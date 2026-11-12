//! Request compatibility cases from CLIProxyAPI's Gemini and Antigravity paths.

use axum::http::HeaderMap;
use proxi::auth::{Credentials, Secret};
use proxi::formats;
use proxi::ir::{Format, Upstream};
use proxi::providers::{GeminiApi, GeminiOAuth, Operation, Provider, Request};
use serde_json::{Value, json};

fn prepare(provider: &dyn Provider, model: &str, body: Value, operation: Operation) -> Value {
    provider
        .prepare(
            Request {
                model,
                headers: &HeaderMap::new(),
                body,
                stream: false,
                operation,
                session_id: "session",
                native: false,
            },
            &Credentials {
                access_token: Secret::new("fake"),
                project_id: Some("managed-project".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .body
}

fn inner(body: &Value) -> &Value {
    body.get("request").or_else(|| body.get("generateContentRequest")).unwrap_or(body)
}

#[test]
fn both_providers_enforce_generation_boundaries_without_changing_token_count_history() {
    for provider in [Box::new(GeminiApi::default()) as Box<dyn Provider>, Box::new(GeminiOAuth::default())] {
        let history = json!({"contents":[{"role":"model","parts":[
            {"functionCall":{"name":"lookup","args":{}},"thoughtSignature":"sig"}]}]});
        let generate = prepare(provider.as_ref(), "gemini-3-flash", history.clone(), Operation::Generate);
        let count = prepare(provider.as_ref(), "gemini-3-flash", history, Operation::CountTokens);
        assert_eq!(inner(&generate)["contents"][0], json!({"role":"user","parts":[{"text":""}]}));
        assert_eq!(inner(&generate)["contents"][1]["parts"][0]["thoughtSignature"], "sig");
        assert_eq!(inner(&generate)["contents"][2]["role"], "user");
        assert_eq!(inner(&count)["contents"].as_array().unwrap().len(), 2);
        assert_eq!(inner(&count)["contents"][1]["role"], "model");
        let thoughts = json!({"contents":[{"role":"user","parts":[{"text":"question"}]},
            {"role":"model","parts":[{"text":"private","thought":true,"thoughtSignature":"sig"}]}]});
        let generate = prepare(provider.as_ref(), "gemini-3-flash", thoughts.clone(), Operation::Generate);
        assert_eq!(inner(&generate)["contents"].as_array().unwrap().len(), 1);
        let count = prepare(provider.as_ref(), "gemini-3-flash", thoughts, Operation::CountTokens);
        assert_eq!(inner(&count)["contents"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn claude_code_search_controls_do_not_poison_mixed_tool_requests() {
    let request = json!({"messages":[{"role":"user","content":"latest rust release"}],"max_tokens":1000,
        "tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8,
            "user_location":{"type":"approximate","country":"US"}},
            {"name":"read","input_schema":{"type":"object","properties":{"path":{"type":"string"}}}}]});
    let (wire, _) = formats::translate(Format::Claude, Upstream::Gemini, &request, "gemini-3-flash", None).unwrap();
    assert_eq!(wire["toolConfig"]["includeServerSideToolInvocations"], true);
    let public = prepare(&GeminiApi::default(), "gemini-3-flash", wire.clone(), Operation::Generate);
    assert_eq!(public["toolConfig"]["includeServerSideToolInvocations"], true);
    let private = prepare(&GeminiOAuth::default(), "gemini-3-flash", wire, Operation::Generate);
    assert!(private["request"]["toolConfig"].get("includeServerSideToolInvocations").is_none());
    assert_eq!(private["request"]["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
    assert!(private["request"]["tools"][0]["googleSearch"].is_object());
}

#[test]
fn private_count_tokens_normalizes_tool_schemas_and_pro_models_get_placeholders() {
    let schema = json!({"title":"Parameters","type":"object","$defs":{"text":{"type":"string","const":"fixed"}},
        "properties":{"literal":{"$ref":"#/$defs/text"},"empty":{"type":"object"},
            "optional":{"type":"object","properties":{"value":{"type":"string"}}}}});
    let body = json!({"contents":[{"role":"user","parts":[{"text":"question"}]}],
        "tools":[{"functionDeclarations":[{"name":"lookup","parametersJsonSchema":schema}]}]});
    let count = prepare(&GeminiOAuth::default(), "gemini-3-pro", body, Operation::CountTokens);
    let declaration = &count["request"]["tools"][0]["functionDeclarations"][0];
    assert!(declaration.get("parametersJsonSchema").is_none());
    let parameters = &declaration["parameters"];
    assert!(parameters.get("$defs").is_none());
    assert_eq!(parameters["title"], "Parameters");
    assert_eq!(parameters["properties"]["literal"]["type"], "string");
    assert_eq!(parameters["properties"]["empty"]["required"], json!(["reason"]));
    assert_eq!(parameters["properties"]["optional"]["required"], json!(["_"]));
    assert!(parameters.get("required").is_none());
}

#[test]
fn large_mcp_schemas_are_not_limited_to_five_hundred_nodes() {
    let properties =
        (0..1000).map(|i| (format!("field{i}"), json!({"type":"string"}))).collect::<serde_json::Map<_, _>>();
    let body = json!({"contents":[{"role":"user","parts":[{"text":"question"}]}],
        "tools":[{"functionDeclarations":[{"name":"large","parametersJsonSchema":{"type":"object","properties":properties}}]}]});
    let prepared = prepare(&GeminiOAuth::default(), "gemini-3-flash", body, Operation::Generate);
    assert_eq!(
        prepared["request"]["tools"][0]["functionDeclarations"][0]["parameters"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        1000
    );
}
