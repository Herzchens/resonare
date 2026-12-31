//! The facade: input resolution, adaptive search, verified audio fallback,
//! caching and provider health.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::{join_all, maybe_done, select};
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::Notify;
use url::Url;

use crate::cache::Bounded;
#[cfg(all(test, feature = "http-client"))]
use crate::config::ClientTuning;
use crate::config::{CacheSettings, ResonareConfig};
use crate::error::{Error, Result};
use crate::matching::{self, Identity, MatchMode, Query, Verdict};
use crate::metrics::{Lookups, Metrics};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider, SearchHit, SearchRequest};
use crate::providers::{self, ProviderContext};
use crate::types::{Collection, EntityKind, MediaSource, ProviderId, TrackInfo, VideoSource};

/// Providers queried together in the first search round.
const SEARCH_FAN_OUT: usize = 3;
/// How long the other providers may take once one has a good answer. Theirs
/// tell namesakes and covers apart, and mostly come within half a second.
const SEARCH_GRACE: Duration = Duration::from_millis(800);
/// The same when the good answer can be played as it is. In 126 of 128 searches
/// from a server, the others had answered by then.
const PLAYABLE_GRACE: Duration = Duration::from_millis(250);
/// A search that takes this long is worth a line in the log.
const SLOW_SEARCH_MS: u128 = 700;
/// Score of an answer that is good enough to ask no further providers.
const GOOD_SCORE: f64 = 0.75;
const SEARCH_LIMIT: usize = 8;
/// How many answers are checked against a known recording. Services send about
/// as many at once, and covers and concerts may come before the original.
const FALLBACK_LIMIT: usize = 20;
const FALLBACK_CANDIDATES: usize = 3;
/// How many recordings that may be the same are named.
const SIMILAR: usize = 3;
/// How long a verified stand-in is remembered at least.
const STAND_IN_SECONDS: u64 = 24 * 3600;
/// The whole fallback ends by then, losers included. It equals the longest a
/// single YouTube stream check may take, so no lane is cut before one check.
const FALLBACK_DEADLINE: Duration = Duration::from_secs(45);
/// The same where the part of the song that was asked for can be played.
const WHOLE_SONG_DEADLINE: Duration = Duration::from_secs(8);
const BREAKER_THRESHOLD: u32 = 3;
/// How long a provider is left alone that could not be warmed up.
const WARM_UP_AGAIN: Duration = Duration::from_secs(120);
const BREAKER_BASE: Duration = Duration::from_secs(30);
const BREAKER_MAX: Duration = Duration::from_secs(300);

/// How to resolve an input.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResolveOptions {
    /// `None` selects providers automatically.
    pub provider: Option<ProviderId>,
    /// Original vocal language.
    pub language: Option<String>,
    /// Requested version keyword (`live`, `cover`, ...).
    pub version: Option<String>,
    /// How far playback may stray from the item found.
    pub mode: MatchMode,
    /// `false` returns choices instead of picking.
    pub auto_select: bool,
}

impl Default for ResolveOptions {
    fn default() -> Self {
        Self {
            provider: None,
            language: None,
            version: None,
            mode: MatchMode::Exact,
            auto_select: true,
        }
    }
}

/// What an input turned out to be.
#[derive(Debug, Clone)]
pub enum Resolution {
    /// One track.
    Track(Box<TrackInfo>),
    /// An album, artist or playlist.
    Collection(Box<Collection>),
    /// The caller must choose; either manual selection or ambiguity.
    Choices(Vec<TrackInfo>),
}

/// A playable stream and the item it actually comes from.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AudioResolution {
    /// The stream.
    pub source: MediaSource,
    /// The item it belongs to.
    pub track: TrackInfo,
    /// The stream comes from a different provider item than requested.
    pub substituted: bool,
}

/// What a breaker guards: a provider that cannot search may still play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Operation {
    /// Finding items by text.
    Search,
    /// Reading metadata.
    Catalog,
    /// Getting streams.
    Audio,
    /// Getting pictures.
    Video,
}

/// Passive health observed from real traffic.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct HealthState {
    /// Operations that worked.
    pub successes: u64,
    /// Operations that failed through a fault of the provider.
    pub failures: u64,
    /// Failures since the last success.
    pub consecutive_failures: u32,
    /// The provider is left out until then.
    pub open_until: Option<Instant>,
    /// The latest failure.
    pub last_error: Option<String>,
    /// Hash of the item whose failure was counted last.
    failed_item: Option<u64>,
}

impl HealthState {
    /// Whether the provider is being asked at present.
    pub fn is_available(&self) -> bool {
        self.open_until.is_none_or(|until| Instant::now() >= until)
    }

    /// The worst of two operations, for the provider as a whole.
    fn merge(mut self, other: &Self) -> Self {
        self.successes += other.successes;
        self.failures += other.failures;
        if other.consecutive_failures >= self.consecutive_failures {
            self.consecutive_failures = other.consecutive_failures;
            self.last_error = other.last_error.clone().or(self.last_error);
        }
        self.open_until = self.open_until.max(other.open_until);
        self
    }
}

/// Why a host took a provider out of service, and when.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Offline {
    /// What the host gave as the cause.
    pub reason: String,
    /// When it was first taken out.
    pub since: Instant,
}

/// An initialised provider and how it is doing.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProviderStatus {
    /// The provider.
    pub id: ProviderId,
    /// What it can do.
    pub capabilities: Capabilities,
    /// What real traffic showed.
    pub health: HealthState,
    /// Set while the host keeps the provider out of service.
    pub offline: Option<Offline>,
}

impl ProviderStatus {
    /// Whether the provider is being asked at present.
    pub fn is_available(&self) -> bool {
        self.offline.is_none() && self.health.is_available()
    }
}

/// Entries in each cache.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct CacheStats {
    /// Text queries.
    pub search: u64,
    /// Tracks.
    pub metadata: u64,
    /// Audio addresses.
    pub stream: u64,
    /// Answers such as "not found".
    pub negative: u64,
}

type ItemKey = (ProviderId, String);

struct Inner {
    config: Arc<ResonareConfig>,
    http: Http,
    providers: Vec<Arc<dyn Provider>>,
    health: Mutex<HashMap<(ProviderId, Operation), HealthState>>,
    offline: Mutex<HashMap<ProviderId, Offline>>,
    /// Until when not to warm up a provider again that could not be.
    cold: Mutex<HashMap<ProviderId, Instant>>,
    search: Bounded<String, Arc<Resolution>>,
    metadata: Bounded<ItemKey, Arc<TrackInfo>>,
    stream: Bounded<ItemKey, Arc<MediaSource>>,
    negative: Bounded<String, Error>,
    /// The verified recording that stood in for a track that cannot play
    /// itself, so that the next time needs no search.
    stand_ins: Bounded<ItemKey, Arc<TrackInfo>>,
    /// The searches for one that are under way, for all who ask meanwhile.
    seeking: Bounded<(ItemKey, MatchMode), AudioResolution>,
    searched: Lookups,
    described: Lookups,
    streamed: Lookups,
}

/// Cheap to clone; clones share providers and caches.
#[derive(Clone)]
pub struct Resonare {
    inner: Arc<Inner>,
}

fn resolution_weight(resolution: &Arc<Resolution>) -> usize {
    match resolution.as_ref() {
        Resolution::Track(t) => t.weight(),
        Resolution::Collection(c) => c.tracks.iter().map(TrackInfo::weight).sum(),
        Resolution::Choices(c) => c.iter().map(TrackInfo::weight).sum(),
    }
}

/// Cached streams must not outlive the provider expiry.
fn stream_lifetime(source: &Arc<MediaSource>) -> Option<Duration> {
    source.expires_at.map(|at| {
        at.duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
    })
}

/// What one provider has for a track that cannot be played where it is from.
enum Lane {
    Plays(Box<AudioResolution>, Verdict),
    /// Nothing guessed. Only the search of the same provider says more.
    Missed,
    Silent {
        /// These may be the same, with their likeness.
        similar: Vec<(TrackInfo, f64)>,
        /// Why the provider could not say, or not play, what it has.
        fault: Option<Error>,
    },
}

/// What to search for to find `track` elsewhere, the best first.
fn wordings(track: &TrackInfo) -> impl Iterator<Item = String> {
    let (first, others) = match track.artists.split_first() {
        Some((first, others)) => (Some(first.as_str()), others.join(" ")),
        None => (None, String::new()),
    };
    let named = first.map(|first| format!("{first} {}", track.title));
    let otherwise = format!("{others} {}", track.title);
    named
        .into_iter()
        .chain([otherwise])
        .map(|text| text.trim().to_owned())
}

/// The most alike first, and of those the ones that last about as long.
fn closest(wanted: &TrackInfo, mut similar: Vec<(TrackInfo, f64)>) -> Vec<TrackInfo> {
    let off = |track: &TrackInfo| match (wanted.duration, track.duration) {
        (Some(a), Some(b)) => a.abs_diff(b),
        _ => Duration::MAX,
    };
    similar.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| off(a).cmp(&off(b))));
    // YouTube and YouTube Music have the same videos.
    let mut seen = HashSet::new();
    let tracks = similar.into_iter().map(|(track, _)| track);
    let tracks = tracks.filter(|track| seen.insert(track.id.clone()));
    tracks.take(SIMILAR).collect()
}

impl Resonare {
    /// Initialises the configured providers. Makes no requests.
    pub fn new(config: ResonareConfig) -> Result<Self> {
        let http = Self::http_for(&config)?;
        let config = Arc::new(config);
        let ctx = ProviderContext {
            http: http.clone(),
            config: config.clone(),
        };
        let mut ids = config.providers.clone();
        ids.sort_unstable();
        ids.dedup();
        let providers = ids
            .into_iter()
            .map(|id| providers::build(id, &ctx))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self::assemble(config, http, providers))
    }

    /// Builds a resolver from caller-supplied providers.
    pub fn with_providers(
        config: ResonareConfig,
        providers: Vec<Arc<dyn Provider>>,
    ) -> Result<Self> {
        let http = Self::http_for(&config)?;
        Ok(Self::assemble(Arc::new(config), http, providers))
    }

    fn http_for(config: &ResonareConfig) -> Result<Http> {
        Http::tuned(
            config.request_timeout(),
            config.max_concurrent_requests,
            config.max_response_bytes,
            config.allow_private_networks,
            &config.request_rates,
            config.client_tuning.as_ref(),
        )
    }

    fn assemble(
        config: Arc<ResonareConfig>,
        http: Http,
        mut providers: Vec<Arc<dyn Provider>>,
    ) -> Self {
        // Link parsing order: YouTube Music before YouTube, Direct last.
        providers.sort_by_key(|p| match p.id() {
            ProviderId::YouTubeMusic => 0,
            ProviderId::Direct => 2,
            _ => 1,
        });
        let cache = config.cache;
        Self {
            inner: Arc::new(Inner {
                search: Bounded::new(cache.search, |key, found| {
                    key.len() + resolution_weight(found)
                }),
                metadata: Bounded::new(cache.metadata, |(_, id), t| id.len() + t.weight()),
                stream: Bounded::with_lifetime(
                    cache.stream,
                    |(_, id), source| id.len() + source.weight(),
                    stream_lifetime,
                ),
                negative: Bounded::new(cache.negative, |key, _| {
                    key.len() + size_of::<Error>() + 64
                }),
                // Which recordings are the same does not change by the minute, and one
                // that no longer plays is forgotten.
                stand_ins: Bounded::new(
                    CacheSettings {
                        ttl_seconds: STAND_IN_SECONDS.max(cache.metadata.ttl_seconds),
                        ..cache.metadata
                    },
                    |(_, id), t| id.len() + t.weight(),
                ),
                seeking: Bounded::with_lifetime(
                    CacheSettings::new(1, 64),
                    |_, _| 1,
                    |_| Some(Duration::ZERO),
                ),
                config,
                http,
                providers,
                health: Mutex::default(),
                offline: Mutex::default(),
                cold: Mutex::default(),
                searched: Lookups::default(),
                described: Lookups::default(),
                streamed: Lookups::default(),
            }),
        }
    }

    /// The configuration in use.
    pub fn config(&self) -> &ResonareConfig {
        &self.inner.config
    }

    /// The HTTP client all providers share.
    pub fn http(&self) -> &Http {
        &self.inner.http
    }

    /// One initialised provider.
    pub fn provider(&self, id: ProviderId) -> Result<&Arc<dyn Provider>> {
        self.inner
            .providers
            .iter()
            .find(|p| p.id() == id)
            .ok_or(Error::Disabled(id))
    }

    fn health_map(&self) -> MutexGuard<'_, HashMap<(ProviderId, Operation), HealthState>> {
        self.inner
            .health
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every initialised provider.
    pub fn status(&self) -> Vec<ProviderStatus> {
        let health = self.health_map();
        let offline = self.offline_map();
        self.inner
            .providers
            .iter()
            .map(|p| ProviderStatus {
                id: p.id(),
                capabilities: p.capabilities(),
                health: health
                    .iter()
                    .filter(|((id, _), _)| *id == p.id())
                    .fold(HealthState::default(), |all, (_, one)| all.merge(one)),
                offline: offline.get(&p.id()).cloned(),
            })
            .collect()
    }

    fn observe<T>(&self, id: ProviderId, operation: Operation, result: &Result<T>) {
        self.observe_item(id, operation, None, result);
    }

    /// [`observe`](Self::observe) for one item: that the same one fails again
    /// says nothing new about its provider.
    fn observe_item<T>(
        &self,
        id: ProviderId,
        operation: Operation,
        item: Option<&str>,
        result: &Result<T>,
    ) {
        let item = item.map(|item| {
            let mut hasher = DefaultHasher::new();
            item.hash(&mut hasher);
            hasher.finish()
        });
        let mut health = self.health_map();
        let state = health.entry((id, operation)).or_default();
        match result {
            Err(error) if error.is_provider_fault() => {
                state.failures += 1;
                state.last_error = Some(error.to_string());
                let known = item.is_some() && state.failed_item == item;
                if known && !matches!(error, Error::RateLimited { .. }) {
                    return;
                }
                state.failed_item = item;
                state.consecutive_failures += 1;
                if state.consecutive_failures >= BREAKER_THRESHOLD && id.is_one_service() {
                    let doublings = (state.consecutive_failures - BREAKER_THRESHOLD).min(4);
                    let pause = match error {
                        Error::RateLimited {
                            retry_after: Some(after),
                            ..
                        } => *after,
                        _ => BREAKER_BASE * (1 << doublings),
                    };
                    state.open_until = Some(Instant::now() + pause.min(BREAKER_MAX));
                }
            }
            _ => {
                state.successes += 1;
                state.failed_item = None;
                state.consecutive_failures = 0;
                state.open_until = None;
            }
        }
    }

    fn offline_map(&self) -> MutexGuard<'_, HashMap<ProviderId, Offline>> {
        self.inner
            .offline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn cold_map(&self) -> MutexGuard<'_, HashMap<ProviderId, Instant>> {
        self.inner
            .cold
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Leaves `id` out of searches and fallbacks until
    /// [`bring_back`](Self::bring_back), for a provider the host knows to be
    /// failing. Unlike a breaker neither time nor traffic ends it. What a caller
    /// asks of this very provider, such as a link to it, is still tried.
    pub fn take_offline(&self, id: ProviderId, reason: impl Into<String>) {
        let reason = reason.into();
        self.offline_map()
            .entry(id)
            .and_modify(|known| known.reason.clone_from(&reason))
            .or_insert_with(|| Offline {
                reason,
                since: Instant::now(),
            });
    }

    /// Ends [`take_offline`](Self::take_offline), and closes the breakers that
    /// opened meanwhile. Returns whether the provider was offline.
    pub fn bring_back(&self, id: ProviderId) -> bool {
        let was_offline = self.offline_map().remove(&id).is_some();
        if was_offline {
            for state in self
                .health_map()
                .iter_mut()
                .filter_map(|((known, _), state)| (*known == id).then_some(state))
            {
                state.consecutive_failures = 0;
                state.open_until = None;
            }
        }
        was_offline
    }

    fn is_offline(&self, id: ProviderId) -> bool {
        self.offline_map().contains_key(&id)
    }

    fn is_available(&self, id: ProviderId, operation: Operation) -> bool {
        if self.is_offline(id) {
            return false;
        }
        self.health_map()
            .get(&(id, operation))
            .is_none_or(HealthState::is_available)
    }

    /// Runs a real capability check and records the outcome.
    pub async fn health_check(&self, id: ProviderId) -> Result<()> {
        let provider = self.provider(id)?;
        let result =
            tokio::time::timeout(self.inner.config.request_timeout() * 2, provider.health())
                .await
                .unwrap_or(Err(Error::Timeout));
        // The check asks for what is known to exist, so its failure confirms
        // a fault, and its success clears every breaker.
        if result.is_ok() {
            for operation in [Operation::Catalog, Operation::Audio, Operation::Video] {
                self.observe(id, operation, &result);
            }
        }
        self.observe(id, Operation::Search, &result);
        result
    }

    /// Finds the provider and entity a link refers to.
    pub async fn identify(&self, url: &str) -> Result<(Arc<dyn Provider>, Link)> {
        let url = self.inner.http.check_url(url.trim())?;
        if let Some(found) = self.parse_link(&url) {
            return Ok(found);
        }
        for provider in &self.inner.providers {
            if let Some(expanded) = provider.expand_url(&url).await? {
                crate::net::validate_url(&expanded, self.inner.config.allow_private_networks)?;
                if let Some(found) = self.parse_link(&expanded) {
                    return Ok(found);
                }
            }
        }
        Err(Error::Unsupported(
            "no enabled provider handles this link".into(),
        ))
    }

    fn parse_link(&self, url: &Url) -> Option<(Arc<dyn Provider>, Link)> {
        self.inner
            .providers
            .iter()
            .find_map(|p| p.parse_url(url).map(|link| (p.clone(), link)))
    }

    /// Resolves a link or a search query. Audio is not resolved here.
    pub async fn resolve(&self, input: &str, options: &ResolveOptions) -> Result<Resolution> {
        let input = input.trim().trim_start_matches('<').trim_end_matches('>');
        if input.is_empty() || input.len() > 2000 {
            return Err(Error::Unsupported("empty or oversized input".into()));
        }
        let key = format!(
            "{}|{}|{}|{}|{:?}|{}",
            options.provider.map_or("auto", ProviderId::key),
            options.language.as_deref().unwrap_or(""),
            options.version.as_deref().unwrap_or(""),
            options.auto_select,
            options.mode,
            input
        );
        if let Some(error) = self.inner.negative.get(&key) {
            return Err(error);
        }
        let is_link = ["http://", "https://"].iter().any(|scheme| {
            input
                .get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
        });
        self.inner.searched.total.add();
        let result = self
            .inner
            .search
            .get_or_try(key.clone(), async {
                self.inner.searched.loaded.add();
                if is_link {
                    self.resolve_link(input).await.map(Arc::new)
                } else {
                    self.resolve_query(input, options).await.map(Arc::new)
                }
            })
            .await;
        match result {
            Ok(resolution) => Ok(resolution.as_ref().clone()),
            Err(error) => {
                if error.is_cacheable_negative() {
                    self.inner.negative.insert(key, error.clone());
                }
                Err(error)
            }
        }
    }

    async fn resolve_link(&self, input: &str) -> Result<Resolution> {
        match self.follow_link(input).await {
            Err(error @ (Error::NotPlayable { .. } | Error::Unsupported(_))) => {
                Err(self.turned_off(input).map_or(error, Error::Disabled))
            }
            other => other,
        }
    }

    /// The provider that would have known this link, if it is one that is not
    /// configured and no other knows it. Any file plays from a direct link, so
    /// this is only asked once that has failed.
    fn turned_off(&self, input: &str) -> Option<ProviderId> {
        let url = Url::parse(input).ok()?;
        let known = |provider: &Arc<dyn Provider>| provider.parse_url(&url).is_some();
        let on = &self.inner.providers;
        let direct = ProviderId::Direct;
        if on
            .iter()
            .any(|provider| provider.id() != direct && known(provider))
        {
            return None;
        }
        let ctx = ProviderContext {
            http: self.inner.http.clone(),
            config: self.inner.config.clone(),
        };
        let off = |id: &ProviderId| on.iter().all(|provider| provider.id() != *id);
        // Direct links come last here: they are what no other provider knows.
        let others = ProviderId::ALL.iter().filter(|&&id| id != direct);
        let mut off = others.chain([&direct]).copied().filter(off);
        off.find(|&id| providers::build(id, &ctx).is_ok_and(|provider| known(&provider)))
    }

    async fn follow_link(&self, input: &str) -> Result<Resolution> {
        let (provider, link) = self.identify(input).await?;
        let id = provider.id();
        if !provider.capabilities().audio {
            self.expect_stand_in();
        }
        match link.kind {
            EntityKind::Track | EntityKind::Video => {
                let track = self.track(id, &link.id).await?;
                Ok(Resolution::Track(Box::new(track)))
            }
            _ => {
                let limit = self.inner.config.max_collection_tracks;
                let result = provider.collection(&link, limit).await;
                self.observe(id, Operation::Catalog, &result);
                let mut collection = result?;
                if collection.tracks.len() > limit {
                    collection.tracks.truncate(limit);
                    collection.truncated = true;
                }
                if collection.tracks.is_empty() {
                    return Err(Error::NotFound(format!("{id}: empty collection")));
                }
                Ok(Resolution::Collection(Box::new(collection)))
            }
        }
    }

    /// Tells those who may have to stand in for a provider without audio that
    /// they will be searched once the link has been read.
    fn expect_stand_in(&self) {
        for &id in &self.inner.config.audio_order {
            let Ok(provider) = self.provider(id) else {
                continue;
            };
            let capabilities = provider.capabilities();
            if !(capabilities.search && capabilities.audio)
                || !self.is_available(id, Operation::Search)
            {
                continue;
            }
            let provider = provider.clone();
            tokio::spawn(async move {
                if let Err(error) = provider.expect_search().await {
                    tracing::debug!(provider = id.key(), %error, "cannot connect ahead of a search");
                }
            });
        }
    }

    /// Metadata of one item, from the cache when possible.
    pub async fn track(&self, id: ProviderId, item: &str) -> Result<TrackInfo> {
        let provider = self.provider(id)?;
        self.inner.described.total.add();
        let track = self
            .inner
            .metadata
            .get_or_try((id, item.to_owned()), async {
                self.inner.described.loaded.add();
                let result = provider.track(item).await;
                self.observe(id, Operation::Catalog, &result);
                result.map(Arc::new)
            })
            .await?;
        Ok(track.as_ref().clone())
    }

    /// Search providers in the order to try them.
    fn search_providers(
        &self,
        options: &ResolveOptions,
        kind: EntityKind,
    ) -> Result<Vec<Arc<dyn Provider>>> {
        let supports = |c: Capabilities| match kind {
            EntityKind::Track | EntityKind::Video => c.search,
            EntityKind::Album => c.search_albums,
            EntityKind::Artist => c.search_artists,
            EntityKind::Playlist => c.search_playlists,
        };
        if let Some(id) = options.provider {
            let provider = self.provider(id)?;
            if !supports(provider.capabilities()) {
                return Err(Error::Unsupported(format!("{id} search")));
            }
            return Ok(vec![provider.clone()]);
        }
        let mut list: Vec<_> = self
            .inner
            .config
            .search_order
            .iter()
            .filter_map(|id| self.provider(*id).ok())
            .filter(|p| supports(p.capabilities()))
            .cloned()
            .collect();
        // One that is offline is only asked when there is no other.
        if list.iter().any(|p| !self.is_offline(p.id())) {
            list.retain(|p| !self.is_offline(p.id()));
        }
        // Healthy providers first, configured order otherwise preserved.
        list.sort_by_key(|p| !self.is_available(p.id(), Operation::Search));
        if list.is_empty() {
            return Err(Error::Unsupported("no search provider enabled".into()));
        }
        Ok(list)
    }

    /// Results of `providers` by their place among them. Those that take much
    /// longer than one that `is_good` are left out unless `everyone` counts.
    /// An answer that is not good before any that is gives cause for `doubt`.
    async fn search_each(
        &self,
        providers: &[Arc<dyn Provider>],
        request: &SearchRequest,
        everyone: bool,
        is_good: impl Fn(&[SearchHit]) -> bool,
        doubt: &Notify,
    ) -> Vec<(usize, Result<Vec<SearchHit>>)> {
        let mut running: FuturesUnordered<_> = providers
            .iter()
            .enumerate()
            .map(|(place, provider)| {
                let (this, provider, request) = (self.clone(), provider.clone(), request.clone());
                async move { (place, this.search_one(&provider, &request).await) }
            })
            .collect();
        let mut results = Vec::with_capacity(providers.len());
        let mut grace: Option<tokio::time::Instant> = None;
        let mut found = false;
        loop {
            let next = running.next();
            let next = match grace {
                None => next.await,
                Some(end) => match tokio::time::timeout_at(end, next).await {
                    Ok(next) => next,
                    Err(_) => {
                        // To its end, so that the breaker learns how it went.
                        tokio::spawn(async move { while running.next().await.is_some() {} });
                        break;
                    }
                },
            };
            let Some((place, result)) = next else { break };
            // One that failed says nothing about what the others know.
            let good = result.as_ref().ok().map(|hits| is_good(hits));
            found |= good == Some(true);
            if good == Some(false) && !found {
                doubt.notify_one();
            }
            if good == Some(true) && !everyone {
                let longest = match providers[place].capabilities().audio {
                    true => PLAYABLE_GRACE,
                    false => SEARCH_GRACE,
                };
                let end = tokio::time::Instant::now() + longest;
                grace = Some(grace.map_or(end, |before| before.min(end)));
            }
            results.push((place, result));
        }
        results.sort_by_key(|(place, _)| *place);
        results
    }

    async fn search_one(
        &self,
        provider: &Arc<dyn Provider>,
        request: &SearchRequest,
    ) -> Result<Vec<SearchHit>> {
        let asked = Instant::now();
        let result =
            tokio::time::timeout(self.inner.config.search_timeout(), provider.search(request))
                .await
                .unwrap_or(Err(Error::Timeout));
        let ms = asked.elapsed().as_millis();
        if ms >= SLOW_SEARCH_MS {
            tracing::info!(provider = provider.id().key(), ms, "slow search");
        }
        // Nothing found is an answer to most queries and a failure of few, so
        // on its own it neither opens nor closes the breaker.
        if !matches!(&result, Ok(hits) if hits.is_empty()) {
            self.observe(provider.id(), Operation::Search, &result);
        }
        if let Err(error) = &result {
            tracing::debug!(provider = provider.id().key(), %error, "search failed");
        }
        result
    }

    /// Raw search results of any entity kind, for discovery.
    pub async fn search(
        &self,
        query: &str,
        kind: EntityKind,
        options: &ResolveOptions,
    ) -> Result<Vec<SearchHit>> {
        let request = SearchRequest {
            query: query.to_owned(),
            kind,
            limit: SEARCH_LIMIT,
            language: options.language.clone(),
        };
        if kind == EntityKind::Track {
            let mut options = options.clone();
            options.auto_select = false;
            let (found, _) = self.ranked_tracks(query, &options, true).await?;
            return Ok(found
                .into_iter()
                .map(|(t, _)| SearchHit::track(t))
                .collect());
        }
        let providers = self.search_providers(options, kind)?;
        let mut hits = Vec::new();
        let mut first_error = None;
        let results = join_all(
            providers
                .iter()
                .take(SEARCH_FAN_OUT)
                .map(|p| self.search_one(p, &request)),
        )
        .await;
        for result in results {
            match result {
                Ok(found) => hits.extend(found),
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        match first_error {
            Some(error) if hits.is_empty() => Err(error),
            _ => Ok(hits),
        }
    }

    /// Scored, deduplicated track candidates for a text query, and whether the
    /// first has a far more popular namesake. For someone who picks `by_hand`,
    /// tracks that are not what the words ask for are better than none.
    async fn ranked_tracks(
        &self,
        text: &str,
        options: &ResolveOptions,
        by_hand: bool,
    ) -> Result<(Vec<(TrackInfo, f64)>, bool)> {
        let query = Query::new(
            text,
            options.version.as_deref(),
            options.language.as_deref(),
        );
        let mut search_text = text.to_owned();
        if let Some(version) = &options.version
            && !text.to_lowercase().contains(version.as_str())
        {
            search_text = format!("{text} {version}");
        }
        let request = SearchRequest {
            query: search_text,
            kind: EntityKind::Track,
            limit: SEARCH_LIMIT,
            language: options.language.clone(),
        };
        let providers = self.search_providers(options, EntityKind::Track)?;

        let is_good = |hits: &[SearchHit]| {
            let tracks = hits.iter().filter_map(|hit| match hit {
                SearchHit::Track(track) => Some(track),
                SearchHit::Collection(_) => None,
            });
            let tracks = tracks.enumerate();
            let mut scores = tracks.filter_map(|(rank, t)| matching::score_query(&query, t, rank));
            scores.any(|score| score >= GOOD_SCORE)
        };
        let mut scored: Vec<(TrackInfo, f64)> = Vec::new();
        let mut others: Vec<(TrackInfo, f64)> = Vec::new();
        let mut first_error = None;
        // Those first in line know nearly every song. When the first to answer
        // does not, the next are asked while the others are still busy, and
        // count only if none of these has it.
        let rounds: Vec<_> = providers.chunks(SEARCH_FAN_OUT).collect();
        let doubts: Vec<_> = rounds.iter().map(|_| Notify::new()).collect();
        let ask = |round: usize| {
            let (batch, doubts, request) = (rounds[round], &doubts, &request);
            let is_good = &is_good;
            Box::pin(maybe_done(async move {
                if let Some(before) = round.checked_sub(1) {
                    doubts[before].notified().await;
                }
                let doubt = &doubts[round];
                self.search_each(batch, request, by_hand, is_good, doubt)
                    .await
            }))
        };
        let mut current = ask(0);
        for (round, doubt) in doubts.iter().enumerate() {
            let mut next = (round + 1 < rounds.len()).then(|| ask(round + 1));
            if let Some(next) = &mut next {
                // This round is waited for also when the next is done first.
                select(&mut current, next).await;
            }
            current.as_mut().await;
            let results = current.as_mut().take_output().unwrap_or_default();
            for (offset, result) in results {
                // Earlier configured providers win near ties.
                let priority = round * SEARCH_FAN_OUT + offset;
                match result {
                    Ok(hits) => {
                        let tracks = hits.into_iter().filter_map(SearchHit::into_track);
                        for (rank, track) in tracks.enumerate() {
                            match matching::score_query(&query, &track, rank) {
                                Some(score) => {
                                    scored.push((track, score - 0.004 * priority as f64))
                                }
                                None if by_hand => others.push((track, -(rank as f64))),
                                None => {}
                            }
                        }
                    }
                    Err(error) => first_error = first_error.or(Some(error)),
                }
            }
            if scored.iter().any(|(_, score)| *score >= GOOD_SCORE) {
                break;
            }
            let Some(next) = next else { break };
            doubt.notify_one();
            current = next;
        }
        if scored.is_empty() {
            scored = others;
        }
        if scored.is_empty() {
            return Err(first_error.unwrap_or_else(|| Error::NotFound("no results".into())));
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        // Before duplicates collapse: the copy that stays may be from a
        // provider that publishes no popularity.
        let namesake = matching::has_popular_namesake((&scored[0].0, scored[0].1), &scored[1..]);
        // Collapse verified duplicates so choices are distinct recordings.
        let mut unique: Vec<(Identity, f64)> = Vec::new();
        for (track, score) in scored {
            let track = Identity::of(track);
            if !unique.iter().any(|(kept, _)| kept.is_same(&track)) {
                unique.push((track, score));
            }
            // The rest could only be dropped.
            if unique.len() == 10 {
                break;
            }
        }
        let unique = unique.into_iter().map(|(t, score)| (t.into_track(), score));
        Ok((unique.collect(), namesake))
    }

    async fn resolve_query(&self, text: &str, options: &ResolveOptions) -> Result<Resolution> {
        let (ranked, namesake) = self.ranked_tracks(text, options, false).await?;
        let ambiguous = namesake
            || (ranked.len() > 1
                && matching::is_ambiguous(
                    (&ranked[0].0, ranked[0].1),
                    (&ranked[1].0, ranked[1].1),
                ));
        // A weak best answer is not selected silently outside best mode.
        let weak = options.mode != MatchMode::Best && ranked[0].1 < 0.55;
        // A copy by an uploader the query does not name may be a cover.
        // Unless it is far more watched than every other answer: views on
        // YouTube follow the original, plays on other platforms follow fans.
        let dominant = matching::is_dominant_upload(&ranked);
        let unattested = options.mode != MatchMode::Best
            && !dominant
            && matching::is_unattested_upload(text, &ranked[0].0);
        if !options.auto_select
            || weak
            || unattested
            || (ambiguous && options.mode != MatchMode::Best)
        {
            return Ok(Resolution::Choices(
                ranked.into_iter().map(|(t, _)| t).collect(),
            ));
        }
        let (track, _) = ranked.into_iter().next().ok_or(Error::NoVerifiedMatch)?;
        self.inner
            .metadata
            .insert((track.provider, track.id.clone()), Arc::new(track.clone()));
        Ok(Resolution::Track(Box::new(track)))
    }

    async fn audio_from(&self, track: &TrackInfo) -> Result<MediaSource> {
        let id = track.provider;
        let provider = self.provider(id)?;
        if !provider.capabilities().audio {
            return Err(Error::Unsupported(format!("{id} does not provide audio")));
        }
        let key = (id, track.id.clone());
        self.inner.streamed.total.add();
        let margin = Duration::from_secs(self.inner.config.cache.stream_expiry_margin_seconds);
        if let Some(cached) = self.inner.stream.get(&key) {
            if !cached.expires_within(margin) {
                return Ok(cached.as_ref().clone());
            }
            self.inner.stream.invalidate(&key);
        }
        let source = self
            .inner
            .stream
            .get_or_try(key, async {
                self.inner.streamed.loaded.add();
                let result = provider.resolve_audio(track).await;
                self.observe_item(id, Operation::Audio, Some(&track.id), &result);
                let source = result?;
                if source.preview {
                    return Err(Error::denied(id, "only a preview is available"));
                }
                self.inner.http.check_url(&source.url)?;
                Ok(Arc::new(source))
            })
            .await?;
        Ok(source.as_ref().clone())
    }

    /// Drops a stream that failed during playback.
    pub fn invalidate_audio(&self, track: &TrackInfo) {
        self.inner
            .stream
            .invalidate(&(track.provider, track.id.clone()));
    }

    /// Resolves a stream for `track`, falling back to a verified equivalent
    /// recording unless `mode` is strict. `exclude` skips providers whose
    /// delivery already failed for this item.
    pub async fn resolve_audio(
        &self,
        track: &TrackInfo,
        mode: MatchMode,
        exclude: &[ProviderId],
    ) -> Result<AudioResolution> {
        // A metadata-only provider never delivered, so excluding it means nothing.
        let delivers = self
            .provider(track.provider)
            .is_ok_and(|p| p.capabilities().audio);
        // Who sends a part of a song wants to hear the song.
        if delivers && track.excerpt && mode != MatchMode::Strict {
            let part = Error::Unsupported("only a part of the song".into());
            // The closest one is worse here than the sound of the video.
            let found = self.stand_in(track, MatchMode::Exact, exclude, part);
            match tokio::time::timeout(WHOLE_SONG_DEADLINE, found).await {
                Ok(Ok(found)) => return Ok(found),
                Ok(Err(error)) => tracing::debug!(%error, "only the part is played"),
                Err(_) => tracing::debug!("only the part is played: the song took too long"),
            }
        }
        let original = if delivers && exclude.contains(&track.provider) {
            Error::unavailable(track.provider, "delivery previously failed")
        } else {
            match self.audio_from(track).await {
                Ok(source) => {
                    return Ok(AudioResolution {
                        source,
                        track: track.clone(),
                        substituted: false,
                    });
                }
                Err(error) => error,
            }
        };
        if mode == MatchMode::Strict || track.live {
            return Err(original);
        }

        let found = self.stand_in(track, mode, exclude, original);
        if !exclude.is_empty() {
            return found.await;
        }
        let key = ((track.provider, track.id.clone()), mode);
        self.inner.seeking.get_or_try(key, found).await
    }

    /// The picture of `track`: the best of at most `max_height` lines, or the
    /// smallest there is. Of an upright video the shorter side counts, as in
    /// "1080p". Among equals one with sound comes first, then H.264.
    ///
    /// It is looked up each time, and only where the track is from: other
    /// providers are not searched. [`VideoSource::sound`] says whether
    /// [`resolve_audio`](Self::resolve_audio) is needed as well.
    pub async fn resolve_video(
        &self,
        track: &TrackInfo,
        max_height: Option<u32>,
    ) -> Result<VideoSource> {
        let id = track.provider;
        let provider = self.provider(id)?;
        if !provider.capabilities().video {
            return Err(Error::Unsupported(format!("{id} does not provide video")));
        }
        let result = provider.resolve_video(track, max_height).await;
        self.observe_item(id, Operation::Video, Some(&track.id), &result);
        let source = result?;
        self.inner.http.check_url(&source.url)?;
        Ok(source)
    }

    /// Another recording of `track`, which does not play itself because of
    /// `original`.
    async fn stand_in(
        &self,
        track: &TrackInfo,
        mode: MatchMode,
        exclude: &[ProviderId],
        original: Error,
    ) -> Result<AudioResolution> {
        let key = (track.provider, track.id.clone());
        if let Some(known) = self.inner.stand_ins.get(&key)
            && !exclude.contains(&known.provider)
            && self.is_available(known.provider, Operation::Audio)
        {
            match self.audio_from(&known).await {
                Ok(source) => {
                    return Ok(AudioResolution {
                        source,
                        track: known.as_ref().clone(),
                        substituted: true,
                    });
                }
                Err(error) => {
                    tracing::debug!(provider = known.provider.key(), %error, "known stand-in failed");
                    self.inner.stand_ins.invalidate(&key);
                }
            }
        }

        // Without an answer from everyone there may be one that has it.
        let mut fault = None;
        let mut eligible: Vec<(ProviderId, &Arc<dyn Provider>)> = self
            .inner
            .config
            .audio_order
            .iter()
            .copied()
            .filter(|&id| id != track.provider && !exclude.contains(&id))
            .filter_map(|id| self.provider(id).ok().map(|p| (id, p)))
            .filter(|(_, p)| {
                let capabilities = p.capabilities();
                capabilities.search && capabilities.audio
            })
            .filter(|&(id, _)| {
                let available = self.is_available(id, Operation::Search)
                    && self.is_available(id, Operation::Audio);
                if !available {
                    fault = Some(Error::unavailable(id, "out of service for now"));
                }
                available
            })
            .collect();

        // The performer named first may be one that nobody else names.
        let mut similar: Vec<(TrackInfo, f64)> = Vec::new();
        let deadline = tokio::time::sleep(FALLBACK_DEADLINE);
        tokio::pin!(deadline);
        for (round, text) in wordings(track).enumerate() {
            let request = SearchRequest {
                query: text,
                kind: EntityKind::Track,
                limit: FALLBACK_LIMIT,
                language: track.language.clone(),
            };
            // Every eligible provider searches, checks and validates at once.
            // The first verified recording that plays wins and the rest are
            // dropped: their requests close and their permits return, and a
            // cancelled call never counts against a provider. An uncertain match
            // (best mode only) waits for the others, so it never beats a verified
            // one, and among uncertain ones the configured order decides.
            // What a provider guesses runs beside its search, once.
            let guesses: &[bool] = if round == 0 { &[true, false] } else { &[false] };
            let mut lanes: FuturesUnordered<_> = eligible
                .iter()
                .enumerate()
                .flat_map(|(rank, &lane)| guesses.iter().map(move |&guess| (rank, lane, guess)))
                .map(|(rank, (id, provider), guess)| {
                    let request = &request;
                    async move {
                        let lane = if guess {
                            self.guessed_lane(provider, track).await
                        } else {
                            self.fallback_lane(id, provider, track, mode, request).await
                        };
                        (rank, lane)
                    }
                })
                .collect();
            let mut uncertain: Option<(usize, AudioResolution)> = None;
            let mut answered = Vec::new();
            let mut late = false;
            loop {
                tokio::select! {
                    lane = lanes.next() => match lane {
                        Some((_, Lane::Plays(found, Verdict::Same))) => {
                            let known = Arc::new(found.track.clone());
                            self.inner.stand_ins.insert(key, known);
                            return Ok(*found);
                        }
                        Some((rank, Lane::Plays(found, _))) => {
                            if uncertain.as_ref().is_none_or(|(held, _)| rank < *held) {
                                uncertain = Some((rank, *found));
                            }
                        }
                        Some((_, Lane::Missed)) => {}
                        Some((rank, Lane::Silent { similar: found, fault: why })) => {
                            similar.extend(found);
                            if why.is_none() {
                                answered.push(eligible[rank]);
                            }
                            fault = why.or(fault);
                        }
                        None => break,
                    },
                    () = &mut deadline => {
                        tracing::debug!(provider = track.provider.key(), "fallback deadline reached");
                        fault = Some(Error::Timeout);
                        late = true;
                        break;
                    }
                }
            }
            if let Some((_, found)) = uncertain {
                return Ok(found);
            }
            if late {
                break;
            }
            drop(lanes);
            // One in trouble is not asked again at once.
            answered.sort_by_key(|(id, _)| eligible.iter().position(|(other, _)| other == id));
            eligible = answered;
        }
        // Keep the informative cause when the original could have played.
        Err(match original {
            Error::Unsupported(_) if similar.is_empty() => fault.unwrap_or(Error::NoVerifiedMatch),
            Error::Unsupported(_) => Error::OnlySimilar {
                candidates: closest(track, similar),
                complete: fault.is_none(),
            },
            other => other,
        })
    }

    /// Plays what a provider guesses if it is verified like what a search finds.
    async fn guessed_lane(&self, provider: &Arc<dyn Provider>, track: &TrackInfo) -> Lane {
        let guesses = match provider.guess(track).await {
            Ok(guesses) => guesses,
            Err(error) => {
                tracing::debug!(provider = provider.id().key(), %error, "guess failed");
                return Lane::Missed;
            }
        };
        let wanted = Identity::new(track);
        let is_same =
            |guess: &TrackInfo| wanted.assess(&Identity::new(guess)).verdict == Verdict::Same;
        let Some(guess) = guesses.into_iter().find(is_same) else {
            return Lane::Missed;
        };
        match self.audio_from(&guess).await {
            Ok(source) => {
                let found = AudioResolution {
                    source,
                    track: guess,
                    substituted: true,
                };
                Lane::Plays(Box::new(found), Verdict::Same)
            }
            Err(error) => {
                tracing::debug!(provider = provider.id().key(), %error, "guess does not play");
                Lane::Missed
            }
        }
    }

    /// One provider's part of a fallback: the first of its candidates that
    /// plays, in order of confidence. Only the best mode plays one that is not
    /// verified; the others name it.
    async fn fallback_lane(
        &self,
        id: ProviderId,
        provider: &Arc<dyn Provider>,
        track: &TrackInfo,
        mode: MatchMode,
        request: &SearchRequest,
    ) -> Lane {
        let hits = match self.search_one(provider, request).await {
            Ok(hits) => hits,
            Err(error) => {
                return Lane::Silent {
                    similar: Vec::new(),
                    fault: Some(error).filter(Error::is_provider_fault),
                };
            }
        };
        let mut fault = None;
        let wanted = Identity::new(track);
        let (mut candidates, similar): (Vec<_>, Vec<_>) = hits
            .into_iter()
            .filter_map(SearchHit::into_track)
            .map(|c| {
                let candidate = Identity::of(c);
                let assessment = wanted.assess(&candidate);
                (candidate.into_track(), assessment)
            })
            .filter(|(_, a)| a.verdict != Verdict::Different)
            .partition(|(_, a)| a.verdict == Verdict::Same || mode == MatchMode::Best);
        let astray = |found: &TrackInfo| {
            let lengths = track.duration.zip(found.duration);
            lengths.map(|(wanted, found)| wanted.abs_diff(found))
        };
        candidates.sort_by(|a, b| {
            let rank = |v: Verdict| u8::from(v != Verdict::Same);
            rank(a.1.verdict)
                .cmp(&rank(b.1.verdict))
                .then(b.0.official.cmp(&a.0.official))
                .then(b.1.score.total_cmp(&a.1.score))
                .then(astray(&a.0).cmp(&astray(&b.0)))
        });
        for (candidate, assessment) in candidates.into_iter().take(FALLBACK_CANDIDATES) {
            match self.audio_from(&candidate).await {
                Ok(source) => {
                    let found = AudioResolution {
                        source,
                        track: candidate,
                        substituted: true,
                    };
                    return Lane::Plays(Box::new(found), assessment.verdict);
                }
                Err(error) => {
                    tracing::debug!(provider = id.key(), %error, "fallback candidate failed");
                    fault = Some(error).filter(Error::is_provider_fault).or(fault);
                }
            }
        }
        Lane::Silent {
            similar: similar.into_iter().map(|(t, a)| (t, a.score)).collect(),
            fault,
        }
    }

    /// What a provider plays after `seed`: its own, or another that has the
    /// song if its own knows no related ones.
    pub async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
        let provider = self.provider(seed.provider)?;
        if provider.capabilities().related {
            return self.related_to(provider, seed, limit).await;
        }
        let known = self.elsewhere(seed).await?;
        let provider = self.provider(known.provider)?;
        self.related_to(provider, &known, limit).await
    }

    async fn related_to(
        &self,
        provider: &Arc<dyn Provider>,
        seed: &TrackInfo,
        limit: usize,
    ) -> Result<Vec<TrackInfo>> {
        let result = provider.related(seed, limit).await;
        self.observe(seed.provider, Operation::Catalog, &result);
        result
    }

    /// `seed` at a provider that knows what is related to it. An uncertain
    /// match will do: it plays nothing itself, and leads to much the same.
    async fn elsewhere(&self, seed: &TrackInfo) -> Result<Arc<TrackInfo>> {
        let knows = |id| {
            self.is_available(id, Operation::Catalog)
                && self.provider(id).is_ok_and(|p| p.capabilities().related)
        };
        let key = (seed.provider, seed.id.clone());
        if let Some(known) = self.inner.stand_ins.get(&key)
            && knows(known.provider)
        {
            return Ok(known);
        }
        let wanted = Identity::new(seed);
        let mut fault = None;
        // Nobody waits for this yet, so one provider at a time is asked.
        for query in wordings(seed) {
            let request = SearchRequest {
                query,
                kind: EntityKind::Track,
                limit: FALLBACK_LIMIT,
                language: seed.language.clone(),
            };
            let mut close = None;
            for &id in &self.inner.config.audio_order {
                let Ok(provider) = self.provider(id) else {
                    continue;
                };
                if !provider.capabilities().search
                    || !knows(id)
                    || !self.is_available(id, Operation::Search)
                {
                    continue;
                }
                let hits = match self.search_one(provider, &request).await {
                    Ok(hits) => hits,
                    Err(error) => {
                        tracing::debug!(provider = id.key(), %error, "cannot look for a seed");
                        fault = Some(error);
                        continue;
                    }
                };
                for track in hits.into_iter().filter_map(SearchHit::into_track) {
                    let candidate = Identity::of(track);
                    match wanted.assess(&candidate).verdict {
                        Verdict::Same => return Ok(Arc::new(candidate.into_track())),
                        Verdict::Uncertain if close.is_none() => {
                            close = Some(candidate.into_track());
                        }
                        Verdict::Uncertain | Verdict::Different => {}
                    }
                }
            }
            if let Some(close) = close {
                return Ok(Arc::new(close));
            }
        }
        Err(fault.unwrap_or(Error::NoVerifiedMatch))
    }

    /// Requests sent and cache work done since the resolver was built.
    pub fn metrics(&self) -> Metrics {
        let inner = &self.inner;
        Metrics {
            providers: ProviderId::EVERY
                .into_iter()
                .map(|id| (id, inner.http.request_counts(id)))
                .filter(|(_, counts)| counts.requests > 0)
                .collect(),
            search: inner.searched.snapshot(),
            metadata: inner.described.snapshot(),
            stream: inner.streamed.snapshot(),
        }
    }

    /// Counts the cached entries.
    pub fn cache_stats(&self) -> CacheStats {
        CacheStats {
            search: self.inner.search.len(),
            metadata: self.inner.metadata.len(),
            stream: self.inner.stream.len(),
            negative: self.inner.negative.len(),
        }
    }

    /// Has every provider that is not offline fetch what each of its lookups
    /// needs and open its connections, so that nobody waits for that. What
    /// cannot be fetched now is fetched by the lookup that needs it.
    ///
    /// Called every [`WARM_UP_EVERY`](crate::net::WARM_UP_EVERY), it also
    /// replaces what is about to expire and keeps the connections open. That
    /// takes one small request to each server.
    pub async fn warm_up(&self) {
        let now = Instant::now();
        let cold = |id| self.cold_map().get(&id).is_some_and(|at| now < *at);
        let ready = self.inner.providers.iter().filter(|provider| {
            let id = provider.id();
            !self.is_offline(id) && !cold(id)
        });
        join_all(ready.map(|provider| async move {
            if let Err(error) = provider.warm_up().await {
                tracing::debug!(provider = %provider.id(), %error, "cannot warm up");
                let again = Instant::now() + WARM_UP_AGAIN;
                self.cold_map().insert(provider.id(), again);
            }
        }))
        .await;
    }

    /// Drops everything cached that has expired. An expired entry is never
    /// used, but otherwise stays in memory until it is asked for or its room is
    /// needed, so a host that has gone quiet calls this now and then.
    pub fn trim(&self) {
        let inner = &self.inner;
        inner.search.sweep();
        inner.metadata.sweep();
        inner.stream.sweep();
        inner.negative.sweep();
        inner.stand_ins.sweep();
        for provider in &inner.providers {
            provider.trim();
        }
    }

    /// Forgets everything cached.
    pub fn clear_caches(&self) {
        self.inner.search.clear();
        self.inner.metadata.clear();
        self.inner.stream.clear();
        self.inner.negative.clear();
        self.inner.stand_ins.clear();
    }
}

#[cfg(test)]
mod tests;
