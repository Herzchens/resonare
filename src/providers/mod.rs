//! Provider construction. Each provider lives behind its feature flag.

use std::sync::Arc;

use crate::config::ResonareConfig;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::Provider;
use crate::types::ProviderId;

#[cfg(feature = "apple")]
pub mod apple;
#[cfg(feature = "archive")]
pub mod archive;
#[cfg(feature = "audius")]
pub mod audius;
#[cfg(feature = "bilibili")]
pub mod bilibili;
#[cfg(feature = "deezer")]
pub mod deezer;
#[cfg(feature = "direct")]
pub mod direct;
#[cfg(feature = "gdrive")]
pub mod gdrive;
#[cfg(feature = "jamendo")]
pub mod jamendo;
#[cfg(feature = "netease")]
pub mod netease;
#[cfg(feature = "niconico")]
pub mod niconico;
#[cfg(feature = "qqmusic")]
pub mod qqmusic;
#[cfg(feature = "soundcloud")]
pub mod soundcloud;
#[cfg(feature = "spotify")]
pub mod spotify;
#[cfg(feature = "youtube")]
pub mod youtube;

/// Dependencies shared by providers.
#[derive(Debug, Clone)]
pub struct ProviderContext {
    pub http: Http,
    pub config: Arc<ResonareConfig>,
}

/// Builds one provider. Construction performs no I/O.
pub fn build(id: ProviderId, ctx: &ProviderContext) -> Result<Arc<dyn Provider>> {
    use ProviderId as P;
    let _ = ctx;
    Ok(match id {
        #[cfg(feature = "youtube")]
        P::YouTube => Arc::new(youtube::YouTube::new(ctx)),
        #[cfg(feature = "youtube")]
        P::YouTubeMusic => Arc::new(youtube::YouTubeMusic::new(ctx)),
        #[cfg(feature = "spotify")]
        P::Spotify => Arc::new(spotify::Spotify::new(ctx)),
        #[cfg(feature = "soundcloud")]
        P::SoundCloud => Arc::new(soundcloud::SoundCloud::new(ctx)),
        #[cfg(feature = "apple")]
        P::AppleMusic => Arc::new(apple::AppleMusic::new(ctx)),
        #[cfg(feature = "deezer")]
        P::Deezer => Arc::new(deezer::Deezer::new(ctx)),
        #[cfg(feature = "netease")]
        P::NetEase => Arc::new(netease::NetEase::new(ctx)),
        #[cfg(feature = "qqmusic")]
        P::QqMusic => Arc::new(qqmusic::QqMusic::new(ctx)),
        #[cfg(feature = "bilibili")]
        P::Bilibili => Arc::new(bilibili::Bilibili::new(ctx)),
        #[cfg(feature = "niconico")]
        P::NicoNico => Arc::new(niconico::NicoNico::new(ctx)),
        #[cfg(feature = "audius")]
        P::Audius => Arc::new(audius::Audius::new(ctx)),
        #[cfg(feature = "jamendo")]
        P::Jamendo => Arc::new(jamendo::Jamendo::new(ctx)),
        #[cfg(feature = "archive")]
        P::InternetArchive => Arc::new(archive::InternetArchive::new(ctx)),
        #[cfg(feature = "gdrive")]
        P::GoogleDrive => Arc::new(gdrive::GoogleDrive::new(ctx)),
        #[cfg(feature = "direct")]
        P::Direct => Arc::new(direct::Direct::new(ctx)),
        // Reached only for providers whose feature is compiled out.
        #[allow(unreachable_patterns)]
        other => return Err(Error::Disabled(other)),
    })
}
