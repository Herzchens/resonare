//! Settings, deserialisable from a configuration file of the host.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::types::ProviderId;

/// Settings for one bounded cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub struct CacheSettings {
    /// Lifetime of an entry.
    pub ttl_seconds: u64,
    /// Zero disables idle expiry.
    pub idle_seconds: u64,
    /// Zero disables the cache.
    pub capacity: u64,
    /// Zero means entry capacity is the only bound.
    pub memory_budget_bytes: u64,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            ttl_seconds: 3600,
            idle_seconds: 0,
            capacity: 1024,
            memory_budget_bytes: 0,
        }
    }
}

impl CacheSettings {
    /// A cache without idle expiry or a memory budget.
    pub const fn new(ttl_seconds: u64, capacity: u64) -> Self {
        Self {
            ttl_seconds,
            idle_seconds: 0,
            capacity,
            memory_budget_bytes: 0,
        }
    }

    /// The same cache, bounded to this many bytes.
    pub const fn within(self, memory_budget_bytes: u64) -> Self {
        Self {
            memory_budget_bytes,
            ..self
        }
    }
}

const MIB: u64 = 1024 * 1024;

/// Cache defaults preserve the values of Serenya 1.x.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct CacheConfig {
    /// Results of text queries.
    pub search: CacheSettings,
    /// Single tracks.
    pub metadata: CacheSettings,
    /// Audio addresses, kept no longer than they are valid.
    pub stream: CacheSettings,
    /// Answers such as "not found".
    pub negative: CacheSettings,
    /// A cached stream is discarded this long before the provider expiry.
    pub stream_expiry_margin_seconds: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            // Entry counts alone do not bound memory: one cached collection
            // can hold hundreds of tracks.
            search: CacheSettings::new(300, 512).within(4 * MIB),
            metadata: CacheSettings::new(300, 512).within(2 * MIB),
            stream: CacheSettings::new(300, 256).within(MIB),
            negative: CacheSettings::new(120, 256).within(MIB / 8),
            stream_expiry_margin_seconds: 60,
        }
    }
}

/// Requests a second, after a burst of as many. Zero is no limit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RequestRates {
    /// Each provider's own rate. One that is not listed has no limit.
    pub providers: BTreeMap<ProviderId, u32>,
    /// All providers together, on top of their own.
    pub together: u32,
}

impl Default for RequestRates {
    fn default() -> Self {
        // YouTube turns away addresses that ask too often. Ten is well above
        // what playback needs and below what a runaway loop would send.
        Self {
            providers: [(ProviderId::YouTube, 10), (ProviderId::YouTubeMusic, 10)].into(),
            together: 0,
        }
    }
}

impl RequestRates {
    /// The rate of one provider; zero is no limit.
    pub fn of(&self, provider: ProviderId) -> u32 {
        self.providers.get(&provider).copied().unwrap_or(0)
    }
}

/// Keys and cookies. All are optional; a provider that cannot work without
/// its own answers [`Error::Auth`](crate::Error::Auth) or similar. `Debug`
/// prints which are set, never what they are.
#[derive(Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ProviderCredentials {
    /// Spotify `sp_dc` web session cookie.
    pub spotify_sp_dc: Option<String>,
    /// Spotify application, used together with its secret.
    pub spotify_client_id: Option<String>,
    /// Secret of the Spotify application.
    pub spotify_client_secret: Option<String>,
    /// Jamendo application.
    pub jamendo_client_id: Option<String>,
    /// Audiomack application, used together with its secret.
    pub audiomack_consumer_key: Option<String>,
    /// Secret of the Audiomack application.
    pub audiomack_consumer_secret: Option<String>,
    /// Name sent to Audius.
    pub audius_app_name: Option<String>,
    /// `Cookie` header of a YouTube session.
    pub youtube_cookie: Option<String>,
    /// `Cookie` header of a NetEase Cloud Music session.
    pub netease_cookie: Option<String>,
    /// `Cookie` header of a QQ Music session.
    pub qqmusic_cookie: Option<String>,
    /// `Cookie` header of a Bilibili session.
    pub bilibili_cookie: Option<String>,
    /// SoundCloud client, instead of the one its website uses.
    pub soundcloud_client_id: Option<String>,
    /// `auth-token` cookie of a Twitch account. Twitch shows no advertisements
    /// to those who pay for Turbo, or for the channel.
    pub twitch_auth_token: Option<String>,
}

impl fmt::Debug for ProviderCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Without `..`, so that a new one cannot be forgotten here.
        let Self {
            spotify_sp_dc,
            spotify_client_id,
            spotify_client_secret,
            jamendo_client_id,
            audiomack_consumer_key,
            audiomack_consumer_secret,
            audius_app_name,
            youtube_cookie,
            netease_cookie,
            qqmusic_cookie,
            bilibili_cookie,
            soundcloud_client_id,
            twitch_auth_token,
        } = self;
        let all = [
            ("spotify_sp_dc", spotify_sp_dc),
            ("spotify_client_id", spotify_client_id),
            ("spotify_client_secret", spotify_client_secret),
            ("jamendo_client_id", jamendo_client_id),
            ("audiomack_consumer_key", audiomack_consumer_key),
            ("audiomack_consumer_secret", audiomack_consumer_secret),
            ("audius_app_name", audius_app_name),
            ("youtube_cookie", youtube_cookie),
            ("netease_cookie", netease_cookie),
            ("qqmusic_cookie", qqmusic_cookie),
            ("bilibili_cookie", bilibili_cookie),
            ("soundcloud_client_id", soundcloud_client_id),
            ("twitch_auth_token", twitch_auth_token),
        ];
        let set = all.iter().filter(|(_, value)| value.is_some());
        f.write_str("ProviderCredentials ")?;
        f.debug_set().entries(set.map(|(name, _)| name)).finish()
    }
}

/// Everything a [`Resonare`](crate::Resonare) can be told. Start from the default
/// and change fields.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ResonareConfig {
    /// Providers to initialise. Others allocate nothing. The default leaves out
    /// those without their Cargo feature and those that need credentials;
    /// naming one without its feature is an error.
    pub providers: Vec<ProviderId>,
    /// Search order for automatic provider selection.
    pub search_order: Vec<ProviderId>,
    /// Providers allowed as audio fallback for metadata-only items.
    pub audio_order: Vec<ProviderId>,
    /// Keys and cookies of the providers.
    pub credentials: ProviderCredentials,
    /// Sizes and lifetimes of the caches.
    pub cache: CacheConfig,
    /// Catalog markets (ISO 3166-1 alpha-2) in preference order. Providers
    /// with regional catalogs search them in turn; the first is the default.
    pub markets: Vec<String>,
    /// Time limit of one request.
    pub request_timeout_ms: u64,
    /// Time budget for each provider during a multi-provider search.
    pub search_timeout_ms: u64,
    /// Requests in flight at once, over all providers.
    pub max_concurrent_requests: usize,
    /// How often the providers may be asked.
    pub request_rates: RequestRates,
    /// Longer albums and playlists are cut here.
    pub max_collection_tracks: usize,
    /// Larger metadata responses are refused.
    pub max_response_bytes: usize,
    /// Permit loopback and private networks. Only for tests.
    #[serde(skip)]
    pub allow_private_networks: bool,
    /// Host settings for the HTTP client, applied after the URL guard.
    #[serde(skip)]
    pub client_tuning: Option<ClientTuning>,
}

/// Adjusts the HTTP client builder for settings Resonare leaves alone, such
/// as buffer sizes. It runs after the redirect policy, DNS resolver and proxy
/// settings that keep requests on public addresses, and must not replace them.
#[derive(Clone)]
pub struct ClientTuning(
    Arc<dyn Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync>,
);

impl ClientTuning {
    /// `tune` receives the guarded builder and returns the one to use.
    #[cfg(feature = "http-client")]
    pub fn new(
        tune: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(tune))
    }

    pub(crate) fn apply(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        (self.0)(builder)
    }
}

impl fmt::Debug for ClientTuning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientTuning")
    }
}

impl Default for ResonareConfig {
    fn default() -> Self {
        use ProviderId as P;
        Self {
            providers: vec![
                P::YouTube,
                P::YouTubeMusic,
                P::SoundCloud,
                P::AppleMusic,
                P::Deezer,
                P::NetEase,
                P::QqMusic,
                P::Bilibili,
                P::NicoNico,
                P::Audius,
                P::Bandcamp,
                P::HearThis,
                P::InternetArchive,
                P::GoogleDrive,
                P::Facebook,
                P::TikTok,
                P::Twitch,
                P::Radio,
                P::Direct,
            ]
            .into_iter()
            .filter(|p| p.is_built())
            .collect(),
            search_order: vec![
                P::YouTubeMusic,
                P::Deezer,
                P::AppleMusic,
                P::Spotify,
                P::SoundCloud,
                P::YouTube,
            ],
            audio_order: vec![P::YouTubeMusic, P::YouTube, P::SoundCloud],
            credentials: ProviderCredentials::default(),
            cache: CacheConfig::default(),
            markets: ["US", "VN", "CN"].map(String::from).into(),
            request_timeout_ms: 8000,
            search_timeout_ms: 3500,
            max_concurrent_requests: 64,
            request_rates: RequestRates::default(),
            max_collection_tracks: 500,
            max_response_bytes: 8 * 1024 * 1024,
            allow_private_networks: false,
            client_tuning: None,
        }
    }
}

impl ResonareConfig {
    /// `request_timeout_ms` as a duration.
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms)
    }

    /// `search_timeout_ms` as a duration.
    pub fn search_timeout(&self) -> Duration {
        Duration::from_millis(self.search_timeout_ms)
    }

    /// Whether `provider` is listed in `providers`.
    pub fn is_enabled(&self, provider: ProviderId) -> bool {
        self.providers.contains(&provider)
    }

    /// Well-formed markets, upper case and without duplicates. Never empty.
    pub fn market_codes(&self) -> Vec<String> {
        let mut codes: Vec<String> = Vec::new();
        for market in &self.markets {
            let code = market.trim().to_ascii_uppercase();
            let valid = code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic());
            if valid && !codes.contains(&code) {
                codes.push(code);
            }
        }
        if codes.is_empty() {
            codes.push("US".into());
        }
        codes
    }

    /// The market used where a request can name only one.
    pub fn primary_market(&self) -> String {
        self.market_codes().swap_remove(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_cache_has_a_byte_budget() {
        let cache = CacheConfig::default();
        let all = [cache.search, cache.metadata, cache.stream, cache.negative];
        assert!(all.iter().all(|c| c.memory_budget_bytes > 0));
        let total: u64 = all.iter().map(|c| c.memory_budget_bytes).sum();
        assert!(total <= 8 * 1024 * 1024);
    }

    #[test]
    fn credentials_are_not_printed() {
        let text = |text: &str| Some(text.to_owned());
        let config = ResonareConfig {
            credentials: ProviderCredentials {
                spotify_client_secret: text("hidden-secret"),
                youtube_cookie: text("SID=hidden"),
                ..ProviderCredentials::default()
            },
            ..ResonareConfig::default()
        };
        let printed = format!("{config:?}");
        assert!(!printed.contains("hidden"), "{printed}");
        assert!(printed.contains("youtube_cookie"), "{printed}");
    }

    #[test]
    fn the_default_configuration_works_with_any_set_of_features() {
        for &id in ProviderId::ALL {
            let config = ResonareConfig {
                providers: vec![id],
                ..ResonareConfig::default()
            };
            assert_eq!(crate::Resonare::new(config).is_ok(), id.is_built(), "{id}");
        }
        crate::Resonare::new(ResonareConfig::default())
            .map(drop)
            .unwrap();
    }

    #[test]
    fn markets_are_normalised_and_never_empty() {
        let mut config = ResonareConfig {
            markets: ["vn", "VN", " cn ", "zzz", ""].map(String::from).into(),
            ..ResonareConfig::default()
        };
        assert_eq!(config.market_codes(), ["VN", "CN"]);
        assert_eq!(config.primary_market(), "VN");
        config.markets.clear();
        assert_eq!(config.market_codes(), ["US"]);
    }
}
