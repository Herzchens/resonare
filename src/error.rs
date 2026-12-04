use std::time::Duration;

use crate::types::ProviderId;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Typed resolution failure. Messages never carry credentials or signed URLs.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("unsupported input or capability: {0}")]
    Unsupported(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("{provider}: authentication required or rejected: {reason}")]
    Auth {
        provider: ProviderId,
        reason: String,
    },
    #[error("{provider}: rate limited")]
    RateLimited {
        provider: ProviderId,
        retry_after: Option<Duration>,
    },
    /// Geo restriction, premium only, DRM, age gate, private item and similar.
    #[error("{provider}: access denied: {reason}")]
    AccessDenied {
        provider: ProviderId,
        reason: String,
    },
    #[error("{provider}: unavailable: {reason}")]
    Unavailable {
        provider: ProviderId,
        reason: String,
    },
    #[error("network error: {0}")]
    Network(String),
    #[error("{provider}: unexpected response: {context}")]
    Parse {
        provider: ProviderId,
        context: String,
    },
    #[error("request blocked by URL policy: {0}")]
    Blocked(String),
    #[error("resource limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("operation timed out")]
    Timeout,
    #[error("no verified matching recording")]
    NoVerifiedMatch,
    #[error("provider disabled or not configured: {0}")]
    Disabled(ProviderId),
}

impl Error {
    pub fn parse(provider: ProviderId, context: impl Into<String>) -> Self {
        Self::Parse {
            provider,
            context: context.into(),
        }
    }

    pub fn unavailable(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self::Unavailable {
            provider,
            reason: reason.into(),
        }
    }

    pub fn denied(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self::AccessDenied {
            provider,
            reason: reason.into(),
        }
    }

    pub fn auth(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self::Auth {
            provider,
            reason: reason.into(),
        }
    }

    /// Whether the failure says something about provider health (used by the
    /// circuit breaker). A missing or restricted item does not.
    pub fn is_provider_fault(&self) -> bool {
        matches!(
            self,
            Self::Network(_)
                | Self::Timeout
                | Self::Parse { .. }
                | Self::Unavailable { .. }
                | Self::RateLimited { .. }
                | Self::Auth { .. }
        )
    }

    /// Transient failures must not be stored in the negative cache.
    pub fn is_cacheable_negative(&self) -> bool {
        matches!(
            self,
            Self::NotFound(_) | Self::AccessDenied { .. } | Self::NoVerifiedMatch
        )
    }
}

impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            return Self::Timeout;
        }
        // reqwest errors embed the full URL, which may contain signed tokens.
        Self::Network(err.without_url().to_string())
    }
}
