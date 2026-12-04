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
#[derive(Debug, Clone)]
pub struct ProviderContext {
    pub http: Http,
    pub config: Arc<ResonareConfig>,
}

/// Builds one provider. Construction performs no I/O.
#[allow(unused_imports, unreachable_code)]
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
