//! Multi-provider lyrics with recording verification.
//!
//! A result is only returned for a recording that [`crate::matching::verify`]
//! accepts as the same one: same version, same stated language, same performer
//! and a close duration. In addition the performer must be listed in the
//! provider's artist field, not merely mentioned in its title. Word-synced
//! lyrics are preferred over line-synced and plain ones. Timestamps from a
//! recording whose duration differs by more than 3.5 s are discarded and only
//! the text is used. Nothing is translated or generated, and bodies that
//! interleave translations on shared timestamps are refused.
//!
//! # Providers
//!
//! All requests are anonymous, with no account, key, cookie, request signing or
//! decryption.
//!
//! * [`LyricsProvider::LrcLib`]: documented public API (<https://lrclib.net/docs>),
//!   word, line and plain. Set [`LyricsConfig::user_agent`] to identify the
//!   application for its higher rate limit.
//! * [`LyricsProvider::NetEase`], [`LyricsProvider::QqMusic`],
//!   [`LyricsProvider::KuGou`], [`LyricsProvider::Kuwo`]: **undocumented** web
//!   endpoints. They answer anonymous requests but carry no usage grant and can
//!   change or block clients at any time; operators who need a licensed source
//!   should remove them from [`LyricsConfig::providers`]. NetEase offers word
//!   timing (YRC). QQ Music (QRC) and KuGou (KRC) serve word timing only in
//!   encrypted containers, which are not decrypted, so these are line-synced.
//!   QQ Music's anonymous lookup returns few suggestions, so its coverage is
//!   lower. Kuwo is not enabled by default: its lyric endpoint fails
//!   intermittently and often mixes translations into foreign-language lyrics.
//!
//! # Excluded
//!
//! * Musixmatch: the official API requires a key and a licence for lyrics; the
//!   keyless route imitates the vendor's desktop application to mint tokens.
//! * Apple Music: needs a developer token and a subscriber's user token.
//! * Spotify: private endpoint requiring an account session; terms forbid it.
//! * YouTube Music: lyrics are licensed from third parties and only reachable
//!   through the private InnerTube API, whose terms forbid automated access.
//! * Genius: the official API returns no lyrics; obtaining them means scraping
//!   web pages.
//! * PetitLyrics: requires a licensed client application id.
//! * LyricFind: commercial licence required.

mod engine;
mod parse;
mod sources;
#[cfg(test)]
mod tests;

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::cache::Bounded;
use crate::config::CacheSettings;
use crate::net::Http;
use crate::types::{ProviderId, TrackInfo};
use engine::{Limits, Outcome, SearchQuery, Source};

/// A source of lyrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum LyricsProvider {
    /// LRCLIB, an open database.
    LrcLib,
    /// NetEase Cloud Music.
    NetEase,
    /// QQ Music.
    QqMusic,
    /// KuGou.
    KuGou,
    /// Kuwo.
    Kuwo,
}

impl LyricsProvider {
    /// Every implemented provider, in priority order.
    pub const ALL: &'static [Self] = &[
        Self::LrcLib,
        Self::NetEase,
        Self::QqMusic,
        Self::KuGou,
        Self::Kuwo,
    ];

    /// Stable identifier for configuration and commands.
    pub const fn key(self) -> &'static str {
        match self {
            Self::LrcLib => "lrclib",
            Self::NetEase => "netease",
            Self::QqMusic => "qqmusic",
            Self::KuGou => "kugou",
            Self::Kuwo => "kuwo",
        }
    }

    /// Name to show to people.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::LrcLib => "LRCLIB",
            Self::NetEase => "NetEase Cloud Music",
            Self::QqMusic => "QQ Music",
            Self::KuGou => "KuGou",
            Self::Kuwo => "Kuwo",
        }
    }
}

impl fmt::Display for LyricsProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

impl FromStr for LyricsProvider {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
        Self::ALL
            .iter()
            .copied()
            .find(|p| p.key() == s)
            .or(match s.as_str() {
                "qq" => Some(Self::QqMusic),
                "163" => Some(Self::NetEase),
                _ => None,
            })
            .ok_or(())
    }
}

/// Timing detail of returned lyrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum LyricsFormat {
    /// Every word has a time.
    Word,
    /// Every line has a time.
    Line,
    /// Text only.
    Plain,
}

/// Format asked for by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RequestedFormat {
    /// Word-synced, else line-synced, else plain.
    #[default]
    Auto,
    /// Word- or line-synced only.
    Synced,
    /// Text without timing.
    Plain,
}

/// What to look for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct LyricsRequest {
    /// Ask only this provider instead of falling back across all of them.
    pub provider: Option<LyricsProvider>,
    /// The detail of timing asked for.
    pub format: RequestedFormat,
}

/// One timed unit. `text` keeps its own spacing: concatenating the words of a
/// line reproduces the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Word {
    /// When it is sung.
    pub start: Duration,
    /// When it ends.
    pub end: Option<Duration>,
    /// The word with the spaces that belong to it.
    pub text: String,
}

/// Timestamps are on the recording's own timeline; they are `None` for plain
/// lyrics, and `end` is `None` when the provider does not imply one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Line {
    /// When it begins.
    pub start: Option<Duration>,
    /// When it ends.
    pub end: Option<Duration>,
    /// The whole line.
    pub text: String,
    /// Its timed words; empty unless the format is [`LyricsFormat::Word`].
    pub words: Vec<Word>,
}

/// The provider's record that was verified against the requested track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct MatchedRecording {
    /// Identifier at the provider.
    pub id: String,
    /// Title at the provider.
    pub title: String,
    /// Performers at the provider.
    pub artists: Vec<String>,
    /// Album, when stated.
    pub album: Option<String>,
    /// Length, when stated.
    pub duration: Option<Duration>,
    /// Identity score in `0.0..=1.0`.
    pub score: f64,
}

/// Lyrics of a verified recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Lyrics {
    /// The detail of timing found.
    pub format: LyricsFormat,
    /// Empty when `instrumental`.
    pub lines: Vec<Line>,
    /// Only when the provider states it.
    pub language: Option<String>,
    /// Where they come from.
    pub provider: LyricsProvider,
    /// The recording they belong to.
    pub matched: MatchedRecording,
    /// The recording is verified to have no lyrics.
    pub instrumental: bool,
}

/// Why a provider gave no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum FailureKind {
    /// The request did not complete.
    #[error("network error: {0}")]
    Network(String),
    /// A time limit passed.
    #[error("timed out")]
    Timeout,
    /// It asks for fewer requests.
    #[error("rate limited")]
    RateLimited {
        /// How long it asked to wait.
        retry_after: Option<Duration>,
    },
    /// It refused access.
    #[error("access denied")]
    Denied,
    /// It failed or has no usable answer.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// Its answer does not have the expected form.
    #[error("unexpected response: {0}")]
    Parse(String),
    /// Its answer is larger than allowed.
    #[error("response exceeds size limits")]
    TooLarge,
    /// The address is not public.
    #[error("request blocked by URL policy")]
    Blocked,
}

impl From<crate::Error> for FailureKind {
    fn from(error: crate::Error) -> Self {
        use crate::Error as E;
        match error {
            E::Network(message) => Self::Network(message),
            E::Timeout => Self::Timeout,
            E::RateLimited { retry_after, .. } => Self::RateLimited { retry_after },
            E::Auth { .. } | E::AccessDenied { .. } => Self::Denied,
            E::Unavailable { reason, .. } => Self::Unavailable(reason),
            E::Parse { context, .. } => Self::Parse(context),
            E::LimitExceeded(_) => Self::TooLarge,
            E::Blocked(_) => Self::Blocked,
            other => Self::Unavailable(other.to_string()),
        }
    }
}

/// A provider that could not be consulted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{provider}: {kind}")]
#[non_exhaustive]
pub struct ProviderFailure {
    /// The provider.
    pub provider: LyricsProvider,
    /// What went wrong.
    pub kind: FailureKind,
}

/// `failures` lists providers that could not be consulted, so a negative answer
/// with a non-empty list is not definitive.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LyricsError {
    /// The provider asked for is not enabled.
    #[error("lyrics provider disabled: {0}")]
    Disabled(LyricsProvider),
    /// The configuration enables none.
    #[error("no lyrics provider is enabled")]
    NoProviders,
    /// No provider knows the recording.
    #[error("no lyrics found")]
    NotFound {
        /// Providers that could not be consulted.
        failures: Vec<ProviderFailure>,
    },
    /// Candidates exist, but none is verified to be the recording.
    #[error("no verified matching recording")]
    NoVerifiedMatch {
        /// Providers that could not be consulted.
        failures: Vec<ProviderFailure>,
    },
    /// Lyrics exist, but not in the format asked for.
    #[error("no lyrics in the requested format")]
    FormatUnavailable {
        /// Providers that could not be consulted.
        failures: Vec<ProviderFailure>,
    },
    /// The only provider asked, or every provider, failed.
    #[error(transparent)]
    Provider(ProviderFailure),
    /// The time for the whole lookup passed.
    #[error("lyrics lookup timed out")]
    Timeout,
}

/// The result of a lyrics lookup.
pub type Result<T, E = LyricsError> = std::result::Result<T, E>;

/// Settings of a [`LyricsService`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct LyricsConfig {
    /// Enabled providers in priority order. Others allocate nothing.
    pub providers: Vec<LyricsProvider>,
    /// Budget for one provider, covering search and download.
    pub provider_timeout_ms: u64,
    /// Budget for the whole lookup; the best answer so far is returned.
    pub total_timeout_ms: u64,
    /// Providers asked at once.
    pub max_concurrency: usize,
    /// Cache of answers. Zero capacity disables it.
    pub cache: CacheSettings,
    /// Lifetime of "not found" answers and of answers obtained while a provider
    /// was failing.
    pub negative_ttl_seconds: u64,
    /// `User-Agent` sent to the providers.
    pub user_agent: String,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            providers: vec![
                LyricsProvider::LrcLib,
                LyricsProvider::NetEase,
                LyricsProvider::QqMusic,
                LyricsProvider::KuGou,
            ],
            provider_timeout_ms: 8000,
            total_timeout_ms: 15_000,
            max_concurrency: 3,
            cache: CacheSettings {
                ttl_seconds: 21_600,
                idle_seconds: 0,
                capacity: 512,
                memory_budget_bytes: 8 * 1024 * 1024,
            },
            negative_ttl_seconds: 900,
            user_agent: "Mozilla/5.0 (compatible; lyrics-client/1.0)".into(),
        }
    }
}

/// Result of a live capability check.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LyricsHealth {
    /// The provider checked.
    pub provider: LyricsProvider,
    /// Best format obtained for the probe recording.
    pub format: LyricsFormat,
    /// How long the probe took.
    pub latency: Duration,
}

struct Cached {
    result: Result<Lyrics>,
    /// Shortens the configured TTL; zero means do not keep.
    lifetime: Option<Duration>,
}

fn weigh<K>(_: &K, entry: &Arc<Cached>) -> usize {
    let Ok(lyrics) = &entry.result else {
        return 256;
    };
    512 + lyrics
        .lines
        .iter()
        .map(|line| {
            size_of::<Line>()
                + line.text.len()
                + line
                    .words
                    .iter()
                    .map(|w| size_of::<Word>() + w.text.len())
                    .sum::<usize>()
        })
        .sum::<usize>()
}

/// Looks lyrics up and caches them.
pub struct LyricsService {
    sources: Vec<Arc<dyn Source>>,
    limits: Limits,
    negative_ttl: Duration,
    cache: Bounded<String, Arc<Cached>>,
}

impl LyricsService {
    /// Uses the HTTP client of a [`Resonare`](crate::Resonare), see
    /// [`Resonare::http`](crate::Resonare::http).
    pub fn new(http: Http, config: LyricsConfig) -> Self {
        let client = sources::Client {
            http,
            user_agent: config.user_agent.as_str().into(),
        };
        let mut enabled = Vec::new();
        for provider in &config.providers {
            if !enabled.contains(provider) {
                enabled.push(*provider);
            }
        }
        let sources = enabled
            .into_iter()
            .map(|p| sources::source(p, client.clone()))
            .collect();
        Self::with_sources(sources, &config)
    }

    fn with_sources(sources: Vec<Arc<dyn Source>>, config: &LyricsConfig) -> Self {
        Self {
            sources,
            limits: Limits {
                provider_timeout: Duration::from_millis(config.provider_timeout_ms),
                total_timeout: Duration::from_millis(config.total_timeout_ms),
                concurrency: config.max_concurrency,
            },
            negative_ttl: Duration::from_secs(config.negative_ttl_seconds),
            cache: Bounded::with_lifetime(config.cache, weigh, |entry| entry.lifetime),
        }
    }

    /// Drops lyrics that have expired, see
    /// [`Resonare::trim`](crate::Resonare::trim).
    pub fn trim(&self) {
        self.cache.sweep();
    }

    /// Enabled providers in priority order.
    pub fn providers(&self) -> Vec<LyricsProvider> {
        self.sources.iter().map(|s| s.id()).collect()
    }

    fn select(&self, provider: Option<LyricsProvider>) -> Result<Vec<Arc<dyn Source>>> {
        let selected: Vec<_> = self
            .sources
            .iter()
            .filter(|s| provider.is_none_or(|p| s.id() == p))
            .cloned()
            .collect();
        match provider {
            _ if !selected.is_empty() => Ok(selected),
            Some(provider) => Err(LyricsError::Disabled(provider)),
            None => Err(LyricsError::NoProviders),
        }
    }

    /// Lyrics for exactly this recording. A reference without a duration can
    /// only be answered by the catalog it came from.
    pub async fn fetch(&self, track: &TrackInfo, request: &LyricsRequest) -> Result<Lyrics> {
        let sources = self.select(request.provider)?;
        let key = cache_key(track, request);
        let load = async {
            let query = Arc::new(SearchQuery::new(track));
            let resolved = engine::resolve(&sources, query, request.format, self.limits).await;
            let lifetime = match (&resolved.result, resolved.degraded) {
                (Ok(_), false) => None,
                (Ok(_), true) => Some(self.negative_ttl),
                (
                    Err(
                        LyricsError::NotFound { .. }
                        | LyricsError::NoVerifiedMatch { .. }
                        | LyricsError::FormatUnavailable { .. },
                    ),
                    false,
                ) => Some(self.negative_ttl),
                // Transient failures are shared with waiters, never stored.
                (Err(_), _) => Some(Duration::ZERO),
            };
            Ok(Arc::new(Cached {
                result: resolved.result,
                lifetime,
            }))
        };
        match self.cache.get_or_try(key, load).await {
            Ok(entry) => entry.result.clone(),
            // The loader above never fails; this keeps the path total.
            Err(error) => Err(LyricsError::Provider(ProviderFailure {
                provider: sources[0].id(),
                kind: error.into(),
            })),
        }
    }

    /// Searches, verifies and downloads a well-known recording, bypassing the
    /// cache.
    pub async fn health(&self, provider: LyricsProvider) -> Result<LyricsHealth> {
        let source = self.select(Some(provider))?.remove(0);
        let query = SearchQuery::new(&probe(provider));
        let started = Instant::now();
        let work = engine::query_source(source.as_ref(), &query, RequestedFormat::Auto);
        let outcome = tokio::time::timeout(self.limits.provider_timeout, work)
            .await
            .unwrap_or(Outcome::Failed(FailureKind::Timeout));
        let failures = Vec::new();
        match outcome {
            Outcome::Found(lyrics) if !lyrics.instrumental => Ok(LyricsHealth {
                provider,
                format: lyrics.format,
                latency: started.elapsed(),
            }),
            Outcome::Found(_) | Outcome::NotFound => Err(LyricsError::NotFound { failures }),
            Outcome::WrongFormat => Err(LyricsError::FormatUnavailable { failures }),
            Outcome::Unverified => Err(LyricsError::NoVerifiedMatch { failures }),
            Outcome::Failed(kind) => Err(LyricsError::Provider(ProviderFailure { provider, kind })),
        }
    }
}

/// A long-standing recording each catalog is known to carry.
fn probe(provider: LyricsProvider) -> TrackInfo {
    let (title, artist, seconds) = match provider {
        LyricsProvider::LrcLib => ("Shape of You", "Ed Sheeran", 234),
        LyricsProvider::NetEase => ("起风了", "买辣椒也用券", 325),
        LyricsProvider::QqMusic | LyricsProvider::KuGou | LyricsProvider::Kuwo => {
            ("晴天", "周杰伦", 269)
        }
    };
    let mut track = TrackInfo::new(ProviderId::Direct, "lyrics-health-probe", "", title);
    track.artists = vec![artist.to_owned()];
    track.duration = Some(Duration::from_secs(seconds));
    track
}

fn cache_key(track: &TrackInfo, request: &LyricsRequest) -> String {
    format!(
        "{:?}",
        (
            track.provider,
            &track.id,
            &track.title,
            &track.aliases,
            &track.artists,
            &track.duration,
            &track.isrc,
            &track.language,
            request,
        )
    )
}
