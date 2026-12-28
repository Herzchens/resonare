//! Public videos and photo posts on TikTok, without an account. There is no
//! search. The feed of the app describes a post by its number and needs no
//! signature when asked with `OPTIONS`; the page of a post wants a browser.

use async_trait::async_trait;
use reqwest::Method;
use reqwest::header::USER_AGENT;
use serde::Deserialize;
use std::time::{Duration, SystemTime};
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider};
use crate::providers::ProviderContext;
use crate::types::{Codec, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::TikTok;
const AGENT: &str = concat!("resonare/", env!("CARGO_PKG_VERSION"));
/// The first is the steadier one. The second leaves one request in fourteen
/// without an answer, and is asked when the first has none.
const FEEDS: [&str; 2] = [
    "https://api16-normal-useast5.tiktokv.us/aweme/v1/feed/",
    "https://api16-normal-c-useast2a.tiktokv.com/aweme/v1/feed/",
];
/// How long to wait for the first alone. It takes 3.4 to 5.6 s.
const PATIENCE: Duration = Duration::from_millis(5800);
const LONGEST_TITLE: usize = 100;

pub struct TikTok {
    http: Http,
    described: Described<MediaSource>,
}

#[derive(Deserialize)]
struct Feed {
    #[serde(default)]
    aweme_list: Option<Vec<Post>>,
}

#[derive(Deserialize)]
struct Post {
    aweme_id: String,
    #[serde(default)]
    desc: String,
    author: Option<Author>,
    music: Option<Music>,
    video: Option<Video>,
    /// The pictures of a post without a video.
    image_post_info: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Author {
    uid: Option<String>,
    nickname: Option<String>,
    unique_id: Option<String>,
}

#[derive(Deserialize)]
struct Music {
    title: Option<String>,
    author: Option<String>,
    /// The account whose video the sound is from.
    owner_id: Option<String>,
    /// Released music, and not the sound of somebody's video.
    #[serde(default)]
    is_pgc: bool,
    duration: Option<f64>,
    play_url: Option<File>,
}

#[derive(Deserialize)]
struct Video {
    /// In milliseconds.
    duration: Option<u64>,
    play_addr: Option<File>,
    bit_rate: Option<Vec<Rendition>>,
    cover: Option<File>,
}

#[derive(Deserialize)]
struct Rendition {
    bit_rate: Option<u64>,
    play_addr: Option<File>,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    url_list: Option<Vec<String>>,
}

impl File {
    fn url(&self) -> Option<&str> {
        let urls = self.url_list.as_deref()?;
        urls.iter().map(String::as_str).find(|url| !url.is_empty())
    }
}

fn is_id(s: &str) -> bool {
    (15..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_tiktok(host: &str) -> bool {
    host == "tiktok.com" || host.ends_with(".tiktok.com")
}

fn parse_link(url: &Url) -> Option<Link> {
    if !is_tiktok(url.host_str()?) {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let id = match segments.as_slice() {
        [user, "video" | "photo", id] if user.starts_with('@') => id,
        ["embed" | "v", id] | ["embed" | "player", _, id] => id.trim_end_matches(".html"),
        _ => return None,
    };
    is_id(id).then(|| Link::new(EntityKind::Track, id))
}

/// Links that only lead to another one.
fn is_short(url: &Url) -> bool {
    match url.host_str() {
        Some("vm.tiktok.com" | "vt.tiktok.com") => true,
        Some(host) => is_tiktok(host) && url.path().starts_with("/t/"),
        None => false,
    }
}

/// When the address stops working: its second part is the time in hexadecimal.
fn expiry(url: &str) -> Option<SystemTime> {
    let url = Url::parse(url).ok()?;
    let at = url.path_segments()?.nth(1)?;
    let seconds = (at.len() == 8).then(|| u64::from_str_radix(at, 16).ok())??;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

impl Post {
    /// The sound as its author uploaded it. Of others the video may play only a
    /// part, or speak over it.
    fn own_sound(&self) -> Option<&str> {
        let music = self.music.as_ref()?;
        let owner = music.owner_id.as_deref().filter(|id| !id.is_empty())?;
        let own = self.author.as_ref()?.uid.as_deref() == Some(owner);
        let lasts = self.video.as_ref()?.duration? as f64 / 1000.0;
        let whole = (music.duration? - lasts).abs() <= 1.0;
        (own && whole && !music.is_pgc).then(|| music.play_url.as_ref()?.url())?
    }

    fn source(&self) -> Result<MediaSource> {
        let music = || self.music.as_ref()?.play_url.as_ref()?.url();
        // In a video it has a quarter of the bits.
        let sound = match self.image_post_info {
            Some(_) => music(),
            None => self.own_sound(),
        };
        let mut source = if let Some(url) = sound {
            let mut source = MediaSource::progressive(ID, url);
            source.container = Container::Mp3;
            source.codec = Codec::Mp3;
            source
        } else {
            let video = self.video.as_ref();
            // They sound alike, so the one with the worst picture will do.
            let smallest = video
                .and_then(|v| v.bit_rate.as_deref())
                .unwrap_or_default()
                .iter()
                .filter_map(|r| Some((r.bit_rate?, r.play_addr.as_ref()?.url()?)))
                .min_by_key(|(rate, _)| *rate)
                .map(|(_, url)| url);
            let whole = || video?.play_addr.as_ref()?.url();
            let url = smallest.or_else(whole).ok_or_else(|| Error::NotPlayable {
                provider: ID,
                found: "a post without sound".into(),
            })?;
            let mut source = MediaSource::progressive(ID, url);
            source.container = Container::Mp4;
            source.codec = Codec::Aac;
            source
        };
        source.expires_at = expiry(&source.url);
        Ok(source)
    }

    /// The first line of what was written with the post.
    fn caption(&self) -> Option<String> {
        let mut lines = self.desc.lines().map(str::trim);
        let line = lines.find(|line| !line.is_empty())?;
        if line.chars().count() <= LONGEST_TITLE {
            return Some(line.to_owned());
        }
        let cut: String = line.chars().take(LONGEST_TITLE - 1).collect();
        Some(format!("{}…", cut.trim_end()))
    }

    fn track(&self) -> TrackInfo {
        let id = &self.aweme_id;
        let named = |name: &Option<String>| name.clone().filter(|n| !n.trim().is_empty());
        let author = self.author.as_ref();
        let name = author.and_then(|a| named(&a.nickname).or_else(|| named(&a.unique_id)));
        // Any name leads there, also the wrong one.
        let user = author.and_then(|a| named(&a.unique_id)).unwrap_or_default();
        let url = format!("https://www.tiktok.com/@{user}/video/{id}");
        let song = self
            .music
            .as_ref()
            .filter(|music| music.is_pgc)
            .and_then(|music| Some((named(&music.title)?, named(&music.author)?)));
        let mut track = match song {
            Some((title, artist)) => {
                let mut track = TrackInfo::new(ID, id, url, title);
                track.artists = vec![artist];
                track.excerpt = true;
                track
            }
            None => {
                let title = self.caption().or_else(|| name.clone());
                let title = title.unwrap_or_else(|| "TikTok video".to_owned());
                let mut track = TrackInfo::new(ID, id, url, title);
                track.artists = name.into_iter().collect();
                track
            }
        };
        let video = self.video.as_ref();
        track.duration = match self.image_post_info {
            Some(_) => self.music.as_ref().and_then(|m| m.duration),
            None => video.and_then(|v| Some(v.duration? as f64 / 1000.0)),
        }
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .filter(|d| !d.is_zero());
        track.artwork = video
            .and_then(|v| v.cover.as_ref()?.url())
            .map(str::to_owned);
        track
    }
}

/// The post asked for. The feed goes on with others, and has only those when
/// there is no such post.
fn find(feed: Feed, id: &str) -> Result<Post> {
    let posts = feed.aweme_list.unwrap_or_default();
    if posts.is_empty() {
        return Err(Error::unavailable(ID, "the feed is empty"));
    }
    let mut posts = posts.into_iter();
    posts
        .find(|post| post.aweme_id == id)
        .ok_or_else(|| Error::denied(ID, "the video is not public, or gone"))
}

/// The answer of `first`, or that of `second` if the first fails or takes
/// longer than `PATIENCE`. A refusal is an answer, and so is being told to ask
/// less.
async fn either<T>(
    first: impl Future<Output = Result<T>>,
    second: impl Future<Output = Result<T>>,
) -> Result<T> {
    let failed =
        |error: &Error| error.is_provider_fault() && !matches!(error, Error::RateLimited { .. });
    let mut first = std::pin::pin!(first);
    match tokio::time::timeout(PATIENCE, &mut first).await {
        Ok(Err(error)) if failed(&error) => {
            tracing::debug!(%error, "asking the other feed");
            return second.await;
        }
        Ok(answer) => return answer,
        Err(_) => tracing::debug!("asking the other feed as well"),
    }
    let mut second = std::pin::pin!(second);
    tokio::select! {
        answer = &mut first => match answer {
            Err(error) if failed(&error) => second.await,
            answer => answer,
        },
        answer = &mut second => match answer {
            // The first was asked alone for a while, so it has the last word.
            Err(_) => first.await,
            answer => answer,
        },
    }
}

impl TikTok {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
        }
    }

    async fn ask(&self, feed: &str, id: &str) -> Result<Post> {
        let request = self.http.raw().request(Method::OPTIONS, feed);
        let request = request.query(&[("aweme_id", id)]).header(USER_AGENT, AGENT);
        find(self.http.json(ID, request).await?, id)
    }

    async fn post(&self, id: &str) -> Result<Post> {
        if !is_id(id) {
            return Err(Error::NotFound(format!("{ID}: invalid video id")));
        }
        either(self.ask(FEEDS[0], id), self.ask(FEEDS[1], id)).await
    }
}

#[async_trait]
impl Provider for TikTok {
    fn trim(&self) {
        self.described.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            ..Capabilities::default()
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn expand_url(&self, url: &Url) -> Result<Option<Url>> {
        if !is_short(url) {
            return Ok(None);
        }
        let request = self.http.get(url.as_str()).header(USER_AGENT, AGENT);
        let found = self.http.send(ID, request).await?.url().clone();
        if parse_link(&found).is_none() {
            return Err(Error::denied(ID, "the link leads to no public video"));
        }
        Ok(Some(found))
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let post = self.post(id).await?;
        self.described.keep(id, post.source());
        Ok(post.track())
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        self.post(&track.id).await?.source()
    }

    /// Reads a video that has been up since 2019.
    async fn health(&self) -> Result<()> {
        self.post("6718335390845095173").await?.source().map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const VIDEO: &str = "7431473521395584288";

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    fn file(name: &str) -> Value {
        json!({ "url_list": [format!("https://v16m.example/0a1b/6a000000/{name}?a=0")] })
    }

    fn post(music: Value) -> Value {
        json!({
            "aweme_id": VIDEO,
            "desc": "\n  Live at the harbour  \n#music",
            "author": { "uid": "11", "nickname": "Harbour Club", "unique_id": "harbour" },
            "music": music,
            "video": {
                "duration": 25_633,
                "play_addr": file("play"),
                "cover": file("cover"),
                "bit_rate": [
                    { "bit_rate": 900_000, "play_addr": file("large") },
                    { "bit_rate": 200_000, "play_addr": file("small") },
                ],
            },
        })
    }

    fn own() -> Value {
        json!({
            "title": "original sound - Harbour Club", "author": "Harbour Club",
            "owner_id": "11", "is_pgc": false, "duration": 25, "play_url": file("sound"),
        })
    }

    fn song() -> Value {
        json!({
            "title": "Quiet Harbour", "author": "Mira Vale",
            "owner_id": "", "is_pgc": true, "duration": 60, "play_url": file("song"),
        })
    }

    fn read(post: Value) -> Post {
        serde_json::from_value(post).unwrap()
    }

    fn plays(post: Value) -> (String, Codec) {
        let source = read(post).source().unwrap();
        let url = Url::parse(&source.url).unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(0x6A00_0000);
        assert_eq!(source.expires_at, Some(at));
        let name = url.path_segments().unwrap().next_back().unwrap();
        (name.to_owned(), source.codec)
    }

    #[test]
    fn parses_links() {
        for url in [
            format!("https://www.tiktok.com/@some.user/video/{VIDEO}?is_from_webapp=1"),
            format!("https://m.tiktok.com/@some.user/photo/{VIDEO}/"),
            format!("https://www.tiktok.com/@/video/{VIDEO}"),
            format!("https://www.tiktok.com/embed/v2/{VIDEO}"),
            format!("https://www.tiktok.com/player/v1/{VIDEO}"),
            format!("https://m.tiktok.com/v/{VIDEO}.html"),
        ] {
            let found = Some(Link::new(EntityKind::Track, VIDEO));
            assert_eq!(link(&url), found, "{url}");
        }
        for url in [
            "https://www.tiktok.com/@some.user",
            "https://www.tiktok.com/@some.user/video/abc",
            "https://www.tiktok.com/music/a-song-7431473521395584288",
            "https://nottiktok.com/@some.user/video/7431473521395584288",
            "https://vm.tiktok.com/ZMabc123/",
        ] {
            assert_eq!(link(url), None, "{url}");
        }
    }

    #[test]
    fn follows_only_short_links() {
        let short = |url: &str| is_short(&Url::parse(url).unwrap());
        assert!(short("https://vm.tiktok.com/ZMabc123/"));
        assert!(short("https://vt.tiktok.com/ZSabc123/"));
        assert!(short("https://www.tiktok.com/t/ZTabc123/"));
        assert!(!short("https://www.tiktok.com/@some.user"));
        assert!(!short("https://vm.tiktok.com.example.com/x"));
    }

    #[test]
    fn a_released_song_is_named_and_marked_as_a_part_of_it() {
        let track = read(post(song())).track();
        assert_eq!(track.title, "Quiet Harbour");
        assert_eq!(track.artists, ["Mira Vale"]);
        assert!(track.excerpt);
        assert_eq!(track.duration, Some(Duration::from_millis(25_633)));
        let url = format!("https://www.tiktok.com/@harbour/video/{VIDEO}");
        assert_eq!(track.url, url);
        assert_eq!(link(&track.url), Some(Link::new(EntityKind::Track, VIDEO)));
        assert!(track.artwork.is_some());
    }

    #[test]
    fn other_sound_goes_by_its_caption_and_account() {
        for music in [own(), Value::Null] {
            let track = read(post(music)).track();
            assert_eq!(track.title, "Live at the harbour");
            assert_eq!(track.artists, ["Harbour Club"]);
            assert!(!track.excerpt);
        }
        let mut wordless = post(own());
        wordless["desc"] = json!("");
        assert_eq!(read(wordless.clone()).track().title, "Harbour Club");
        wordless["desc"] = json!("é".repeat(300));
        let title = read(wordless).track().title;
        assert_eq!(title.chars().count(), LONGEST_TITLE);
    }

    #[test]
    fn the_sound_alone_is_taken_only_where_it_is_that_of_the_video() {
        assert_eq!(plays(post(own())), ("sound".into(), Codec::Mp3));
        let small = ("small".to_owned(), Codec::Aac);
        assert_eq!(plays(post(song())), small);
        // Somebody else's sound, and one that is longer than the video.
        for (field, value) in [("owner_id", json!("12")), ("duration", json!(40))] {
            let mut other = own();
            other[field] = value;
            assert_eq!(plays(post(other)), small, "{field}");
        }
        let mut plain = post(Value::Null);
        plain["video"]["bit_rate"] = Value::Null;
        assert_eq!(plays(plain.clone()), ("play".into(), Codec::Aac));
        plain["video"] = Value::Null;
        let error = read(plain).source().unwrap_err();
        assert!(matches!(error, Error::NotPlayable { .. }), "{error}");
    }

    #[test]
    fn pictures_play_their_music() {
        let mut pictures = post(song());
        pictures["image_post_info"] = json!({ "images": [] });
        assert_eq!(plays(pictures.clone()), ("song".into(), Codec::Mp3));
        let track = read(pictures).track();
        assert_eq!(track.duration, Some(Duration::from_secs(60)));
    }

    #[test]
    fn a_feed_without_the_video_says_why() {
        let feed = |posts: Value| serde_json::from_value(json!({ "aweme_list": posts })).unwrap();
        let mut other = post(own());
        other["aweme_id"] = json!("7431473521395584289");
        let found = find(feed(json!([other, post(own())])), VIDEO).unwrap();
        assert_eq!(found.aweme_id, VIDEO);
        let gone = find(feed(json!([other])), VIDEO);
        assert!(matches!(gone, Err(Error::AccessDenied { .. })));
        for nothing in [json!([]), Value::Null] {
            let refused = find(feed(nothing), VIDEO);
            assert!(matches!(refused, Err(Error::Unavailable { .. })));
        }
    }

    /// Answers after so many milliseconds.
    async fn after(ms: u64, answer: Result<u8>) -> Result<u8> {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        answer
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_feed_does_not_hold_up_the_other() {
        let start = tokio::time::Instant::now();
        let answer = either(after(60_000, Ok(1)), after(3000, Ok(2))).await;
        assert_eq!(answer.unwrap(), 2);
        assert_eq!(start.elapsed(), PATIENCE + Duration::from_secs(3));
        // One that is only slow still counts.
        let answer = either(after(6000, Ok(1)), after(3000, Ok(2))).await;
        assert_eq!(answer.unwrap(), 1);
        let answer = either(after(9000, Ok(1)), after(100, Err(Error::Timeout))).await;
        assert_eq!(answer.unwrap(), 1);
        for ms in [10, 6000] {
            let answer = either(after(ms, Err(Error::Timeout)), after(3000, Ok(2))).await;
            assert_eq!(answer.unwrap(), 2, "{ms}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_not_taken_to_the_other_feed() {
        let limited = || Error::RateLimited {
            provider: ID,
            retry_after: None,
        };
        for refusal in [Error::denied(ID, "private"), limited()] {
            let answer = either(after(10, Err(refusal)), after(10, Ok(2))).await;
            assert!(answer.is_err(), "{answer:?}");
        }
    }

    #[tokio::test]
    async fn a_described_video_is_not_looked_up_again() {
        let provider = TikTok::new(&ProviderContext::offline());
        let post = read(post(own()));
        provider.described.keep(VIDEO, post.source());
        let track = post.track();
        assert!(provider.resolve_audio(&track).await.is_ok());
        assert!(provider.resolve_audio(&track).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_public_videos_and_a_missing_one() {
        let p = TikTok::new(&ProviderContext {
            http: Http::new(Duration::from_secs(30), 4, 8 << 20, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        p.health().await.unwrap();
        // A song, and somebody's own sound.
        for (id, song, codec) in [
            ("7381878311552601365", true, Codec::Aac),
            ("7489192907279256874", false, Codec::Mp3),
        ] {
            let video = p.track(id).await.unwrap();
            assert_eq!(video.excerpt, song, "{video:?}");
            let source = p.resolve_audio(&video).await.unwrap();
            assert_eq!(source.codec, codec);
            // Some addresses of sounds are good for ever.
            let good = |at| at > SystemTime::now();
            assert!(source.expires_at.is_none_or(good), "{source:?}");
        }
        let missing = p.track("7000000000000000001").await;
        assert!(matches!(missing, Err(Error::AccessDenied { .. })));
    }
}
