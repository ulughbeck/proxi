use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use proxi::auth::Credentials;
use proxi::auth::oauth::{Authorization, Login};
use proxi::providers::{Kind, OpenRouter, Operation, Provider, Request, Scope};
use serde_json::{Value, json};

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (format!("http://{address}"), task)
}

#[test]
fn prepares_paid_chat_with_usage_and_reasoning() {
    let provider = OpenRouter::with_endpoints("https://example.test/v1/", "https://example.test/token");
    assert_eq!(provider.kind(), Kind::ApiKey);
    assert!(!provider.supports_websocket());
    let prepared = provider
        .prepare(
            Request {
                model: "anthropic/claude-opus-5.5",
                headers: &HeaderMap::new(),
                body: json!({"messages":[],"reasoning_effort":"high","reasoning":{"max_tokens":4096},
            "stream_options":{"other":true}}),
                stream: true,
                operation: Operation::Generate,
                session_id: "test",
                client_session: true,
                native: false,
                listed: &[],
            },
            &Credentials::api_key("test-key").unwrap(),
        )
        .unwrap();
    assert_eq!(prepared.url, "https://example.test/v1/chat/completions");
    assert_eq!(prepared.headers["authorization"], "Bearer test-key");
    assert!(prepared.headers["authorization"].is_sensitive());
    assert_eq!(prepared.body["reasoning"], json!({"effort":"high","max_tokens":4096}));
    assert!(prepared.body.get("reasoning_effort").is_none());
    assert_eq!(prepared.body["model"], "anthropic/claude-opus-5.5");
    assert_eq!(prepared.body["stream_options"], json!({"other":true,"include_usage":true}));
    for operation in [Operation::CountTokens, Operation::Compact, Operation::Search, Operation::WebSocket] {
        assert!(!provider.handles(operation));
        assert!(
            provider
                .prepare(
                    Request {
                        model: "a/b",
                        headers: &HeaderMap::new(),
                        body: json!({}),
                        stream: false,
                        operation,
                        session_id: "test",
                        client_session: true,
                        native: false,
                        listed: &[]
                    },
                    &Credentials::api_key("key").unwrap()
                )
                .is_err()
        );
    }
}

#[test]
fn imports_only_api_keys_and_preserves_error_scope_and_retry_hints() {
    let provider = OpenRouter::default();
    for field in ["api_key", "key", "OPENROUTER_API_KEY"] {
        let credentials = provider.import_credentials(json!({field:"test-key"})).unwrap();
        assert_eq!(credentials.access_token.expose(), "test-key");
        assert!(credentials.expires_at.is_none());
        assert!(credentials.refresh_token.is_none());
    }
    assert!(provider.import_credentials(json!({"access_token":"secret","refresh_token":"secret"})).is_err());
    assert!(provider.import_credentials(json!({"type":"antigravity","api_key":"secret"})).is_err());
    assert!(provider.import_credentials(json!({"type":"oauth","key":"secret"})).is_err());
    assert!(provider.import_credentials(json!({"type":"api_key","key":"test-key"})).is_ok());
    let headers = HeaderMap::new();
    assert_eq!(provider.classify(402, &headers, &json!({})).scope, Scope::Account);
    assert!(!provider.classify(400, &headers, &json!({})).retryable);
    assert!(!provider.classify(403, &headers, &json!({"error":{"metadata":{"reasons":[]}}})).retryable);
    let body = json!({"error":{"message":"Tokens per minute limit exceeded"}});
    assert_eq!(provider.classify(429, &headers, &body).retry_after.unwrap().as_secs(), 60);
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", "0".parse().unwrap());
    assert_eq!(provider.classify(429, &headers, &body).retry_after.unwrap().as_secs(), 0);
    headers.insert("retry-after", "12".parse().unwrap());
    assert_eq!(provider.classify(503, &headers, &json!({})).retry_after.unwrap().as_secs(), 12);
}

#[tokio::test]
async fn personalized_catalog_keeps_raw_ids_and_reported_capabilities() {
    let router = Router::new().route(
        "/models/user",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer test-key");
            Json(json!({"data":[
                {"id":"anthropic/claude-opus-5.5","name":"Claude Opus", "context_length":1000,
                    "top_provider":{"context_length":2000,"max_completion_tokens":300},
                    "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
                    "supported_parameters":["tools","reasoning"],"pricing":{"prompt":"0.1"},
                    "reasoning":{"supported_efforts":["high","medium","low"],"mandatory":true,"supports_max_tokens":true}},
                {"id":"vendor/plain","architecture":{"input_modalities":["text"],"output_modalities":["text"]},
                    "supported_parameters":["tools"]},
                {"id":"vendor/image","architecture":{"output_modalities":["image"]}},
                {"id":"vendor/embedding","architecture":{"output_modalities":["embeddings"]}}
            ]}))
        }),
    );
    let (base, task) = serve(router).await;
    let models = OpenRouter::with_endpoints(&base, format!("{base}/token"))
        .list_models(&wreq::Client::new(), &Credentials::api_key("test-key").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["id"], "anthropic/claude-opus-5.5");
    assert_eq!(models[0]["display_name"], "Claude Opus");
    assert_eq!(models[0]["context_length"], 2000);
    assert_eq!(models[0]["max_completion_tokens"], 300);
    assert_eq!(models[0]["input_modalities"], json!(["text", "image"]));
    assert_eq!(models[0]["thinking"]["levels"], json!(["high", "medium", "low"]));
    assert_eq!(models[0]["thinking"]["zero_allowed"], false);
    assert_eq!(models[1]["thinking"], false);
    task.abort();
}

#[tokio::test]
async fn browser_login_uses_pkce_and_returns_a_non_expiring_paid_key() {
    let router = Router::new()
        .route(
            "/token",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(
                    body,
                    json!({"code":"test-code","code_verifier":"test-verifier","code_challenge_method":"S256"})
                );
                Json(json!({"key":"issued-key"}))
            }),
        )
        .route(
            "/key",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer issued-key");
                Json(json!({"data":{"label":"proxi"}}))
            }),
        );
    let (base, task) = serve(router).await;
    let provider = OpenRouter::with_endpoints(&base, format!("{base}/token"));
    let login = Login::new(&provider.oauth().unwrap()).unwrap();
    let url = url::Url::parse(&login.url).unwrap();
    let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["callback_url"], "http://127.0.0.1:7767/oauth/callback");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["state"], login.state);
    assert!(!query.contains_key("client_id"));
    assert!(!query.contains_key("scope"));
    assert!(!query.contains_key("response_type"));
    assert!(login.code_from_redirect("http://127.0.0.1:7767/oauth/callback?code=test&state=wrong").is_err());
    let client = wreq::Client::new();
    let credentials = provider
        .exchange(&client, &Authorization { code: "test-code".into(), client_id: None }, "test-verifier", "state")
        .await
        .unwrap();
    assert_eq!(credentials.access_token.expose(), "issued-key");
    assert!(credentials.expires_at.is_none());
    assert!(credentials.refresh_token.is_none());
    assert!(!provider.needs_credential_update(&credentials));
    assert_eq!(provider.check(&client, &credentials).await.unwrap(), vec!["API key accepted"]);
    task.abort();
}

#[tokio::test]
async fn exchange_errors_never_include_upstream_secrets() {
    for (status, body) in [
        (StatusCode::BAD_REQUEST, "secret-code secret-key"),
        (StatusCode::OK, "secret-code secret-key"),
        (StatusCode::OK, "{\"access_token\":\"secret-key\"}"),
    ] {
        let router = Router::new().route("/token", post(move || async move { (status, body) }));
        let (base, task) = serve(router).await;
        let provider = OpenRouter::with_endpoints(&base, format!("{base}/token"));
        let error = provider
            .exchange(
                &wreq::Client::new(),
                &Authorization { code: "secret-code".into(), client_id: None },
                "secret-verifier",
                "state",
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secret"), "{error}");
        task.abort();
    }
}
