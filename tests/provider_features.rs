mod common;

use axum::http::{HeaderMap, StatusCode};
use common::{call, claude, gateway, reply, start, status};
use proxi::auth::{Credentials, Secret};
use proxi::formats;
use proxi::ir::{Format, Upstream};
use proxi::providers::{AnthropicApi, AnthropicOAuth, OpenAiOAuth, Operation, Provider, Request};
use serde_json::{Value, json};

fn credentials() -> Credentials {
    Credentials {
        access_token: Secret::new("subscription"),
        account_id: Some("account".into()),
        device_id: Some("a".repeat(64)),
        ..Credentials::default()
    }
}
fn prepare(
    provider: &dyn Provider,
    body: Value,
    operation: Operation,
    headers: &HeaderMap,
) -> proxi::Result<proxi::providers::PreparedRequest> {
    let model = body["model"].as_str().unwrap_or("gpt-5.4").to_string();
    provider.prepare(
        Request {
            model: &model,
            headers,
            body,
            stream: true,
            operation,
            session_id: "session",
            client_session: true,
            native: true,
            listed: &[],
        },
        &credentials(),
    )
}

#[test]
fn chatgpt_gets_sdk_requests_in_the_shape_its_backend_accepts() {
    let body = json!({"model":"gpt-5.4","service_tier":"auto","prompt_cache_options":{"mode":"explicit"},
    "context_management":[{"type":"compaction"}],
    "tools":[{"type":"web_search_preview"}],"tool_choice":{"type":"web_search_preview_2025_03_11"},
    "input":[
        {"role":"system","content":"be brief"},
        {"role":"user","content":[{"type":"input_text","text":"q","prompt_cache_breakpoint":{}}]},
        {"type":"function_call","call_id":"c1","name":"now","arguments":""},
        {"type":"function_call_output","call_id":"c1","output":[{"type":"input_text","text":"noon","prompt_cache_breakpoint":{}}]}
    ]});
    let prepared = prepare(&OpenAiOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    let sent = &prepared.body;
    for field in ["service_tier", "prompt_cache_options", "context_management"] {
        assert!(sent.get(field).is_none(), "{field}");
    }
    assert!(!sent.to_string().contains("prompt_cache_breakpoint"), "{sent}");
    assert_eq!(sent["input"][0]["role"], "developer");
    assert_eq!(sent["input"][2]["arguments"], "{}");
    assert_eq!(sent["tools"][0]["type"], "web_search");
    assert_eq!(sent["tool_choice"]["type"], "web_search");
    // Without stored responses, only encrypted reasoning carries the model's state to the next turn.
    assert_eq!(sent["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(prepared.headers["x-codex-routing-hint"], "model=gpt-5.4");

    let fast = json!({"model":"gpt-5.4","service_tier":"fast","input":"q"});
    let prepared = prepare(&OpenAiOAuth::default(), fast, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["service_tier"], "priority");
}

#[test]
fn websocket_keeps_continuation_and_prewarm_fields() {
    let body = json!({"model":"gpt-5.4","input":[],"previous_response_id":"resp_1","generate":false});
    let prepared = prepare(&OpenAiOAuth::default(), body, Operation::WebSocket, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["type"], "response.create");
    assert_eq!(prepared.body["previous_response_id"], "resp_1");
    assert_eq!(prepared.body["generate"], false);
    assert!(prepared.body.get("stream").is_none());
    assert_eq!(prepared.headers["openai-beta"], "responses_websockets=2026-02-06");
    assert_eq!(prepared.headers["authorization"], "Bearer subscription");
}

#[test]
fn alpha_search_removes_cache_options_and_keeps_search_fields() {
    let prepared=prepare(&OpenAiOAuth::default(),json!({"model":"gpt-5.4","query":"docs","filters":{"scope":"web"},"prompt_cache_key":"key","prompt_cache_retention":"24h"}),Operation::Search,&HeaderMap::new()).unwrap();
    assert!(prepared.url.ends_with("/alpha/search"));
    assert_eq!(prepared.body["filters"]["scope"], "web");
    assert!(prepared.body.get("prompt_cache_key").is_none());
}

#[test]
fn claude_count_tokens_uses_the_minimal_wire_contract() {
    let prepared=prepare(&AnthropicOAuth::default(),json!({"model":"claude-sonnet-4-6","system":"Count this too","max_tokens":123,"metadata":{"user_id":"client"},"context_management":{"edits":[]},"messages":[{"role":"user","content":"question"}]}),Operation::CountTokens,&HeaderMap::new()).unwrap();
    for field in ["system", "metadata", "context_management", "max_tokens", "stream"] {
        assert!(prepared.body.get(field).is_none(), "{field}");
    }
    assert!(prepared.body["messages"].to_string().contains("Count this too"));
    assert!(!prepared.body.to_string().contains("billing-header"));
    assert_eq!(
        prepared.headers["anthropic-beta"],
        "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,token-counting-2024-11-01"
    );
    assert!(
        prepare(
            &AnthropicOAuth::default(),
            json!({"model":"claude-sonnet-4-6","messages":[]}),
            Operation::CountTokens,
            &HeaderMap::new()
        )
        .is_err()
    );
}

#[test]
fn claude_betas_follow_tools_fast_mode_and_thinking_display() {
    let prepared=prepare(&AnthropicOAuth::default(),json!({"model":"claude-opus-5-5","max_tokens":1024,"speed":"fast","thinking":{"type":"adaptive","display":"summarized"},"tools":[{"name":"lookup","input_schema":{"type":"object"},"defer_loading":true}],"messages":[{"role":"user","content":"question"}],"betas":["future-beta"]}),Operation::Generate,&HeaderMap::new()).unwrap();
    let betas = prepared.headers["anthropic-beta"].to_str().unwrap();
    for beta in [
        "advanced-tool-use-2025-11-20",
        "fast-mode-2026-02-01",
        "future-beta",
        "mid-conversation-tool-changes-2026-07-01",
    ] {
        assert!(betas.contains(beta), "{beta}");
    }
    assert!(!betas.contains("redact-thinking"));
    assert!(prepared.body.get("betas").is_none());
}

#[test]
fn translated_requests_to_the_newest_claude_models_show_their_thinking() {
    let codex = |summary: Value| {
        let body =
            json!({"model":"claude-opus-5-5","reasoning":{"effort":"high","summary":summary},"input":"question"});
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-opus-5-5", None).unwrap().0
    };
    assert_eq!(codex(json!("auto"))["thinking"]["display"], "summarized");
    assert_eq!(codex(json!("none"))["thinking"]["display"], "omitted");
    // A client that did not say gets the progress Claude Code shows, rather than redacted thinking.
    let body = codex(Value::Null);
    assert_eq!(body["thinking"]["display"], "omitted");
    let unsaid = json!({"model":"claude-opus-5-5","reasoning":{"effort":"high"},"input":"question"});
    let (body, _) = formats::translate(Format::Responses, Upstream::Claude, &unsaid, "claude-opus-5-5", None).unwrap();
    assert!(body["thinking"].get("display").is_none(), "{body}");
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["thinking"]["display"], "updates");
    let betas = prepared.headers["anthropic-beta"].to_str().unwrap();
    assert!(betas.contains("thinking-display-updates-2026-08-18") && !betas.contains("redact-thinking"), "{betas}");
}

#[test]
fn an_agent_sdk_identity_line_is_replaced_by_claude_codes_own() {
    for line in [
        "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.",
        "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
    ] {
        let body = json!({"model":"claude-sonnet-4-6","max_tokens":64,"system":[
            {"type":"text","text":line},{"type":"text","text":"Answer in French."}
        ],"messages":[{"role":"user","content":"question"}]});
        let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
        let sent = prepared.body.to_string();
        assert!(!sent.contains(line), "{sent}");
        assert_eq!(prepared.body["system"][1]["text"], "You are Claude Code, Anthropic's official CLI for Claude.");
        assert!(sent.contains("Answer in French."), "{sent}");
    }
}

#[test]
fn compaction_capsules_round_trip_and_reject_damage() {
    let capsule = proxi::compaction::seal("Keep the current task", "claude-sonnet-4-6").unwrap();
    assert!(capsule.starts_with("cpa-ag-compact-v1:"));
    assert_eq!(proxi::compaction::unseal(&capsule).unwrap(), "Keep the current task");
    let mut body = json!({"input":[{"type":"compaction","encrypted_content":capsule},{"type":"compaction","encrypted_content":"foreign"},{"role":"user","content":"next"}]});
    proxi::compaction::expand(&mut body).unwrap();
    assert_eq!(body["input"].as_array().unwrap().len(), 2);
    assert_eq!(body["input"][0]["role"], "developer");
    assert!(body["input"][0]["content"][0]["text"].as_str().unwrap().contains("Keep the current task"));
    let mut corrupt = capsule.into_bytes();
    corrupt[30] = if corrupt[30] == b'A' { b'B' } else { b'A' };
    assert!(proxi::compaction::unseal(std::str::from_utf8(&corrupt).unwrap()).is_err());
}

#[test]
fn compaction_summary_ignores_the_clients_output_schema() {
    let body = json!({"model":"claude-sonnet-4-6","input":[
        {"role":"user","content":"plan the migration"},
        {"type":"configuration_update","reasoning":{"effort":"high"}},
        {"type":"compaction_trigger"}],
        "text":{"format":{"type":"json_schema","name":"answer","schema":{"type":"object"}}}});
    let summary = proxi::compaction::summary(body).unwrap();
    assert!(summary.get("text").is_none());
    let types: Vec<_> = summary["input"].as_array().unwrap().iter().map(|item| &item["type"]).collect();
    assert!(!types.iter().any(|kind| *kind == "configuration_update" || *kind == "compaction_trigger"), "{types:?}");
}

#[test]
fn pdf_content_and_file_urls_map_between_responses_and_claude() {
    let input = json!({"model":"claude-sonnet-4-6","input":[{"role":"user","content":[{"type":"input_file","filename":"notes.pdf","file_data":"data:application/pdf;base64,JVBERg=="},{"type":"input_file","file_url":"https://example.invalid/notes.pdf"}]}]});
    let (claude, _) =
        formats::translate(Format::Responses, Upstream::Claude, &input, "claude-sonnet-4-6", None).unwrap();
    assert_eq!(claude["messages"][0]["content"][0]["type"], "document");
    assert_eq!(claude["messages"][0]["content"][0]["source"]["media_type"], "application/pdf");
    assert_eq!(claude["messages"][0]["content"][1]["source"]["type"], "url");
    let (back, _) = formats::translate(Format::Claude, Upstream::Responses, &claude, "gpt-5.4", None).unwrap();
    assert_eq!(back["input"][0]["content"][0]["file_data"], "data:application/pdf;base64,JVBERg==");
}

#[test]
fn discovered_tools_are_deferred_and_referenced_after_a_stable_anchor() {
    let body = json!({"tools":[{"type":"tool_search","execution":"client"},{"type":"function","name":"hidden","defer_loading":true,"parameters":{"type":"object"}}],"input":[
        {"role":"user","content":"find tool"},
        {"type":"tool_search_call","execution":"client","call_id":"search1","arguments":{"query":"file"}},
        {"type":"tool_search_output","call_id":"search1","tools":[{"type":"function","name":"read_file","parameters":{"type":"object"}}]}
    ]});
    let (claude, _) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let tools = claude["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|tool| tool["name"] == "hidden"));
    let anchor = tools.iter().position(|tool| tool["name"] == "tool_search_deferred_anchor").unwrap();
    let discovered = tools.iter().position(|tool| tool["name"] == "read_file").unwrap();
    assert!(anchor < discovered);
    assert_eq!(tools[discovered]["defer_loading"], true);
    assert!(claude["messages"].to_string().contains("tool_reference"));
}

#[test]
fn local_count_matches_bpe_segments_including_tools() {
    let body = json!({"instructions":"Read carefully","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello world"}]}],"tools":[{"type":"function","name":"lookup","description":"Search","parameters":{"type":"object"}}]});
    let count = OpenAiOAuth::default().local_response(Operation::CountTokens, &body, "gpt-5.4").unwrap().unwrap();
    let expected = tiktoken_rs::o200k_base_singleton()
        .encode_ordinary("Read carefully\nhello world\nlookup\nSearch\n{\"type\":\"object\"}")
        .len();
    assert_eq!(count["input_tokens"], expected);
    let plain = OpenAiOAuth::default()
        .local_response(Operation::CountTokens, &json!({"input":"hello world"}), "gpt-6-astra")
        .unwrap()
        .unwrap();
    assert_eq!(plain["input_tokens"], tiktoken_rs::o200k_base_singleton().encode_ordinary("hello world").len());
}

#[test]
fn modern_claude_instructions_use_mid_conversation_system_turns() {
    let body = json!({"model":"claude-opus-5-5","system":"Caller instructions","max_tokens":1024,"messages":[{"role":"user","content":"Question"},{"role":"assistant","content":"Previous answer"}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["messages"][1]["role"], "system");
    assert_eq!(prepared.body["messages"][1]["content"][0]["text"], "Caller instructions");
    assert_eq!(prepared.body["messages"][2]["role"], "assistant");
    assert!(prepared.body["messages"][0]["content"][0]["text"].as_str().unwrap().contains("# currentDate"));
    assert_eq!(prepared.body["messages"][0]["content"][1]["text"], "Question");
}

#[test]
fn cloaked_claude_requests_with_thinking_carry_claude_code_context_management() {
    let body = json!({"model":"claude-opus-5-5","max_tokens":1024,"thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"Question"}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["context_management"]["edits"][0]["type"], "clear_thinking_20251015");
    assert_eq!(prepared.body["context_management"]["edits"][0]["keep"], "all");
    // Anthropic rejects the edit without thinking.
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"thinking":{"type":"disabled"},"messages":[{"role":"user","content":"Question"}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert!(prepared.body.get("context_management").is_none());
}
#[test]
fn claude_cache_limit_preserves_final_tool_and_system_boundaries() {
    let cache = json!({"type":"ephemeral"});
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", "claude-cli/2.1.280".parse().unwrap());
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,
        "tools":[{"name":"one","input_schema":{"type":"object"},"cache_control":cache},{"name":"two","input_schema":{"type":"object"},"cache_control":cache}],
        "system":[{"type":"text","text":"first","cache_control":cache},{"type":"text","text":"last","cache_control":cache}],
        "messages":[{"role":"user","content":[{"type":"text","text":"old","cache_control":cache},{"type":"text","text":"recent","cache_control":cache}]}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &headers).unwrap();
    // A system prompt without Claude Code's billing block gets one first, marked for signing.
    assert!(prepared.body["system"][0]["text"].as_str().unwrap().ends_with("cch=proxi;"));
    assert!(prepared.body["system"][1].get("cache_control").is_none());
    assert!(prepared.body["tools"][0].get("cache_control").is_none());
    assert!(prepared.body["system"][2].get("cache_control").is_some());
    assert!(prepared.body["tools"][1].get("cache_control").is_some());
    assert!(prepared.body["messages"][0]["content"][1].get("cache_control").is_some());
}

#[test]
fn rate_limit_resets_accept_fractional_and_date_formats() {
    let provider = AnthropicOAuth::default();
    let reset = chrono::Utc::now().timestamp() as f64 + 3600.5;
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-ratelimit-unified-5h-status", "rejected".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-5h-reset", format!("{reset:.3}").parse().unwrap());
    let failure = provider.classify(429, &headers, &json!({}));
    assert_eq!(failure.scope, proxi::providers::Scope::Account);
    // The reset, plus up to 30 seconds of slack.
    let seconds = failure.retry_after.unwrap().as_secs();
    assert!((3590..=3631).contains(&seconds), "{seconds}");

    // The 7d_oi window limits some models, not the whole subscription, while the shared windows have room.
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-7d_oi-status", "rejected".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-5h-status", "allowed".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-7d-status", "allowed_warning".parse().unwrap());
    assert_eq!(provider.classify(429, &headers, &json!({})).scope, proxi::providers::Scope::Model);

    // An overage rejection's unified reset is the end of the billing period, not a time to wait for.
    let month = (chrono::Utc::now().timestamp() + 20 * 86_400).to_string();
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-ratelimit-unified-status", "rejected".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-representative-claim", "overage".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-reset", month.parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-overage-reset", month.parse().unwrap());
    let failure = provider.classify(429, &headers, &json!({}));
    assert_eq!(failure.scope, proxi::providers::Scope::Model);
    assert!(failure.retry_after.is_none());

    // A shared-window reset past the seven-day window is ignored.
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-ratelimit-unified-7d-status", "rejected".parse().unwrap());
    headers.insert("anthropic-ratelimit-unified-7d-reset", month.parse().unwrap());
    let failure = provider.classify(429, &headers, &json!({}));
    assert_eq!(failure.scope, proxi::providers::Scope::Account);
    assert!(failure.retry_after.is_none());

    let mut headers = HeaderMap::new();
    let date = (chrono::Utc::now() + chrono::Duration::seconds(120)).to_rfc2822();
    headers.insert("retry-after", date.parse().unwrap());
    let seconds = OpenAiOAuth::default().classify(429, &headers, &json!({})).retry_after.unwrap().as_secs();
    assert!((110..=120).contains(&seconds), "{seconds}");
    headers.insert("retry-after", "2.5".parse().unwrap());
    assert_eq!(
        OpenAiOAuth::default().classify(429, &headers, &json!({})).retry_after,
        Some(std::time::Duration::from_millis(2500))
    );
}

#[test]
fn incomplete_codex_tool_output_becomes_a_claude_tool_error() {
    let body = json!({"model":"claude-sonnet-4-6","input":[
        {"type":"function_call","call_id":"call_1","name":"shell","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_1","output":"interrupted","status":"incomplete"}
    ]});
    let (claude, _) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let result = claude["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .find(|b| b["type"] == "tool_result")
        .unwrap()
        .clone();
    assert_eq!(result["is_error"], true);
}

#[test]
fn claude_subscription_requests_carry_a_request_id() {
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"Question"}]});
    let first = prepare(&AnthropicOAuth::default(), body.clone(), Operation::Generate, &HeaderMap::new()).unwrap();
    let second = prepare(&AnthropicOAuth::default(), body.clone(), Operation::Generate, &HeaderMap::new()).unwrap();
    assert_ne!(first.headers["x-client-request-id"], second.headers["x-client-request-id"]);
    // Claude Code's own ID passes through.
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", "claude-cli/2.1.280".parse().unwrap());
    headers.insert("x-client-request-id", "client-id".parse().unwrap());
    let native = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &headers).unwrap();
    assert_eq!(native.headers["x-client-request-id"], "client-id");
}

#[test]
fn codex_subagent_tasks_and_long_call_ids_translate_for_claude_and_gpt() {
    let body = json!({"model":"claude-sonnet-4-6","input":[
        {"type":"agent_message","author":"root","recipient":"worker","content":[{"type":"encrypted_content","encrypted_content":"Review the diff"}]}
    ]});
    let (claude, _) =
        formats::translate(Format::Responses, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    assert_eq!(claude["messages"][0]["role"], "user");
    assert!(claude["messages"][0].to_string().contains("Review the diff"));

    let id = format!("toolu_{}", "x".repeat(80));
    let body = json!({"model":"gpt-5.4","max_tokens":16,"messages":[
        {"role":"user","content":"run it"},
        {"role":"assistant","content":[{"type":"tool_use","id":id,"name":"shell","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":"done"}]}
    ]});
    let (responses, _) = formats::translate(Format::Claude, Upstream::Responses, &body, "gpt-5.4", None).unwrap();
    let ids =
        responses["input"].as_array().unwrap().iter().filter_map(|item| item["call_id"].as_str()).collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
    assert!(ids[0].len() <= 64);
}

#[test]
fn thinking_from_another_account_is_dropped_after_a_signature_error() {
    let provider = AnthropicOAuth::default();
    let body = json!({"messages":[
        {"role":"user","content":"question"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"other"},{"type":"text","text":"answer"}]},
        {"role":"user","content":"next"}
    ]});
    let error = json!({"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block"}});
    let repaired = provider.repair(400, &error, &body).unwrap();
    assert_eq!(repaired["messages"][1]["content"], json!([{"type":"text","text":"answer"}]));
    assert!(provider.repair(400, &json!({"error":{"message":"bad"}}), &body).is_none());
}

fn claude_code_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", "claude-cli/2.1.280".parse().unwrap());
    headers
}

#[test]
fn signed_thinking_on_newer_claude_models_is_dropped_on_a_prefix_change() {
    let history = |model: &str, thinking: Value| {
        let mut body = json!({"model":model,"max_tokens":1024,"messages":[
            {"role":"user","content":"question"},
            {"role":"assistant","content":[{"type":"thinking","thinking":"t","signature":"sig"},{"type":"text","text":"answer"}]},
            {"role":"user","content":"again"}]});
        if !thinking.is_null() {
            body["thinking"] = thinking;
        }
        body
    };
    // A native Claude Code request without thinking settings runs adaptive, so it gets the binding and its beta.
    let prepared = prepare(
        &AnthropicOAuth::default(),
        history("claude-opus-5-5", Value::Null),
        Operation::Generate,
        &claude_code_headers(),
    )
    .unwrap();
    assert_eq!(prepared.body["thinking"]["type"], "adaptive");
    assert_eq!(prepared.body["thinking"]["block_binding"]["prefix_mismatch_behavior"], "drop_block");
    assert!(prepared.headers["anthropic-beta"].to_str().unwrap().contains("thinking-binding-controls-2026-08-01"));
    // Sonnet 5.5 takes the binding only with adaptive thinking; older models and forced tools never get it. Opus 5.5
    // refuses forced tools, which become a choice, so the forced case is Haiku 5.5's.
    let enabled = json!({"type":"enabled","budget_tokens":2048});
    for body in [history("claude-sonnet-5-5", enabled.clone()), history("claude-sonnet-4-6", Value::Null), {
        let mut body = history("claude-haiku-5-5", Value::Null);
        body["tool_choice"] = json!({"type":"any"});
        body
    }] {
        let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &claude_code_headers()).unwrap();
        assert!(prepared.body["thinking"]["block_binding"].is_null(), "{}", prepared.body["model"]);
    }
    // A caller's own choice stays.
    let mut body =
        history("claude-opus-5-5", json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"error"}}));
    body["model"] = "claude-opus-5-5".into();
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &claude_code_headers()).unwrap();
    assert_eq!(prepared.body["thinking"]["block_binding"]["prefix_mismatch_behavior"], "error");
    // An API key gets the binding too: a failover from a subscription changes the prefix.
    let prepared = prepare(
        &AnthropicApi::default(),
        history("claude-opus-5-5", Value::Null),
        Operation::Generate,
        &HeaderMap::new(),
    )
    .unwrap();
    assert_eq!(prepared.body["thinking"]["block_binding"]["prefix_mismatch_behavior"], "drop_block");
    assert!(prepared.headers["anthropic-beta"].to_str().unwrap().contains("thinking-binding-controls-2026-08-01"));
}

#[test]
fn sonnet_5_5_turns_thinking_off_between_tools() {
    for provider in [&AnthropicOAuth::default() as &dyn Provider, &AnthropicApi::default()] {
        let body = json!({"model":"claude-sonnet-5-5","max_tokens":1024,"thinking":{"type":"disabled"},
            "output_config":{"effort":"low"},"messages":[{"role":"user","content":"hi"}]});
        let prepared = prepare(provider, body, Operation::Generate, &claude_code_headers()).unwrap();
        assert_eq!(prepared.body["thinking"], json!({"type":"between_tools"}));
        assert!(prepared.body["output_config"]["effort"].is_null());
    }
}

#[test]
fn a_replaced_date_reminder_keeps_the_users_text_and_the_callers_date() {
    let reminder = "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# currentDate\nToday's date is 2026-01-02.\n</system-reminder>\n\nfix the bug";
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"system":"be brief","messages":[{"role":"user","content":reminder}]});
    let provider = AnthropicOAuth::default();
    let headers = HeaderMap::new();
    let prepared = provider
        .prepare(
            Request {
                model: "claude-sonnet-4-6",
                headers: &headers,
                body,
                stream: true,
                operation: Operation::Generate,
                session_id: "date-session",
                client_session: true,
                native: false,
                listed: &[],
            },
            &credentials(),
        )
        .unwrap();
    let texts = prepared.body["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("|");
    assert!(texts.contains("fix the bug"), "{texts}");
    assert!(texts.contains("Today's date is 2026-01-02."), "{texts}");
    assert_eq!(texts.matches("currentDate").count(), 1, "{texts}");
}

#[test]
fn replayed_codex_web_searches_keep_a_declared_search_tool() {
    let body = |extra: Value| {
        let mut body = json!({"model":"gpt-5.4","input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"look it up"}]},
            {"type":"web_search_call","id":"ws_1","status":"completed","action":{"type":"search","query":"x"}}]});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        body
    };
    let provider = OpenAiOAuth::default();
    let prepared = prepare(&provider, body(json!({})), Operation::Generate, &HeaderMap::new()).unwrap();
    let tools = prepared.body["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["type"] == "web_search"));
    // Responses Lite has no hosted tools, so the replayed search is dropped. WebSocket requests flag it in metadata.
    let lite = json!({"client_metadata":{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}});
    let prepared = prepare(&provider, body(lite), Operation::Generate, &HeaderMap::new()).unwrap();
    assert!(prepared.body["input"].as_array().unwrap().iter().all(|item| item["type"] != "web_search_call"));
    assert!(prepared.body["tools"].as_array().into_iter().flatten().all(|tool| tool["type"] != "web_search"));
    // Tools as an input item do not make a request Lite: only the flag tells the backend to treat it so.
    let mut items = body(json!({}));
    items["input"].as_array_mut().unwrap().insert(0, json!({"type":"additional_tools","role":"developer","tools":[]}));
    let prepared = prepare(&provider, items, Operation::Generate, &HeaderMap::new()).unwrap();
    assert!(prepared.body["input"].as_array().unwrap().iter().any(|item| item["type"] == "web_search_call"));
    assert!(prepared.body["tools"].as_array().unwrap().iter().any(|tool| tool["type"] == "web_search"));
    // A declared search tool is left alone.
    let declared = json!({"tools":[{"type":"web_search_preview"}]});
    let prepared = prepare(&provider, body(declared), Operation::Compact, &HeaderMap::new()).unwrap();
    assert_eq!(
        prepared.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tool| tool["type"].as_str().unwrap().starts_with("web_search"))
            .count(),
        1
    );
}

#[test]
fn codex_responses_lite_keeps_parallel_tool_calls_off_without_tools() {
    // Lite moves tools into an `additional_tools` input item, and the backend rejects it unless parallel tool calls
    // are off.
    let body = json!({"model":"gpt-5.4","parallel_tool_calls":true,"input":[
        {"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"shell","parameters":{}}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]});
    let provider = OpenAiOAuth::default();
    let mut headers = HeaderMap::new();
    headers.insert("x-openai-internal-codex-responses-lite", "true".parse().unwrap());
    let prepared = prepare(&provider, body.clone(), Operation::Generate, &headers).unwrap();
    assert_eq!(prepared.body["parallel_tool_calls"], false);
    let mut ws = body.clone();
    ws["client_metadata"] = json!({"ws_request_header_x_openai_internal_codex_responses_lite":"true"});
    let prepared = prepare(&provider, ws, Operation::WebSocket, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["parallel_tool_calls"], false);
    // Lite compaction has the same rule, and gets the instructions a turn gets.
    let prepared = prepare(&provider, body.clone(), Operation::Compact, &headers).unwrap();
    assert_eq!(prepared.body["parallel_tool_calls"], false);
    assert_eq!(prepared.body["instructions"], "");
    // Without Lite and without tools, an HTTP compaction sends no `parallel_tool_calls`, and a WebSocket turn keeps
    // what the client sent.
    let mut plain = body;
    plain["input"].as_array_mut().unwrap().remove(0);
    let prepared = prepare(&provider, plain.clone(), Operation::Compact, &HeaderMap::new()).unwrap();
    assert!(prepared.body.get("parallel_tool_calls").is_none());
    let prepared = prepare(&provider, plain, Operation::WebSocket, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["parallel_tool_calls"], true);
}

#[test]
fn codex_compaction_cleans_tool_schemas() {
    // A schema the backend cannot compile fails compaction as it fails a turn. Reference: CLIProxyAPI
    // NormalizeCodexToolSchemas on the compact path.
    let body = json!({"model":"gpt-5.4","input":"hi","tools":[{"type":"function","name":"read",
        "parameters":{"type":"object"}}]});
    let generate = prepare(&OpenAiOAuth::default(), body.clone(), Operation::Generate, &HeaderMap::new()).unwrap();
    let compact = prepare(&OpenAiOAuth::default(), body, Operation::Compact, &HeaderMap::new()).unwrap();
    assert_eq!(compact.body["tools"][0]["parameters"], generate.body["tools"][0]["parameters"]);
    assert_eq!(compact.body["tools"][0]["parameters"]["properties"], json!({}));
}

#[test]
fn codex_compaction_drops_reasoning_carried_over_from_another_provider() {
    let body = json!({"model":"gpt-5.4","input":[
        {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
        {"type":"reasoning","summary":[],"encrypted_content":"cpx-claude:sig"},
        {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"gAAAA-own"}]});
    let compact = prepare(&OpenAiOAuth::default(), body, Operation::Compact, &HeaderMap::new()).unwrap();
    let input = compact.body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2, "{}", compact.body);
    assert_eq!(input[1]["encrypted_content"], "gAAAA-own");
}

#[test]
fn built_in_client_versions_reach_the_upstream_identity() {
    let codex = proxi::providers::CODEX_VERSION;
    let prepared = prepare(
        &OpenAiOAuth::default(),
        json!({"model":"gpt-5.4","input":"hi"}),
        Operation::Generate,
        &HeaderMap::new(),
    )
    .unwrap();
    assert!(prepared.headers["user-agent"].to_str().unwrap().starts_with(&format!("codex-tui/{codex} ")));
    let claude = proxi::providers::CLAUDE_CODE_VERSION;
    let body =
        json!({"model":"claude-sonnet-4-6","max_tokens":64,"system":"s","messages":[{"role":"user","content":"hi"}]});
    let provider = AnthropicOAuth::default();
    let headers = HeaderMap::new();
    let prepared = provider
        .prepare(
            Request {
                model: "claude-sonnet-4-6",
                headers: &headers,
                body,
                stream: true,
                operation: Operation::Generate,
                session_id: "s",
                client_session: true,
                native: false,
                listed: &[],
            },
            &credentials(),
        )
        .unwrap();
    assert_eq!(prepared.headers["user-agent"], format!("claude-cli/{claude} (external, cli)"));
    assert!(prepared.body["system"][0]["text"].as_str().unwrap().contains(&format!("cc_version={claude}.")));
}

#[test]
fn translated_cache_breakpoints_stay_within_anthropic_limit_after_cloaking() {
    let body = json!({"model":"claude-sonnet-4-6","messages":[
        {"role":"system","content":"house rules"},
        {"role":"user","content":"question"}
    ],"tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]});
    let (claude, _) = formats::translate(Format::Chat, Upstream::Claude, &body, "claude-sonnet-4-6", None).unwrap();
    let prepared = prepare(&AnthropicOAuth::default(), claude, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["tools"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(prepared.body.to_string().matches("\"cache_control\"").count(), 3);
}

#[test]
fn codex_backend_requests_carry_a_routing_hint_and_keep_summary_delivery() {
    let mut headers = HeaderMap::new();
    headers.insert("x-codex-routing-hint", "model=gpt-5.5".parse().unwrap());
    let body = json!({"model":"gpt-5.4","input":"question","service_tier":"priority",
        "stream_options":{"include_usage":true,"reasoning_summary_delivery":"sequential_cutoff"}});
    let prepared = prepare(&OpenAiOAuth::default(), body, Operation::Generate, &headers).unwrap();
    // A native client's copy names the model it asked for, so the hint follows the model actually sent.
    assert_eq!(prepared.headers["x-codex-routing-hint"], "model=gpt-5.4;tier=priority");
    assert_eq!(prepared.body["stream_options"], json!({"reasoning_summary_delivery":"sequential_cutoff"}));
    let body = json!({"model":"gpt-5.4","input":"question","stream_options":{"include_usage":true}});
    let prepared = prepare(&OpenAiOAuth::default(), body, Operation::WebSocket, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.headers["x-codex-routing-hint"], "model=gpt-5.4");
    assert!(prepared.body.get("stream_options").is_none());
    let body = json!({"model":"gpt-5.4","query":"docs"});
    let prepared = prepare(&OpenAiOAuth::default(), body, Operation::Search, &HeaderMap::new()).unwrap();
    assert!(prepared.headers.get("x-codex-routing-hint").is_none());
}

#[test]
fn cloaked_claude_requests_drop_sampling_the_model_or_thinking_rejects() {
    let cloaked =
        |body: Value| prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap().body;
    let message = json!([{"role":"user","content":"question"}]);
    let body = cloaked(json!({"model":"claude-opus-5-5","max_tokens":64,"temperature":0.2,"messages":message}));
    assert!(body.get("temperature").is_none());
    // An older model keeps the temperature, but not both settings.
    let body =
        cloaked(json!({"model":"claude-sonnet-4-6","max_tokens":64,"temperature":0.2,"top_p":0.5,"messages":message}));
    assert_eq!(body["temperature"], 0.2);
    assert!(body.get("top_p").is_none());
    let thinking = json!({"type":"enabled","budget_tokens":2048});
    let body = cloaked(json!({"model":"claude-sonnet-4-6","max_tokens":4096,"thinking":thinking,
        "temperature":0.5,"top_p":0.97,"top_k":5,"messages":message}));
    assert!(body.get("temperature").is_none() && body.get("top_k").is_none());
    assert_eq!(body["top_p"], 0.97);
    // Claude Code's own requests are its to shape.
    let native = prepare(
        &AnthropicOAuth::default(),
        json!({"model":"claude-opus-5-5","max_tokens":64,"temperature":1,"messages":message}),
        Operation::Generate,
        &claude_code_headers(),
    )
    .unwrap();
    assert_eq!(native.body["temperature"], 1);
}

#[test]
fn claude_betas_match_what_claude_code_sends_for_each_kind_of_request() {
    let betas = |body: Value, headers: &HeaderMap| {
        let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, headers).unwrap();
        prepared.headers["anthropic-beta"].to_str().unwrap().to_string()
    };
    let claude_code = |list: &str| {
        let mut headers = claude_code_headers();
        headers.insert("anthropic-beta", list.parse().unwrap());
        headers
    };
    let message = json!([{"role":"user","content":"question"}]);
    let user_id =
        json!({"user_id": json!({"device_id":"a".repeat(64),"account_uuid":"","session_id":"s"}).to_string()});

    // Claude Code's main loop, pointed at proxi with a client key: the account's OAuth beta and long cache TTL.
    let main = "claude-code-20250219,interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,\
                thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05,\
                effort-2025-11-24";
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":32000,"metadata":user_id,"messages":message});
    assert_eq!(
        betas(body.clone(), &claude_code(main)),
        format!(
            "claude-code-20250219,oauth-2025-04-20,{},extended-cache-ttl-2025-04-11",
            main.strip_prefix("claude-code-20250219,").unwrap()
        )
    );
    // A subagent without a one-hour breakpoint has no long cache TTL.
    let mut subagent = claude_code(main);
    subagent.insert("x-claude-code-agent-id", "agent-1".parse().unwrap());
    assert!(!betas(body, &subagent).contains("extended-cache-ttl"));

    // The 2.1.280 session-title helper sends a short list of its own, without Claude Code's main beta.
    let title = "interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,thinking-token-count-2026-05-13,\
                 context-management-2025-06-27,prompt-caching-scope-2026-01-05,structured-outputs-2025-12-15,\
                 server-side-fallback-2026-06-01,fallback-credit-2026-06-01,cache-diagnosis-2026-04-07";
    let body = json!({"model":"claude-haiku-4-5-20251001","max_tokens":512,"metadata":user_id,
        "system":[{"type":"text","text":"Generate a concise title for naming a coding session."}],
        "output_config":{"format":{"type":"json_schema","schema":{"type":"object","properties":{"title":{"type":"string"}}}}},
        "messages":[{"role":"user","content":"<session>fix the build</session>"}]});
    assert_eq!(betas(body, &claude_code(title)), format!("oauth-2025-04-20,{title}"));

    // Another client gets Claude Code's list for its body. Managed betas it asks for take their place in that list;
    // others belong to newer clients and follow it.
    let mut headers = HeaderMap::new();
    headers
        .insert("anthropic-beta", "future-beta,interleaved-thinking-2025-05-14,context-1m-2025-08-07".parse().unwrap());
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"messages":message});
    assert_eq!(
        betas(body, &headers),
        "claude-code-20250219,oauth-2025-04-20,context-1m-2025-08-07,interleaved-thinking-2025-05-14,\
         redact-thinking-2026-02-12,context-management-2025-06-27,prompt-caching-scope-2026-01-05,\
         tool-provenance-2026-10-26,thinking-token-count-2026-05-13,effort-2025-11-24,extended-cache-ttl-2025-04-11,\
         future-beta"
    );
    // A quota probe has neither effort nor the long cache TTL.
    let probe = json!({"model":"claude-sonnet-4-6","max_tokens":1,"messages":[{"role":"user","content":"quota"}]});
    let list = betas(probe, &HeaderMap::new());
    assert!(!list.contains("effort") && !list.contains("extended-cache-ttl"), "{list}");
}

#[test]
fn claude_code_requests_name_the_account_they_use_not_the_callers_login() {
    let caller = json!({"device_id":"b".repeat(64),"account_uuid":"callers-own","session_id":"s1"}).to_string();
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"metadata":{"user_id":caller},
        "messages":[{"role":"user","content":"question"}]});
    let user_id = |headers: &HeaderMap| {
        let prepared = prepare(&AnthropicOAuth::default(), body.clone(), Operation::Generate, headers).unwrap();
        let session = prepared.headers["x-claude-code-session-id"].to_str().unwrap().to_string();
        let user_id: Value = serde_json::from_str(prepared.body["metadata"]["user_id"].as_str().unwrap()).unwrap();
        (user_id, session)
    };
    // Claude Code keeps the session it names.
    let (native, _) = user_id(&claude_code_headers());
    assert_eq!(native, json!({"device_id":"a".repeat(64),"account_uuid":"account","session_id":"s1"}));
    // Any other caller's session becomes a UUIDv4 scoped to the account, the same in the header and the body.
    let (translated, header) = user_id(&HeaderMap::new());
    let session = translated["session_id"].as_str().unwrap();
    assert_eq!(session, header);
    let uuid = uuid::Uuid::parse_str(session).unwrap();
    assert_eq!(uuid.get_version_num(), 4);
    assert_eq!(translated["device_id"], "a".repeat(64));
    assert_eq!(translated["account_uuid"], "account");
}

#[test]
fn requests_proxi_sends_as_claude_code_cache_like_claude_code() {
    // A client without breakpoints of its own on a subscription: Claude Code's breakpoints, for an hour.
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"system":"be brief",
        "tools":[{"name":"read","input_schema":{"type":"object"}}],"messages":[{"role":"user","content":"question"}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    let sent = &prepared.body;
    let hour = json!({"type":"ephemeral","ttl":"1h"});
    assert_eq!(sent["tools"][0]["cache_control"], hour);
    assert_eq!(
        sent["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().last().unwrap()["cache_control"],
        hour,
        "{sent}"
    );
    assert!(prepared.headers["anthropic-beta"].to_str().unwrap().contains("extended-cache-ttl-2025-04-11"));

    // A client's own breakpoints and Claude Code's own requests are left as they are.
    let own = json!({"model":"claude-sonnet-4-6","max_tokens":1024,
        "messages":[{"role":"user","content":[{"type":"text","text":"q","cache_control":{"type":"ephemeral"}}]}]});
    for headers in [HeaderMap::new(), claude_code_headers()] {
        let prepared = prepare(&AnthropicOAuth::default(), own.clone(), Operation::Generate, &headers).unwrap();
        let blocks = prepared.body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
        assert_eq!(blocks.as_array().unwrap().last().unwrap()["cache_control"], json!({"type":"ephemeral"}));
    }
}

#[test]
fn gpt_commentary_a_claude_client_sends_back_reaches_anthropic_as_text() {
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":100,"messages":[
        {"role":"user","content":"fix it"},
        {"role":"assistant","content":[
            {"type":"thinking","thinking":"I'll check the tests first.","signature":"cpx-commentary:"},
            {"type":"thinking","thinking":"","signature":"cpx-commentary:"},
            {"type":"thinking","thinking":"private","signature":"cpx-codex:ENC"},
            {"type":"text","text":"Done."}]},
        {"role":"user","content":"and now?"}]});
    for provider in [&AnthropicOAuth::default() as &dyn Provider, &AnthropicApi::default()] {
        let prepared = prepare(provider, body.clone(), Operation::Generate, &HeaderMap::new()).unwrap();
        assert_eq!(
            prepared.body["messages"][1]["content"],
            json!([{"type":"text","text":"I'll check the tests first."},{"type":"text","text":"Done."}])
        );
        assert!(!prepared.body.to_string().contains("cpx-"), "{}", prepared.body);
    }
}

#[tokio::test]
async fn an_anthropic_key_without_credit_fails_over_before_any_output_and_rests() {
    let broke = || {
        status(
            400,
            json!({"type":"error","error":{"type":"invalid_request_error",
            "message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."}}),
        )
    };
    let upstream = start(vec![("sk-ant-broke", reply(move |_, _| broke())), ("sk-ant-ready", claude())]).await;
    let accounts = [("anthropic-api", "sk-ant-broke"), ("anthropic-api", "sk-ant-ready")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    for _ in 0..2 {
        let body =
            json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]});
        let (code, _, text) = call(&gateway, "/v1/messages", body).await;
        assert_eq!(code, StatusCode::OK, "{text}");
    }
    // The drained key is asked once; the second request goes straight to the account with credit.
    assert_eq!(upstream.calls(), ["sk-ant-broke", "sk-ant-ready", "sk-ant-ready"]);
}

/// Claude Code 2.1.321's main-thread list for an interactive turn. Reference: CLIProxyAPI b4e7dbd2 and 704d76b3.
const MAIN_2_1_321: &str = "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,\
    context-management-2025-06-27,prompt-caching-scope-2026-01-05,per-turn-control-2026-07-01,\
    mid-conversation-tool-changes-2026-07-01,inline-tools-2026-09-15,advisor-tool-2026-03-01,\
    tool-provenance-2026-10-26,thinking-token-count-2026-05-13,advanced-tool-use-2025-11-20,\
    mid-conversation-system-clear-at-2026-08-21,\
    effort-2025-11-24,dangerous-tool-use-2026-09-03,thinking-binding-controls-2026-08-01,\
    thinking-display-updates-2026-08-18,extended-cache-ttl-2025-04-11,cache-diagnosis-2026-04-07,\
    message-threads-2026-08-12";

fn main_thread_body(model: &str, display: &str) -> Value {
    json!({"model":model,"max_tokens":128000,
        "messages":[{"role":"user","content":[{"type":"text","text":"say ok"}]},
            {"role":"system","content":[{"type":"text","text":"tools changed"},
                {"type":"tool_addition","tool":{"type":"tool_definition","definition":{"name":"mcp__docs__guide","input_schema":{"type":"object"}}}}]}],
        "system":[{"type":"text","text":"prompt","cache_control":{"type":"ephemeral","ttl":"1h","scope":"global"}}],
        "tools":[{"name":"Read","input_schema":{"type":"object"}},
            {"name":"Deferred","input_schema":{"type":"object"},"defer_loading":true},
            {"type":"advisor_20260301","name":"advisor","model":"claude-opus-5-5","defer_loading":true}],
        "thinking":{"type":"adaptive","display":display},
        "safeguards":{"type":"dangerous_tool_use"},"output_config":{"effort":"medium"},
        "thread":{"type":"create"},"diagnostics":{"previous_message_id":null}})
}

#[test]
fn claude_betas_follow_the_2_1_321_order_for_fable_5_2_and_haiku_5_5() {
    let betas = |body: Value| {
        let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
        prepared.headers["anthropic-beta"].to_str().unwrap().to_string()
    };
    for model in ["claude-fable-5-2", "claude-fable-5-1", "claude-opus-5-5", "claude-sonnet-5-5"] {
        assert_eq!(betas(main_thread_body(model, "updates")), MAIN_2_1_321, "{model}");
    }
    // Haiku 5.5 sends the main beta after the cache scope beta, and sends effort.
    let haiku = MAIN_2_1_321.replacen("claude-code-20250219,oauth-2025-04-20,", "oauth-2025-04-20,", 1).replacen(
        "prompt-caching-scope-2026-01-05,",
        "prompt-caching-scope-2026-01-05,claude-code-20250219,",
        1,
    );
    assert_eq!(betas(main_thread_body("claude-haiku-5-5", "updates")), haiku);
    // A quota probe sends neither the main beta nor the token count beta.
    let probe =
        json!({"model":"claude-haiku-4-5-20251001","max_tokens":1,"messages":[{"role":"user","content":"quota"}]});
    assert_eq!(
        betas(probe),
        "oauth-2025-04-20,interleaved-thinking-2025-05-14,redact-thinking-2026-02-12,context-management-2025-06-27,\
         prompt-caching-scope-2026-01-05"
    );
}

#[test]
fn a_global_cache_scope_after_a_narrower_breakpoint_falls_back_to_the_default_scope() {
    let global = json!({"type":"ephemeral","ttl":"1h","scope":"global"});
    let body = json!({"model":"claude-opus-5-5","max_tokens":64,
        "system":[
            {"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude.","cache_control":{"type":"ephemeral","ttl":"1h"}},
            {"type":"text","text":"house rules","cache_control":global}],
        "messages":[{"role":"user","content":[{"type":"text","text":"question"}]}]});
    // Cloaking keeps the identity's breakpoint and moves the globally scoped rules after it.
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["system"][1]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    let moved = prepared.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .find(|block| block["text"].as_str().is_some_and(|text| text.contains("house rules")))
        .unwrap();
    assert_eq!(moved["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    // A layout Anthropic accepts keeps its scope.
    let body = json!({"model":"claude-opus-5-5","max_tokens":64,
        "system":[{"type":"text","text":"house rules","cache_control":global}],
        "messages":[{"role":"user","content":[{"type":"text","text":"question","cache_control":{"type":"ephemeral"}}]}]});
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", "claude-cli/2.1.341 (external, cli)".parse().unwrap());
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &headers).unwrap();
    assert_eq!(prepared.body["system"][1]["cache_control"], global, "{}", prepared.body);
}

#[test]
fn a_top_level_cache_control_moves_to_the_last_block_before_the_cache_limits() {
    let cache = json!({"type":"ephemeral"});
    let body = json!({"model":"claude-opus-5-5","max_tokens":64,"cache_control":{"type":"ephemeral","ttl":"1h"},
        "system":[{"type":"text","text":"You are helpful.","cache_control":cache}],
        "tools":[{"name":"get_time","input_schema":{"type":"object"},"cache_control":cache}],
        "messages":[{"role":"user","content":[{"type":"text","text":"What time is it?"}]},
            {"role":"assistant","content":[{"type":"text","text":"Let me look."}]},
            {"role":"user","content":[{"type":"text","text":"Go on"}]}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert!(prepared.body.get("cache_control").is_none(), "{}", prepared.body);
    let last = prepared.body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["content"][0]["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    let marked = prepared.body.to_string().matches("cache_control").count();
    assert!(marked <= 4, "{}", prepared.body);
}

#[test]
fn a_fable_only_rejection_without_5h_headers_stays_model_scoped() {
    let provider = AnthropicOAuth::default();
    let weekly = (chrono::Utc::now().timestamp() + 6 * 86_400).to_string();
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("unified-status", "rejected"),
        ("unified-representative-claim", "seven_day_overage_included"),
        ("unified-7d-status", "allowed"),
        ("unified-7d-utilization", "0.62"),
        ("unified-7d-reset", weekly.as_str()),
        ("unified-7d_oi-status", "rejected"),
        ("unified-overage-status", "rejected"),
        ("unified-overage-disabled-reason", "out_of_credits"),
        ("unified-reset", weekly.as_str()),
    ] {
        headers.insert(
            format!("anthropic-ratelimit-{name}").parse::<axum::http::HeaderName>().unwrap(),
            value.parse().unwrap(),
        );
    }
    assert_eq!(provider.classify(429, &headers, &json!({})).scope, proxi::providers::Scope::Model);
    // A 5h window that is present and exhausted still cools the account.
    headers.insert("anthropic-ratelimit-unified-5h-utilization", "1.0".parse().unwrap());
    assert_eq!(provider.classify(429, &headers, &json!({})).scope, proxi::providers::Scope::Account);
}

#[test]
fn an_advisor_tool_names_the_base_model_without_its_thinking_suffix() {
    // The gateway has already resolved the top-level suffix; the advisor's own model is the body's to clean.
    let body = json!({"model":"claude-opus-5-5","max_tokens":1024,
        "tools":[{"type":"advisor_20260301","name":"advisor","model":"claude-opus-5-5(high)"},
            {"name":"lookup","model":"keep(me)","input_schema":{"type":"object"}}],
        "messages":[{"role":"user","content":"question"}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.body["tools"][0]["model"], "claude-opus-5-5");
    assert_eq!(prepared.body["tools"][1]["model"], "keep(me)");
}

#[test]
fn a_claude_code_thread_continuation_keeps_the_betas_its_caller_sent() {
    let mut headers = claude_code_headers();
    headers.insert("anthropic-beta", "claude-code-20250219,message-threads-2026-08-12".parse().unwrap());
    let continuation = json!({"model":"claude-sonnet-4-6","max_tokens":1024,
        "thread":{"type":"continue","previous_message_id":"msg_1"},
        "messages":[{"role":"user","content":"more"}],"betas":["context-1m-2025-08-07"]});
    let prepared = prepare(&AnthropicOAuth::default(), continuation, Operation::Generate, &headers).unwrap();
    // The caller's list goes through, with the betas a signed-in Claude Code adds, and no derived one.
    assert_eq!(
        prepared.headers["anthropic-beta"].to_str().unwrap(),
        "claude-code-20250219,oauth-2025-04-20,message-threads-2026-08-12,context-1m-2025-08-07,\
         extended-cache-ttl-2025-04-11"
    );
    assert!(prepared.body.get("betas").is_none());
}

#[test]
fn a_claude_code_thread_continuation_keeps_the_binding_rule() {
    let mut headers = claude_code_headers();
    headers.insert("anthropic-beta", "claude-code-20250219,message-threads-2026-08-12".parse().unwrap());
    let continuation = json!({"model":"claude-sonnet-4-6","max_tokens":1024,
        "thread":{"type":"continue","previous_message_id":"msg_1"},"thinking":{"type":"enabled","budget_tokens":2048,"block_binding":"bound"},
        "messages":[{"role":"user","content":"more"}]});
    let prepared = prepare(&AnthropicOAuth::default(), continuation, Operation::Generate, &headers).unwrap();
    let betas = prepared.headers["anthropic-beta"].to_str().unwrap().to_string();
    assert!(betas.contains("thinking-binding-controls-2026-08-01"), "{betas}");
}

#[test]
fn a_claude_code_thread_create_turn_keeps_the_same_betas_as_its_continuations() {
    let mut headers = claude_code_headers();
    headers.insert(
        "anthropic-beta",
        "claude-code-20250219,server-side-fallback-2026-06-01,thinking-display-updates-2026-08-18,\
         message-threads-2026-08-12"
            .parse()
            .unwrap(),
    );
    let turn = |thread: Value| {
        let body = json!({"model":"claude-haiku-5-5","max_tokens":1024,"thread":thread,
            "thinking":{"type":"disabled"},"messages":[{"role":"user","content":"hi"}]});
        let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &headers).unwrap();
        prepared.headers["anthropic-beta"].to_str().unwrap().to_string()
    };
    let created = turn(json!({"type":"create"}));
    // Derivation would drop both of these for a Haiku turn with thinking disabled.
    assert!(created.contains("server-side-fallback-2026-06-01"), "{created}");
    assert!(created.contains("thinking-display-updates-2026-08-18"), "{created}");
    assert_eq!(created, turn(json!({"type":"continue","previous_message_id":"msg_1"})));
}

#[test]
fn a_claude_code_thread_create_turn_adds_the_advisor_beta_its_body_needs() {
    let mut headers = claude_code_headers();
    headers.insert("anthropic-beta", "claude-code-20250219,message-threads-2026-08-12".parse().unwrap());
    let mut body = main_thread_body("claude-opus-5-5", "updates");
    body["thread"] = json!({"type":"create"});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &headers).unwrap();
    let betas = prepared.headers["anthropic-beta"].to_str().unwrap().to_string();
    // The advisor tool in the body needs its beta, which the caller's list does not name.
    assert!(betas.contains("advisor-tool-2026-03-01"), "{betas}");
    assert!(betas.contains("extended-cache-ttl-2025-04-11"), "{betas}");
}

#[test]
fn a_thread_request_from_another_client_gets_the_claude_code_list() {
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-beta", "message-threads-2026-08-12".parse().unwrap());
    let continuation = json!({"model":"claude-sonnet-4-6","max_tokens":1024,
        "thread":{"type":"continue","previous_message_id":"msg_1"},"messages":[{"role":"user","content":"more"}]});
    let prepared = prepare(&AnthropicOAuth::default(), continuation, Operation::Generate, &headers).unwrap();
    let betas = prepared.headers["anthropic-beta"].to_str().unwrap().to_string();
    // Cloaked as Claude Code, so the list starts as Claude Code's does, not as the caller's.
    assert!(betas.starts_with("claude-code-20250219,oauth-2025-04-20,"), "{betas}");
    assert!(betas.contains("extended-cache-ttl-2025-04-11"), "{betas}");
}

#[test]
fn a_caller_that_asks_for_five_minute_caching_keeps_it() {
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,
        "system":[{"type":"text","text":"prompt","cache_control":{"type":"ephemeral","ttl":"5m"}}],
        "messages":[{"role":"user","content":[{"type":"text","text":"question","cache_control":{"type":"ephemeral"}}]}]});
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &HeaderMap::new()).unwrap();
    assert!(!prepared.body.to_string().contains("\"1h\""), "{}", prepared.body);
    let betas = prepared.headers["anthropic-beta"].to_str().unwrap();
    assert!(!betas.contains("extended-cache-ttl"), "{betas}");
}

#[test]
fn a_main_loop_request_names_its_class_and_a_subagent_does_not() {
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"messages":[{"role":"user","content":"question"}]});
    let prepared = prepare(&AnthropicOAuth::default(), body.clone(), Operation::Generate, &HeaderMap::new()).unwrap();
    assert_eq!(prepared.headers["x-claude-code-request-class"], "main");
    assert_eq!(prepared.headers["x-claude-code-sandy-plover"], "[]");

    let mut subagent = claude_code_headers();
    subagent.insert("anthropic-beta", "claude-code-20250219".parse().unwrap());
    subagent.insert("x-claude-code-agent-id", "agent-1".parse().unwrap());
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &subagent).unwrap();
    assert!(!prepared.headers.contains_key("x-claude-code-request-class"));
    assert_eq!(prepared.headers["x-claude-code-sandy-plover"], "[]");
}

/// Reference: CLIProxyAPI de9cd278. One prompt keeps its ID through its tool loop, on one account and session only.
#[test]
fn a_prompt_id_covers_one_prompt_of_one_session_on_one_account() {
    let user = |content: Value| json!({"role":"user","content":content});
    let call = json!({"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"read","input":{}}]});
    let result = user(json!([{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]));
    let answer = json!({"role":"assistant","content":[{"type":"text","text":"done"}]});
    let send = |messages: Vec<Value>, session: &str, account: &str, headers: &HeaderMap| {
        let body = json!({"model":"claude-sonnet-4-6","max_tokens":1024,"messages":messages,
            "tools":[{"name":"read","input_schema":{"type":"object"}}]});
        let request = Request {
            model: "claude-sonnet-4-6",
            headers,
            body,
            stream: true,
            operation: Operation::Generate,
            session_id: session,
            client_session: true,
            native: true,
            listed: &[],
        };
        let credentials = Credentials { account_id: Some(account.into()), ..credentials() };
        let prepared = AnthropicOAuth::default().prepare(request, &credentials).unwrap();
        // The billing block is ahead of the cached prefix, so a new ID there would cost a cache miss.
        assert!(!prepared.body["system"].to_string().contains("cc_prompt_id"));
        prepared.headers.get("x-claude-code-prompt-id").map(|id| id.to_str().unwrap().to_string())
    };
    let first = vec![user(json!("go"))];
    let step = vec![user(json!("go")), call.clone(), result.clone()];
    // The same words again are still another prompt.
    let second = vec![user(json!("go")), call, result.clone(), answer, user(json!("go"))];
    let mut native = claude_code_headers();
    native.insert("anthropic-beta", "claude-code-20250219".parse().unwrap());
    for headers in [&HeaderMap::new(), &native] {
        let id = send(first.clone(), "session", "a", headers).unwrap();
        assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 4);
        assert_eq!(send(step.clone(), "session", "a", headers), Some(id.clone()));
        assert_ne!(send(second.clone(), "session", "a", headers), Some(id.clone()));
        assert_ne!(send(first.clone(), "other", "a", headers), Some(id.clone()));
        assert_ne!(send(first.clone(), "session", "b", headers), Some(id));
        // Tool results alone, as a Threads continuation sends, do not say which prompt they serve.
        assert_eq!(send(vec![result.clone()], "session", "a", headers), None);
    }
    native.insert("x-claude-code-prompt-id", "the-clients-own".parse().unwrap());
    assert_eq!(send(first, "session", "a", &native).as_deref(), Some("the-clients-own"));
}

#[test]
fn cloaked_claude_requests_write_their_keys_in_claude_codes_order() {
    let body = json!({"stream":true,"max_tokens":1024,"diagnostics":{},"thinking":{"type":"adaptive"},
        "stop_sequences":["END"],"output_config":{"effort":"high"},"system":"Rules",
        "tools":[{"name":"one","input_schema":{"type":"object"}}],
        "messages":[{"role":"user","content":"Question"}],"model":"claude-opus-5-5"});
    let keys = |body: &Value| body.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    let prepared = prepare(&AnthropicOAuth::default(), body.clone(), Operation::Generate, &HeaderMap::new()).unwrap();
    let sent = keys(&prepared.body);
    let expected = [
        "model",
        "messages",
        "system",
        "tools",
        "metadata",
        "max_tokens",
        "thinking",
        "context_management",
        "output_config",
        "stop_sequences",
        "diagnostics",
        "stream",
    ];
    assert_eq!(sent, expected);
    // Claude Code's own request keeps the order it came in.
    let mut headers = HeaderMap::new();
    headers.insert("user-agent", "claude-cli/2.1.280 (external, cli)".parse().unwrap());
    let prepared = prepare(&AnthropicOAuth::default(), body, Operation::Generate, &headers).unwrap();
    assert_eq!(keys(&prepared.body)[0], "stream");
}
