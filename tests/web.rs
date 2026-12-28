use std::net::SocketAddr;
use std::path::Path;

use proxi::Settings;
use proxi::auth::Store;
use proxi::providers::Registry;
use proxi::runtime::Server;

async fn server(
    home: &Path,
    settings: Settings,
) -> (SocketAddr, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<std::io::Result<()>>) {
    let server =
        Server::start(Registry::default(), Store::new(home.join("auth")), settings, "127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
    let address = server.address().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve(async {
        let _ = stopped.await;
    }));
    (address, stop, task)
}

#[tokio::test]
async fn the_page_and_proxy_share_a_port_without_changing_api_authentication() {
    let dir = tempfile::tempdir().unwrap();
    let (address, stop, task) = server(dir.path(), Settings::default()).await;
    let client = proxi::gateway::http_client().unwrap();
    for path in ["/", "/index.html", "/providers", "/logs", "/settings"] {
        let page =
            client.get(format!("http://{address}{path}")).header("sec-fetch-mode", "navigate").send().await.unwrap();
        assert_eq!(page.status(), 200);
        assert_eq!(page.headers()["content-type"], "text/html; charset=utf-8");
        assert_eq!(page.headers()["cache-control"], "no-store");
        assert!(page.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));
        assert_eq!(page.text().await.unwrap(), include_str!("../web/index.html"));
    }
    for (path, mime, content) in [
        ("/index.js", "text/javascript; charset=utf-8", include_str!("../web/index.js")),
        ("/style.css", "text/css; charset=utf-8", include_str!("../web/style.css")),
    ] {
        let response = client.get(format!("http://{address}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], mime);
        assert_eq!(response.text().await.unwrap(), content);
    }
    let response = client.get(format!("http://{address}/v1/models")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let missing = client.get(format!("http://{address}/missing")).send().await.unwrap();
    assert_eq!(missing.status(), 404);
    let response =
        client.get(format!("http://{address}/v1/models")).header("sec-fetch-site", "same-origin").send().await.unwrap();
    assert_eq!(response.status(), 401);
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    assert!(!dir.path().join("auth").exists());
    assert!(!dir.path().join("config.toml").exists());
}

#[tokio::test]
async fn the_hub_accepts_a_client_key_without_a_dashboard_session_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.config.keys.insert("t3".into(), proxi::auth::Secret::new("hub-test-key"));
    let (address, stop, task) = server(dir.path(), settings).await;
    let client = proxi::gateway::http_client().unwrap();
    let url = format!("http://{address}/v0/management/auth-files");
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    let response = client.get(&url).bearer_auth("hub-test-key").send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<serde_json::Value>().await.unwrap(), serde_json::json!({"files":[]}));
    assert_eq!(client.get(format!("http://{address}/missing")).send().await.unwrap().status(), 404);
    assert_eq!(
        client.get(format!("http://{address}/admin/config")).bearer_auth("hub-test-key").send().await.unwrap().status(),
        401
    );
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod cli {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn command(home: &Path, success: bool) -> (tokio::process::Command, std::path::PathBuf) {
        let bin = home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        script(
            &bin.join(opener),
            if success {
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$PROXI_BROWSER_TEST_OUTPUT\"\n"
            } else {
                "#!/bin/sh\nexit 1\n"
            },
        );
        // A synthetic PID entry can exercise the recorded-address path without a daily-driver process.
        script(&bin.join("ps"), "#!/bin/sh\nprintf 'proxi\\n'\n");
        let output = home.join("opened-url");
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_proxi"));
        command.arg("web").env("PROXI_HOME", home).env("PATH", bin).env("PROXI_BROWSER_TEST_OUTPUT", &output);
        (command, output)
    }

    #[tokio::test]
    async fn web_opens_the_recorded_listen_address_and_does_not_modify_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (address, stop, task) = server(dir.path(), Settings::default()).await;
        let config = "[server]\nlisten = \"127.0.0.1:1\"\n";
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        std::fs::write(dir.path().join("proxi.pid"), format!("12345\n0.0.0.0:{}\n", address.port())).unwrap();
        let (mut command, opened) = command(dir.path(), true);
        let result = command.output().await.unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let url = format!("http://{address}/");
        assert_eq!(std::fs::read_to_string(opened).unwrap(), format!("{url}\n"));
        assert_eq!(String::from_utf8(result.stdout).unwrap(), format!("Opened {url}\n"));
        assert_eq!(std::fs::read_to_string(dir.path().join("config.toml")).unwrap(), config);
        assert!(!dir.path().join("auth").exists());
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn web_reports_browser_failure_with_a_url_to_open_manually() {
        let dir = tempfile::tempdir().unwrap();
        let (address, stop, task) = server(dir.path(), Settings::default()).await;
        std::fs::write(dir.path().join("config.toml"), format!("[server]\nlisten = \"{address}\"\n")).unwrap();
        let (mut command, _) = command(dir.path(), false);
        let result = command.output().await.unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(&format!("open http://{address}/")));
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn web_does_not_open_a_browser_when_the_proxy_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let config = format!("[server]\nlisten = \"{address}\"\n");
        std::fs::write(dir.path().join("config.toml"), &config).unwrap();
        let (mut command, opened) = command(dir.path(), true);
        let result = command.output().await.unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("start it with `proxi up`"));
        assert!(!opened.exists());
        assert!(!dir.path().join("auth").exists());
        assert_eq!(std::fs::read_to_string(dir.path().join("config.toml")).unwrap(), config);
    }
}
