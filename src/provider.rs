//! The unified capability interface implemented by every provider.

use async_trait::async_trait;
use url::Url;

use crate::error::{Error, Result};
use crate::types::{Collection, EntityKind, MediaSource, ProviderId, TrackInfo};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub search: bool,
    /// Entity kinds accepted by `search` besides tracks.
    pub search_albums: bool,
    pub search_artists: bool,
    pub search_playlists: bool,
    pub collections: bool,
    /// `resolve_audio` can return a full-length stream.
    pub audio: bool,
    /// A provider-native continuation (radio/related) exists.
    pub related: bool,
    /// Some or all features need credentials.
    pub requires_auth: bool,
}

/// What a link points at on a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub kind: EntityKind,
    pub id: String,
}

impl Link {
    pub fn new(kind: EntityKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub kind: EntityKind,
    pub limit: usize,
    /// Preferred vocal language hint (BCP-47-like), if any.
    pub language: Option<String>,
}

impl SearchRequest {
    pub fn tracks(query: impl Into<String>, limit: usize) -> Self {
        Self {
            query: query.into(),
            kind: EntityKind::Track,
            limit,
            language: None,
        }
    }
}

/// A non-track search hit (album, artist or playlist).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionSummary {
    pub provider: ProviderId,
    pub kind: EntityKind,
    pub id: String,
    pub url: String,
    pub title: String,
    pub author: Option<String>,
    pub track_count: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum SearchHit {
    Track(Box<TrackInfo>),
    Collection(CollectionSummary),
}

impl SearchHit {
    pub fn track(track: TrackInfo) -> Self {
        Self::Track(Box::new(track))
    }

    pub fn into_track(self) -> Option<TrackInfo> {
        match self {
            Self::Track(track) => Some(*track),
            Self::Collection(_) => None,
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> ProviderId;

    fn capabilities(&self) -> Capabilities;

    /// Recognises a public link of this provider. Must not perform I/O.
    fn parse_url(&self, url: &Url) -> Option<Link>;

    /// Follows a provider short link (e.g. `spotify.link`) to its canonical URL.
    /// Return `None` when `url` is not a short link of this provider.
    async fn expand_url(&self, _url: &Url) -> Result<Option<Url>> {
        Ok(None)
    }

    async fn search(&self, _request: &SearchRequest) -> Result<Vec<SearchHit>> {
        Err(Error::Unsupported(format!("{} search", self.id())))
    }

    async fn track(&self, id: &str) -> Result<TrackInfo>;

    /// Album, artist top tracks or playlist, truncated at `limit`.
    async fn collection(&self, _link: &Link, _limit: usize) -> Result<Collection> {
        Err(Error::Unsupported(format!("{} collections", self.id())))
    }

    /// Resolves a stream for a track previously returned by this provider.
    async fn resolve_audio(&self, _track: &TrackInfo) -> Result<MediaSource> {
        Err(Error::Unsupported(format!(
            "{} does not provide audio",
            self.id()
        )))
    }

    /// Provider-native continuation of `seed`, best first.
    async fn related(&self, _seed: &TrackInfo, _limit: usize) -> Result<Vec<TrackInfo>> {
        Err(Error::Unsupported(format!("{} related", self.id())))
    }

    /// Performs a real, minimal capability check against the service.
    async fn health(&self) -> Result<()>;
}
