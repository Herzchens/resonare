//! Public videos and Reels on Facebook, without an account. There is no search,
//! and what only people who are signed in may see is refused.

use async_trait::async_trait;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, HeaderName, USER_AGENT};
use serde_json::Value;
use std::time::{Duration, SystemTime};
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::html::unescape;
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider};
use crate::providers::{ProviderContext, picture};
use crate::types::{Codec, Container, EntityKind, MediaSource, ProviderId, TrackInfo, VideoSource};

const ID: ProviderId = ProviderId::Facebook;
/// What a page calls the sound of a video in which it knows no song. Pages are
/// asked for in English.
const OWN_SOUND: &str = "Original audio";
const AGENT: &str = concat!("resonare/", env!("CARGO_PKG_VERSION"));
const LONGEST_TITLE: usize = 100;

pub struct Facebook {
    http: Http,
    described: Described<MediaSource>,
}

fn is_id(s: &str) -> bool {
    (5..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_facebook(host: &str) -> bool {
    host == "facebook.com" || host.ends_with(".facebook.com")
}

fn parse_link(url: &Url) -> Option<Link> {
    if !is_facebook(url.host_str()?) {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let id = match segments.as_slice() {
        ["reel" | "reels", id] | [_, "videos", id] | [_, "videos", _, id] => (*id).to_owned(),
        ["watch" | "video.php"] | ["watch", "live"] => {
            url.query_pairs().find(|(k, _)| k == "v")?.1.into_owned()
        }
        _ => return None,
    };
    is_id(&id).then(|| Link::new(EntityKind::Track, id))
}

/// Links that only lead to another one.
fn is_short(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host == "fb.watch" || (is_facebook(host) && url.path().starts_with("/share/"))
}

/// Every address of a video leads to the same page.
fn page_url(id: &str) -> String {
    format!("https://www.facebook.com/reel/{id}/")
}

/// The post around a video. A page holds those of further videos too.
fn find_post<'a>(value: &'a Value, id: &str) -> Option<&'a Value> {
    match value {
        Value::Object(fields) => {
            let own = value.pointer("/short_form_video_context/playback_video/id");
            if own.and_then(Value::as_str) == Some(id) {
                return Some(value);
            }
            fields.values().find_map(|v| find_post(v, id))
        }
        Value::Array(items) => items.iter().find_map(|v| find_post(v, id)),
        _ => None,
    }
}

/// Reads the post of the video out of its page.
fn post_of(page: &str, id: &str) -> Result<Value> {
    const OPEN: &str = "<script type=\"application/json\"";
    let mut described = false;
    for script in page.split(OPEN).skip(1) {
        let Some((_, body)) = script.split_once('>') else {
            continue;
        };
        let body = body.split("</script>").next().unwrap_or_default();
        if !body.contains("videoDeliveryLegacyFields") {
            continue;
        }
        described = true;
        let value: Value = serde_json::from_str(body)
            .map_err(|e| Error::parse(ID, format!("invalid page data: {e}")))?;
        if let Some(post) = find_post(&value, id) {
            return Ok(post.clone());
        }
    }
    // The page is the same for a video that is gone and one that is private.
    Err(match described || page.contains("id=\"facebook\"") {
        true => Error::denied(ID, "the video is not public"),
        false => Error::parse(ID, "not a page of a video"),
    })
}

/// When the address stops working: `oe` holds the time in hexadecimal.
fn expiry(url: &str) -> Option<SystemTime> {
    let url = Url::parse(url).ok()?;
    let (_, at) = url.query_pairs().find(|(k, _)| k == "oe")?;
    let seconds = u64::from_str_radix(&at, 16).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = tag.split_once(&format!(" {name}=\""))?;
    rest.split('"').next()
}

/// The streams of one `kind`, as their tags and addresses.
fn streams<'a>(manifest: &'a str, kind: &'a str) -> impl Iterator<Item = (&'a str, String)> {
    let parts = manifest.split("<Representation").skip(1);
    parts.filter_map(move |part| {
        let (tag, body) = part.split_once('>')?;
        if !attribute(tag, "mimeType")?.starts_with(kind) {
            return None;
        }
        let (_, address) = body.split_once("<BaseURL>")?;
        Some((tag, unescape(address.split("</BaseURL>").next()?)))
    })
}

/// The best sound without a picture, as its address and bits a second.
fn sound_of(manifest: &str) -> Option<(String, Option<u32>)> {
    streams(manifest, "audio/")
        .filter_map(|(tag, address)| Some((address, attribute(tag, "bandwidth")?.parse().ok())))
        .max_by_key(|(_, bandwidth)| *bandwidth)
}

fn media(url: String) -> MediaSource {
    let mut source = MediaSource::progressive(ID, url);
    source.expires_at = expiry(&source.url);
    source.container = Container::Mp4;
    source
}

/// The files of a video.
fn files_of(post: &Value) -> Result<&Value> {
    let video = &post["short_form_video_context"]["playback_video"];
    if video["is_live_streaming"].as_bool() == Some(true) {
        return Err(Error::NotPlayable {
            provider: ID,
            found: "a broadcast that is on now".into(),
        });
    }
    Ok(&video["videoDeliveryLegacyFields"])
}

fn no_file() -> Error {
    Error::NotPlayable {
        provider: ID,
        found: "a video without a file".into(),
    }
}

fn picture_of(post: &Value, max_height: Option<u32>) -> Result<VideoSource> {
    let files = files_of(post)?;
    let manifest = files["dash_manifest_xml_string"].as_str();
    let all = manifest.into_iter().flat_map(|m| streams(m, "video/"));
    let all = all.map(|(tag, address)| {
        let number = |name: &str| attribute(tag, name)?.parse().ok();
        let mut video = VideoSource::from(media(address));
        video.codec = picture::codec(attribute(tag, "codecs").unwrap_or_default());
        video.width = number("width");
        video.height = number("height");
        video.bitrate_bps = number("bandwidth");
        video.sound = false;
        video
    });
    // The size of whole files is not said. The large one starts at 720p.
    let mut names = ["browser_native_hd_url", "browser_native_sd_url"];
    if max_height.is_some_and(|lines| lines < 720) {
        names.reverse();
    }
    let whole = || names.iter().find_map(|name| files[name].as_str());
    picture::best(all.collect(), max_height, |video| video)
        .or_else(|| Some(VideoSource::from(media(whole()?.to_owned()))))
        .ok_or_else(no_file)
}

fn source_of(post: &Value) -> Result<MediaSource> {
    let files = files_of(post)?;
    let sound = files["dash_manifest_xml_string"]
        .as_str()
        .and_then(sound_of);
    // Old videos only exist with their picture. The smaller one sounds the same.
    let whole = ["browser_native_sd_url", "browser_native_hd_url"]
        .iter()
        .find_map(|name| files[name].as_str())
        .map(|url| (url.to_owned(), None));
    let (url, bitrate) = sound.or(whole).ok_or_else(no_file)?;
    let mut source = media(url);
    source.codec = Codec::Aac;
    source.bitrate_bps = bitrate;
    Ok(source)
}

/// The song the page recognised in the video, as performer and title.
fn song_of(post: &Value) -> Option<(&str, &str)> {
    let named = post["short_form_video_context"]["track_title"].as_str()?;
    let (artist, title) = named.split_once(" · ")?;
    let (artist, title) = (artist.trim(), title.trim());
    (!artist.is_empty() && !title.is_empty() && title != OWN_SOUND).then_some((artist, title))
}

/// The first line of what was written with the video.
fn caption_of(post: &Value) -> Option<String> {
    let text = post["message"]["text"].as_str()?;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    if line.chars().count() <= LONGEST_TITLE {
        return Some(line.to_owned());
    }
    let cut: String = line.chars().take(LONGEST_TITLE - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

fn track_of(post: &Value, id: &str) -> TrackInfo {
    let context = &post["short_form_video_context"];
    let video = &context["playback_video"];
    let owner = context["video_owner"]["name"].as_str().map(str::to_owned);
    let mut track = match song_of(post) {
        Some((artist, title)) => {
            let mut track = TrackInfo::new(ID, id, page_url(id), title);
            track.artists = vec![artist.to_owned()];
            track.excerpt = true;
            track
        }
        None => {
            let title = caption_of(post)
                .or_else(|| owner.clone())
                .unwrap_or_else(|| "Facebook video".to_owned());
            let mut track = TrackInfo::new(ID, id, page_url(id), title);
            track.artists = owner.into_iter().collect();
            track
        }
    };
    track.duration = video["length_in_second"]
        .as_f64()
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .filter(|d| !d.is_zero());
    track.artwork = video["preferred_thumbnail"]["image"]["uri"]
        .as_str()
        .map(str::to_owned);
    track
}

impl Facebook {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
        }
    }

    /// Without a name, or the header that says somebody opens it, a page comes empty.
    fn open(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .get(url)
            .header(USER_AGENT, AGENT)
            .header(ACCEPT, "text/html")
            .header(ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(HeaderName::from_static("sec-fetch-mode"), "navigate")
    }

    async fn post(&self, id: &str) -> Result<Value> {
        if !is_id(id) {
            return Err(Error::NotFound(format!("{ID}: invalid video id")));
        }
        let page = self.http.text(ID, self.open(&page_url(id))).await?;
        post_of(&page, id)
    }
}

#[async_trait]
impl Provider for Facebook {
    fn trim(&self) {
        self.described.sweep();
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
        let response = self.http.send(ID, self.open(url.as_str())).await?;
        let found = response.url().clone();
        if parse_link(&found).is_none() {
            return Err(Error::denied(ID, "the link leads to no public video"));
        }
        Ok(Some(found))
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let post = self.post(id).await?;
        self.described.keep(id, source_of(&post));
        Ok(track_of(&post, id))
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        source_of(&self.post(&track.id).await?)
    }

    async fn resolve_video(
        &self,
        track: &TrackInfo,
        max_height: Option<u32>,
    ) -> Result<VideoSource> {
        picture_of(&self.post(&track.id).await?, max_height)
    }

    /// Reads a video of Facebook's own page, up since 2014.
    async fn health(&self) -> Result<()> {
        source_of(&self.post("10153231379946729").await?).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VIDEO: &str = "1448931959339701";

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    fn post(id: &str, sound: Option<&str>) -> Value {
        json!({
            "message": { "text": "\n  Live at the harbour  \n#music" },
            "short_form_video_context": {
                "track_title": sound,
                "video_owner": { "name": "Harbour Club" },
                "playback_video": {
                    "id": id,
                    "length_in_second": 25.633,
                    "is_live_streaming": false,
                    "preferred_thumbnail": { "image": { "uri": "https://scontent.example/a.jpg" } },
                    "videoDeliveryLegacyFields": {
                        "dash_manifest_xml_string": concat!(
                            "<MPD><AdaptationSet><Representation id=\"1v\" bandwidth=\"900000\" mimeType=\"video/mp4\">",
                            "<BaseURL>https://video.example/v.mp4?oe=6A000000</BaseURL></Representation></AdaptationSet>",
                            "<AdaptationSet><Representation id=\"2a\" bandwidth=\"48000\" codecs=\"mp4a.40.5\" mimeType=\"audio/mp4\">",
                            "<BaseURL>https://video.example/a.mp4?x=1&amp;oe=6A000000</BaseURL></Representation></AdaptationSet></MPD>"
                        ),
                        "browser_native_sd_url": "https://video.example/sd.mp4?oe=6A000001",
                        "browser_native_hd_url": "https://video.example/hd.mp4",
                    },
                },
            },
        })
    }

    fn page(posts: &[Value]) -> String {
        format!(
            "<html id=\"facebook\"><script type=\"application/json\" data-sjs>{{\"a\":1}}</script>\
             <script type=\"application/json\" nonce=\"x\">{}</script></html>",
            json!({ "require": [[{ "data": posts }]] })
        )
    }

    #[test]
    fn parses_links() {
        for url in [
            format!("https://www.facebook.com/reel/{VIDEO}/?mibextid=abc"),
            format!("https://m.facebook.com/reel/{VIDEO}"),
            format!("https://www.facebook.com/some.page/videos/{VIDEO}/"),
            format!("https://www.facebook.com/some.page/videos/a-song-live/{VIDEO}/"),
            format!("https://web.facebook.com/watch/?v={VIDEO}&ref=sharing"),
            format!("https://facebook.com/watch/live/?ref=x&v={VIDEO}"),
            format!("https://www.facebook.com/video.php?v={VIDEO}"),
        ] {
            assert_eq!(
                link(&url),
                Some(Link::new(EntityKind::Track, VIDEO)),
                "{url}"
            );
        }
        for url in [
            "https://www.facebook.com/some.page",
            "https://www.facebook.com/some.page/posts/1448931959339701",
            "https://www.facebook.com/reel/abc",
            "https://www.facebook.com/watch/",
            "https://notfacebook.com/reel/1448931959339701",
            "https://www.facebook.com/share/r/1AbCdEf/",
        ] {
            assert_eq!(link(url), None, "{url}");
        }
    }

    #[test]
    fn follows_only_short_links() {
        let short = |url: &str| is_short(&Url::parse(url).unwrap());
        assert!(short("https://fb.watch/aBcD123/"));
        assert!(short("https://www.facebook.com/share/v/1AbCdEf/"));
        assert!(!short("https://www.facebook.com/some.page"));
        assert!(!short("https://fb.watch.example.com/x"));
    }

    #[test]
    fn a_recognised_song_is_named_and_marked_as_a_part_of_it() {
        let page = page(&[post(VIDEO, Some("Mira Vale · Quiet Harbour"))]);
        let track = track_of(&post_of(&page, VIDEO).unwrap(), VIDEO);
        assert_eq!(track.title, "Quiet Harbour");
        assert_eq!(track.artists, ["Mira Vale"]);
        assert!(track.excerpt);
        assert_eq!(track.duration, Some(Duration::from_millis(25_633)));
        assert_eq!(track.url, format!("https://www.facebook.com/reel/{VIDEO}/"));
        assert!(track.artwork.is_some());
    }

    #[test]
    fn other_sound_goes_by_its_caption_and_page() {
        for sound in [
            None,
            Some("Harbour Club · Original audio"),
            Some("Harbour Club"),
        ] {
            let track = track_of(&post(VIDEO, sound), VIDEO);
            assert_eq!(track.title, "Live at the harbour");
            assert_eq!(track.artists, ["Harbour Club"]);
            assert!(!track.excerpt);
        }
        let mut silent = post(VIDEO, None);
        silent["message"] = Value::Null;
        assert_eq!(track_of(&silent, VIDEO).title, "Harbour Club");
        silent["message"] = json!({ "text": "é".repeat(300) });
        assert_eq!(
            track_of(&silent, VIDEO).title.chars().count(),
            LONGEST_TITLE
        );
    }

    #[test]
    fn the_video_asked_for_is_taken_and_not_the_next_one() {
        let posts = [
            post("793109323417609", Some("Somebody · Else")),
            post(VIDEO, Some("Mira Vale · Quiet Harbour")),
        ];
        let found = post_of(&page(&posts), VIDEO).unwrap();
        assert_eq!(track_of(&found, VIDEO).title, "Quiet Harbour");
    }

    #[test]
    fn a_page_without_the_video_says_why() {
        let others = page(&[post("793109323417609", None)]);
        for page in [others.as_str(), "<html id=\"facebook\"></html>"] {
            let error = post_of(page, VIDEO).unwrap_err();
            assert!(matches!(error, Error::AccessDenied { .. }), "{error}");
        }
        let error = post_of("<html>Bad gateway</html>", VIDEO).unwrap_err();
        assert!(matches!(error, Error::Parse { .. }), "{error}");
    }

    #[test]
    fn the_picture_has_no_sound_unless_it_is_in_a_whole_file() {
        let mut post = post(VIDEO, None);
        let picture = picture_of(&post, None).unwrap();
        assert_eq!(picture.url, "https://video.example/v.mp4?oe=6A000000");
        assert_eq!(picture.bitrate_bps, Some(900_000));
        assert!(!picture.sound);

        let video = &mut post["short_form_video_context"]["playback_video"];
        video["videoDeliveryLegacyFields"]["dash_manifest_xml_string"] = Value::Null;
        for (lines, name) in [(None, "hd"), (Some(1080), "hd"), (Some(480), "sd")] {
            let whole = picture_of(&post, lines).unwrap();
            assert!(whole.url.contains(name) && whole.sound, "{lines:?}");
        }
    }

    #[test]
    fn the_sound_is_taken_without_its_picture_where_it_exists() {
        let mut post = post(VIDEO, None);
        let source = source_of(&post).unwrap();
        assert_eq!(source.url, "https://video.example/a.mp4?x=1&oe=6A000000");
        assert_eq!(source.bitrate_bps, Some(48_000));
        assert_eq!(
            (source.container, source.codec),
            (Container::Mp4, Codec::Aac)
        );
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(0x6A00_0000);
        assert_eq!(source.expires_at, Some(at));

        let video = &mut post["short_form_video_context"]["playback_video"];
        video["videoDeliveryLegacyFields"]["dash_manifest_xml_string"] = Value::Null;
        assert_eq!(
            source_of(&post).unwrap().url,
            "https://video.example/sd.mp4?oe=6A000001"
        );
        let video = &mut post["short_form_video_context"]["playback_video"];
        video["is_live_streaming"] = json!(true);
        assert!(matches!(source_of(&post), Err(Error::NotPlayable { .. })));
    }

    #[tokio::test]
    async fn a_described_video_is_not_looked_up_again() {
        let provider = Facebook::new(&ProviderContext::offline());
        let post = post(VIDEO, None);
        provider.described.keep(VIDEO, source_of(&post));
        let track = track_of(&post, VIDEO);
        assert!(provider.resolve_audio(&track).await.is_ok());
        assert!(provider.resolve_audio(&track).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_public_videos_and_a_missing_one() {
        let p = Facebook::new(&ProviderContext {
            http: Http::new(Duration::from_secs(30), 4, 8 << 20, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        p.health().await.unwrap();
        let video = p.track("1448931959339701").await.unwrap();
        let source = p.resolve_audio(&video).await.unwrap();
        assert!(source.expires_at.is_some() && source.bitrate_bps.is_some());
        let missing = p.track("1000000000000001").await;
        assert!(matches!(missing, Err(Error::AccessDenied { .. })));
    }
}
