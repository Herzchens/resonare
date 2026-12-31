//! Bilibili videos and the audio zone through the web API. Anonymous DASH audio
//! needs a `Referer`; paid and members-only items are refused.
//!
//! Track ids: `BVxxxxxxxxxx`, `BVxxxxxxxxxx:2` (page), `au123` (audio zone).
//! Collection ids: `am123` (audio menu), `ml123` (favourites),
//! `season:mid:id` (video season).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use md5::{Digest, Md5};
use reqwest::header::{COOKIE, HeaderValue, RANGE, REFERER, USER_AGENT};
use serde_json::Value;
use url::Url;

use crate::cache::{Bounded, json_weight};
use crate::config::{CacheSettings, ResonareConfig};
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider, SearchHit, SearchRequest};
use crate::providers::{ProviderContext, picture};
use crate::types::{
    Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo, VideoSource,
};

const ID: ProviderId = ProviderId::Bilibili;
const API: &str = "https://api.bilibili.com";
const AUDIO_API: &str = "https://www.bilibili.com/audio/music-service-c/web";
const SITE: &str = "https://www.bilibili.com/";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const PREVIEW_TOLERANCE: Duration = Duration::from_secs(10);
/// `getMixinKey` permutation of the web player.
const MIXIN: [usize; 32] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13,
];

pub struct Bilibili {
    http: Http,
    config: Arc<ResonareConfig>,
    api: String,
    wbi_key: Bounded<(), String>,
    visitor: Bounded<(), String>,
    /// `view` replies: a link is described and then played from the same one.
    views: Bounded<String, Arc<Value>>,
}

impl Bilibili {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            config: ctx.config.clone(),
            api: API.to_owned(),
            wbi_key: Bounded::new(CacheSettings::new(3600, 1), |_, v| v.len()),
            visitor: Bounded::new(CacheSettings::new(86_400, 1), |_, v| v.len()),
            // Those of a long series run to megabytes.
            views: Bounded::new(CacheSettings::new(120, 32).within(4 << 20), |_, view| {
                json_weight(view)
            }),
        }
    }

    fn user_cookie(&self) -> Option<&str> {
        self.config
            .credentials
            .bilibili_cookie
            .as_deref()
            .filter(|c| !c.trim().is_empty())
    }

    /// A request as any visitor makes it: the account cookie, or else the
    /// anonymous device id on API calls, which are refused without one.
    async fn send(&self, url: &str) -> Result<Value> {
        let visitor = match self.user_cookie().is_none() && url.starts_with(&self.api) {
            true => Some(self.visitor_cookie().await?),
            false => None,
        };
        self.send_with(url, visitor.as_deref()).await
    }

    async fn send_with(&self, url: &str, cookie: Option<&str>) -> Result<Value> {
        let mut request = self
            .http
            .get(url)
            .header(USER_AGENT, AGENT)
            .header(REFERER, SITE);
        // The account cookie wins over the anonymous visitor cookie.
        if let Some(cookie) = self.user_cookie().or(cookie) {
            let mut value = HeaderValue::from_str(cookie)
                .map_err(|_| Error::auth(ID, "bilibili_cookie is not a valid header value"))?;
            value.set_sensitive(true);
            request = request.header(COOKIE, value);
        }
        self.http
            .json(ID, request)
            .await
            .map_err(|error| match error {
                // 412 is the site's risk control.
                Error::Unavailable { reason, .. } if reason == "HTTP 412" => {
                    Error::unavailable(ID, "refused by the site's risk control (HTTP 412)")
                }
                other => other,
            })
    }

    /// GET returning the `data` member of a successful envelope.
    async fn api(&self, base: &str, query: &[(&str, &str)]) -> Result<Value> {
        let url = Url::parse_with_params(base, query)
            .map_err(|_| Error::parse(ID, "invalid request URL"))?;
        let url = if query.is_empty() { base } else { url.as_str() };
        data(self.send(url).await?)
    }

    async fn wbi_key(&self) -> Result<String> {
        self.wbi_key
            .get_or_try((), async {
                // `nav` answers "not logged in" but still carries the keys.
                let value = self
                    .send(&format!("{}/x/web-interface/nav", self.api))
                    .await?;
                let images = &value["data"]["wbi_img"];
                let stem = |field: &str| {
                    images[field]
                        .as_str()
                        .and_then(|u| u.rsplit('/').next())
                        .and_then(|f| f.split('.').next())
                };
                match (stem("img_url"), stem("sub_url")) {
                    (Some(img), Some(sub)) => mixin_key(img, sub)
                        .ok_or_else(|| Error::parse(ID, "unexpected signing keys")),
                    _ => Err(Error::parse(ID, "missing signing keys")),
                }
            })
            .await
    }

    async fn signed(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let key = self.wbi_key().await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let query = sign(params, &key, now);
        let result = data(self.send(&format!("{}{path}?{query}", self.api)).await?);
        if matches!(result, Err(Error::AccessDenied { .. })) {
            // Keys rotate daily; refetch on the next call.
            self.wbi_key.invalidate(&());
        }
        result
    }

    async fn video(&self, bvid: &str) -> Result<Arc<Value>> {
        self.views
            .get_or_try(bvid.to_owned(), async {
                self.fetch_video(bvid).await.map(Arc::new)
            })
            .await
    }

    async fn fetch_video(&self, bvid: &str) -> Result<Value> {
        let field = if bvid.starts_with("BV") {
            "bvid"
        } else {
            "aid"
        };
        let value = bvid.strip_prefix("av").unwrap_or(bvid);
        self.signed("/x/web-interface/wbi/view", &[(field, value)])
            .await
    }

    async fn audio_info(&self, sid: &str) -> Result<Value> {
        self.api(&format!("{AUDIO_API}/song/info"), &[("sid", sid)])
            .await
    }

    /// The anonymous device id search expects, issued by a public endpoint.
    async fn visitor_cookie(&self) -> Result<String> {
        self.visitor
            .get_or_try((), async {
                let url = format!("{}/x/frontend/finger/spi", self.api);
                let data = data(self.send_with(&url, None).await?)?;
                data["b_3"]
                    .as_str()
                    .map(|b3| format!("buvid3={b3}"))
                    .ok_or_else(|| Error::parse(ID, "missing visitor id"))
            })
            .await
    }

    async fn video_audio(&self, bvid: &str, page: usize) -> Result<MediaSource> {
        let (play, full) = self.playurl(bvid, page, &[]).await?;
        let source = media_from_playurl(&play, full)?;
        let others = best_audio(&play).map(mirrors).unwrap_or_default();
        self.streamable(source, others).await
    }

    /// Where the streams of a video are, and how long it is.
    async fn playurl(
        &self,
        bvid: &str,
        page: usize,
        extra: &[(&str, &str)],
    ) -> Result<(Value, Option<Duration>)> {
        let video = self.video(bvid).await?;
        check_rights(&video)?;
        let part = &video["pages"][page - 1];
        let cid = part["cid"]
            .as_u64()
            .ok_or_else(|| Error::NotFound(format!("{ID}: no such page")))?
            .to_string();
        let bvid = text(&video["bvid"]).ok_or_else(|| Error::parse(ID, "video without bvid"))?;
        let mut query = vec![("bvid", bvid.as_str()), ("cid", &cid), ("fnval", "16")];
        query.extend_from_slice(extra);
        let play = self.signed("/x/player/wbi/playurl", &query).await?;
        Ok((play, part["duration"].as_u64().map(Duration::from_secs)))
    }

    /// The first address that serves an open-ended range, which is how a
    /// player reads. Some mirrors answer bounded ranges only and refuse that.
    async fn streamable(&self, source: MediaSource, others: Vec<String>) -> Result<MediaSource> {
        if others.is_empty() {
            return Ok(source);
        }
        let mut refused = None;
        for url in std::iter::once(source.url.clone()).chain(others).take(3) {
            let mut request = self.http.get(&url).header(RANGE, "bytes=0-");
            for (name, value) in &source.headers {
                request = request.header(name, value);
            }
            match self.http.send_media(ID, request).await {
                Ok(_) => {
                    let mut chosen = stream(&url);
                    chosen.bitrate_bps = source.bitrate_bps;
                    chosen.content_length = source.content_length;
                    return Ok(chosen);
                }
                Err(error) => refused = Some(error),
            }
        }
        Err(Error::unavailable(
            ID,
            format!(
                "no mirror delivers the stream: {}",
                refused.map_or_else(String::new, |e| e.to_string())
            ),
        ))
    }

    async fn zone_audio(&self, sid: &str) -> Result<MediaSource> {
        let data = self
            .api(&format!("{AUDIO_API}/url"), &[("sid", sid)])
            .await?;
        self.zone_source(&data).await
    }

    async fn zone_source(&self, data: &Value) -> Result<MediaSource> {
        let others = data["cdns"].as_array().into_iter().flatten().skip(1);
        let others = others.filter_map(|u| u.as_str().map(str::to_owned));
        let source = media_from_zone(data)?;
        self.streamable(source, others.collect()).await
    }
}

/// Unwraps `{code, data}`.
fn data(mut value: Value) -> Result<Value> {
    match value["code"].as_i64() {
        Some(0) => {}
        Some(-404 | 62002 | 62004 | 7_201_006 | 11010) => {
            return Err(Error::NotFound(format!("{ID}: no such item")));
        }
        Some(-101) => return Err(Error::auth(ID, "login required")),
        Some(-403 | -10403 | 62012 | 11011) => {
            return Err(Error::denied(ID, "private or restricted item"));
        }
        Some(-352 | -412 | -509 | -799) => {
            return Err(Error::RateLimited {
                provider: ID,
                retry_after: None,
            });
        }
        Some(code) => return Err(Error::unavailable(ID, format!("API code {code}"))),
        None => return Err(Error::parse(ID, "response without code")),
    }
    let data = value["data"].take();
    if data["v_voucher"].is_string() {
        // A human verification challenge; it is not worked around.
        return Err(Error::denied(ID, "verification challenge required"));
    }
    if data.is_null() {
        return Err(Error::NotFound(format!("{ID}: no data")));
    }
    Ok(data)
}

fn mixin_key(img: &str, sub: &str) -> Option<String> {
    let lookup: Vec<char> = img.chars().chain(sub.chars()).collect();
    MIXIN.iter().map(|&i| lookup.get(i).copied()).collect()
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            // The server drops these before verifying.
            b'!' | b'\'' | b'(' | b')' | b'*' => {}
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// WBI signature: md5 over the sorted query followed by the mixin key.
fn sign(params: &[(&str, &str)], key: &str, timestamp: u64) -> String {
    let timestamp = timestamp.to_string();
    let mut all: Vec<(&str, &str)> = params.to_vec();
    all.push(("wts", &timestamp));
    all.sort_unstable();
    let query = all
        .iter()
        .map(|(k, v)| format!("{k}={}", encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let digest = Md5::digest(format!("{query}{key}"));
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{query}&w_rid={hex}")
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn artwork(v: &Value) -> Option<String> {
    let url = text(v)?;
    Some(if let Some(rest) = url.strip_prefix("http://") {
        format!("https://{rest}")
    } else if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url
    })
}

/// Search titles carry highlight tags and HTML entities.
fn clean_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut rest = title;
    while let Some(start) = rest.find("<em") {
        out.push_str(&rest[..start]);
        rest = rest[start..]
            .find('>')
            .map_or("", |end| &rest[start + end + 1..]);
    }
    out.push_str(rest);
    out.replace("</em>", "")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Seconds as a number, or `m:ss` as search returns it.
fn duration_of(v: &Value) -> Option<Duration> {
    let seconds = v.as_u64().or_else(|| {
        v.as_str()?.split(':').try_fold(0u64, |total, part| {
            total.checked_mul(60)?.checked_add(part.parse().ok()?)
        })
    })?;
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

fn video_url(bvid: &str, page: usize) -> String {
    if page > 1 {
        format!("{SITE}video/{bvid}?p={page}")
    } else {
        format!("{SITE}video/{bvid}")
    }
}

/// Video entries of view, related, favourites, season and search responses.
fn video_from(v: &Value) -> Option<TrackInfo> {
    let bvid = text(&v["bvid"]).filter(|b| is_bvid(b))?;
    let title = clean_title(v["title"].as_str()?);
    let mut track = TrackInfo::new(ID, &bvid, video_url(&bvid, 1), title);
    track.artists = text(&v["owner"]["name"])
        .or_else(|| text(&v["upper"]["name"]))
        .or_else(|| text(&v["author"]))
        .into_iter()
        .collect();
    track.duration = duration_of(&v["duration"]);
    track.artwork = artwork(&v["pic"]).or_else(|| artwork(&v["cover"]));
    track.popularity = v["stat"]["view"]
        .as_u64()
        .or_else(|| v["cnt_info"]["play"].as_u64())
        .or_else(|| v["play"].as_u64());
    Some(track)
}

fn audio_from(v: &Value) -> Option<TrackInfo> {
    let sid = v["id"].as_u64()?;
    let mut track = TrackInfo::new(
        ID,
        format!("au{sid}"),
        format!("{SITE}audio/au{sid}"),
        text(&v["title"])?,
    );
    track.artists = text(&v["author"])
        .or_else(|| text(&v["uname"]))
        .into_iter()
        .collect();
    track.duration = duration_of(&v["duration"]);
    track.artwork = artwork(&v["cover"]);
    track.popularity = v["statistic"]["play"].as_u64();
    Some(track)
}

fn check_rights(video: &Value) -> Result<()> {
    let rights = &video["rights"];
    if ["pay", "ugc_pay", "arc_pay"]
        .iter()
        .any(|key| rights[*key] == 1)
        || video["is_upower_exclusive"] == true
    {
        return Err(Error::denied(ID, "paid or supporters-only video"));
    }
    Ok(())
}

fn stream(url: &str) -> MediaSource {
    let mut source = MediaSource::progressive(ID, url);
    source.expires_at = Url::parse(url).ok().and_then(|u| {
        let (_, value) = u.query_pairs().find(|(k, _)| k == "deadline")?;
        UNIX_EPOCH.checked_add(Duration::from_secs(value.parse().ok()?))
    });
    source.headers = vec![
        ("User-Agent".into(), AGENT.into()),
        ("Referer".into(), SITE.into()),
    ];
    source.container = Container::Mp4;
    source.codec = Codec::Aac;
    source
}

fn whole(play: &Value, full: Option<Duration>) -> Result<()> {
    let served = play["timelength"].as_u64().map(Duration::from_millis);
    match (served, full) {
        (Some(served), Some(full)) if served + PREVIEW_TOLERANCE < full => {
            Err(Error::denied(ID, "only a preview is offered"))
        }
        _ => Ok(()),
    }
}

fn best_audio(play: &Value) -> Option<&Value> {
    let all = play["dash"]["audio"].as_array().into_iter().flatten();
    all.max_by_key(|a| a["bandwidth"].as_u64())
}

fn address(stream: &Value) -> Result<&str> {
    stream["baseUrl"]
        .as_str()
        .or_else(|| stream["base_url"].as_str())
        .ok_or_else(|| Error::parse(ID, "stream without URL"))
}

/// The best picture of at most `max_height` lines, and its backup addresses.
fn picture_from_playurl(
    play: &Value,
    full: Option<Duration>,
    max_height: Option<u32>,
) -> Result<(VideoSource, Vec<String>)> {
    whole(play, full)?;
    let number = |v: &Value| v.as_u64().and_then(|n| n.try_into().ok());
    let mut all = Vec::new();
    for entry in play["dash"]["video"].as_array().into_iter().flatten() {
        let mut video = VideoSource::from(stream(address(entry)?));
        video.codec = picture::codec(entry["codecs"].as_str().unwrap_or_default());
        video.width = number(&entry["width"]);
        video.height = number(&entry["height"]);
        video.bitrate_bps = number(&entry["bandwidth"]);
        video.sound = false;
        all.push((video, entry));
    }
    match picture::best(all, max_height, |(video, _)| video) {
        Some((video, entry)) => Ok((video, mirrors(entry))),
        None => Ok((VideoSource::from(single_file(play)?), Vec::new())),
    }
}

fn media_from_playurl(play: &Value, full: Option<Duration>) -> Result<MediaSource> {
    whole(play, full)?;
    if let Some(audio) = best_audio(play) {
        let mut source = stream(address(audio)?);
        source.bitrate_bps = audio["bandwidth"]
            .as_u64()
            .and_then(|b| u32::try_from(b).ok());
        return Ok(source);
    }
    single_file(play)
}

fn single_file(play: &Value) -> Result<MediaSource> {
    // Old uploads only have a single muxed MP4.
    match play["durl"].as_array().map(Vec::as_slice) {
        Some([only])
            if play["format"]
                .as_str()
                .is_some_and(|f| f.starts_with("mp4")) =>
        {
            let url = only["url"]
                .as_str()
                .ok_or_else(|| Error::parse(ID, "stream without URL"))?;
            let mut source = stream(url);
            source.content_length = only["size"].as_u64();
            Ok(source)
        }
        Some(_) => Err(Error::Unsupported(format!("{ID} segmented legacy video"))),
        None => Err(Error::denied(ID, "no stream offered")),
    }
}

/// The backup addresses of a stream.
fn mirrors(stream: &Value) -> Vec<String> {
    let others = stream["backupUrl"].as_array();
    let others = others.or_else(|| stream["backup_url"].as_array());
    others
        .into_iter()
        .flatten()
        .filter_map(|u| u.as_str().map(str::to_owned))
        .collect()
}

fn media_from_zone(data: &Value) -> Result<MediaSource> {
    // Type -1 is the trial clip of a paid song.
    if data["type"] == -1 {
        return Err(Error::denied(ID, "only a trial clip is available"));
    }
    let url = data["cdns"][0]
        .as_str()
        .ok_or_else(|| Error::denied(ID, "no stream offered"))?;
    let mut source = stream(url);
    source.content_length = data["size"].as_u64();
    Ok(source)
}

fn is_bvid(s: &str) -> bool {
    s.len() == 12 && s.starts_with("BV") && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The id of a video as this module writes it. Pages accept either case.
fn video_id(s: &str) -> Option<String> {
    let (prefix, rest) = s.split_at_checked(2)?;
    let id = if prefix.eq_ignore_ascii_case("BV") {
        format!("BV{rest}")
    } else {
        format!("{}{rest}", prefix.to_ascii_lowercase())
    };
    (is_bvid(&id) || prefixed(&id, "av").is_some()).then_some(id)
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn prefixed<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.strip_prefix(prefix).filter(|rest| is_numeric(rest))
}

enum TrackRef<'a> {
    Video { id: &'a str, page: usize },
    Audio(&'a str),
}

fn track_ref(id: &str) -> Result<TrackRef<'_>> {
    if let Some(sid) = prefixed(id, "au") {
        return Ok(TrackRef::Audio(sid));
    }
    let (video, page) = match id.split_once(':') {
        Some((video, page)) => (video, page.parse().ok().filter(|p| *p > 0)),
        None => (id, Some(1)),
    };
    match page {
        Some(page) if is_bvid(video) || prefixed(video, "av").is_some() => {
            Ok(TrackRef::Video { id: video, page })
        }
        _ => Err(Error::NotFound(format!("{ID}: invalid id"))),
    }
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(
        host,
        "bilibili.com"
            | "www.bilibili.com"
            | "m.bilibili.com"
            | "player.bilibili.com"
            | "space.bilibili.com"
    ) {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let given = |name: &str| {
        let mut pairs = url.query_pairs();
        pairs.find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
    };
    let query = |name: &str| given(name).filter(|v| is_numeric(v));
    let playlist = |id: String| Some(Link::new(EntityKind::Playlist, id));
    if host == "space.bilibili.com" {
        return match segments.as_slice() {
            [.., _, "favlist"] => playlist(format!("ml{}", query("fid")?)),
            [.., mid, "channel", "collectiondetail"] if is_numeric(mid) => {
                playlist(format!("season:{mid}:{}", query("sid")?))
            }
            [.., mid, "channel", "seriesdetail"] if is_numeric(mid) => {
                playlist(format!("series:{mid}:{}", query("sid")?))
            }
            [.., mid, "lists", sid] if is_numeric(mid) && is_numeric(sid) => {
                match given("type").as_deref() {
                    None | Some("season") => playlist(format!("season:{mid}:{sid}")),
                    Some("series") => playlist(format!("series:{mid}:{sid}")),
                    Some(_) => None,
                }
            }
            _ => None,
        };
    }
    // An id says itself what it is of. The pages around it are many and come
    // in several languages, so the rest of the path is not looked at.
    let of = |prefix| {
        let mut ids = segments.iter().filter(|s| prefixed(s, prefix).is_some());
        ids.next().map(|s| (*s).to_owned())
    };
    if let Some(list) = of("ml").or_else(|| of("am")) {
        return playlist(list);
    }
    if let Some(song) = of("au") {
        return Some(Link::new(EntityKind::Track, song));
    }
    let id = segments
        .iter()
        .find_map(|s| video_id(s))
        .or_else(|| video_id(&given("bvid")?))
        .or_else(|| Some(format!("av{}", query("aid")?)))?;
    let page = query("p").or_else(|| query("page"));
    let id = match page.filter(|p| p != "1" && p != "0") {
        Some(page) => format!("{id}:{page}"),
        None => id,
    };
    Some(Link::new(EntityKind::Video, id))
}

#[async_trait]
impl Provider for Bilibili {
    fn trim(&self) {
        self.wbi_key.sweep();
        self.visitor.sweep();
        self.views.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            search_albums: false,
            search_artists: false,
            search_playlists: false,
            collections: true,
            audio: true,
            video: true,
            related: true,
            requires_auth: false,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn expand_url(&self, url: &Url) -> Result<Option<Url>> {
        if !matches!(url.host_str(), Some("b23.tv" | "bili2233.cn")) {
            return Ok(None);
        }
        let request = self.http.get(url.as_str()).header(USER_AGENT, AGENT);
        let response = self.http.send(ID, request).await?;
        Ok(Some(response.url().clone()))
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        if !matches!(request.kind, EntityKind::Track | EntityKind::Video) {
            return Err(Error::Unsupported(format!(
                "{ID} {:?} search",
                request.kind
            )));
        }
        let url = Url::parse_with_params(
            &format!("{}/x/web-interface/search/type", self.api),
            &[
                ("search_type", "video"),
                ("keyword", &request.query),
                ("page", "1"),
            ],
        )
        .map_err(|_| Error::parse(ID, "invalid request URL"))?;
        let found = data(self.send(url.as_str()).await?)?;
        Ok(found["result"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["type"] == "video" && v["is_pay"] != 1)
            .filter_map(video_from)
            .take(request.limit)
            .map(SearchHit::track)
            .collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        match track_ref(id)? {
            TrackRef::Audio(sid) => audio_from(&self.audio_info(sid).await?)
                .ok_or_else(|| Error::parse(ID, "incomplete audio entry")),
            TrackRef::Video { id: video, page } => {
                let value = self.video(video).await?;
                let mut track =
                    video_from(&value).ok_or_else(|| Error::parse(ID, "incomplete video"))?;
                let pages = value["pages"].as_array().map_or(0, Vec::len);
                if pages > 1 || page > 1 {
                    let part = &value["pages"][page - 1];
                    if part.is_null() {
                        return Err(Error::NotFound(format!("{ID}: no such page")));
                    }
                    // The part name identifies the recording within the upload.
                    if let Some(name) = text(&part["part"]) {
                        track.album = Some(std::mem::replace(&mut track.title, name));
                    }
                    track.duration = duration_of(&part["duration"]);
                    track.url = video_url(&track.id, page);
                }
                track.id = id.to_owned();
                Ok(track)
            }
        }
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let id = link.id.as_str();
        let (url, title, author, artwork_url, mut tracks, total, more) =
            if let Some(menu) = prefixed(id, "am") {
                let info = self
                    .api(&format!("{AUDIO_API}/menu/info"), &[("sid", menu)])
                    .await?;
                let mut tracks = Vec::new();
                let mut total = 0;
                let mut page = 1;
                while tracks.len() < limit {
                    let number = page.to_string();
                    let songs = self
                        .api(
                            &format!("{AUDIO_API}/song/of-menu"),
                            &[("sid", menu), ("pn", &number), ("ps", "100")],
                        )
                        .await?;
                    total = songs["totalSize"].as_u64().unwrap_or_default() as usize;
                    let before = tracks.len();
                    tracks.extend(
                        songs["data"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(audio_from),
                    );
                    if tracks.len() == before || page >= songs["pageCount"].as_u64().unwrap_or(1) {
                        break;
                    }
                    page += 1;
                }
                (
                    format!("{SITE}audio/{id}"),
                    text(&info["title"]),
                    text(&info["uname"]),
                    artwork(&info["cover"]),
                    tracks,
                    Some(total),
                    false,
                )
            } else if let Some(media) = prefixed(id, "ml") {
                let mut tracks = Vec::new();
                let mut info = Value::Null;
                let mut page = 1u32;
                let mut more = true;
                while more && tracks.len() < limit {
                    let number = page.to_string();
                    let mut list = self
                        .api(
                            &format!("{}/x/v3/fav/resource/list", self.api),
                            &[
                                ("media_id", media),
                                ("pn", &number),
                                ("ps", "20"),
                                ("platform", "web"),
                            ],
                        )
                        .await?;
                    more = list["has_more"] == true;
                    tracks.extend(
                        list["medias"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            // Type 2 is a video; deleted entries keep attr != 0.
                            .filter(|m| m["type"] == 2 && m["attr"].as_u64().unwrap_or(0) & 1 == 0)
                            .filter_map(video_from),
                    );
                    info = list["info"].take();
                    page += 1;
                }
                (
                    format!("{SITE}medialist/detail/{id}"),
                    text(&info["title"]),
                    text(&info["upper"]["name"]),
                    artwork(&info["cover"]),
                    tracks,
                    info["media_count"].as_u64().map(|c| c as usize),
                    more,
                )
            } else if let Some((mid, series)) = id
                .strip_prefix("series:")
                .and_then(|rest| rest.split_once(':'))
                .filter(|(m, s)| is_numeric(m) && is_numeric(s))
            {
                let info = self
                    .api(
                        &format!("{}/x/series/series", self.api),
                        &[("series_id", series)],
                    )
                    .await?;
                let mut tracks = Vec::new();
                let mut page = 1u32;
                let mut total = 0;
                while tracks.len() < limit {
                    let number = page.to_string();
                    let list = self
                        .api(
                            &format!("{}/x/series/archives", self.api),
                            &[
                                ("mid", mid),
                                ("series_id", series),
                                ("pn", &number),
                                ("ps", "30"),
                            ],
                        )
                        .await?;
                    total = list["page"]["total"].as_u64().unwrap_or_default() as usize;
                    let before = tracks.len();
                    tracks.extend(
                        list["archives"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(video_from),
                    );
                    if tracks.len() == before || tracks.len() >= total {
                        break;
                    }
                    page += 1;
                }
                (
                    format!("https://space.bilibili.com/{mid}/lists/{series}?type=series"),
                    text(&info["meta"]["name"]),
                    None,
                    artwork(&info["meta"]["cover"]),
                    tracks,
                    Some(total),
                    false,
                )
            } else {
                let (mid, season) = id
                    .strip_prefix("season:")
                    .and_then(|rest| rest.split_once(':'))
                    .filter(|(m, s)| is_numeric(m) && is_numeric(s))
                    .ok_or_else(|| Error::NotFound(format!("{ID}: invalid collection id")))?;
                let mut tracks = Vec::new();
                let mut meta = Value::Null;
                let mut page = 1u32;
                let mut total = 0;
                while tracks.len() < limit {
                    let number = page.to_string();
                    let mut list = self
                        .api(
                            &format!("{}/x/polymer/web-space/seasons_archives_list", self.api),
                            &[
                                ("mid", mid),
                                ("season_id", season),
                                ("page_num", &number),
                                ("page_size", "30"),
                            ],
                        )
                        .await?;
                    total = list["page"]["total"].as_u64().unwrap_or_default() as usize;
                    let before = tracks.len();
                    tracks.extend(
                        list["archives"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(video_from),
                    );
                    meta = list["meta"].take();
                    if tracks.len() == before || tracks.len() >= total {
                        break;
                    }
                    page += 1;
                }
                (
                    format!("https://space.bilibili.com/{mid}/lists/{season}?type=season"),
                    text(&meta["name"]),
                    None,
                    artwork(&meta["cover"]),
                    tracks,
                    Some(total),
                    false,
                )
            };
        let found = tracks.len();
        tracks.truncate(limit);
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Playlist,
            id: link.id.clone(),
            url,
            title: title.ok_or_else(|| Error::parse(ID, "missing title"))?,
            author,
            artwork: artwork_url,
            truncated: more
                || found > tracks.len()
                || total.is_some_and(|t| t > found && found >= limit),
            total,
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        match track_ref(&track.id)? {
            TrackRef::Audio(sid) => self.zone_audio(sid).await,
            TrackRef::Video { id, page } => self.video_audio(id, page).await,
        }
    }

    async fn resolve_video(
        &self,
        track: &TrackInfo,
        max_height: Option<u32>,
    ) -> Result<VideoSource> {
        let TrackRef::Video { id, page } = track_ref(&track.id)? else {
            return Err(Error::NotPlayable {
                provider: ID,
                found: "a song without a picture".into(),
            });
        };
        // Large pictures are only listed when asked for.
        let (play, full) = self
            .playurl(id, page, &[("qn", "120"), ("fourk", "1")])
            .await?;
        let (video, others) = picture_from_playurl(&play, full, max_height)?;
        let media = self.streamable(stream(&video.url), others).await?;
        Ok(VideoSource {
            url: media.url,
            expires_at: media.expires_at,
            ..video
        })
    }

    async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
        let TrackRef::Video { id, .. } = track_ref(&seed.id)? else {
            return Err(Error::Unsupported(format!("{ID} audio zone related")));
        };
        let field = if id.starts_with("BV") { "bvid" } else { "aid" };
        let value = id.strip_prefix("av").unwrap_or(id);
        let list = self
            .api(
                &format!("{}/x/web-interface/archive/related", self.api),
                &[(field, value)],
            )
            .await?;
        Ok(list
            .as_array()
            .ok_or_else(|| Error::parse(ID, "related is not a list"))?
            .iter()
            .filter_map(video_from)
            .take(limit)
            .collect())
    }

    async fn health(&self) -> Result<()> {
        self.video("BV1Yt411u7UD").await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type Seen = Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// A stand-in for the API and its mirrors. Records each path with the
    /// cookie and range sent.
    fn site(status_of_view: &'static str) -> (String, Seen) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (seen, own) = (Seen::default(), base.clone());
        let seen_by_server = seen.clone();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let mut buffer = [0; 4096];
                let read = socket.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let path = path.split('?').next().unwrap_or_default().to_owned();
                let header = |name: &str| {
                    request
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix(name).map(str::to_owned))
                        .unwrap_or_default()
                };
                let sent = format!("{}{}", header("cookie: "), header("range: "));
                seen_by_server.lock().unwrap().push((path.clone(), sent));
                let (status, body) = match path.as_str() {
                    "/x/frontend/finger/spi" => {
                        ("200 OK", json!({"code":0,"data":{"b_3":"visitor"}}))
                    }
                    "/x/web-interface/nav" => (
                        "200 OK",
                        json!({"code":-101,"data":{"wbi_img":{
                            "img_url":"https://i/7cd084941338484aae1ad9425b84077c.png",
                            "sub_url":"https://i/4932caff0ff746eab6f01bf08b70ac45.png"}}}),
                    ),
                    "/x/web-interface/wbi/view" => (
                        status_of_view,
                        json!({"code":0,"data":{"bvid":"BV1Yt411u7UD","title":"t",
                            "duration":10,"pages":[{"cid":1,"duration":10}]}}),
                    ),
                    "/x/player/wbi/playurl" => (
                        "200 OK",
                        json!({"code":0,"data":{"timelength":10000,"dash":{"audio":[{
                            "bandwidth":128000,"baseUrl":format!("{own}/bounded-only"),
                            "backupUrl":[format!("{own}/open")]}]}}}),
                    ),
                    "/x/series/series" => (
                        "200 OK",
                        json!({"code":0,"data":{"meta":{"name":"Old songs","total":2}}}),
                    ),
                    "/x/series/archives" => (
                        "200 OK",
                        json!({"code":0,"data":{"page":{"total":2},"archives":[
                            {"bvid":"BV13h411v7uW","title":"One","duration":811},
                            {"bvid":"BV1rv411e7fR","title":"Two","duration":138}]}}),
                    ),
                    "/open" => ("206 Partial Content", json!({})),
                    _ => ("403 Forbidden", json!({})),
                };
                let body = body.to_string();
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (base, seen)
    }

    fn at(base: &str) -> Bilibili {
        let mut provider = Bilibili::new(&ProviderContext {
            http: Http::new(Duration::from_secs(5), 2, 1 << 16, true).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        provider.api = base.to_owned();
        provider
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_view_as_a_visitor() {
        let (base, seen) = site("200 OK");
        let provider = at(&base);
        let track = provider.track("BV1Yt411u7UD").await.unwrap();
        let source = provider.resolve_audio(&track).await.unwrap();
        // The first mirror refuses an open range, so the second is used.
        assert!(source.url.ends_with("/open"), "{}", source.url);
        assert_eq!(source.bitrate_bps, Some(128_000));
        let seen = seen.lock().unwrap();
        let count = |path: &str| seen.iter().filter(|(p, _)| p == path).count();
        assert_eq!(count("/x/web-interface/wbi/view"), 1);
        assert_eq!(count("/x/frontend/finger/spi"), 1);
        for (path, sent) in seen.iter() {
            if path.starts_with("/x/") && path != "/x/frontend/finger/spi" {
                assert!(sent.contains("buvid3=visitor"), "{path}: {sent}");
            }
            if path == "/open" || path == "/bounded-only" {
                assert_eq!(sent, "bytes=0-", "{path}");
            }
        }
    }

    #[tokio::test]
    async fn a_song_is_played_from_the_first_server_that_delivers_it() {
        let (base, _) = site("200 OK");
        let data = json!({"type": 0, "size": 9,
            "cdns": [format!("{base}/bounded-only"), format!("{base}/open")]});
        let source = at(&base).zone_source(&data).await.unwrap();
        assert!(source.url.ends_with("/open"), "{}", source.url);
        assert_eq!(source.content_length, Some(9));
    }

    #[test]
    fn descriptions_kept_stay_within_their_budget() {
        let provider = at("http://127.0.0.1:9");
        let long = Arc::new(json!({"pages": vec![json!({"part": "x".repeat(1000)}); 1000]}));
        for i in 0..32 {
            provider.views.insert(i.to_string(), long.clone());
        }
        assert!((1..5).contains(&provider.views.len()));
    }

    #[tokio::test]
    async fn risk_control_is_named_and_not_cached() {
        let (base, seen) = site("412 Precondition Failed");
        let provider = at(&base);
        for _ in 0..2 {
            let error = provider.track("BV1Yt411u7UD").await.unwrap_err();
            assert!(error.to_string().contains("risk control"), "{error}");
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().filter(|(p, _)| p.ends_with("/view")).count(), 2);
    }

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    #[test]
    fn parses_links() {
        assert_eq!(
            link("https://www.bilibili.com/video/BV1Yt411u7UD/?spm=1&p=2"),
            Some(Link::new(EntityKind::Video, "BV1Yt411u7UD:2"))
        );
        assert_eq!(
            link("https://m.bilibili.com/video/av170001"),
            Some(Link::new(EntityKind::Video, "av170001"))
        );
        assert_eq!(
            link("https://www.bilibili.com/audio/au1003142"),
            Some(Link::new(EntityKind::Track, "au1003142"))
        );
        for (url, id) in [
            ("https://www.bilibili.com/audio/am10624", "am10624"),
            (
                "https://www.bilibili.com/medialist/detail/ml1103407912",
                "ml1103407912",
            ),
            (
                "https://space.bilibili.com/84912/favlist?fid=1103407912",
                "ml1103407912",
            ),
            (
                "https://space.bilibili.com/8251621/channel/collectiondetail?sid=624793",
                "season:8251621:624793",
            ),
            (
                "https://space.bilibili.com/8251621/lists/624793?type=season",
                "season:8251621:624793",
            ),
        ] {
            assert_eq!(
                link(url),
                Some(Link::new(EntityKind::Playlist, id)),
                "{url}"
            );
        }
        assert_eq!(link("https://www.bilibili.com/video/xyz"), None);
    }

    #[test]
    fn a_link_is_known_by_the_id_in_it_wherever_the_page_is() {
        for (url, id) in [
            (
                "https://www.bilibili.com/en/video/BV1Yt411u7UD/?p=2",
                "BV1Yt411u7UD:2",
            ),
            (
                "https://bilibili.com/zh-Hant/video/BV1Yt411u7UD",
                "BV1Yt411u7UD",
            ),
            (
                "https://www.bilibili.com/video/bv1Yt411u7UD/",
                "BV1Yt411u7UD",
            ),
            ("https://www.bilibili.com/video/AV170001", "av170001"),
            ("https://www.bilibili.com/BV1Yt411u7UD", "BV1Yt411u7UD"),
            (
                "https://www.bilibili.com/s/video/BV1Yt411u7UD",
                "BV1Yt411u7UD",
            ),
            (
                "https://www.bilibili.com/medialist/play/watchlater/BV1Yt411u7UD",
                "BV1Yt411u7UD",
            ),
            (
                "https://www.bilibili.com/list/watchlater?bvid=BV1Yt411u7UD&oid=1",
                "BV1Yt411u7UD",
            ),
            (
                "https://www.bilibili.com/festival/2026bnj?bvid=BV1Yt411u7UD",
                "BV1Yt411u7UD",
            ),
            (
                "https://player.bilibili.com/player.html?bvid=BV1Yt411u7UD&page=3",
                "BV1Yt411u7UD:3",
            ),
            (
                "https://player.bilibili.com/player.html?aid=170001&cid=1&p=1",
                "av170001",
            ),
        ] {
            assert_eq!(link(url), Some(Link::new(EntityKind::Video, id)), "{url}");
        }
        for (url, id) in [
            (
                "https://www.bilibili.com/en/list/ml1103407912?bvid=BV1Yt411u7UD",
                "ml1103407912",
            ),
            (
                "https://space.bilibili.com/8251621/lists/624793",
                "season:8251621:624793",
            ),
            (
                "https://space.bilibili.com/8251621/lists/7?type=series",
                "series:8251621:7",
            ),
            (
                "https://space.bilibili.com/8251621/channel/seriesdetail?sid=7",
                "series:8251621:7",
            ),
            (
                "https://space.bilibili.com/en/8251621/lists/7?type=series",
                "series:8251621:7",
            ),
        ] {
            assert_eq!(
                link(url),
                Some(Link::new(EntityKind::Playlist, id)),
                "{url}"
            );
        }
        for url in [
            "https://www.bilibili.com/en/",
            "https://www.bilibili.com/en/video/xyz",
            "https://www.bilibili.com/read/cv170001",
            "https://www.bilibili.com/bangumi/play/ep170001",
            "https://www.bilibili.com/list/watchlater?bvid=xyz",
            "https://example.com/video/BV1Yt411u7UD",
        ] {
            assert_eq!(link(url), None, "{url}");
        }
    }

    #[tokio::test]
    async fn a_series_lists_its_videos() {
        let (base, _) = site("200 OK");
        let link = Link::new(EntityKind::Playlist, "series:8251621:7");
        let list = at(&base).collection(&link, 10).await.unwrap();
        assert_eq!(list.title, "Old songs");
        assert_eq!(list.total, Some(2));
        let titles: Vec<_> = list.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["One", "Two"]);
        assert!(!list.truncated);
    }

    /// Published reference keys of the signing scheme.
    #[test]
    fn signs_requests() {
        let key = mixin_key(
            "7cd084941338484aae1ad9425b84077c",
            "4932caff0ff746eab6f01bf08b70ac45",
        )
        .unwrap();
        assert_eq!(key, "ea1db124af3c7062474693fa704f4ff8");
        let query = sign(
            &[("zab", "1919810"), ("foo", "114"), ("bar", "514")],
            &key,
            1_702_204_169,
        );
        assert_eq!(
            query,
            "bar=514&foo=114&wts=1702204169&zab=1919810&w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4"
        );
        assert_eq!(encode("a b(c)*"), "a%20bc");
    }

    #[test]
    fn parses_search_entries_and_streams() {
        let track = video_from(&json!({
            "bvid": "BV1Yt411u7UD", "title": "a <em class=\"keyword\">b</em> &amp; c",
            "author": "up", "duration": "3:01", "pic": "//i0.hdslb.com/x.jpg", "play": 5
        }))
        .unwrap();
        assert_eq!(track.title, "a b & c");
        assert_eq!(track.duration, Some(Duration::from_secs(181)));
        assert_eq!(track.artwork.as_deref(), Some("https://i0.hdslb.com/x.jpg"));

        let play = json!({"timelength": 181_000, "dash": {"audio": [
            {"baseUrl": "https://c/low.m4s", "bandwidth": 1},
            {"baseUrl": "https://c/high.m4s?deadline=100", "bandwidth": 2}
        ]}});
        let source = media_from_playurl(&play, Some(Duration::from_secs(181))).unwrap();
        assert!(source.url.contains("high"));
        assert!(source.expires_at.is_some());
        assert!(source.headers.iter().any(|(k, _)| k == "Referer"));
        assert!(media_from_playurl(&play, Some(Duration::from_secs(600))).is_err());
        let play = json!({"timelength": 180_000, "dash": {"video": [
            {"baseUrl": "https://c/480", "width": 852, "height": 480, "bandwidth": 9,
             "codecs": "hev1.1.6.L120", "backupUrl": ["https://d/480"]},
            {"baseUrl": "https://c/360", "width": 640, "height": 360, "bandwidth": 5,
             "codecs": "avc1.64001E", "backupUrl": []},
        ]}});
        let (video, others) = picture_from_playurl(&play, None, None).unwrap();
        assert_eq!((video.height, video.sound), (Some(480), false));
        assert_eq!(others, ["https://d/480"]);
        let (video, _) = picture_from_playurl(&play, None, Some(360)).unwrap();
        assert_eq!(video.url, "https://c/360");
        // Old uploads are one file with both.
        let old = json!({"format": "mp4", "durl": [{"url": "https://c/old", "size": 7}]});
        let (video, _) = picture_from_playurl(&old, None, None).unwrap();
        assert_eq!((video.content_length, video.sound), (Some(7), true));
        assert!(media_from_zone(&json!({"type": -1, "cdns": ["https://x"]})).is_err());
        assert!(check_rights(&json!({"rights": {"ugc_pay": 1}})).is_err());
        assert!(matches!(
            data(json!({"code": 0, "data": {"v_voucher": "x"}})),
            Err(Error::AccessDenied { .. })
        ));
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    async fn play(p: &Bilibili, track: &TrackInfo) {
        let source = p.resolve_audio(track).await.unwrap();
        let mut request = p.http.get(&source.url).header("Range", "bytes=0-4095");
        for (name, value) in &source.headers {
            request = request.header(name, value);
        }
        let mut response = p.http.send(ID, request).await.unwrap();
        assert!(!response.chunk().await.unwrap().unwrap().is_empty());
    }

    #[tokio::test]
    async fn live_metadata_and_audio() {
        let p = Bilibili::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let video = p.track("BV1Yt411u7UD").await.unwrap();
        play(&p, &video).await;
        let audio = p.track("au1003142").await.unwrap();
        play(&p, &audio).await;
        assert!(!p.related(&video, 3).await.unwrap().is_empty());
        for id in ["am10624", "ml1103407912", "season:8251621:624793"] {
            match p.collection(&Link::new(EntityKind::Playlist, id), 3).await {
                Ok(list) => println!("{id}: {} tracks", list.tracks.len()),
                Err(error) => println!("{id}: {error}"),
            }
        }
        match p.search(&SearchRequest::tracks("yellow tsukimi", 3)).await {
            Ok(hits) => println!("search hits: {}", hits.len()),
            Err(error) => println!("search refused: {error}"),
        }
        p.health().await.unwrap();
    }
}
