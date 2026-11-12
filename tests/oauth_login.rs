use futures_util::future::BoxFuture;
use proxi::auth::Credentials;
use proxi::auth::oauth::{Authorization, BrowserLogin, Encoding, OAuthConfig};
use proxi::providers::{PreparedRequest, Provider, Request};
use proxi::{Error, Result};
use serde_json::Value;

struct MockProvider {
    config: OAuthConfig,
    fail_exchange: bool,
}

impl Provider for MockProvider {
    fn id(&self) -> &'static str {
        "mock"
    }
    fn format(&self) -> proxi::ir::Upstream {
        proxi::ir::Upstream::Responses
    }
    fn accepts_model(&self, _: &str) -> bool {
        true
    }
    fn prepare(&self, _: Request<'_>, _: &Credentials) -> Result<PreparedRequest> {
        Err(Error::InvalidRequest("unused".into()))
    }
    fn import_credentials(&self, _: Value) -> Result<Credentials> {
        Credentials::api_key("unused")
    }
    fn oauth(&self) -> Option<OAuthConfig> {
        Some(self.config.clone())
    }
    fn exchange<'a>(
        &'a self,
        _: &'a wreq::Client,
        authorization: &'a Authorization,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            if self.fail_exchange {
                return Err(Error::Authentication("exchange rejected".into()));
            }
            assert_eq!(authorization.code, "valid-code");
            assert_eq!(authorization.client_id.as_deref(), Some("issued-client"));
            Credentials::api_key("test-token")
        })
    }
}

fn mock_provider(fail_exchange: bool) -> MockProvider {
    let probe = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let redirect_uri: &'static str = Box::leak(format!("http://127.0.0.1:{port}/callback").into_boxed_str());
    MockProvider {
        config: OAuthConfig {
            authorize_url: "https://auth.example/authorize",
            token_url: "https://auth.example/token".into(),
            client_id: "test-client".into(),
            redirect_uri,
            redirect_parameter: "redirect_uri",
            scope: "test",
            refresh_scope: None,
            resource: None,
            encoding: Encoding::Form,
            token_state: false,
            extra_authorize: vec![],
        },
        fail_exchange,
    }
}

async fn callback(url: &str, query: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let redirect = url::Url::parse(url).unwrap();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", redirect.port().unwrap())).await.unwrap();
    let request = format!("GET /callback?{query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

#[tokio::test]
async fn callback_rejects_wrong_state_then_exchanges_valid_dynamic_registration() {
    let provider = mock_provider(false);
    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let state = browser.url().split("state=").nth(1).unwrap().split('&').next().unwrap();
    let mismatch = callback(provider.config.redirect_uri, "code=bad&state=wrong").await;
    assert!(mismatch.starts_with("HTTP/1.1 400"));
    let missing = callback(provider.config.redirect_uri, "code=bad").await;
    assert!(missing.starts_with("HTTP/1.1 400"));
    let mismatched_denial = callback(provider.config.redirect_uri, "error=access_denied&state=wrong").await;
    assert!(mismatched_denial.starts_with("HTTP/1.1 400"));
    let accepted =
        callback(provider.config.redirect_uri, &format!("code=valid-code&client_id=issued-client&state={state}")).await;
    assert!(accepted.starts_with("HTTP/1.1 200"));
    let client = proxi::gateway::http_client().unwrap();
    let credentials = browser.finish(&provider, &client).await.unwrap();
    assert_eq!(credentials.access_token.expose(), "test-token");
}

#[tokio::test]
async fn callback_and_provider_errors_are_reported() {
    let provider = mock_provider(false);
    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let state = browser.url().split("state=").nth(1).unwrap().split('&').next().unwrap();
    let response = callback(provider.config.redirect_uri, &format!("error=access_denied&state={state}")).await;
    assert!(response.starts_with("HTTP/1.1 400"));
    let client = proxi::gateway::http_client().unwrap();
    assert!(browser.finish(&provider, &client).await.unwrap_err().to_string().contains("authorization was rejected"));

    let provider = mock_provider(true);
    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let state = browser.url().split("state=").nth(1).unwrap().split('&').next().unwrap();
    callback(provider.config.redirect_uri, &format!("code=valid-code&client_id=issued-client&state={state}")).await;
    let error = browser.finish(&provider, &client).await.unwrap_err();
    assert!(error.to_string().contains("exchange rejected"));
}

#[tokio::test]
async fn denial_without_state_ends_the_login_without_an_exchange() {
    let provider = mock_provider(false);
    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let response = callback(provider.config.redirect_uri, "error=access_denied").await;
    assert!(response.starts_with("HTTP/1.1 400"));
    let client = proxi::gateway::http_client().unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), browser.finish(&provider, &client))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("authorization was rejected"));
}

#[tokio::test]
async fn cancel_and_drop_release_callback_listener() {
    let provider = mock_provider(false);
    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let port = url::Url::parse(provider.config.redirect_uri).unwrap().port().unwrap();
    browser.cancel().await;
    tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await.unwrap();

    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let port = url::Url::parse(provider.config.redirect_uri).unwrap().port().unwrap();
    drop(browser);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await.is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let provider = mock_provider(false);
    let browser = BrowserLogin::start(&provider.config).await.unwrap();
    let port = url::Url::parse(provider.config.redirect_uri).unwrap().port().unwrap();
    let client = proxi::gateway::http_client().unwrap();
    let finish = tokio::spawn(async move { browser.finish(&provider, &client).await });
    tokio::task::yield_now().await;
    finish.abort();
    let _ = finish.await;
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await.is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
