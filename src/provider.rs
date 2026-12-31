//! The unified capability interface implemented by every provider.

use async_trait::async_trait;
use url::Url;

use crate::error::{Error, Result};
use crate::types::{Collection, EntityKind, MediaSource, ProviderId, TrackInfo, VideoSource};

/// What a provider can do. Everything is off by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Capabilities {
    /// Finds tracks by text.
    pub search: bool,
    /// Entity kinds accepted by `search` besides tracks.
    pub search_albums: bool,
    /// See `search_albums`.
    pub search_artists: bool,
    /// See `search_albums`.
    pub search_playlists: bool,
    /// Lists the tracks of albums, artists or playlists.
    pub collections: bool,
    /// `resolve_audio` can return a full-length stream.
    pub audio: bool,
    /// `resolve_video` can return a picture.
    pub video: bool,
    /// A provider-native continuation (radio/related) exists.
    pub related: bool,
    /// Some or all features need credentials.
    pub requires_auth: bool,
}

/// What a link points at on a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Link {
    /// The kind of item.
    pub kind: EntityKind,
    /// Identifier at the provider.
    pub id: String,
}

impl Link {
    /// A link to an item of `kind`.
    pub fn new(kind: EntityKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            id: id.into(),
        }
    }
}

/// A text search on one provider.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SearchRequest {
    /// The words to look for.
    pub query: String,
    /// The kind of item wanted.
    pub kind: EntityKind,
    /// Most results to return.
    pub limit: usize,
    /// Preferred vocal language hint (BCP-47-like), if any.
    pub language: Option<String>,
}

impl SearchRequest {
    /// A search for tracks in any language.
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
#[non_exhaustive]
pub struct CollectionSummary {
    /// Where it was found.
    pub provider: ProviderId,
    /// Album, artist or playlist.
    pub kind: EntityKind,
    /// Identifier at the provider.
    pub id: String,
    /// Public page.
    pub url: String,
    /// Name of it.
    pub title: String,
    /// Artist or curator, when stated.
    pub author: Option<String>,
    /// Number of tracks, when stated.
    pub track_count: Option<usize>,
}

impl CollectionSummary {
    /// A hit of which the author and the number of tracks are not known.
    pub fn new(
        provider: ProviderId,
        kind: EntityKind,
        id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            kind,
            id: id.into(),
            url: url.into(),
            title: title.into(),
            author: None,
            track_count: None,
        }
    }
}

/// One search result.
#[derive(Debug, Clone)]
pub enum SearchHit {
    /// A track.
    Track(Box<TrackInfo>),
    /// An album, artist or playlist.
    Collection(CollectionSummary),
}

impl SearchHit {
    /// Wraps a track.
    pub fn track(track: TrackInfo) -> Self {
        Self::Track(Box::new(track))
    }

    /// The track, unless this is a collection.
    pub fn into_track(self) -> Option<TrackInfo> {
        match self {
            Self::Track(track) => Some(*track),
            Self::Collection(_) => None,
        }
    }
}

/// One music service. Implement it to add your own and pass it to
/// [`Resonare::with_providers`](crate::Resonare::with_providers).
#[async_trait]
pub trait Provider: Send + Sync {
    /// Which provider this is.
    fn id(&self) -> ProviderId;

    /// What it can do. Methods of a missing capability are not called.
    fn capabilities(&self) -> Capabilities;

    /// Recognises a public link of this provider. Must not perform I/O.
    fn parse_url(&self, url: &Url) -> Option<Link>;

    /// Follows a provider short link (e.g. `spotify.link`) to its canonical URL.
    /// Return `None` when `url` is not a short link of this provider.
    async fn expand_url(&self, _url: &Url) -> Result<Option<Url>> {
        Ok(None)
    }

    /// Finds items by text, best first.
    async fn search(&self, _request: &SearchRequest) -> Result<Vec<SearchHit>> {
        Err(Error::Unsupported(format!("{} search", self.id())))
    }

    /// Tracks that are likely to be `wanted`, which this provider does not have
    /// itself, complete with their length. For a provider that can tell some
    /// sooner than a search does; finding none means nothing. A search runs at
    /// the same time.
    async fn guess(&self, _wanted: &TrackInfo) -> Result<Vec<TrackInfo>> {
        Ok(Vec::new())
    }

    /// Metadata of one track.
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

    /// Resolves the picture of a track previously returned by this provider:
    /// the best of at most `max_height` lines, or else the smallest.
    async fn resolve_video(
        &self,
        _track: &TrackInfo,
        _max_height: Option<u32>,
    ) -> Result<VideoSource> {
        Err(Error::Unsupported(format!(
            "{} does not provide video",
            self.id()
        )))
    }

    /// Provider-native continuation of `seed`, best first.
    async fn related(&self, _seed: &TrackInfo, _limit: usize) -> Result<Vec<TrackInfo>> {
        Err(Error::Unsupported(format!("{} related", self.id())))
    }

    /// Performs a real, minimal capability check against the service.
    async fn health(&self) -> Result<()>;

    /// Fetches what every lookup needs and is kept between them, such as an
    /// anonymous identity. See [`Resonare::warm_up`](crate::Resonare::warm_up).
    async fn warm_up(&self) -> Result<()> {
        Ok(())
    }

    /// Called when a search is about to follow, so that it finds an open
    /// connection. Nothing waits for it.
    async fn expect_search(&self) -> Result<()> {
        Ok(())
    }

    /// Drops what this provider keeps and can no longer use, such as expired
    /// tokens. See [`Resonare::trim`](crate::Resonare::trim).
    fn trim(&self) {}
}
