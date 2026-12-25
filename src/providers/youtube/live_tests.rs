//! Opt-in checks against the public service. Anonymous requests only; nothing
//! printed here contains stream addresses.

use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::RANGE;
use url::Url;

use super::*;
use crate::config::ResonareConfig;
use crate::net::Http;
use crate::types::{Codec, Delivery, EntityKind};

fn context() -> ProviderContext {
    let config = ResonareConfig::default();
    let http = Http::new(
        config.request_timeout(),
        config.max_concurrent_requests,
        config.max_response_bytes,
        false,
    )
    .unwrap();
    ProviderContext {
        http,
        config: Arc::new(config),
    }
}

fn describe(track: &TrackInfo) -> String {
    format!(
        "{} | {} | {} | {:?}s official={} popularity={:?} live={} art={}",
        track.id,
        track.title,
        track.artist_line(),
        track.duration.map(|d| d.as_secs()),
        track.official,
        track.popularity,
        track.live,
        track.artwork.is_some(),
    )
}

async fn search_tracks(provider: &dyn Provider, query: &str) -> Vec<TrackInfo> {
    let tracks: Vec<TrackInfo> = provider
        .search(&SearchRequest::tracks(query, 8))
        .await
        .unwrap_or_else(|e| panic!("{} search {query}: {e}", provider.id()))
        .into_iter()
        .filter_map(SearchHit::into_track)
        .collect();
    println!("--- {} `{query}`: {}", provider.id(), tracks.len());
    for track in tracks.iter().take(3) {
        println!("    {}", describe(track));
    }
    assert!(!tracks.is_empty(), "no results for {query}");
    assert!(tracks.iter().all(|t| !t.title.is_empty()));
    assert!(tracks.iter().any(|t| !t.artists.is_empty()));
    // A search for streams may return nothing with a length.
    assert!(tracks.iter().any(|t| t.live || t.duration.is_some()));
    assert!(tracks.iter().any(|t| t.artwork.is_some()));
    tracks
}

/// Downloads the first bytes the way a player host would.
async fn fetch_head(ctx: &ProviderContext, source: &MediaSource, bytes: u64) -> Vec<u8> {
    let mut request = ctx.http.get(&source.url);
    for (name, value) in &source.headers {
        request = request.header(name, value);
    }
    request = request.header(RANGE, format!("bytes=0-{}", bytes - 1));
    let response = ctx.http.send(source.provider, request).await.unwrap();
    ctx.http.read_body(response).await.unwrap()
}

async fn resolve_and_download(
    ctx: &ProviderContext,
    provider: &dyn Provider,
    id: &str,
) -> MediaSource {
    let track = TrackInfo::new(provider.id(), id, "https://www.youtube.com/", "live test");
    let started = Instant::now();
    let source = provider
        .resolve_audio(&track)
        .await
        .unwrap_or_else(|e| panic!("resolve {id}: {e}"));
    let agent: String = source
        .headers
        .iter()
        .map(|(_, v)| v.chars().take(40).collect::<String>())
        .collect();
    println!(
        "--- {id}: {source:?} length={:?} rate={:?} agent={agent} in {:?}",
        source.content_length,
        source.sample_rate,
        started.elapsed()
    );
    assert!(source.expires_at.is_some());
    assert!(!source.expires_within(Duration::from_secs(600)));
    assert_eq!(source.delivery, Delivery::Progressive);
    assert_eq!(source.codec, Codec::Opus);
    let length = source.content_length.expect("content length");
    let started = Instant::now();
    let want = length.min(512 * 1024);
    let body = fetch_head(ctx, &source, want).await;
    println!("    first {} bytes in {:?}", body.len(), started.elapsed());
    assert_eq!(body.len() as u64, want);
    // EBML header of a WebM file.
    assert_eq!(&body[..4], &[0x1a, 0x45, 0xdf, 0xa3]);
    source
}

/// Downloads both ends of `source`: some addresses serve only the beginning.
async fn download_ends(ctx: &ProviderContext, source: &MediaSource) {
    let length = source.content_length.expect("content length");
    let body = fetch_head(ctx, source, 1000).await;
    assert_eq!(&body[..4], &[0x1a, 0x45, 0xdf, 0xa3]);
    let mut request = ctx.http.get(&source.url);
    for (name, value) in &source.headers {
        request = request.header(name, value);
    }
    let request = request.header(RANGE, format!("bytes={}-{}", length - 1000, length - 1));
    let response = ctx.http.send(source.provider, request).await.unwrap();
    assert_eq!(ctx.http.read_body(response).await.unwrap().len(), 1000);
}

#[tokio::test]
async fn searches_multilingual_tracks() {
    let ctx = context();
    let video = YouTube::new(&ctx);
    let music = YouTubeMusic::new(&ctx);
    for query in [
        "never gonna give you up",
        "Sơn Tùng M-TP Lạc Trôi",
        "Em của ngày hôm qua",
        "周杰倫 晴天",
        "YOASOBI 夜に駆ける",
        "米津玄師 Lemon",
    ] {
        search_tracks(&video, query).await;
        search_tracks(&music, query).await;
    }
}

#[tokio::test]
async fn searches_playlists_and_albums() {
    let ctx = context();
    let video = YouTube::new(&ctx);
    let music = YouTubeMusic::new(&ctx);
    for (provider, kind) in [
        (&video as &dyn Provider, EntityKind::Playlist),
        (&music, EntityKind::Playlist),
        (&music, EntityKind::Album),
    ] {
        let request = SearchRequest {
            kind,
            ..SearchRequest::tracks("YOASOBI", 5)
        };
        let hits = provider.search(&request).await.unwrap();
        println!("--- {} {kind:?}: {}", provider.id(), hits.len());
        let Some(SearchHit::Collection(first)) = hits.first() else {
            panic!("no {kind:?} result");
        };
        println!(
            "    {} | {} | {:?} | {:?}",
            first.id, first.title, first.author, first.track_count
        );
        let link = provider
            .parse_url(&Url::parse(&first.url).unwrap())
            .or_else(|| video.parse_url(&Url::parse(&first.url).unwrap()))
            .expect("result URL parses");
        let collection = provider.collection(&link, 10).await.unwrap();
        println!(
            "    opened `{}` by {:?}: {} tracks of {:?}",
            collection.title,
            collection.author,
            collection.tracks.len(),
            collection.total
        );
        for track in collection.tracks.iter().take(2) {
            println!("      {}", describe(track));
        }
        assert!(!collection.tracks.is_empty());
    }
}

#[tokio::test]
async fn loads_a_playlist_across_continuations() {
    let ctx = context();
    let link = Link::new(EntityKind::Playlist, "PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI");
    for provider in [
        &YouTube::new(&ctx) as &dyn Provider,
        &YouTubeMusic::new(&ctx),
    ] {
        let collection = provider.collection(&link, 150).await.unwrap();
        println!(
            "--- {} playlist `{}` by {:?}: {} of {:?}, truncated={}",
            provider.id(),
            collection.title,
            collection.author,
            collection.tracks.len(),
            collection.total,
            collection.truncated
        );
        println!("    {}", describe(&collection.tracks[0]));
        println!("    {}", describe(collection.tracks.last().unwrap()));
        // More than one page of 100.
        assert!(collection.tracks.len() > 100);
        assert!(collection.tracks.len() <= 150);
    }
    let missing = Link::new(EntityKind::Playlist, "PLnonexistent000000000000000000");
    let error = YouTube::new(&ctx)
        .collection(&missing, 5)
        .await
        .unwrap_err();
    println!("--- missing playlist: {error}");
    assert!(matches!(error, Error::NotFound(_)));
}

#[tokio::test]
async fn reads_single_items_and_radio() {
    let ctx = context();
    for provider in [
        &YouTube::new(&ctx) as &dyn Provider,
        &YouTubeMusic::new(&ctx),
    ] {
        let seed = provider.track("by4SYYWlhEs").await.unwrap();
        println!("--- {} track: {}", provider.id(), describe(&seed));
        println!("    album={:?}", seed.album);
        assert!(seed.duration.is_some() && !seed.artists.is_empty());
        let related = provider.related(&seed, 40).await.unwrap();
        println!("--- {} related: {}", provider.id(), related.len());
        for track in related.iter().take(3) {
            println!("    {}", describe(track));
        }
        assert!(related.len() > 25);
        assert!(related.iter().all(|t| t.id != seed.id));
    }
}

#[tokio::test]
async fn resolves_audio_and_downloads_bytes() {
    let ctx = context();
    let video = YouTube::new(&ctx);
    let mut lighter = 0;
    // A short upload, a long-standing music video and a track item.
    for id in ["jNQXAC9IVRw", "dQw4w9WgXcQ", "by4SYYWlhEs"] {
        let source = resolve_and_download(&ctx, &video, id).await;
        // What a player at 64 kbit/s fetches instead. The client that signs
        // every address, the fallback when the first one is refused, has none.
        if let Some(light) = source.within(73_600) {
            download_ends(&ctx, &light).await;
            lighter += 1;
        }
    }
    assert!(lighter > 0, "no lighter rendition of any item");
}

/// "Made for kids" items are refused by the JavaScript-free client, so this
/// exercises the player solver end to end.
#[tokio::test]
async fn resolves_through_the_player_solver() {
    let ctx = context();
    resolve_and_download(&ctx, &YouTubeMusic::new(&ctx), "XqZsoesa55w").await;
}

#[tokio::test]
async fn reports_missing_videos() {
    let ctx = context();
    let video = YouTube::new(&ctx);
    let track = TrackInfo::new(ProviderId::YouTube, "aaaaaaaaaaa", "u", "t");
    let error = video.resolve_audio(&track).await.unwrap_err();
    println!("--- missing video: {error}");
    assert!(matches!(
        error,
        Error::NotFound(_) | Error::AccessDenied { .. }
    ));
}

#[tokio::test]
async fn resolves_a_live_stream() {
    let ctx = context();
    let video = YouTube::new(&ctx);
    let hits = search_tracks(&video, "lofi hip hop radio live").await;
    let live = hits.iter().find(|t| t.live).expect("a live result");
    let source = video.resolve_audio(live).await.unwrap();
    println!("--- live {}: {source:?}", live.id);
    assert_eq!(source.delivery, Delivery::Hls);
    assert!(source.expires_at.is_some() && !source.seekable);
    let playlist = String::from_utf8(fetch_head(&ctx, &source, 1 << 20).await).unwrap();
    assert!(playlist.starts_with("#EXTM3U"));
}

#[tokio::test]
async fn health_checks_pass() {
    let ctx = context();
    YouTube::new(&ctx).health().await.unwrap();
    YouTubeMusic::new(&ctx).health().await.unwrap();
}

/// Songs follow a music video, not more videos.
#[tokio::test]
async fn songs_follow_a_music_video() {
    let ctx = context();
    let music = YouTubeMusic::new(&ctx);
    let video = YouTube::new(&ctx);
    let providers: [&dyn Provider; 2] = [&music, &video];
    // Vietnamese, English and Japanese ones, and one that is no music.
    for id in ["Llw9Q6akRo4", "Ys7-6_t7OEQ", "x8VYWazR5mE", "jNQXAC9IVRw"] {
        for provider in providers {
            let seed = provider.track(id).await.unwrap();
            let started = Instant::now();
            let related = provider.related(&seed, 25).await.unwrap();
            println!(
                "--- {} after {} in {:?}",
                provider.id(),
                describe(&seed),
                started.elapsed()
            );
            for track in related.iter().take(6) {
                println!("    {}", describe(track));
            }
            assert!(related.iter().all(|track| track.id != id));
            let started = Instant::now();
            assert!(!provider.related(&seed, 25).await.unwrap().is_empty());
            println!("    again in {:?}", started.elapsed());
        }
    }
}
