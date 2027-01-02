use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use proxi::auth::{Secret, Store};
use proxi::config::Config;
use proxi::providers::Registry;
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Fixture {
    gateway: Arc<Gateway>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(password: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::create_default(&path).unwrap();
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("password = \"\"", &format!("password = \"{}\"", password.unwrap_or_default()));
        std::fs::write(&path, text).unwrap();
        let gateway = Gateway::load(
            Registry::builtins(),
            Store::new(dir.path().join("auth")),
            Settings { config: Config::load(&path).unwrap(), config_path: Some(path), ..Settings::default() },
        )
        .unwrap();
        Self { gateway, _dir: dir }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Value,
        headers: &[(&str, &str)],
        peer: &str,
        host: &str,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder =
            Request::builder().method(method).uri(path).header("host", host).header("content-type", "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(Body::from(body.to_string())).unwrap();
        request.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        let response = self.gateway.router().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, value)
    }

    async fn login(&self, password: &str) -> (StatusCode, HeaderMap, Value) {
        self.request(
            Method::POST,
            "/admin/session",
            json!({"password":password}),
            &[],
            "127.0.0.1:1234",
            "localhost:7769",
        )
        .await
    }

    async fn bootstrap(&self, cookie: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .request(
                Method::GET,
                "/admin/bootstrap",
                json!({}),
                &[("cookie", cookie)],
                "127.0.0.1:1234",
                "localhost:7769",
            )
            .await;
        (status, body)
    }
}

#[tokio::test]
async fn dashboard_api_requires_password_session_and_csrf_token() {
    let fixture = Fixture::new(Some("test-password"));
    for (method, path) in [
        (Method::GET, "/admin/bootstrap"),
        (Method::GET, "/admin/overview"),
        (Method::GET, "/admin/providers"),
        (Method::POST, "/admin/doctor"),
        (Method::GET, "/admin/config"),
    ] {
        let (status, _, body) = fixture.request(method, path, json!({}), &[], "127.0.0.1:1", "127.0.0.1:7769").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_eq!(body["error"], "Sign in to the dashboard");
        if path.ends_with("bootstrap") {
            assert_eq!(body["password_configured"], true);
            assert!(body.get("token").is_none());
        }
    }
    let (status, _, body) = fixture
        .request(
            Method::GET,
            "/admin/bootstrap",
            json!({}),
            &[("x-proxi-admin", "old-csrf-token")],
            "127.0.0.1:1",
            "127.0.0.1:7769",
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.get("token").is_none());

    let (status, _, wrong) = fixture.login("wrong-password-secret").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong["error"], "Incorrect password.");
    assert!(!wrong.to_string().contains("wrong-password-secret"));

    let (status, headers, body) = fixture.login("test-password").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let set_cookie = headers["set-cookie"].to_str().unwrap();
    assert!(set_cookie.starts_with("proxi_session="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/admin"));
    assert!(set_cookie.contains("Max-Age=604800"));
    assert!(!set_cookie.contains("Secure"));
    let cookie = set_cookie.split(';').next().unwrap();
    let (status, boot) = fixture.bootstrap(cookie).await;
    assert_eq!(status, StatusCode::OK);
    let csrf = boot["token"].as_str().unwrap();

    let (status, _, _) = fixture
        .request(Method::GET, "/admin/providers", json!({}), &[("cookie", cookie)], "127.0.0.1:1", "localhost:7769")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = fixture
        .request(
            Method::GET,
            "/admin/providers",
            json!({}),
            &[("cookie", cookie), ("x-proxi-admin", csrf)],
            "127.0.0.1:1",
            "localhost:7769",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn logout_removes_only_its_session_and_password_changes_revoke_old_sessions() {
    let fixture = Fixture::new(Some("old-password"));
    let (_, first_headers, _) = fixture.login("old-password").await;
    let first_cookie = first_headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let (_, first_boot) = fixture.bootstrap(&first_cookie).await;
    let first_csrf = first_boot["token"].as_str().unwrap();
    let (_, second_headers, _) = fixture.login("old-password").await;
    let second_cookie = second_headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    assert_eq!(fixture.bootstrap(&second_cookie).await.0, StatusCode::OK);

    let (status, headers, _) = fixture
        .request(
            Method::DELETE,
            "/admin/session",
            json!({}),
            &[("cookie", &first_cookie), ("x-proxi-admin", first_csrf)],
            "127.0.0.1:1",
            "localhost:7769",
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(headers["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(fixture.bootstrap(&first_cookie).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(fixture.bootstrap(&second_cookie).await.0, StatusCode::OK);

    let path = fixture._dir.path().join("config.toml");
    let text =
        std::fs::read_to_string(&path).unwrap().replace("password = \"old-password\"", "password = \"new-password\"");
    std::fs::write(&path, &text).unwrap();
    fixture.gateway.reload_config();
    assert_eq!(fixture.bootstrap(&second_cookie).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(fixture.login("old-password").await.0, StatusCode::UNAUTHORIZED);
    let (status, headers, _) = fixture.login("new-password").await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    std::fs::write(&path, text.replace("password = \"new-password\"", "password = \"\"")).unwrap();
    fixture.gateway.reload_config();
    assert_eq!(fixture.bootstrap(cookie).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(fixture.login("new-password").await.0, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn missing_password_fails_closed_and_login_keeps_local_origin_guards() {
    let fixture = Fixture::new(None);
    let (status, _, body) =
        fixture.request(Method::GET, "/admin/bootstrap", json!({}), &[], "127.0.0.1:1", "localhost:7769").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["password_configured"], false);
    let (status, _, body) = fixture.login("anything").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["error"].as_str().unwrap().contains("[dashboard]"));
    assert_eq!(fixture.login("").await.0, StatusCode::SERVICE_UNAVAILABLE);

    let (status, _, _) = fixture
        .request(
            Method::POST,
            "/admin/session",
            json!({"password":"anything"}),
            &[("origin", "http://evil.example")],
            "127.0.0.1:1",
            "localhost:7769",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = fixture
        .request(
            Method::POST,
            "/admin/session",
            json!({"password":"anything"}),
            &[],
            "127.0.0.1:1",
            "rebound.example:7769",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = fixture
        .request(
            Method::POST,
            "/admin/session",
            json!({"password":"anything"}),
            &[("sec-fetch-site", "cross-site")],
            "127.0.0.1:1",
            "localhost:7769",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, _) = fixture
        .request(Method::POST, "/admin/session", json!({"password":"anything"}), &[], "192.168.1.4:1", "localhost:7769")
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, body) = fixture
        .request(Method::POST, "/admin/session", json!({"password":123}), &[], "127.0.0.1:1", "localhost:7769")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.to_string().contains("123"));
}

#[tokio::test]
async fn a_server_listening_outside_loopback_serves_the_dashboard_through_a_proxy_with_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.config.dashboard.password = Some(Secret::new("test-password"));
    settings.config.keys.insert("laptop".into(), Secret::new("client-key"));
    let server = proxi::runtime::Server::start(
        Registry::builtins(),
        Store::new(dir.path().join("auth")),
        settings,
        "0.0.0.0:0".parse().unwrap(),
    )
    .await
    .unwrap();
    let fixture = Fixture { gateway: server.gateway().clone(), _dir: dir };
    let proxied = [("origin", "https://proxi.example"), ("x-forwarded-for", "198.51.100.7")];
    let (status, _, _) =
        fixture.request(Method::GET, "/admin/providers", json!({}), &proxied, "172.18.0.2:1", "proxi.example").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, headers, _) = fixture
        .request(
            Method::POST,
            "/admin/session",
            json!({"password":"test-password"}),
            &proxied,
            "172.18.0.2:1",
            "proxi.example",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let set_cookie = headers["set-cookie"].to_str().unwrap();
    assert!(set_cookie.contains("Secure"));
    let cookie = set_cookie.split(';').next().unwrap();
    let (status, _, boot) = fixture
        .request(Method::GET, "/admin/bootstrap", json!({}), &[("cookie", cookie)], "172.18.0.2:1", "proxi.example")
        .await;
    assert_eq!(status, StatusCode::OK);
    let csrf = boot["token"].as_str().unwrap();

    let signed_in = [("cookie", cookie), ("x-proxi-admin", csrf), ("sec-fetch-site", "same-origin")];
    let (status, _, body) = fixture
        .request(
            Method::GET,
            "/admin/providers",
            json!({}),
            &[&signed_in[..], &proxied[..]].concat(),
            "172.18.0.2:1",
            "proxi.example",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = fixture
        .request(
            Method::GET,
            "/admin/providers",
            json!({}),
            &[&signed_in[..], &[("origin", "https://evil.example")]].concat(),
            "172.18.0.2:1",
            "proxi.example",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Reverse proxies that include the default HTTPS port in Host still match an Origin without `:443`.
    let (status, _, body) = fixture
        .request(
            Method::GET,
            "/admin/providers",
            json!({}),
            &[&signed_in[..], &[("origin", "https://proxi.example")]].concat(),
            "172.18.0.2:1",
            "proxi.example:443",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Explicit mismatched port is still rejected.
    let (status, _, _) = fixture
        .request(
            Method::GET,
            "/admin/providers",
            json!({}),
            &[&signed_in[..], &[("origin", "https://proxi.example")]].concat(),
            "172.18.0.2:1",
            "proxi.example:80",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test(start_paused = true)]
async fn wrong_passwords_take_turns_so_guesses_arrive_at_most_once_a_second() {
    let fixture = Fixture::new(Some("test-password"));
    let start = tokio::time::Instant::now();
    let (first, second) = tokio::join!(fixture.login("guess-one"), fixture.login("guess-two"));
    assert_eq!((first.0, second.0), (StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED));
    assert!(start.elapsed() >= std::time::Duration::from_secs(2));
    assert_eq!(fixture.login("test-password").await.0, StatusCode::OK);
}

#[test]
fn dashboard_password_uses_its_exact_key_and_redacted_secret_debug() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[dashboard]\npassword = \"quoted-secret\"\n").unwrap();
    let config = Config::load(&path).unwrap();
    assert_eq!(config.dashboard.password.as_ref().unwrap().expose(), "quoted-secret");
    assert!(!format!("{config:?}").contains("quoted-secret"));
    std::fs::write(&path, "[dashboard]\npassword = 12345\n").unwrap();
    let invalid = Config::load(&path).unwrap_err().to_string();
    assert!(!invalid.contains("12345"));
    assert!(invalid.contains("line 2"));
    std::fs::write(&path, "[dashboard]\npassword = \"\"\n").unwrap();
    let empty = Config::load(&path).unwrap();
    assert!(empty.dashboard.password.is_none());
    std::fs::write(&path, "").unwrap();
    assert!(Config::load(&path).unwrap().dashboard.password.is_none());
    assert!(!format!("{:?}", Secret::new("secret")).contains("secret"));
}

#[tokio::test]
async fn hanging_up_after_a_wrong_password_does_not_shorten_the_wait() {
    let fixture = Fixture::new(Some("right"));
    let hung_up = tokio::time::timeout(std::time::Duration::from_millis(100), fixture.login("wrong")).await;
    assert!(hung_up.is_err());
    let start = std::time::Instant::now();
    assert_eq!(fixture.login("right").await.0, StatusCode::OK);
    assert!(start.elapsed() > std::time::Duration::from_millis(600), "{:?}", start.elapsed());
}
