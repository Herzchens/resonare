use std::time::Duration;

use serde::Deserialize;

use crate::types::ProviderId;

/// Settings for one bounded cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "snake_case", deny_unknown_fields)]
pub struct CacheSettings {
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
    pub const fn new(ttl_seconds: u64, capacity: u64) -> Self {
        Self {
            ttl_seconds,
            idle_seconds: 0,
            capacity,
            memory_budget_bytes: 0,
        }
    }
}

/// Cache defaults preserve the values of Serenya 1.x.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub search: CacheSettings,
    pub metadata: CacheSettings,
    pub stream: CacheSettings,
    pub negative: CacheSettings,
    /// A cached stream is discarded this long before the provider expiry.
    pub stream_expiry_margin_seconds: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            search: CacheSettings::new(3600, 1024),
            metadata: CacheSettings::new(86_400, 1024),
            stream: CacheSettings::new(3600, 1024),
            negative: CacheSettings::new(1800, 1024),
            stream_expiry_margin_seconds: 60,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderCredentials {
    /// Spotify `sp_dc` web session cookie.
    pub spotify_sp_dc: Option<String>,
    pub spotify_client_id: Option<String>,
    pub spotify_client_secret: Option<String>,
    pub jamendo_client_id: Option<String>,
    pub audius_app_name: Option<String>,
    pub youtube_cookie: Option<String>,
    pub netease_cookie: Option<String>,
    pub qqmusic_cookie: Option<String>,
    pub bilibili_cookie: Option<String>,
    pub soundcloud_client_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResonareConfig {
    /// Providers to initialise. Disabled providers allocate nothing.
    pub providers: Vec<ProviderId>,
    /// Search order for automatic provider selection.
    pub search_order: Vec<ProviderId>,
    /// Providers allowed as audio fallback for metadata-only items.
    pub audio_order: Vec<ProviderId>,
    pub credentials: ProviderCredentials,
    pub cache: CacheConfig,
    /// Catalog market (ISO 3166-1 alpha-2).
    pub market: String,
    pub request_timeout_ms: u64,
    /// Time budget for each provider during a multi-provider search.
    pub search_timeout_ms: u64,
    pub max_concurrent_requests: usize,
    pub max_collection_tracks: usize,
    pub max_response_bytes: usize,
    /// Permit loopback and private networks. Only for tests.
    #[serde(skip)]
    pub allow_private_networks: bool,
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
                P::InternetArchive,
                P::GoogleDrive,
                P::Direct,
            ],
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
            market: "US".into(),
            request_timeout_ms: 8000,
            search_timeout_ms: 3500,
            max_concurrent_requests: 16,
            max_collection_tracks: 500,
            max_response_bytes: 8 * 1024 * 1024,
            allow_private_networks: false,
        }
    }
}

impl ResonareConfig {
    pub fn request_timeout(&self) -> Duration {
        Duration::from_millis(self.request_timeout_ms)
    }

    pub fn search_timeout(&self) -> Duration {
        Duration::from_millis(self.search_timeout_ms)
    }

    pub fn is_enabled(&self, provider: ProviderId) -> bool {
        self.providers.contains(&provider)
    }
}
