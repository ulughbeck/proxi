//! Terminal adapter for the OAuth library.

use proxi::auth::oauth::{self, DeviceChallenge};
use proxi::providers::Provider;
use proxi::{Error, Result};

pub async fn login(provider: &dyn Provider, client: &wreq::Client, manual: bool) -> Result<proxi::auth::Credentials> {
    let config =
        provider.oauth().ok_or_else(|| Error::InvalidRequest("this provider does not support OAuth login".into()))?;
    if manual {
        let login = oauth::Login::new(&config)?;
        eprintln!("Open this URL:\n{}\n\nPaste the full redirect URL or code#state:", login.url);
        let input = tokio::task::spawn_blocking(|| {
            let mut input = String::new();
            std::io::stdin().read_line(&mut input).map(|_| input)
        })
        .await
        .map_err(|_| Error::Authentication("could not read authorization response".into()))??;
        let authorization = login.authorization_from_redirect(&input)?;
        provider.exchange(client, &authorization, &login.verifier, &login.state).await
    } else {
        let browser = oauth::BrowserLogin::start(&config).await?;
        eprintln!("Open this URL:\n{}\n\nWaiting for the browser callback...", browser.url());
        browser.finish(provider, client).await
    }
}

pub async fn device_login(provider: &dyn Provider, client: &wreq::Client) -> Result<proxi::auth::Credentials> {
    let config = provider.device().ok_or_else(|| Error::InvalidRequest("this provider has no device login".into()))?;
    let oauth = provider.oauth().ok_or_else(|| Error::Configuration("device login requires OAuth".into()))?;
    let challenge = oauth::start_device(client, &oauth, &config).await?;
    show_device_challenge(&challenge);
    oauth::finish_device(client, &oauth, &config, challenge).await
}

fn show_device_challenge(challenge: &DeviceChallenge) {
    eprintln!("Open this URL:\n{}\n\nEnter this code: {}", challenge.verification_url, challenge.user_code);
}
