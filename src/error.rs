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
