//! Shared pools with provider-selected TLS profiles. No credential is sent through a redirect.

use std::time::Duration;

use wreq::Client;
use wreq::tls::{AlpnProtocol, Tls13Cipher, TlsOptions, TlsVersion};

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Profile {
    #[default]
    Standard,
    Chrome,
    Node,
    /// Standard TLS over HTTP/1.1, as Antigravity speaks to Cloud Code. Its native client sends no ALPN at all,
    /// which wreq cannot leave out, so this still advertises `http/1.1`. Reference: CLIProxyAPI
    /// cloneTransportWithHTTP11 and d0c90bb5.
    Http1,
}

pub struct Clients {
    standard: Client,
    chrome: Client,
    node: Client,
    http1: Client,
}

impl Clients {
    pub fn new() -> Result<Self> {
        Ok(Self {
            standard: client(Profile::Standard)?,
            chrome: client(Profile::Chrome)?,
            node: client(Profile::Node)?,
            http1: client(Profile::Http1)?,
        })
    }

    pub fn get(&self, profile: Profile) -> &Client {
        match profile {
            Profile::Standard => &self.standard,
            Profile::Chrome => &self.chrome,
            Profile::Node => &self.node,
            Profile::Http1 => &self.http1,
        }
    }
}

pub fn client(profile: Profile) -> Result<Client> {
    build(profile, Client::builder().pool_idle_timeout(Duration::from_secs(90)))
}

/// A client that keeps no idle connection, so each request opens its own.
pub fn unpooled(profile: Profile) -> Result<Client> {
    build(profile, Client::builder().pool_max_idle_per_host(0))
}

fn build(profile: Profile, builder: wreq::ClientBuilder) -> Result<Client> {
    let builder = builder
        .redirect(wreq::redirect::Policy::none())
        .retry(wreq::retry::Policy::never())
        .connect_timeout(Duration::from_secs(20))
        // A stream silent this long has stalled, as on a dead HTTP/2 connection. Codex uses the same limit.
        .read_timeout(Duration::from_secs(300))
        .tcp_keepalive(Duration::from_secs(30));
    let builder = match profile {
        Profile::Standard => builder,
        Profile::Http1 => builder.http1_only(),
        Profile::Chrome => builder.tls_options(
            TlsOptions::builder()
                .min_tls_version(TlsVersion::TLS_1_2)
                .max_tls_version(TlsVersion::TLS_1_3)
                .grease_enabled(true)
                .permute_extensions(true)
                .enable_ocsp_stapling(true)
                .enable_signed_cert_timestamps(true)
                .curves_list("X25519:P-256:P-384")
                .tls13_cipher_list([Tls13Cipher::AES_128_GCM_SHA256,Tls13Cipher::AES_256_GCM_SHA384,Tls13Cipher::CHACHA20_POLY1305_SHA256].as_slice())
                .cipher_list("ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-RSA-AES128-SHA:ECDHE-RSA-AES256-SHA:AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA")
                .build()
        ),
        Profile::Node => builder.http1_only().tls_options(
            TlsOptions::builder()
                .alpn_protocols([AlpnProtocol::HTTP1])
                .min_tls_version(TlsVersion::TLS_1_2)
                .max_tls_version(TlsVersion::TLS_1_3)
                .grease_enabled(false)
                .permute_extensions(false)
                .enable_ocsp_stapling(true)
                .enable_signed_cert_timestamps(true)
                // Current Claude Code builds offer the hybrid post-quantum group first, and BoringSSL then sends key
                // shares for it and X25519. Reference: CLIProxyAPI 6a44d386.
                .curves_list("X25519MLKEM768:X25519:P-256:P-384")
                .tls13_cipher_list([Tls13Cipher::AES_128_GCM_SHA256,Tls13Cipher::AES_256_GCM_SHA384,Tls13Cipher::CHACHA20_POLY1305_SHA256].as_slice())
                .cipher_list("ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-ECDSA-AES128-SHA:ECDHE-RSA-AES128-SHA:ECDHE-ECDSA-AES256-SHA:ECDHE-RSA-AES256-SHA:AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA")
                // Reference: CLIProxyAPI 04727dfc, Claude Code 2.1.351 inference and OAuth ClientHello.
                .sigalgs_list("mldsa65:mldsa87:mldsa44:ecdsa_secp256r1_sha256:rsa_pss_rsae_sha256:rsa_pkcs1_sha256:ecdsa_secp384r1_sha384:rsa_pss_rsae_sha384:rsa_pkcs1_sha384:rsa_pss_rsae_sha512:rsa_pkcs1_sha512:ed25519:ecdsa_secp521r1_sha512:rsa_pkcs1_sha1")
                .build()
        ),
    };
    builder.build().map_err(Error::Transport)
}

pub fn websocket_url(value: &str) -> Result<String> {
    let mut url =
        url::Url::parse(value).map_err(|_| crate::Error::Configuration("invalid WebSocket endpoint".into()))?;
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return Err(crate::Error::Configuration("invalid WebSocket scheme".into())),
    };
    url.set_scheme(scheme).map_err(|_| crate::Error::Configuration("invalid WebSocket endpoint".into()))?;
    Ok(url.into())
}
