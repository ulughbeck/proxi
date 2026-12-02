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
                client_session: true,
                native: false,
                listed: &[],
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
    // Antigravity refuses Google Search beside function tools, so only the functions remain.
    assert_eq!(private["requestType"], "agent");
    let tools = private["request"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert!(tools[0]["functionDeclarations"].is_array());
}

#[test]
fn a_search_only_request_becomes_an_antigravity_web_search() {
    let request = json!({"system":"be brief","messages":[{"role":"user","content":"latest rust release"}],
        "max_tokens":1000,"tools":[{"type":"web_search_20250305","name":"web_search","allowed_domains":["rust-lang.org"]}]});
    let (wire, _) = formats::translate(Format::Claude, Upstream::Gemini, &request, "gemini-3-flash", None).unwrap();
    let mut wire = wire;
    wire["sessionId"] = "client".into();
    let private = prepare(&GeminiOAuth::default(), "gemini-3-flash", wire.clone(), Operation::Generate);
    assert_eq!(private["requestType"], "web_search");
    assert!(private.get("requestId").is_none());
    let inner = &private["request"];
    assert_eq!(
        inner["tools"],
        json!([{"googleSearch":{"enhancedContent":{"imageSearch":{"maxResultCount":5}},"includedDomains":["rust-lang.org"]}}])
    );
    assert_eq!(inner["generationConfig"]["candidateCount"], 1);
    assert_eq!(inner["systemInstruction"]["role"], "user");
    let parts = inner["systemInstruction"]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.starts_with("be brief\n\nYou are a search engine bot."), "{text}");
    assert!(inner["sessionId"].as_str().unwrap().parse::<i64>().is_ok());
    // Without a client session ID, a search request sends none.
    wire.as_object_mut().unwrap().remove("sessionId");
    let private = prepare(&GeminiOAuth::default(), "gemini-3-flash", wire.clone(), Operation::Generate);
    assert!(private["request"].get("sessionId").is_none());
    // The public API keeps the search tool in an ordinary request.
    let public = prepare(&GeminiApi::default(), "gemini-3-flash", wire, Operation::Generate);
    assert!(public["tools"][0]["googleSearch"].is_object());
}

#[test]
fn antigravity_thinking_levels_use_the_enum_names() {
    let body = json!({"contents":[{"role":"user","parts":[{"text":"q"}]}],
        "generationConfig":{"thinkingConfig":{"thinkingLevel":"high","includeThoughts":true}}});
    let private = prepare(&GeminiOAuth::default(), "gemini-3-flash", body.clone(), Operation::Generate);
    assert_eq!(private["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");
    let public = prepare(&GeminiApi::default(), "gemini-3-flash", body, Operation::Generate);
    assert_eq!(public["generationConfig"]["thinkingConfig"]["thinkingLevel"], "high");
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

#[test]
fn gemini_translation_orders_followup_media_normalizes_args_and_accepts_extra_body_thinking() {
    // Follow-up user image beside tool result precedes functionResponse; non-object JSON args become an object.
    let claude_request = json!({
        "max_tokens": 256,
        "messages": [
            {"role": "user", "content": "check this"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "inspect", "input": [1, 2, 3]}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "done"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}
        ]
    });
    let (wire, _) =
        formats::translate(Format::Claude, Upstream::Gemini, &claude_request, "gemini-3-flash", None).unwrap();
    assert_eq!(wire["contents"][1]["parts"][0]["functionCall"]["args"], json!({"_raw": "[1,2,3]"}));
    let user_parts = wire["contents"][2]["parts"].as_array().unwrap();
    assert!(user_parts[0]["inlineData"].is_object(), "image must precede functionResponse: {user_parts:?}");
    assert!(user_parts[1]["functionResponse"].is_object());

    // OpenAI Chat extra_body.google.thinking_config, object tool_choice, allowed_tools, and empty stop filtering.
    let chat_request = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "stop": ["", "END"],
        "extra_body": {"google": {"thinking_config": {"thinking_level": "HIGH"}}},
        "tools": [{"type": "function", "function": {"name": "a", "parameters": {"type": "object"}}},
                  {"type": "function", "function": {"name": "b", "parameters": {"type": "object"}}}],
        "tool_choice": {"type": "allowed_tools", "mode": "none", "tools": [{"type": "function", "function": {"name": "a"}}]}
    });
    let (wire, _) = formats::translate(Format::Chat, Upstream::Gemini, &chat_request, "gemini-3-flash", None).unwrap();
    assert_eq!(wire["generationConfig"]["stopSequences"], json!(["END"]));
    assert_eq!(wire["generationConfig"]["thinkingConfig"]["thinkingLevel"], "high");
    assert_eq!(wire["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
    let decls = wire["tools"][0]["functionDeclarations"].as_array().unwrap();
    assert_eq!(decls.len(), 1);
    assert_eq!(decls[0]["name"], "a");

    // Object-form tool_choice {"type": "required"} / {"type": "none"} / {"type": "auto"} translate cleanly.
    for (choice, mode) in [("auto", "AUTO"), ("none", "NONE"), ("required", "ANY")] {
        let req = json!({
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "function": {"name": "a", "parameters": {"type": "object"}}}],
            "tool_choice": {"type": choice}
        });
        let (wire, _) = formats::translate(Format::Chat, Upstream::Gemini, &req, "gemini-3-flash", None).unwrap();
        assert_eq!(wire["toolConfig"]["functionCallingConfig"]["mode"], mode, "{choice}");
    }

    // audioTranscription / audio_transcription counts as visible output, not a zero-output abnormal finish.
    let mut audio_body = json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"audio_transcription": {"text": "spoken answer"}}]},
            "finishReason": "MALFORMED_RESPONSE"
        }]
    });
    formats::gemini::mark_zero_output(&mut audio_body);
    assert!(audio_body.get("error").is_none(), "{audio_body}");
}
