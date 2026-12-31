//! Turns that build on earlier ones: `previous_response_id`, compaction capsules, and replayed reasoning.

mod common;

use axum::http::StatusCode;
use common::{
    call, chatgpt, claude, claude_block, claude_hello, gateway, reply, responses_hello, responses_text, start, status,
};
use serde_json::{Value, json};

#[tokio::test]
async fn http_continuations_replay_full_context_for_buffered_and_streamed_turns() {
    for stream in [false, true] {
        let upstream = start(vec![("ready", chatgpt())]).await;
        let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
        let (status, _, _) =
            call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"first","stream":stream})).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) =
            call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","previous_response_id":"resp-1","input":"next"}))
                .await;
        assert_eq!(status, StatusCode::OK);
        let sent = &upstream.received()[1].body;
        assert_eq!(sent["input"].as_array().unwrap().len(), 3);
        assert_eq!(sent["input"][0]["content"][0]["text"], "first");
        assert!(sent.get("previous_response_id").is_none());
        let (status, _, _) = call(
            &gateway,
            "/v1/responses",
            json!({"model":"gpt-5.5","previous_response_id":"resp-1","input":"wrong model"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn claude_compaction_returns_a_replayable_capsule() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses/compact",
        json!({"model":"claude-sonnet-4-6","input":"Summarize this conversation"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["object"], "response.compaction");
    assert_eq!(proxi::compaction::unseal(value["output"][0]["encrypted_content"].as_str().unwrap()).unwrap(), "hello");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"claude-sonnet-4-6","input":[value["output"][0],{"role":"user","content":"Continue"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(upstream.received()[1].body.to_string().contains("Context summary from previous turns"));
}

#[tokio::test]
async fn compaction_trigger_streams_return_a_replayable_capsule() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"claude-sonnet-4-6","input":[{"role":"user","content":"history"},{"type":"compaction_trigger"}],"stream":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("response.completed"));
    assert!(text.contains("cpa-ag-compact-v1:"));
}

/// Reference: CLIProxyAPI ba140c4d. The upstream did the work, so neither another account nor another try repeats it,
/// and the account stays in use.
#[tokio::test]
async fn a_finished_compaction_without_a_summary_is_not_repeated() {
    for (provider, model) in [("anthropic-oauth", "claude-sonnet-4-6"), ("openai-siwc", "gpt-5.4")] {
        for tokens in [&["one"][..], &["one", "two"]] {
            let handler = || {
                reply(move |_, body| {
                    let empty = body.to_string().contains("Summarize to nothing");
                    match (provider, empty) {
                        ("anthropic-oauth", true) => claude_block(&body, json!({"type":"text","text":""})),
                        ("anthropic-oauth", false) => claude_hello(&body),
                        (_, true) => responses_text(""),
                        (_, false) => responses_hello(&body),
                    }
                })
            };
            let upstream = start(tokens.iter().map(|token| (*token, handler())).collect()).await;
            let accounts = tokens.iter().map(|token| (provider, *token)).collect::<Vec<_>>();
            let (gateway, _dir) = gateway(&upstream, &accounts, "");
            let compact = |input: &str| call(&gateway, "/v1/responses/compact", json!({"model":model,"input":input}));
            let (status, _, text) = compact("Summarize to nothing").await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{provider}: {text}");
            assert!(text.contains("compaction returned no text summary"), "{provider}: {text}");
            assert_eq!(upstream.calls().len(), 1, "{provider}: {:?}", upstream.calls());

            // New conversations rotate over the accounts, so the one that gave no summary gets its turn.
            for _ in tokens {
                let (status, _, text) = compact("Summarize this conversation").await;
                assert_eq!(status, StatusCode::OK, "{provider}: {text}");
            }
            let calls = upstream.calls();
            assert!(calls[1..].contains(&calls[0]), "{provider}: {calls:?}");
        }
    }
}

#[tokio::test]
async fn chatgpt_answers_a_compaction_trigger_in_the_turn_itself() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-5.4","input":[{"role":"user","content":"history"},{"type":"compaction_trigger"}],"stream":true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("response.completed"));
    let received = upstream.received();
    assert_eq!(received.len(), 1);
    assert!(received[0].path.ends_with("/responses"), "{}", received[0].path);
    assert!(received[0].body["input"].as_array().unwrap().iter().any(|item| item["type"] == "compaction_trigger"));
    // Codex asks for the summary with no tools, so ChatGPT's image tool stays out of it.
    assert!(received[0].body["tools"].as_array().into_iter().flatten().all(|tool| tool["type"] != "image_generation"));
}

#[tokio::test]
async fn a_chatgpt_compaction_stays_on_the_account_that_wrote_it() {
    let writer = reply(|count, body| if count == 0 { responses_hello(&body) } else { common::limited() });
    let upstream = start(vec![("a-writer", writer), ("b-other", chatgpt())]).await;
    let accounts = [("openai-oauth", "a-writer"), ("openai-oauth", "b-other")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-5.4","prompt_cache_key":"thread-1","stream":true,
            "input":[{"role":"user","content":"history"},{"type":"compaction_trigger"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // The next turn carries the compaction, which only the account that wrote it can read. That account is limited
    // now, so the client waits for it instead of losing the conversation on another account.
    let compacted = json!({"model":"gpt-5.4","prompt_cache_key":"thread-1","input":[
        {"type":"compaction","encrypted_content":"sealed-by-a-writer"},{"role":"user","content":"go on"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", compacted.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    let (status, _, text) = call(&gateway, "/v1/responses", compacted.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert!(text.contains("compacted on a-writer"), "{text}");
    assert_eq!(upstream.calls(), ["a-writer", "a-writer"]);
    // Another session, and even another session sending the same compaction, find the writer by the compaction.
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"new thread"})).await;
    assert_eq!(status, StatusCode::OK);
    let mut forked = compacted;
    forked["prompt_cache_key"] = "fork-of-thread-1".into();
    let (status, _, _) = call(&gateway, "/v1/responses", forked).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.calls(), ["a-writer", "a-writer", "b-other"]);
}

#[tokio::test]
async fn a_summary_proxi_compacted_elsewhere_reaches_chatgpt_as_text() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let capsule = proxi::compaction::seal("the user is fixing the parser", "claude-sonnet-4-6").unwrap();
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-5.4","input":[
            {"type":"compaction","encrypted_content":capsule},
            {"type":"compaction","encrypted_content":"chatgpt-sealed"},
            {"role":"user","content":"go on"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let input = upstream.received()[0].body["input"].clone();
    assert!(input[0]["content"][0]["text"].as_str().unwrap().contains("the user is fixing the parser"), "{input}");
    assert_eq!(input[1]["type"], "compaction");
    assert_eq!(input[1]["encrypted_content"], "chatgpt-sealed");
}

#[tokio::test]
async fn reasoning_from_another_account_is_dropped_and_the_turn_retried() {
    // Encrypted reasoning from another account does not verify.
    let verifying = reply(|_, body| {
        if body["input"].as_array().is_some_and(|items| items.iter().any(|item| item["encrypted_content"] == "foreign"))
        {
            status(
                400,
                json!({"error":{"message":"The encrypted content for item rs_1 could not be verified.","code":"invalid_encrypted_content"}}),
            )
        } else {
            responses_hello(&body)
        }
    });
    let upstream = start(vec![("ready", verifying)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","input":[
        {"type":"message","role":"user","content":[{"type":"input_text","text":"question"}]},
        {"type":"reasoning","summary":[],"encrypted_content":"foreign"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"next"}]}
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    assert_eq!(received.len(), 2);
    let input = received[1].body["input"].as_array().unwrap();
    assert!(input.iter().all(|item| item["type"] != "reasoning"));
    assert_eq!(input.len(), 2);
}

#[tokio::test]
async fn a_restarted_gateway_still_sends_a_compaction_to_the_account_that_wrote_it() {
    // The first account is limited only on its first request, so the second one writes the compaction.
    let first = reply(|count, body| if count == 0 { common::limited() } else { responses_hello(&body) });
    let upstream = start(vec![("a-first", first), ("b-writer", chatgpt())]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = common::store(&dir);
    for token in ["a-first", "b-writer"] {
        store.insert("openai-oauth", common::credentials(token), Some(token)).unwrap();
    }
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let load = || {
        let settings = proxi::Settings {
            config: proxi::config::Config::load(&path).unwrap(),
            compactions: Some(dir.path().join("compactions.json")),
            ..proxi::Settings::default()
        };
        proxi::gateway::Gateway::load(common::registry(&upstream.url), common::store(&dir), settings).unwrap()
    };
    let gateway = load();
    let trigger = json!({"model":"gpt-5.4","prompt_cache_key":"thread-1","stream":true,
        "input":[{"role":"user","content":"history"},{"type":"compaction_trigger"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", trigger).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let compacted = json!({"model":"gpt-5.4","prompt_cache_key":"thread-1","input":[
        {"type":"compaction","encrypted_content":"sealed-by-b-writer"},{"role":"user","content":"go on"}]});
    let (status, _, _) = call(&gateway, "/v1/responses", compacted.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.calls(), ["a-first", "b-writer", "b-writer"]);

    // After a restart nothing else remembers the session, and the first account is healthy again.
    drop(gateway);
    let gateway = load();
    let (status, _, _) = call(&gateway, "/v1/responses", compacted).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.calls().last().unwrap(), "b-writer");
}
