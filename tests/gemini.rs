use axum::extract::RawQuery;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use proxi::auth::Credentials;
use proxi::providers::{GeminiApi, Operation, Provider, Request};
use serde_json::json;

#[test]
fn api_key_prepares_native_generate_stream_and_count_requests() {
    let provider = GeminiApi::with_endpoint("https://example.test/v1beta/");
    let credentials = Credentials::api_key("test-key").unwrap();
    let headers = HeaderMap::new();
    for (operation, stream, suffix) in [
        (Operation::Generate, false, "generateContent"),
        (Operation::Generate, true, "streamGenerateContent?alt=sse"),
        (Operation::CountTokens, false, "countTokens"),
    ] {
        let body = json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}]});
        let prepared = provider
            .prepare(
                Request {
                    model: "gemini-3-flash",
                    headers: &headers,
                    body: body.clone(),
                    stream,
                    operation,
                    session_id: "s",
                    client_session: true,
                    native: false,
                    listed: &[],
                },
                &credentials,
            )
            .unwrap();
        assert_eq!(prepared.url, format!("https://example.test/v1beta/models/gemini-3-flash:{suffix}"));
        if operation == Operation::CountTokens {
            assert_eq!(prepared.body["generateContentRequest"]["model"], "models/gemini-3-flash");
            assert_eq!(prepared.body["generateContentRequest"]["contents"], body["contents"]);
        } else {
            assert_eq!(prepared.body, body);
        }
        assert_eq!(prepared.headers["x-goog-api-key"], "test-key");
        assert!(prepared.headers["x-goog-api-key"].is_sensitive());
        assert!(prepared.headers.get("authorization").is_none());
        assert_eq!(prepared.headers["accept"], if stream { "text/event-stream" } else { "application/json" });
    }
    assert!(provider.handles(Operation::Compact) && !provider.handles(Operation::Search));
    assert_eq!(
        provider.output(Operation::CountTokens, json!({"totalTokens":42}), "gemini-3-flash", &json!({})).unwrap(),
        json!({"input_tokens":42})
    );
    assert!(
        provider
            .prepare(
                Request {
                    model: "../bad",
                    headers: &headers,
                    body: json!({}),
                    stream: false,
                    operation: Operation::Generate,
                    session_id: "s",
                    client_session: true,
                    native: false,
                    listed: &[]
                },
                &credentials
            )
            .is_err()
    );
}

#[test]
fn public_count_includes_system_instruction_and_tools() {
    let provider = GeminiApi::default();
    let body = json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}],
        "systemInstruction":{"parts":[{"text":"Be concise"}]},
        "tools":[{"functionDeclarations":[{"name":"lookup","parametersJsonSchema":{"type":"object"}}]}]});
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body: body.clone(),
                stream: false,
                operation: Operation::CountTokens,
                session_id: "s",
                client_session: true,
                native: false,
                listed: &[],
            },
            &Credentials::api_key("test-key").unwrap(),
        )
        .unwrap();
    assert_eq!(prepared.body["generateContentRequest"]["systemInstruction"], body["systemInstruction"]);
    assert_eq!(prepared.body["generateContentRequest"]["tools"], body["tools"]);
    assert!(prepared.body.get("contents").is_none());
}

#[tokio::test]
async fn api_key_lists_paginated_generation_models_only() {
    let app = Router::new().route("/v1beta/models", get(|headers: HeaderMap, RawQuery(query): RawQuery| async move {
        assert_eq!(headers["x-goog-api-key"], "test-key");
        if query.as_deref() == Some("pageToken=next") {
            Json(json!({"models":[
                {"name":"models/gemini-3-pro","displayName":"Gemini 3 Pro","supportedGenerationMethods":["generateContent"],
                 "inputTokenLimit":200000,"outputTokenLimit":32000}
            ]}))
        } else {
            Json(json!({"models":[
                {"name":"models/gemini-3-flash","displayName":"Gemini 3 Flash","supportedGenerationMethods":["generateContent"],
                 "inputTokenLimit":100000,"outputTokenLimit":16000},
                {"name":"models/gemini-embedding-001","supportedGenerationMethods":["embedContent"]}
            ],"nextPageToken":"next"}))
        }
    }));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = GeminiApi::with_endpoint(format!("http://{address}/v1beta"));
    let models =
        provider.list_models(&wreq::Client::new(), &Credentials::api_key("test-key").unwrap()).await.unwrap().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["id"], "gemini-3-flash");
    assert_eq!(models[1]["id"], "gemini-3-pro");
    assert_eq!(models[1]["context_length"], 200000);
    assert!(models[0].get("client").is_none());
    server.abort();
}

#[test]
fn api_key_classifies_request_model_and_quota_errors() {
    let provider = GeminiApi::default();
    let headers = HeaderMap::new();
    let invalid = provider.classify(400, &headers, &json!({"error":{"status":"INVALID_ARGUMENT"}}));
    assert!(!invalid.retryable);
    let model = provider.classify(404, &headers, &json!({"error":{"status":"NOT_FOUND"}}));
    assert!(model.retryable);
    let quota = provider.classify(429, &headers, &json!({"error":{"status":"RESOURCE_EXHAUSTED"}}));
    assert!(quota.retryable);
    let quota = provider.classify(
        429,
        &headers,
        &json!({"error":{"details":[
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2.5s"},
            {"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{"quotaResetDelay":"4s"}}
        ]}}),
    );
    assert_eq!(quota.retry_after, Some(std::time::Duration::from_millis(2500)));
    let quota = provider.classify(
        429,
        &headers,
        &json!({"error":{"details":[
            {"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{"quotaResetDelay":"4s"}}
        ]}}),
    );
    assert_eq!(quota.retry_after, Some(std::time::Duration::from_secs(4)));
}
