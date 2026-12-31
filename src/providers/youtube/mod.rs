//! YouTube and YouTube Music through the InnerTube API.

mod catalog;
mod client;
mod parse;
mod player;
mod session;
mod slice;
mod solver;
mod stream;
mod urls;

#[cfg(all(test, feature = "live-tests"))]
mod live_tests;

use std::sync::Arc;

use async_trait::async_trait;
use url::Url;

use self::session::Shared;
use crate::error::{Error, Result};
use crate::provider::{Capabilities, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Collection, MediaSource, ProviderId, TrackInfo, VideoSource};

/// A long-lived public video used to prove that audio is delivered.
const HEALTH_VIDEO: &str = "jNQXAC9IVRw";
const HEALTH_QUERY: &str = "never gonna give you up";

/// Refuses what no stream can be found for.
fn check(provider: ProviderId, track: &TrackInfo) -> Result<()> {
    if !matches!(
        track.provider,
        ProviderId::YouTube | ProviderId::YouTubeMusic
    ) {
        return Err(Error::Unsupported(format!(
            "{provider} cannot play {} items",
            track.provider
        )));
    }
    if !urls::is_video_id(&track.id) {
        return Err(Error::NotFound(format!("{provider}: invalid video id")));
    }
    Ok(())
}

async fn within_budget<T>(found: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(stream::RESOLVE_BUDGET, found)
        .await
        .map_err(|_| Error::Timeout)?
}

/// Search answers and a known item delivers audio bytes.
async fn health(shared: &Shared, provider: ProviderId) -> Result<()> {
    let hits = catalog::search(shared, provider, &SearchRequest::tracks(HEALTH_QUERY, 1)).await?;
    if hits.is_empty() {
        return Err(Error::unavailable(provider, "search returned nothing"));
    }
    within_budget(stream::resolve(shared, provider, HEALTH_VIDEO))
        .await
        .map(drop)
}

macro_rules! youtube_provider {
    ($(#[$doc:meta])* $name:ident, $id:expr, albums: $albums:expr, parse: $parse:expr) => {
        $(#[$doc])*
        pub struct $name {
            shared: Arc<Shared>,
        }

        impl $name {
            /// Performs no I/O.
            pub fn new(ctx: &ProviderContext) -> Self {
                Self {
                    shared: Shared::for_context(ctx),
                }
            }
        }

        #[async_trait]
        impl Provider for $name {
            async fn warm_up(&self) -> Result<()> {
                // The visitor first: with one, streams can already be found.
                self.shared.visitor($id).await;
                let (visitor, connections) = tokio::join!(
                    stream::prepare(&self.shared, $id, HEALTH_VIDEO),
                    catalog::keep_open(&self.shared, $id),
                );
                visitor.and(connections)
            }

            async fn expect_search(&self) -> Result<()> {
                catalog::expect_search(&self.shared, $id).await
            }

            fn trim(&self) {
                self.shared.trim();
            }

            fn id(&self) -> ProviderId {
                $id
            }

            fn capabilities(&self) -> Capabilities {
                Capabilities {
                    search: true,
                    search_albums: $albums,
                    search_artists: false,
                    search_playlists: true,
                    collections: true,
                    audio: true,
                    video: true,
                    related: true,
                    requires_auth: false,
                }
            }

            fn parse_url(&self, url: &Url) -> Option<Link> {
                let parse: fn(&Url) -> Option<Link> = $parse;
                parse(url)
            }

            async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
                catalog::search(&self.shared, $id, request).await
            }

            async fn guess(&self, wanted: &TrackInfo) -> Result<Vec<TrackInfo>> {
                catalog::guess(&self.shared, $id, wanted).await
            }

            async fn track(&self, id: &str) -> Result<TrackInfo> {
                catalog::track(&self.shared, $id, id).await
            }

            async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
                catalog::collection(&self.shared, $id, link, limit).await
            }

            async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
                check($id, track)?;
                within_budget(stream::resolve(&self.shared, $id, &track.id)).await
            }

            async fn resolve_video(
                &self,
                track: &TrackInfo,
                max_height: Option<u32>,
            ) -> Result<VideoSource> {
                check($id, track)?;
                let found = stream::resolve_video(&self.shared, $id, &track.id, max_height);
                within_budget(found).await
            }

            async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
                catalog::related(&self.shared, $id, seed, limit).await
            }

            async fn health(&self) -> Result<()> {
                health(&self.shared, $id).await
            }
        }
    };
}

youtube_provider!(
    /// The video site. Also accepts music links when YouTube Music is disabled.
    YouTube,
    ProviderId::YouTube,
    albums: false,
    parse: urls::parse
);

youtube_provider!(
    /// The music catalogue. Claims `music.youtube.com` links only.
    YouTubeMusic,
    ProviderId::YouTubeMusic,
    albums: true,
    parse: |url| urls::is_music_url(url).then(|| urls::parse(url)).flatten()
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResonareConfig;
    use crate::net::Http;
    use crate::types::EntityKind;

    fn context() -> ProviderContext {
        ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        }
    }

    #[test]
    fn only_music_links_belong_to_youtube_music() {
        let ctx = context();
        let video = YouTube::new(&ctx);
        let music = YouTubeMusic::new(&ctx);
        let plain = Url::parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        let from_music = Url::parse("https://music.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        assert!(music.parse_url(&plain).is_none());
        assert!(video.parse_url(&plain).is_some());
        assert_eq!(
            music.parse_url(&from_music),
            Some(Link::new(EntityKind::Track, "dQw4w9WgXcQ"))
        );
        assert!(video.parse_url(&from_music).is_some());
        assert!(music.capabilities().search_albums && !video.capabilities().search_albums);
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_without_requests() {
        let video = YouTube::new(&context());
        assert!(matches!(
            video.track("../etc").await,
            Err(Error::NotFound(_))
        ));
        let foreign = TrackInfo::new(ProviderId::Deezer, "1", "https://x.example", "t");
        assert!(matches!(
            video.resolve_audio(&foreign).await,
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            video.related(&foreign, 5).await,
            Err(Error::Unsupported(_))
        ));
        let albums = SearchRequest {
            kind: EntityKind::Album,
            ..SearchRequest::tracks("x", 1)
        };
        assert!(matches!(
            video.search(&albums).await,
            Err(Error::Unsupported(_))
        ));
    }
}
