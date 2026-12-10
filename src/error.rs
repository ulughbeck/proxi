use std::time::Duration;

use serde_json::Value;

/// Errors keep credentials out of diagnostics. Upstream messages are bounded before they reach a client.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Authentication(String),
    #[error("{0}")]
    Configuration(String),
    #[error("credential storage: {0}")]
    Storage(#[from] std::io::Error),
    #[error("invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("upstream connection failed")]
    Transport(#[source] wreq::Error),
    #[error("{message}")]
    Upstream { status: u16, message: String, retry_after: Option<Duration> },
    /// Every account that could serve the request is cooling down after a spent plan limit. `headers` describe the
    /// limit as the provider built them.
    #[error("{message}")]
    PlanLimit { message: String, retry_after: Duration, headers: Vec<(String, String)> },
    /// An upstream error body already in the client's wire format, returned unchanged. `headers` are plan-limit
    /// headers that go with it, as for [`Self::PlanLimit`].
    #[error("{message}")]
    Relayed {
        status: u16,
        message: String,
        body: Box<Value>,
        retry_after: Option<Duration>,
        headers: Vec<(String, String)>,
    },
}

impl Error {
    pub fn status(&self) -> u16 {
        match self {
            Self::InvalidRequest(_) | Self::Json(_) => 400,
            Self::Authentication(_) => 401,
            Self::Configuration(_) | Self::Storage(_) => 500,
            Self::Transport(_) => 502,
            Self::PlanLimit { .. } => 429,
            Self::Upstream { status, .. } | Self::Relayed { status, .. } => *status,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Upstream { retry_after, .. } | Self::Relayed { retry_after, .. } => *retry_after,
            Self::PlanLimit { retry_after, .. } => Some(*retry_after),
            _ => None,
        }
    }

    /// Headers that go to the client with the error.
    pub fn plan_limit(&self) -> &[(String, String)] {
        match self {
            Self::PlanLimit { headers, .. } | Self::Relayed { headers, .. } => headers,
            _ => &[],
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Replaces Google OAuth tokens, `sk-` API keys, and `plt=` appeal-link tokens in upstream text with `[REDACTED]`,
/// so an error that names one never carries it to a client or the request log. Reference: CLIProxyAPI
/// util.RedactCredentialSecrets, commit 7d3e9b88.
pub fn redact_credentials(text: &str) -> std::borrow::Cow<'_, str> {
    static PATTERNS: std::sync::OnceLock<[(regex::Regex, &str); 2]> = std::sync::OnceLock::new();
    let [(plt, plt_with), (tokens, tokens_with)] = PATTERNS.get_or_init(|| {
        [
            (
                regex::Regex::new(r#"(?i)(^|[?&\s"'(=,:;\[]|\\u0026|\\u003f)plt=(?:\[redacted\]|[^\s&"'<>\\,;)}\]])+"#)
                    .expect("valid pattern"),
                "${1}plt=[REDACTED]",
            ),
            (
                regex::Regex::new(r"\bya29\.[A-Za-z0-9._-]+|\b1//[A-Za-z0-9._-]+|\bsk-[A-Za-z0-9._-]{16,}")
                    .expect("valid pattern"),
                "[REDACTED]",
            ),
        ]
    });
    match plt.replace_all(text, *plt_with) {
        std::borrow::Cow::Borrowed(text) => tokens.replace_all(text, *tokens_with),
        std::borrow::Cow::Owned(text) => std::borrow::Cow::Owned(tokens.replace_all(&text, *tokens_with).into_owned()),
    }
}

/// [`redact_credentials`] on every string in a JSON value.
pub fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let std::borrow::Cow::Owned(redacted) = redact_credentials(text) {
                *text = redacted;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(redact_value),
        Value::Object(fields) => fields.values_mut().for_each(redact_value),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_in_upstream_text_are_redacted_and_redaction_is_idempotent() {
        let text =
            r#"appeal https://x.test/a?plt=abc123&hl=en, token ya29.a0Secret and "plt=xyz" sk-0123456789abcdefXYZ"#;
        let once = redact_credentials(text).into_owned();
        assert_eq!(
            once,
            r#"appeal https://x.test/a?plt=[REDACTED]&hl=en, token [REDACTED] and "plt=[REDACTED]" [REDACTED]"#
        );
        assert_eq!(redact_credentials(&once), once);
        assert!(matches!(redact_credentials("nothing secret"), std::borrow::Cow::Borrowed(_)));
    }
}
