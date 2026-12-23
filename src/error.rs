use std::time::Duration;

use crate::types::{ProviderId, TrackInfo};

/// The result of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Typed resolution failure. Messages never carry credentials or signed URLs.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The input, or the capability asked for, is not supported.
    #[error("unsupported input or capability: {0}")]
    Unsupported(String),
    /// The link leads to something without sound that can be played, such as
    /// a web page, a picture or a file of another kind.
    #[error("{provider}: not playable: {found}")]
    NotPlayable {
        /// The provider it happened on.
        provider: ProviderId,
        /// What is there instead.
        found: String,
    },
    /// Nothing matches, or the item does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// Credentials are missing, expired or refused.
    #[error("{provider}: authentication required or rejected: {reason}")]
    Auth {
        /// The provider it happened on.
        provider: ProviderId,
        /// What is known of the cause.
        reason: String,
    },
    /// The provider asks for fewer requests.
    #[error("{provider}: rate limited")]
    RateLimited {
        /// The provider it happened on.
        provider: ProviderId,
        /// How long it asked to wait.
        retry_after: Option<Duration>,
    },
    /// Geo restriction, premium only, DRM, age gate, private item and similar.
    #[error("{provider}: access denied: {reason}")]
    AccessDenied {
        /// The provider it happened on.
        provider: ProviderId,
        /// What is known of the cause.
        reason: String,
    },
    /// The provider failed or offers no usable answer.
    #[error("{provider}: unavailable: {reason}")]
    Unavailable {
        /// The provider it happened on.
        provider: ProviderId,
        /// What is known of the cause.
        reason: String,
    },
    /// The request did not complete.
    #[error("network error: {0}")]
    Network(String),
    /// The answer does not have the expected form.
    #[error("{provider}: unexpected response: {context}")]
    Parse {
        /// The provider it happened on.
        provider: ProviderId,
        /// What was being read.
        context: String,
    },
    /// The address is private, or not HTTP.
    #[error("request blocked by URL policy: {0}")]
    Blocked(String),
    /// The answer is larger than the configuration allows.
    #[error("resource limit exceeded: {0}")]
    LimitExceeded(String),
    /// A time limit passed.
    #[error("operation timed out")]
    Timeout,
    /// No other provider has a recording that was verified to be the same, and
    /// each of them answered. One that did not is reported instead.
    #[error("no verified matching recording")]
    NoVerifiedMatch,
    /// As [`NoVerifiedMatch`](Self::NoVerifiedMatch), but these recordings are
    /// close: they may be the same, which is for a person to say.
    #[error("no verified matching recording, {} similar", candidates.len())]
    OnlySimilar {
        /// The closest first.
        candidates: Vec<TrackInfo>,
        /// Whether every provider answered. If not, the recording itself may
        /// be found when asked again.
        complete: bool,
    },
    /// The provider is not configured, or was not built.
    #[error("provider disabled or not configured: {0}")]
    Disabled(ProviderId),
}

impl Error {
    /// An [`Error::Parse`].
    pub fn parse(provider: ProviderId, context: impl Into<String>) -> Self {
        Self::Parse {
            provider,
            context: context.into(),
        }
    }

    /// An [`Error::Unavailable`].
    pub fn unavailable(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self::Unavailable {
            provider,
            reason: reason.into(),
        }
    }

    /// An [`Error::AccessDenied`].
    pub fn denied(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self::AccessDenied {
            provider,
            reason: reason.into(),
        }
    }

    /// An [`Error::Auth`].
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
            Self::NotFound(_)
                | Self::AccessDenied { .. }
                | Self::NoVerifiedMatch
                | Self::OnlySimilar { .. }
        )
    }
}

impl Error {
    /// Not a `From`, which would make `reqwest` part of the public API.
    pub(crate) fn from_http(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            return Self::Timeout;
        }
        // reqwest errors embed the full URL, which may contain signed tokens.
        Self::Network(err.without_url().to_string())
    }
}
