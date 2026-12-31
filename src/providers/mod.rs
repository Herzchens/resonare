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
#[cfg(feature = "audiomack")]
pub mod audiomack;
#[cfg(feature = "audius")]
pub mod audius;
#[cfg(feature = "bandcamp")]
pub mod bandcamp;
#[cfg(feature = "bilibili")]
pub mod bilibili;
#[cfg(feature = "deezer")]
pub mod deezer;
#[cfg(feature = "direct")]
pub mod direct;
#[cfg(feature = "facebook")]
pub mod facebook;
#[cfg(feature = "gdrive")]
pub mod gdrive;
#[cfg(feature = "hearthis")]
pub mod hearthis;
#[cfg(feature = "jamendo")]
pub mod jamendo;
#[cfg(feature = "netease")]
pub mod netease;
#[cfg(feature = "niconico")]
pub mod niconico;
#[cfg(any(
    feature = "bilibili",
    feature = "facebook",
    feature = "niconico",
    feature = "tiktok",
    feature = "twitch",
    feature = "youtube",
))]
mod picture;
#[cfg(feature = "qqmusic")]
pub mod qqmusic;
#[cfg(feature = "radio")]
pub mod radio;
#[cfg(feature = "soundcloud")]
pub mod soundcloud;
#[cfg(feature = "spotify")]
pub mod spotify;
#[cfg(feature = "tiktok")]
pub mod tiktok;
#[cfg(feature = "twitch")]
pub mod twitch;
#[cfg(feature = "youtube")]
pub mod youtube;

/// Asks each market in turn until one has results. Failures that another
/// market cannot fix end the walk; otherwise an error is reported only when no
/// market answered.
#[cfg(any(feature = "apple", feature = "spotify"))]
pub(crate) async fn first_market<T, F>(
    markets: &[String],
    mut ask: impl FnMut(String) -> F,
) -> Result<Vec<T>>
where
    F: Future<Output = Result<Vec<T>>>,
{
    let mut failure = None;
    let mut answered = false;
    for market in markets {
        match ask(market.clone()).await {
            Ok(found) if !found.is_empty() => return Ok(found),
            Ok(_) => answered = true,
            Err(e @ (Error::RateLimited { .. } | Error::Auth { .. } | Error::Timeout)) => {
                return Err(e);
            }
            Err(e) => failure = Some(e),
        }
    }
    match failure {
        Some(e) if !answered => Err(e),
        _ => Ok(Vec::new()),
    }
}

#[cfg(all(test, any(feature = "apple", feature = "spotify")))]
mod tests {
    use super::*;

    async fn walk(replies: &[Result<Vec<u8>>]) -> (Result<Vec<u8>>, usize) {
        let markets: Vec<String> = (0..replies.len()).map(|i| i.to_string()).collect();
        let mut asked = 0;
        let result = first_market(&markets, |market| {
            asked += 1;
            let index: usize = market.parse().unwrap();
            std::future::ready(replies[index].clone())
        })
        .await;
        (result, asked)
    }

    #[tokio::test]
    async fn falls_through_empty_and_failing_markets() {
        let missing = || Err(Error::NotFound("x".into()));
        let (found, asked) = walk(&[Ok(vec![]), missing(), Ok(vec![3]), Ok(vec![4])]).await;
        assert_eq!((found.unwrap(), asked), (vec![3], 3));
        let (found, _) = walk(&[missing(), Ok(vec![])]).await;
        assert_eq!(found.unwrap(), Vec::<u8>::new());
        assert!(walk(&[missing(), missing()]).await.0.is_err());
        let (result, asked) = walk(&[Err(Error::Timeout), Ok(vec![1])]).await;
        assert!(result.is_err() && asked == 1);
    }
}

/// Dependencies shared by providers.
#[cfg_attr(
    not(all(feature = "all-providers", feature = "lyrics")),
    allow(
        dead_code,
        reason = "a build with few providers needs only some of these"
    )
)]
#[derive(Debug, Clone)]
pub struct ProviderContext {
    pub http: Http,
    pub config: Arc<ResonareConfig>,
}

#[cfg(all(
    test,
    any(
        feature = "archive",
        feature = "audius",
        feature = "bandcamp",
        feature = "facebook",
        feature = "gdrive",
        feature = "hearthis",
        feature = "jamendo",
        feature = "niconico",
        feature = "qqmusic",
        feature = "tiktok"
    )
))]
impl ProviderContext {
    /// Every request fails: for what must not ask for anything.
    pub fn offline() -> Self {
        Self {
            http: Http::new(std::time::Duration::from_nanos(1), 1, 1 << 16, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        }
    }
}

/// Builds one provider. Construction performs no I/O.
pub fn build(id: ProviderId, ctx: &ProviderContext) -> Result<Arc<dyn Provider>> {
    // Unused when every provider is compiled out.
    let _ = ctx;
    // One arm per provider, so that no feature set leaves a dead catch-all.
    macro_rules! provider {
        ($feature:literal, $make:expr) => {{
            #[cfg(feature = $feature)]
            {
                Ok(Arc::new($make) as Arc<dyn Provider>)
            }
            #[cfg(not(feature = $feature))]
            {
                Err(Error::Disabled(id))
            }
        }};
    }
    match id {
        ProviderId::YouTube => provider!("youtube", youtube::YouTube::new(ctx)),
        ProviderId::YouTubeMusic => provider!("youtube", youtube::YouTubeMusic::new(ctx)),
        ProviderId::Spotify => provider!("spotify", spotify::Spotify::new(ctx)),
        ProviderId::SoundCloud => provider!("soundcloud", soundcloud::SoundCloud::new(ctx)),
        ProviderId::AppleMusic => provider!("apple", apple::AppleMusic::new(ctx)),
        ProviderId::Deezer => provider!("deezer", deezer::Deezer::new(ctx)),
        ProviderId::NetEase => provider!("netease", netease::NetEase::new(ctx)),
        ProviderId::QqMusic => provider!("qqmusic", qqmusic::QqMusic::new(ctx)),
        ProviderId::Bilibili => provider!("bilibili", bilibili::Bilibili::new(ctx)),
        ProviderId::NicoNico => provider!("niconico", niconico::NicoNico::new(ctx)),
        ProviderId::Audius => provider!("audius", audius::Audius::new(ctx)),
        ProviderId::Jamendo => provider!("jamendo", jamendo::Jamendo::new(ctx)),
        ProviderId::Audiomack => provider!("audiomack", audiomack::Audiomack::new(ctx)),
        ProviderId::Bandcamp => provider!("bandcamp", bandcamp::Bandcamp::new(ctx)),
        ProviderId::HearThis => provider!("hearthis", hearthis::HearThis::new(ctx)),
        ProviderId::InternetArchive => provider!("archive", archive::InternetArchive::new(ctx)),
        ProviderId::GoogleDrive => provider!("gdrive", gdrive::GoogleDrive::new(ctx)),
        ProviderId::Facebook => provider!("facebook", facebook::Facebook::new(ctx)),
        ProviderId::TikTok => provider!("tiktok", tiktok::TikTok::new(ctx)),
        ProviderId::Twitch => provider!("twitch", twitch::Twitch::new(ctx)),
        ProviderId::Radio => provider!("radio", radio::Radio::new(ctx)),
        ProviderId::Direct => provider!("direct", direct::Direct::new(ctx)),
    }
}
