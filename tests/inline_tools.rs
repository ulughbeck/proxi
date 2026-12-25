//! Tools a Responses client adds mid-conversation reach Claude in place, so the cached prefix survives the addition.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::{Value, json};

fn function(name: &str, description: &str) -> Value {
    json!({"type":"function","name":name,"description":description,"parameters":{"type":"object","properties":{"query":{"type":"string"}}}})
}

/// The Claude names of the tool definitions in each system turn, by message index.
fn additions(body: &Value) -> Vec<(usize, Vec<String>)> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(_, message)| message["role"] == "system")
        .filter_map(|(index, message)| {
            let names: Vec<String> = message["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|block| block["type"] == "tool_addition")
                .map(|block| block["tool"]["definition"]["name"].as_str().unwrap().to_string())
                .collect();
            (!names.is_empty()).then_some((index, names))
        })
        .collect()
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"].as_array().into_iter().flatten().map(|tool| tool["name"].as_str().unwrap().to_string()).collect()
}

fn without_cache_control(mut value: Value) -> Value {
    match &mut value {
        Value::Object(object) => {
            object.shift_remove("cache_control");
            for field in object.values_mut() {
                *field = without_cache_control(field.take());
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = without_cache_control(item.take());
            }
        }
        _ => {}
    }
    value
}

#[tokio::test]
async fn a_tool_added_mid_conversation_is_declared_in_place_and_keeps_the_prefix() {
    // Claude calls the added tool by the name its inline declaration gave it.
    let upstream = start(vec![(
        "ready",
        reply(|count, body| {
            if count == 0 {
                return claude_hello(&body);
            }
            let name = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "system")
                .flat_map(|message| message["content"].as_array().unwrap())
                .find_map(|block| block["tool"]["definition"]["name"].as_str())
                .unwrap()
                .to_string();
            claude_block(&body, json!({"type":"tool_use","id":"toolu_2","name":name,"input":{"query":"x"}}))
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let first = json!({"model":"claude-opus-5-5","tools":[function("shell", "Runs a command")],"input":[
        {"role":"user","content":"hi"},
        {"role":"assistant","content":[{"type":"output_text","text":"hello"}]},
        {"type":"additional_tools","tools":[{"type":"namespace","name":"docs","tools":[function("lookup", "Finds a page")]}]},
        {"role":"user","content":"look it up"}
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", first.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");

    // The next turn repeats the addition unchanged and adds the model's answer.
    let mut second = first.clone();
    let input = second["input"].as_array_mut().unwrap();
    input.push(json!({"role":"assistant","content":[{"type":"output_text","text":"which page?"}]}));
    input.push(json!({"type":"additional_tools","tools":[{"type":"namespace","name":"docs","tools":[function("lookup", "Finds a page")]}]}));
    input.push(json!({"role":"user","content":"the first"}));
    let (status, _, text) = call(&gateway, "/v1/responses", second).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // The call comes back under the client's own name and namespace.
    let answer: Value = serde_json::from_str(&text).unwrap();
    let call = answer["output"].as_array().unwrap().iter().find(|item| item["type"] == "function_call").unwrap();
    assert_eq!(call["name"], "lookup", "{answer}");
    assert_eq!(call["namespace"], "docs", "{answer}");

    let received = upstream.received();
    let (sent, next) = (&received[0].body, &received[1].body);
    // Only the leading tool sits in `tools`, under the same alias on both turns.
    assert_eq!(tool_names(sent).len(), 1, "{sent}");
    assert!(tool_names(sent)[0].ends_with("_shell"), "{sent}");
    assert_eq!(without_cache_control(sent["tools"].clone()), without_cache_control(next["tools"].clone()));
    // The added tool is declared once, in a system turn right after the user turn it followed.
    let added = additions(sent);
    assert_eq!(added.len(), 1, "{sent}");
    let (at, names) = &added[0];
    assert!(names[0].starts_with("mcp__") && names[0].ends_with("_docs__lookup"), "{sent}");
    assert_eq!(sent["messages"][at - 1]["role"], "user");
    assert_eq!(additions(next), added, "{next}");
    // Everything up to and including the declaration is the same on the next turn.
    let prefix = |body: &Value| without_cache_control(json!(body["messages"].as_array().unwrap()[..=*at]));
    assert_eq!(prefix(sent), prefix(next));
    // The billing header names each turn's own content; the rest of the system prompt stays.
    assert_eq!(sent["system"].as_array().unwrap()[1..], next["system"].as_array().unwrap()[1..]);
    let betas = received[0].headers["anthropic-beta"].to_str().unwrap();
    assert!(betas.contains("inline-tools-2026-09-15") && betas.contains("mid-conversation-tool-changes"), "{betas}");
    assert_eq!(sent["tool_choice"]["type"], "auto", "{sent}");
}

#[tokio::test]
async fn a_changed_definition_is_declared_again_under_the_same_name() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-opus-5-5","input":[
        {"role":"user","content":"hi"},
        {"type":"additional_tools","tools":[function("lookup", "Finds a page")]},
        {"role":"assistant","content":[{"type":"output_text","text":"hello"}]},
        {"role":"user","content":"again"},
        {"type":"additional_tools","tools":[function("lookup", "Finds a page by title")]},
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    let added = additions(sent);
    assert_eq!(added.len(), 2, "{sent}");
    assert_eq!(added[0].1, added[1].1);
    // The last turn closes with the redefinition, which Anthropic takes at the end of the messages.
    assert_eq!(added[1].0, sent["messages"].as_array().unwrap().len() - 1);
    assert!(sent.get("tools").is_none(), "{sent}");
    assert_eq!(sent["tool_choice"]["type"], "auto", "{sent}");
}

#[tokio::test]
async fn a_tool_called_before_a_user_turn_closes_its_addition_joins_the_tool_list() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-opus-5-5","tools":[function("shell", "Runs a command")],"input":[
        {"role":"user","content":"hi"},
        {"type":"function_call","call_id":"call_1","name":"shell","arguments":"{}"},
        {"type":"additional_tools","tools":[function("lookup", "Finds a page")]},
        {"type":"function_call","call_id":"call_2","name":"lookup","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_1","output":"done"},
        {"type":"function_call_output","call_id":"call_2","output":"found"},
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert!(additions(sent).is_empty(), "{sent}");
    let names = tool_names(sent);
    assert_eq!(names.len(), 2, "{sent}");
    assert!(names[0].ends_with("_shell") && names[1].ends_with("_lookup"), "{sent}");
}

#[tokio::test]
async fn models_and_accounts_without_inline_tools_get_them_in_the_tool_list() {
    let upstream = start(vec![("oauth", claude()), ("key", claude())]).await;
    let body = |model: &str| {
        json!({"model":model,"tools":[function("shell", "Runs a command")],"input":[
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[{"type":"output_text","text":"hello"}]},
            {"type":"additional_tools","tools":[function("lookup", "Finds a page")]},
            {"role":"user","content":"look it up"}
        ]})
    };
    // Sonnet 5 and the 4.x models take no inline tools, and an API key is not sent as Claude Code.
    let (oauth, _dir) = gateway(&upstream, &[("anthropic-oauth", "oauth")], "");
    let (key, _key_dir) = gateway(&upstream, &[("anthropic-api", "key")], "");
    for (gateway, model) in [(&oauth, "claude-sonnet-5"), (&oauth, "claude-sonnet-4-6"), (&key, "claude-opus-5-5")] {
        let (status, _, text) = call(gateway, "/v1/responses", body(model)).await;
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
    }
    for received in upstream.received() {
        let sent = &received.body;
        assert!(sent["messages"].as_array().unwrap().iter().all(|message| message["role"] != "system"), "{sent}");
        let names = tool_names(sent);
        assert_eq!(names.len(), 2, "{sent}");
        assert!(names[0].ends_with("shell") && names[1].ends_with("lookup"), "{sent}");
        // The tool-list cache breakpoint stays on the last tool.
        assert!(sent["tools"][1]["cache_control"].is_object(), "{sent}");
        let betas = received.headers.get("anthropic-beta").map(|betas| betas.to_str().unwrap()).unwrap_or_default();
        assert!(!betas.contains("inline-tools"), "{betas}");
    }
}

#[tokio::test]
async fn sonnet_56_accepts_inline_tools() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-sonnet-5-6","input":[{"role":"user","content":"hello"},
        {"role":"assistant","content":"hi"},
        {"type":"additional_tools","tools":[function("lookup","Find a page")]},
        {"role":"user","content":"look it up"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, 200, "{text}");
    let sent = &upstream.received()[0];
    assert_eq!(additions(&sent.body).len(), 1);
    assert!(sent.headers["anthropic-beta"].to_str().unwrap().contains("inline-tools"));
}
