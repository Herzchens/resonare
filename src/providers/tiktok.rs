//! Public videos and photo posts on TikTok, without an account. There is no
//! search. The page of a post describes it to whoever says what they are, and
//! has nothing for a program that calls itself a browser. The feed of the app
//! needs no signature when asked with `OPTIONS`, but takes six times as long.

use async_trait::async_trait;
use reqwest::Method;
use reqwest::header::{SET_COOKIE, USER_AGENT};
use serde::Deserialize;
use std::time::{Duration, SystemTime};
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider};
use crate::providers::{ProviderContext, picture};
use crate::types::{Codec, Container, EntityKind, MediaSource, ProviderId, TrackInfo, VideoSource};

const ID: ProviderId = ProviderId::TikTok;
const AGENT: &str = concat!("resonare/", env!("CARGO_PKG_VERSION"));
const SITE: &str = "https://www.tiktok.com";
/// The page mostly answers within 0.6 s.
const PAGE_PATIENCE: Duration = Duration::from_millis(1500);
/// What the page says of a video that is not there, or not for everybody.
const GONE: std::ops::Range<i64> = 10_200..10_300;
/// Both take about 3 s and now and then twice that, and the second leaves one
/// request in fourteen without an answer. They are asked at the same time.
const FEEDS: [&str; 2] = [
    "https://api16-normal-useast5.tiktokv.us/aweme/v1/feed/",
    "https://api16-normal-c-useast2a.tiktokv.com/aweme/v1/feed/",
];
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
    /// What the host of the video wants to see again.
    #[serde(skip)]
    cookie: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(rename = "__DEFAULT_SCOPE__")]
    scope: Scope,
}

#[derive(Deserialize)]
struct Scope {
    #[serde(rename = "webapp.video-detail")]
    detail: Option<Detail>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    #[serde(default)]
    status_code: i64,
    item_info: Option<ItemInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemInfo {
    item_struct: Option<Item>,
}

/// A post as its page has it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    id: String,
    #[serde(default)]
    desc: String,
    author: Option<ItemAuthor>,
    music: Option<ItemMusic>,
    video: Option<ItemVideo>,
    image_post: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemAuthor {
    id: Option<String>,
    nickname: Option<String>,
    unique_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemMusic {
    id: Option<String>,
    title: Option<String>,
    author_name: Option<String>,
    original: Option<bool>,
    duration: Option<f64>,
    play_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemVideo {
    /// In seconds.
    duration: Option<f64>,
    play_addr: Option<String>,
    cover: Option<String>,
    #[serde(default)]
    bitrate_info: Option<Vec<ItemRendition>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemRendition {
    bitrate: Option<u64>,
    codec_type: Option<String>,
    play_addr: Option<ItemFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemFile {
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    url_list: Option<Vec<String>>,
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
    #[serde(default)]
    is_h265: Flag,
    #[serde(default)]
    is_bytevc1: Flag,
    play_addr: Option<File>,
}

/// The feed says 0 or 1.
#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
struct Flag(u8);

#[derive(Default, Deserialize)]
struct File {
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    url_list: Option<Vec<String>>,
}

impl File {
    fn one(url: Option<String>) -> Option<Self> {
        let url = url.filter(|url| !url.is_empty())?;
        Some(Self {
            url_list: Some(vec![url]),
            ..Self::default()
        })
    }

    fn url(&self) -> Option<&str> {
        let urls = self.url_list.as_deref()?;
        urls.iter().map(String::as_str).find(|url| !url.is_empty())
    }
}

/// When something with this id was made, in seconds.
fn made(id: &str) -> Option<u64> {
    Some(id.parse::<u64>().ok()? >> 32)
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

impl Item {
    fn into_post(self, cookie: Option<String>) -> Post {
        let author = self.author.map(|author| Author {
            uid: author.id,
            nickname: author.nickname,
            unique_id: author.unique_id,
        });
        let music = self.music.map(|music| {
            // The page does not say whose sound it is, only by what name. The
            // sound of a post is made with it.
            let sound = music.id.as_deref().and_then(made);
            let together = (sound.zip(made(&self.id))).is_some_and(|(a, b)| a.abs_diff(b) <= 3600);
            let owner = author.as_ref().filter(|author| {
                let known = music.author_name.as_ref().is_some_and(|n| !n.is_empty());
                together && known && author.nickname == music.author_name
            });
            Music {
                owner_id: owner.and_then(|author| author.uid.clone()),
                title: music.title,
                author: music.author_name,
                is_pgc: music.original == Some(false),
                duration: music.duration,
                play_url: File::one(music.play_url),
            }
        });
        let video = self.video.map(|video| {
            let rendition = |r: ItemRendition| Rendition {
                bit_rate: r.bitrate,
                is_h265: Flag(r.codec_type.is_some_and(|c| c.starts_with("h265")).into()),
                is_bytevc1: Flag::default(),
                play_addr: r.play_addr.map(|file| File {
                    width: file.width,
                    height: file.height,
                    url_list: file.url_list,
                }),
            };
            Video {
                duration: video.duration.map(|s| (s.max(0.0) * 1000.0) as u64),
                play_addr: File::one(video.play_addr),
                bit_rate: video
                    .bitrate_info
                    .map(|all| all.into_iter().map(rendition).collect()),
                cover: File::one(video.cover),
            }
        });
        Post {
            aweme_id: self.id,
            desc: self.desc,
            author,
            music,
            video,
            image_post_info: self.image_post,
            cookie,
        }
    }
}

/// A page that cannot be had, for whatever reason, says nothing about the post:
/// the feed may still have it.
fn no_page(error: Error) -> Error {
    Error::unavailable(ID, format!("no page: {error}"))
}

/// What the page of the post `id` says about it.
fn read_page(html: &str, id: &str, cookie: Option<String>) -> Result<Post> {
    // It answers programs that call themselves browsers with a test.
    let data = html
        .split_once(r#"id="__UNIVERSAL_DATA_FOR_REHYDRATION__""#)
        .and_then(|(_, rest)| rest.split_once('>'))
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map(|(data, _)| data)
        .ok_or_else(|| Error::unavailable(ID, "the page has no data"))?;
    let page: Page = serde_json::from_str(data).map_err(|e| Error::parse(ID, e.to_string()))?;
    let nothing = || Error::unavailable(ID, "the page does not describe the post");
    let detail = page.scope.detail.ok_or_else(nothing)?;
    if GONE.contains(&detail.status_code) {
        return Err(Error::denied(ID, "the video is not public, or gone"));
    }
    let item = detail.item_info.and_then(|info| info.item_struct);
    let item = item.filter(|item| item.id == id).ok_or_else(nothing)?;
    Ok(item.into_post(cookie))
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
        self.address(&mut source);
        Ok(source)
    }

    fn picture(&self, max_height: Option<u32>) -> Result<VideoSource> {
        let video = self.video.as_ref();
        let video = video.filter(|_| self.image_post_info.is_none());
        let found = |file: &File| {
            let mut media = MediaSource::progressive(ID, file.url()?);
            media.container = Container::Mp4;
            self.address(&mut media);
            let mut found = VideoSource::from(media);
            (found.width, found.height) = (file.width, file.height);
            Some(found)
        };
        let all = video
            .and_then(|v| v.bit_rate.as_deref())
            .unwrap_or_default();
        let all = all.iter().filter_map(|r| {
            let mut found = found(r.play_addr.as_ref()?)?;
            let one = Flag(1);
            found.codec = match r.is_h265 == one || r.is_bytevc1 == one {
                true => picture::codec("h265"),
                false => picture::codec("h264"),
            };
            found.bitrate_bps = r.bit_rate.and_then(|rate| rate.try_into().ok());
            Some(found)
        });
        picture::best(all.collect(), max_height, |video| video)
            .or_else(|| found(video?.play_addr.as_ref()?))
            .ok_or_else(|| Error::NotPlayable {
                provider: ID,
                found: "a post without a video".into(),
            })
    }

    /// Adds what the host of the address wants, and until when it holds.
    fn address(&self, source: &mut MediaSource) {
        source.expires_at = expiry(&source.url);
        let site = Url::parse(&source.url).ok();
        let site = site.is_some_and(|url| url.host_str().is_some_and(is_tiktok));
        if let (Some(cookie), true) = (&self.cookie, site) {
            source.headers = vec![
                ("User-Agent".into(), AGENT.into()),
                ("Referer".into(), format!("{SITE}/")),
                ("Cookie".into(), cookie.clone()),
            ];
        }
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

/// Whichever answers first. A refusal is an answer, and a failure is not.
async fn either<T>(
    first: impl Future<Output = Result<T>>,
    second: impl Future<Output = Result<T>>,
) -> Result<T> {
    let failed = |answer: &Result<T>| match answer {
        Err(error) => error.is_provider_fault(),
        Ok(_) => false,
    };
    let (mut first, mut second) = (std::pin::pin!(first), std::pin::pin!(second));
    tokio::select! {
        answer = &mut first => if failed(&answer) { second.await } else { answer },
        answer = &mut second => if failed(&answer) { first.await } else { answer },
    }
}

/// `first`, and from `patience` on or after its failure `second` too. A refusal
/// of `first` counts, whatever `second` may say.
async fn sooner<T>(
    patience: Duration,
    first: impl Future<Output = Result<T>>,
    second: impl Future<Output = Result<T>>,
) -> Result<T> {
    let mut first = std::pin::pin!(first);
    match tokio::time::timeout(patience, &mut first).await {
        Ok(Err(error)) if error.is_provider_fault() => second.await,
        Ok(answer) => answer,
        Err(_) => either(first, second).await,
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

    async fn page(&self, id: &str) -> Result<Post> {
        // Any name leads there.
        let request = self.http.get(format!("{SITE}/@_/video/{id}"));
        let request = request.header(USER_AGENT, AGENT);
        let answer = self.http.text_with_headers(ID, request).await;
        let (headers, html) = answer.map_err(no_page)?;
        let cookies = headers.get_all(SET_COOKIE).iter();
        let cookie = cookies
            .filter_map(|cookie| cookie.to_str().ok()?.split(';').next())
            .find(|cookie| cookie.starts_with("tt_chain_token="));
        read_page(&html, id, cookie.map(str::to_owned))
    }

    async fn post(&self, id: &str) -> Result<Post> {
        if !is_id(id) {
            return Err(Error::NotFound(format!("{ID}: invalid video id")));
        }
        let feeds = either(self.ask(FEEDS[0], id), self.ask(FEEDS[1], id));
        sooner(PAGE_PATIENCE, self.page(id), feeds).await
    }
}

#[async_trait]
impl Provider for TikTok {
    fn trim(&self) {
        self.described.sweep();
    }

    async fn warm_up(&self) -> Result<()> {
        self.http.keep_open(SITE).await
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            video: true,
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

    async fn resolve_video(
        &self,
        track: &TrackInfo,
        max_height: Option<u32>,
    ) -> Result<VideoSource> {
        self.post(&track.id).await?.picture(max_height)
    }

    /// Reads a video that has been up since 2019.
    async fn health(&self) -> Result<()> {
        self.post("6718335390845095173").await?.source().map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VideoCodec;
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
    fn the_picture_is_the_best_within_the_limit() {
        let mut video = post(own());
        video["video"]["bit_rate"] = json!([
            { "bit_rate": 900_000, "is_h265": 0, "play_addr": file("large") },
            { "bit_rate": 200_000, "is_h265": 1, "play_addr": file("small") },
        ]);
        for (at, width) in [(0, 1080), (1, 576)] {
            video["video"]["bit_rate"][at]["play_addr"]["width"] = json!(width);
            video["video"]["bit_rate"][at]["play_addr"]["height"] = json!(width * 16 / 9);
        }
        let video = read(video);
        let large = video.picture(None).unwrap();
        assert!(large.url.contains("/large") && large.sound && large.expires_at.is_some());
        assert_eq!((large.codec, large.width), (VideoCodec::H264, Some(1080)));
        let small = video.picture(Some(720)).unwrap();
        assert!(small.url.contains("/small"));
        assert_eq!(small.codec, VideoCodec::H265);

        let mut pictures = post(song());
        pictures["image_post_info"] = json!({ "images": [] });
        let none = read(pictures).picture(None);
        assert!(matches!(none, Err(Error::NotPlayable { .. })));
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

    /// One feed was asked for up to 5.8 s before the other.
    #[tokio::test(start_paused = true)]
    async fn the_faster_feed_is_not_waited_for_in_vain() {
        let start = tokio::time::Instant::now();
        for (first, second, expected) in [(60_000, 3000, 2), (3000, 60_000, 1)] {
            let answer = either(after(first, Ok(1)), after(second, Ok(2))).await;
            assert_eq!(answer.unwrap(), expected);
        }
        assert_eq!(start.elapsed(), Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn a_feed_that_fails_leaves_it_to_the_other() {
        let limited = || Error::RateLimited {
            provider: ID,
            retry_after: None,
        };
        for failure in [Error::Timeout, limited()] {
            let answer = either(after(10, Err(failure)), after(3000, Ok(2))).await;
            assert_eq!(answer.unwrap(), 2);
        }
        let answer = either(after(3000, Ok(1)), after(10, Err(limited()))).await;
        assert_eq!(answer.unwrap(), 1);
        let answer = either(after(10, Err(Error::Timeout)), after(20, Err(limited()))).await;
        assert!(answer.is_err());
        // It would say the same.
        let start = tokio::time::Instant::now();
        let refusal = Error::denied(ID, "private");
        let answer = either(after(10, Err(refusal)), after(3000, Ok(2))).await;
        assert!(answer.is_err() && start.elapsed() < Duration::from_secs(1));
    }

    fn page(detail: Value) -> String {
        let data = json!({ "__DEFAULT_SCOPE__": { "webapp.video-detail": detail } });
        format!(
            r#"<html><script id="__UNIVERSAL_DATA_FOR_REHYDRATION__" type="application/json">{data}</script></html>"#
        )
    }

    fn item(music: Value) -> Value {
        let at = |name: &str| format!("https://v16-webapp-prime.tiktok.com/0a1b/6a000000/{name}");
        json!({ "statusCode": 0, "itemInfo": { "itemStruct": {
            "id": VIDEO,
            "desc": "Live at the harbour",
            "author": { "id": "11", "nickname": "Harbour Club", "uniqueId": "harbour" },
            "music": music,
            "video": {
                "duration": 25, "playAddr": at("play"), "cover": at("cover"),
                "bitrateInfo": [
                    { "Bitrate": 900_000, "PlayAddr": { "UrlList": [at("large")] } },
                    { "Bitrate": 200_000, "PlayAddr": { "UrlList": [at("small")] } },
                ],
            },
        } } })
    }

    #[test]
    fn a_page_says_the_same_as_the_feed() {
        let cookie = || Some("tt_chain_token=abc".to_owned());
        let read = |music| read_page(&page(item(music)), VIDEO, cookie()).unwrap();
        let sound = |name: &str, author: &str, original: bool| {
            json!({
                "id": "7431473560050290000", "title": name, "authorName": author,
                "original": original, "duration": 25,
                "playUrl": "https://v77.tiktokcdn.example/0a1b/6a000000/sound",
            })
        };
        let released = read(sound("Quiet Harbour", "Mira Vale", false));
        let track = released.track();
        assert_eq!(
            (track.title.as_str(), track.excerpt),
            ("Quiet Harbour", true)
        );
        assert_eq!(track.duration, Some(Duration::from_secs(25)));
        let source = released.source().unwrap();
        assert!(source.url.ends_with("/small"), "{}", source.url);
        // The host refuses whoever does not come from the page.
        let sent = |name: &str| source.headers.iter().any(|(n, _)| n == name);
        assert!(sent("Cookie") && sent("Referer") && sent("User-Agent"));

        let own = read(sound("original sound", "Harbour Club", true));
        assert_eq!(own.track().title, "Live at the harbour");
        let source = own.source().unwrap();
        assert!(source.url.ends_with("/sound"));
        assert!(source.headers.is_empty(), "it is for the site alone");

        let other = read(sound("original sound", "Somebody Else", true));
        assert!(other.source().unwrap().url.ends_with("/small"));
        assert!(!other.track().excerpt);

        // Somebody of the same name, months before.
        let mut namesake = sound("original sound", "Harbour Club", true);
        namesake["id"] = "7315017186528250629".into();
        let source = read(namesake).source().unwrap();
        assert!(source.url.ends_with("/small"));
    }

    #[test]
    fn a_page_without_the_post_says_why() {
        let read = |html: &str| read_page(html, VIDEO, None).map(|post| post.aweme_id);
        let gone = read(&page(json!({ "statusCode": 10_204, "statusMsg": "gone" })));
        assert!(matches!(gone, Err(Error::AccessDenied { .. })), "{gone:?}");
        let mut other = item(own());
        other["itemInfo"]["itemStruct"]["id"] = json!("7431473521395584289");
        for html in [
            "<html>Please wait</html>".to_owned(),
            page(Value::Null),
            page(json!({ "statusCode": 100_004 })),
            page(other),
        ] {
            let failed = read(&html).unwrap_err();
            assert!(failed.is_provider_fault(), "{failed}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_feed_is_asked_when_the_page_takes_long_or_fails() {
        let patience = Duration::from_millis(1500);
        for (page, feed, expected, takes) in [
            (after(600, Ok(1)), after(3000, Ok(2)), 1, 600),
            (after(2000, Ok(1)), after(3000, Ok(2)), 1, 2000),
            (after(60_000, Ok(1)), after(3000, Ok(2)), 2, 4500),
            (after(100, Err(Error::Timeout)), after(3000, Ok(2)), 2, 3100),
        ] {
            let start = tokio::time::Instant::now();
            assert_eq!(sooner(patience, page, feed).await.unwrap(), expected);
            assert_eq!(start.elapsed(), Duration::from_millis(takes));
        }
        let large = Error::LimitExceeded("a large page".into());
        for error in [large, Error::denied(ID, "HTTP 403")] {
            let page = after(100, Err(no_page(error)));
            assert_eq!(sooner(patience, page, after(0, Ok(2))).await.unwrap(), 2);
        }
        let gone = after(100, Err(Error::denied(ID, "gone")));
        assert!(sooner(patience, gone, after(0, Ok(2))).await.is_err());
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
            let asked = std::time::Instant::now();
            let video = p.track(id).await.unwrap();
            println!("{id}: {:?}", asked.elapsed());
            assert_eq!(video.excerpt, song, "{video:?}");
            let source = p.resolve_audio(&video).await.unwrap();
            assert_eq!(source.codec, codec);
            // Some addresses of sounds are good for ever.
            let good = |at| at > SystemTime::now();
            assert!(source.expires_at.is_none_or(good));
            let mut request = p.http.get(&source.url).header("Range", "bytes=0-65535");
            for (name, value) in &source.headers {
                request = request.header(name, value);
            }
            let answer = p.http.send_media(ID, request).await.unwrap();
            assert_eq!(answer.status(), 206);
        }
        let missing = p.track("7000000000000000001").await;
        assert!(matches!(missing, Err(Error::AccessDenied { .. })));
    }
}
