//! SoundCloud through the public `api-v2` used by the web player. The
//! `client_id` is read from the homepage hydration data (or configured) and
//! shared with singleflight refresh. Only unencrypted full-length transcodings
//! are returned; previews and DRM variants are refused.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt, stream};
use serde_json::{Value, json};
use url::Url;

use crate::cache::{Bounded, json_weight};
use crate::config::{CacheSettings, ResonareConfig};
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{
    Codec, Collection, Container, Delivery, EntityKind, MediaSource, ProviderId, TrackInfo,
};

const ID: ProviderId = ProviderId::SoundCloud;
const API: &str = "https://api-v2.soundcloud.com";
const HOME: &str = "https://soundcloud.com";
/// SoundCloud says so when it no longer accepts an id, and only then is reading
/// the homepage again worth the second or more it takes.
const CLIENT_ID_TTL: u64 = 30 * 24 * 3600;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const BULK: usize = 50;
/// Requests for the tracks of one set at once.
const BULKS_AT_ONCE: usize = 4;
/// First path segments that are site pages rather than user names.
const RESERVED: &[&str] = &[
    "charts",
    "discover",
    "feed",
    "jobs",
    "messages",
    "mobile",
    "notifications",
    "pages",
    "people",
    "search",
    "settings",
    "stations",
    "stream",
    "tags",
    "terms-of-use",
    "upload",
    "you",
];

pub struct SoundCloud {
    http: Http,
    config: Arc<ResonareConfig>,
    api: String,
    home: String,
    client_id: Bounded<(), String>,
    /// How to play the tracks that were described and not yet played.
    described: Bounded<String, Arc<Value>>,
}

impl SoundCloud {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            config: ctx.config.clone(),
            api: API.to_owned(),
            home: HOME.to_owned(),
            client_id: Bounded::new(CacheSettings::new(CLIENT_ID_TTL, 1), |_, v| v.len()),
            described: Bounded::new(CacheSettings::new(120, 32).within(256 << 10), |_, v| {
                json_weight(v)
            }),
        }
    }

    fn configured_id(&self) -> Option<&str> {
        self.config
            .credentials
            .soundcloud_client_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
    }

    async fn client_id(&self) -> Result<String> {
        if let Some(id) = self.configured_id() {
            return Ok(id.to_owned());
        }
        self.client_id
            .get_or_try((), async {
                let request = self
                    .http
                    .get(&self.home)
                    .header(reqwest::header::USER_AGENT, USER_AGENT);
                let html = self.http.text(ID, request).await?;
                hydrated_client_id(&html)
                    .ok_or_else(|| Error::parse(ID, "client_id missing from homepage"))
            })
            .await
    }

    async fn request(&self, url: &str, query: &[(&str, &str)], client_id: &str) -> Result<Value> {
        let request = self
            .http
            .get(url)
            .query(query)
            .query(&[("client_id", client_id)])
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        self.http.json(ID, request).await
    }

    /// GET with the shared client id, refreshing a rejected one once.
    async fn api(&self, url: &str, query: &[(&str, &str)]) -> Result<Value> {
        let client_id = self.client_id().await?;
        match self.request(url, query, &client_id).await {
            Err(Error::Auth { .. } | Error::AccessDenied { .. })
                if self.configured_id().is_none() =>
            {
                // Another caller may already have replaced the rejected id.
                if self.client_id.get(&()).as_deref() == Some(&client_id) {
                    self.client_id.invalidate(&());
                }
                let fresh = self.client_id().await?;
                self.request(url, query, &fresh).await
            }
            other => other,
        }
    }

    /// Resolves a permalink path such as `artist/track`.
    async fn resolve(&self, path: &str) -> Result<Value> {
        let url = format!("{HOME}/{path}");
        self.api(&format!("{}/resolve", self.api), &[("url", &url)])
            .await
    }

    async fn raw_track(&self, id: &str) -> Result<Value> {
        let value = if is_numeric(id) {
            self.api(&format!("{}/tracks/{id}", self.api), &[]).await?
        } else {
            self.resolve(id).await?
        };
        if value["kind"] == "track" {
            Ok(value)
        } else {
            Err(Error::NotFound(format!("{ID}: not a track")))
        }
    }

    /// Keeps what playing `track` needs, so that it is not asked for again.
    fn remember(&self, track: &Value) {
        if let Some(id) = track["id"].as_u64() {
            let needed = json!({
                "policy": track["policy"],
                "media": track["media"],
                "track_authorization": track["track_authorization"],
            });
            self.described.insert(id.to_string(), Arc::new(needed));
        }
    }

    async fn source(&self, track: &Value) -> Result<MediaSource> {
        let candidates = playable(track)?;
        let authorization = track["track_authorization"].as_str().unwrap_or("");
        let mut last = Error::unavailable(ID, "no transcoding resolved");
        for candidate in candidates.into_iter().take(3) {
            // The client id is only ever sent to the API host.
            if !is_api_url(&self.api, candidate.url) {
                last = Error::parse(ID, "unexpected transcoding host");
                continue;
            }
            let query: &[(&str, &str)] = &[("track_authorization", authorization)];
            let stream = match self.api(candidate.url, query).await {
                Ok(stream) => stream,
                Err(error) => {
                    last = error;
                    continue;
                }
            };
            let Some(url) = stream["url"].as_str() else {
                last = Error::parse(ID, "stream response without url");
                continue;
            };
            let mut source = MediaSource::progressive(ID, url);
            source.delivery = candidate.delivery;
            source.container = candidate.container;
            source.codec = candidate.codec;
            source.bitrate_bps = candidate.bitrate_bps;
            source.expires_at = expiry(url);
            source.headers = vec![
                ("User-Agent".into(), USER_AGENT.into()),
                ("Referer".into(), format!("{HOME}/")),
                ("Origin".into(), HOME.into()),
            ];
            return Ok(source);
        }
        Err(last)
    }

    /// Expands the id-only stubs playlists return, preserving order.
    async fn hydrate(&self, items: &[Value]) -> Result<Vec<TrackInfo>> {
        let stubs: Vec<String> = items
            .iter()
            .filter(|t| t["title"].is_null())
            .filter_map(|t| t["id"].as_u64().map(|id| id.to_string()))
            .collect();
        let mut full = std::collections::HashMap::new();
        let url = format!("{}/tracks", self.api);
        let bulks: Vec<String> = stubs.chunks(BULK).map(|chunk| chunk.join(",")).collect();
        let mut replies = stream::iter(bulks)
            .map(|ids| {
                let url = &url;
                async move { self.api(url, &[("ids", &ids)]).await }
            })
            .buffer_unordered(BULKS_AT_ONCE);
        while let Some(value) = replies.try_next().await? {
            for item in value.as_array().into_iter().flatten() {
                if let Some(id) = item["id"].as_u64() {
                    full.insert(id, item.clone());
                }
            }
        }
        Ok(items
            .iter()
            .filter_map(|item| {
                let item = item["id"]
                    .as_u64()
                    .and_then(|id| full.get(&id))
                    .unwrap_or(item);
                track_from(item)
            })
            .collect())
    }
}

fn hydrated_client_id(html: &str) -> Option<String> {
    let start = html.find("window.__sc_hydration")?;
    let (json, _) = html[start..].split_once(";</script>")?;
    let (_, json) = json.split_once('=')?;
    let data: Value = serde_json::from_str(json.trim()).ok()?;
    data.as_array()?
        .iter()
        .find(|v| v["hydratable"] == "apiClient")?["data"]["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_owned)
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn large_artwork(url: &str) -> String {
    url.replace("-large.", "-t500x500.")
}

fn track_from(v: &Value) -> Option<TrackInfo> {
    let id = v["id"].as_u64()?.to_string();
    let url = text(&v["permalink_url"])
        .unwrap_or_else(|| format!("https://api.soundcloud.com/tracks/{id}"));
    let mut track = TrackInfo::new(ID, id, url, text(&v["title"])?);
    let publisher = &v["publisher_metadata"];
    track.artists = text(&publisher["artist"])
        .or_else(|| text(&v["user"]["username"]))
        .into_iter()
        .collect();
    track.album = text(&publisher["album_title"]);
    // `duration` is shortened to the preview length on restricted tracks.
    track.duration = v["full_duration"]
        .as_u64()
        .or_else(|| v["duration"].as_u64())
        .filter(|d| *d > 0)
        .map(Duration::from_millis);
    track.isrc = text(&publisher["isrc"]);
    track.artwork = text(&v["artwork_url"])
        .or_else(|| text(&v["user"]["avatar_url"]))
        .map(|u| large_artwork(&u));
    track.explicit = publisher["explicit"].as_bool();
    track.official = v["user"]["verified"].as_bool().unwrap_or(false) || track.isrc.is_some();
    track.popularity = v["playback_count"].as_u64();
    Some(track)
}

/// Permalink path of a public page URL, the id form used by links.
fn permalink_path(v: &Value) -> Option<String> {
    let url = Url::parse(v["permalink_url"].as_str()?).ok()?;
    Some(url.path().trim_matches('/').to_owned())
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let (title, author) = if kind == EntityKind::Artist {
        (text(&v["username"])?, None)
    } else {
        (text(&v["title"])?, text(&v["user"]["username"]))
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        id: permalink_path(v)?,
        url: text(&v["permalink_url"])?,
        title,
        author,
        track_count: v["track_count"].as_u64().map(|c| c as usize),
    })
}

#[derive(Debug, Clone, Copy)]
struct Transcoding<'a> {
    url: &'a str,
    delivery: Delivery,
    container: Container,
    codec: Codec,
    bitrate_bps: Option<u32>,
    quality: u8,
}

fn transcoding(v: &Value) -> Option<Transcoding<'_>> {
    let format = &v["format"];
    let delivery = match format["protocol"].as_str()? {
        "progressive" => Delivery::Progressive,
        "hls" => Delivery::Hls,
        // `ctr-encrypted-hls` and friends are DRM protected.
        _ => return None,
    };
    if v["snipped"].as_bool() == Some(true) {
        return None;
    }
    let preset = v["preset"].as_str().unwrap_or("");
    // Adaptive master presets are not served to this API.
    if preset.starts_with("abr") {
        return None;
    }
    let mime = format["mime_type"].as_str().unwrap_or("");
    let (container, codec) = if mime.contains("opus") {
        (Container::Ogg, Codec::Opus)
    } else if mime.contains("mp4") {
        (Container::Mp4, Codec::Aac)
    } else if mime.contains("mpeg") {
        (Container::Mp3, Codec::Mp3)
    } else {
        (Container::Unknown, Codec::Unknown)
    };
    let bitrate_bps = preset
        .split('_')
        .find_map(|part| part.strip_suffix('k')?.parse::<u32>().ok())
        .map(|k| k * 1000);
    // Order inherited from the 1.x bot: HLS Opus, HLS AAC, HLS, progressive.
    let quality = match (delivery, codec) {
        (Delivery::Hls, Codec::Opus) => 0,
        (Delivery::Hls, Codec::Aac) => 1,
        (Delivery::Hls, _) => 2,
        (Delivery::Progressive | Delivery::Broadcast, _) => 3,
    };
    Some(Transcoding {
        url: v["url"].as_str()?,
        delivery,
        container,
        codec,
        bitrate_bps,
        quality,
    })
}

/// Playable transcodings, best first; a typed refusal when there are none.
fn playable(track: &Value) -> Result<Vec<Transcoding<'_>>> {
    match track["policy"].as_str() {
        Some("BLOCK") => return Err(Error::denied(ID, "blocked in this region")),
        Some("SNIP") => return Err(Error::denied(ID, "subscription only, preview available")),
        _ => {}
    }
    let all = track["media"]["transcodings"]
        .as_array()
        .ok_or_else(|| Error::parse(ID, "track without media"))?;
    let mut usable: Vec<_> = all.iter().filter_map(transcoding).collect();
    if usable.is_empty() {
        return Err(Error::denied(ID, "only DRM or preview streams offered"));
    }
    // Stable: higher bitrate first within the same class.
    usable.sort_by_key(|t| (t.quality, u32::MAX - t.bitrate_bps.unwrap_or(0)));
    Ok(usable)
}

fn expiry(url: &str) -> Option<SystemTime> {
    let url = Url::parse(url).ok()?;
    url.query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("expires"))
        .and_then(|(_, v)| v.parse::<u64>().ok())
        .and_then(|secs| UNIX_EPOCH.checked_add(Duration::from_secs(secs)))
}

/// Whether `url` is on the host of `api`.
fn is_api_url(api: &str, url: &str) -> bool {
    match (Url::parse(api), Url::parse(url)) {
        (Ok(api), Ok(url)) => api.origin() == url.origin(),
        _ => false,
    }
}

fn is_short_host(host: &str) -> bool {
    matches!(host, "on.soundcloud.com" | "snd.sc")
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if host == "api.soundcloud.com" || host == "api-v2.soundcloud.com" {
        let mut segments = url.path_segments()?;
        let kind = segments.next()?;
        let id = segments.next()?;
        let id = id.strip_prefix("soundcloud:tracks:").unwrap_or(id);
        return (kind == "tracks" && is_numeric(id)).then(|| Link::new(EntityKind::Track, id));
    }
    if !matches!(
        host,
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com"
    ) {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let user = *segments.first()?;
    let path = segments.join("/");
    if RESERVED.contains(&user) {
        // The playlists SoundCloud makes for a listener are the one kind of
        // music under a reserved name. The API resolves them like any other.
        return match segments.as_slice() {
            ["discover", "sets", _] => Some(Link::new(EntityKind::Playlist, path)),
            _ => None,
        };
    }
    match segments.as_slice() {
        [_] => Some(Link::new(EntityKind::Artist, path)),
        [_, "tracks" | "popular-tracks"] => Some(Link::new(EntityKind::Artist, user)),
        [
            _,
            "likes" | "reposts" | "followers" | "following" | "albums" | "sets" | "comments",
        ] => None,
        [_, "sets", _] | [_, "sets", _, _] => Some(Link::new(EntityKind::Playlist, path)),
        [_, _] => Some(Link::new(EntityKind::Track, path)),
        // Private share links carry a secret token segment.
        [_, _, secret] if secret.starts_with("s-") => Some(Link::new(EntityKind::Track, path)),
        _ => None,
    }
}

#[async_trait]
impl Provider for SoundCloud {
    async fn warm_up(&self) -> Result<()> {
        self.client_id().await?;
        self.http.keep_open(&self.api).await
    }

    fn trim(&self) {
        self.client_id.sweep();
        self.described.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            search_albums: true,
            search_artists: true,
            search_playlists: true,
            collections: true,
            audio: true,
            video: false,
            related: true,
            requires_auth: false,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn expand_url(&self, url: &Url) -> Result<Option<Url>> {
        if !url.host_str().is_some_and(is_short_host) {
            return Ok(None);
        }
        let request = self
            .http
            .get(url.as_str())
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        let response = self.http.send(ID, request).await?;
        Ok(Some(response.url().clone()))
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let path = match request.kind {
            EntityKind::Track | EntityKind::Video => "tracks",
            EntityKind::Album => "albums",
            EntityKind::Artist => "users",
            EntityKind::Playlist => "playlists_without_albums",
        };
        let limit = request.limit.clamp(1, BULK).to_string();
        let value = self
            .api(
                &format!("{}/search/{path}", self.api),
                &[("q", &request.query), ("limit", &limit)],
            )
            .await?;
        let items = value["collection"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing collection"))?;
        Ok(match request.kind {
            EntityKind::Track | EntityKind::Video => items
                .iter()
                .filter_map(track_from)
                .map(SearchHit::track)
                .collect(),
            kind => items
                .iter()
                .filter_map(|v| summary_from(v, kind))
                .map(SearchHit::Collection)
                .collect(),
        })
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let value = self.raw_track(id).await?;
        self.remember(&value);
        track_from(&value).ok_or_else(|| Error::parse(ID, "incomplete track"))
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let value = if is_numeric(&link.id) {
            let kind = if link.kind == EntityKind::Artist {
                "users"
            } else {
                "playlists"
            };
            self.api(&format!("{}/{kind}/{}", self.api, link.id), &[])
                .await?
        } else {
            self.resolve(&link.id).await?
        };
        let url = text(&value["permalink_url"]).ok_or_else(|| Error::parse(ID, "missing url"))?;
        match value["kind"].as_str() {
            Some("playlist" | "system-playlist") => {
                let items = value["tracks"]
                    .as_array()
                    .ok_or_else(|| Error::parse(ID, "playlist without tracks"))?;
                let total = value["track_count"]
                    .as_u64()
                    .map_or(items.len(), |c| c as usize);
                let tracks = self.hydrate(&items[..items.len().min(limit)]).await?;
                Ok(Collection {
                    provider: ID,
                    kind: if value["is_album"] == true {
                        EntityKind::Album
                    } else {
                        EntityKind::Playlist
                    },
                    id: link.id.clone(),
                    url,
                    title: text(&value["title"])
                        .ok_or_else(|| Error::parse(ID, "missing title"))?,
                    author: text(&value["user"]["username"]),
                    artwork: text(&value["artwork_url"]).map(|u| large_artwork(&u)),
                    truncated: total > tracks.len() && items.len() >= limit,
                    total: Some(total),
                    tracks,
                })
            }
            Some("user") => {
                let user = value["id"]
                    .as_u64()
                    .ok_or_else(|| Error::parse(ID, "user without id"))?;
                let count = limit.clamp(1, BULK).to_string();
                let top = self
                    .api(
                        &format!("{}/users/{user}/toptracks", self.api),
                        &[("limit", &count)],
                    )
                    .await?;
                let tracks: Vec<_> = top["collection"]
                    .as_array()
                    .ok_or_else(|| Error::parse(ID, "missing collection"))?
                    .iter()
                    .filter_map(track_from)
                    .take(limit)
                    .collect();
                let name =
                    text(&value["username"]).ok_or_else(|| Error::parse(ID, "missing name"))?;
                Ok(Collection {
                    provider: ID,
                    kind: EntityKind::Artist,
                    id: link.id.clone(),
                    url,
                    title: name.clone(),
                    author: Some(name),
                    artwork: text(&value["avatar_url"]).map(|u| large_artwork(&u)),
                    truncated: !top["next_href"].is_null(),
                    total: None,
                    tracks,
                })
            }
            _ => Err(Error::NotFound(format!("{ID}: not a collection"))),
        }
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        // Used once: a second resolution means the first address failed.
        if let Some(described) = self.described.take(&track.id)
            && let Ok(source) = self.source(&described).await
        {
            return Ok(source);
        }
        self.source(&self.raw_track(&track.id).await?).await
    }

    async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
        let id = if is_numeric(&seed.id) {
            seed.id.clone()
        } else {
            self.track(&seed.id).await?.id
        };
        let count = limit.clamp(1, BULK).to_string();
        let value = self
            .api(
                &format!("{}/tracks/{id}/related", self.api),
                &[("limit", &count)],
            )
            .await?;
        Ok(value["collection"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing collection"))?
            .iter()
            .filter_map(track_from)
            .filter(|t| t.id != id)
            .take(limit)
            .collect())
    }

    async fn health(&self) -> Result<()> {
        self.api(
            &format!("{}/search/tracks", self.api),
            &[("q", "test"), ("limit", "1")],
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    #[test]
    fn parses_links() {
        assert_eq!(
            link("https://soundcloud.com/forss/flickermood?in=x"),
            Some(Link::new(EntityKind::Track, "forss/flickermood"))
        );
        assert_eq!(
            link("https://m.soundcloud.com/forss/sets/soulhack"),
            Some(Link::new(EntityKind::Playlist, "forss/sets/soulhack"))
        );
        assert_eq!(
            link("https://soundcloud.com/forss"),
            Some(Link::new(EntityKind::Artist, "forss"))
        );
        assert_eq!(
            link("https://soundcloud.com/a/b/s-Secret"),
            Some(Link::new(EntityKind::Track, "a/b/s-Secret"))
        );
        assert_eq!(
            link("https://api.soundcloud.com/tracks/293"),
            Some(Link::new(EntityKind::Track, "293"))
        );
        // Playlists SoundCloud makes for a listener live under "discover".
        let made = "discover/sets/personalized-tracks::someone:2402201151";
        assert_eq!(
            link(&format!(
                "https://soundcloud.com/{made}?si=abc&utm_source=x"
            )),
            Some(Link::new(EntityKind::Playlist, made))
        );
        for page in ["discover", "discover/sets", "charts/top", "you/sets/mine"] {
            assert_eq!(link(&format!("https://soundcloud.com/{page}")), None);
        }
        assert_eq!(link("https://soundcloud.com/forss/likes"), None);
        assert_eq!(link("https://on.soundcloud.com/AbC"), None);
    }

    const PAGE: &str = r#"<script>window.__sc_hydration = [{"hydratable":"apiClient","data":{"id":"abc123"}}];</script>"#;

    /// A provider asking a stand-in for SoundCloud, and what was asked. The
    /// stand-in refuses the first request with an id once `refused` is given.
    fn stand_in(
        id: Option<&str>,
        refused: bool,
    ) -> (SoundCloud, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (asked, own) = (Arc::new(std::sync::Mutex::new(Vec::new())), base.clone());
        let seen = asked.clone();
        std::thread::spawn(move || {
            let mut refused = refused;
            for mut socket in listener.incoming().flatten() {
                let mut buffer = [0; 4096];
                let read = socket.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let path = path.split('?').next().unwrap_or_default().to_owned();
                let mut status = "200 OK";
                let body = match path.as_str() {
                    "/" => PAGE.to_owned(),
                    // Only keeps the connection open.
                    "/generate_204" => String::new(),
                    _ if std::mem::take(&mut refused) => {
                        status = "401 Unauthorized";
                        String::new()
                    }
                    "/stream" => json!({"url": "https://cdn.example/a.mp3"}).to_string(),
                    _ => json!({"kind": "track", "id": 7, "title": "t",
                        "track_authorization": "a", "media": {"transcodings": [{
                            "url": format!("{own}/stream"), "snipped": false,
                            "preset": "mp3_1_0",
                            "format": {"protocol": "progressive", "mime_type": "audio/mpeg"}}]}})
                    .to_string(),
                };
                seen.lock().unwrap().push(path);
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let mut config = ResonareConfig::default();
        config.credentials.soundcloud_client_id = id.map(Into::into);
        let mut provider = SoundCloud::new(&ProviderContext {
            http: Http::new(Duration::from_secs(5), 2, 1 << 16, true).unwrap(),
            config: Arc::new(config),
        });
        provider.api.clone_from(&base);
        provider.home = base;
        (provider, asked)
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_reply() {
        let (provider, asked) = stand_in(Some("id"), false);
        let track = provider.track("artist/t").await.unwrap();
        provider.resolve_audio(&track).await.unwrap();
        assert_eq!(*asked.lock().unwrap(), ["/resolve", "/stream"]);
        // Asked again, its address did not work: nothing old is used.
        provider.resolve_audio(&track).await.unwrap();
        assert_eq!(asked.lock().unwrap()[2..], ["/tracks/7", "/stream"]);
    }

    #[tokio::test]
    async fn the_client_id_is_there_before_the_first_lookup() {
        let (provider, asked) = stand_in(None, false);
        provider.warm_up().await.unwrap();
        assert_eq!(*asked.lock().unwrap(), ["/", "/generate_204"]);
        provider.track("artist/t").await.unwrap();
        assert_eq!(asked.lock().unwrap()[2..], ["/resolve"]);
    }

    #[tokio::test]
    async fn the_client_id_is_kept_until_it_is_refused() {
        let (provider, asked) = stand_in(None, true);
        provider.warm_up().await.unwrap();
        // Only here: a paused clock runs out while a reply is waited for.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(20 * 24 * 3600)).await;
        tokio::time::resume();
        provider.track("artist/t").await.unwrap();
        assert_eq!(
            *asked.lock().unwrap(),
            ["/", "/generate_204", "/resolve", "/", "/resolve"]
        );
    }

    /// Answers a request for tracks only once another one is there, the later
    /// tracks first.
    #[tokio::test]
    async fn the_tracks_of_a_long_set_are_asked_for_at_once() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut provider, _) = stand_in(Some("id"), false);
        provider.api = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            loop {
                let mut both = [(); 2].map(|()| {
                    let mut socket = listener.accept().unwrap().0;
                    let mut buffer = [0; 4096];
                    let read = socket.read(&mut buffer).unwrap();
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let ids = request.split_once("ids=").unwrap().1;
                    let ids = ids.split(['&', ' ']).next().unwrap();
                    let ids: Vec<u64> = ids.split("%2C").map(|id| id.parse().unwrap()).collect();
                    (ids, socket)
                });
                both.sort_by_key(|(ids, _)| std::cmp::Reverse(ids[0]));
                for (ids, socket) in &mut both {
                    let tracks: Vec<_> = ids
                        .iter()
                        .map(|id| json!({"id": id, "title": id.to_string()}))
                        .collect();
                    let body = json!(tracks).to_string();
                    let length = body.len();
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
        let stubs: Vec<_> = (1..=2 * BULK).map(|id| json!({"id": id})).collect();
        let asked = tokio::time::timeout(Duration::from_secs(4), provider.hydrate(&stubs));
        let tracks = asked.await.expect("one after the other").unwrap();
        let titles: Vec<_> = tracks.iter().map(|t| t.title.clone()).collect();
        let order: Vec<_> = (1..=2 * BULK).map(|id| id.to_string()).collect();
        assert_eq!(titles, order);
    }

    #[test]
    fn extracts_client_id() {
        assert_eq!(hydrated_client_id(PAGE).as_deref(), Some("abc123"));
        assert_eq!(hydrated_client_id("<html></html>"), None);
        let cut = "window.__sc_hydration;</script><a href=x>";
        assert_eq!(hydrated_client_id(cut), None);
    }

    #[test]
    fn parses_track_metadata() {
        let track = track_from(&json!({
            "id": 1, "title": "T", "duration": 30000, "full_duration": 200000,
            "permalink_url": "https://soundcloud.com/u/t", "playback_count": 9,
            "artwork_url": "https://i1.sndcdn.com/a-large.jpg",
            "user": {"username": "uploader", "verified": false},
            "publisher_metadata": {"artist": "Real Artist", "isrc": "ISRC1",
                                   "album_title": "Al", "explicit": false}
        }))
        .unwrap();
        assert_eq!(track.artists, ["Real Artist"]);
        assert_eq!(track.duration, Some(Duration::from_secs(200)));
        assert!(track.official);
        assert!(track.artwork.unwrap().ends_with("a-t500x500.jpg"));
    }

    #[test]
    fn selects_only_full_unencrypted_streams() {
        let t = |preset: &str, protocol: &str, mime: &str| {
            json!({"preset": preset, "url": "https://api-v2.soundcloud.com/x",
                   "format": {"protocol": protocol, "mime_type": mime}})
        };
        let track = json!({"policy": "ALLOW", "media": {"transcodings": [
            t("aac_96k", "hls", "audio/mp4; codecs=\"mp4a.40.2\""),
            t("abr_sq", "hls", "audio/mpegurl"),
            t("mp3_0_1", "progressive", "audio/mpeg"),
            t("aac_160k", "hls", "audio/mp4; codecs=\"mp4a.40.2\""),
            t("aac_160k", "ctr-encrypted-hls", "audio/mp4"),
        ]}});
        let list = playable(&track).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].bitrate_bps, Some(160_000));
        assert_eq!(list[2].delivery, Delivery::Progressive);

        for track in [
            json!({"policy": "SNIP", "media": {"transcodings": []}}),
            json!({"policy": "BLOCK"}),
            json!({"media": {"transcodings": [t("aac_160k", "cbc-encrypted-hls", "audio/mp4")]}}),
        ] {
            assert!(matches!(playable(&track), Err(Error::AccessDenied { .. })));
        }
        assert!(!is_api_url(API, "https://evil.example/x"));
        assert!(expiry("https://c/x?expires=100").is_some());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    fn provider() -> SoundCloud {
        SoundCloud::new(&ProviderContext {
            http: Http::new(Duration::from_secs(20), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        })
    }

    async fn fetch(p: &SoundCloud, source: &MediaSource, url: &str) -> Vec<u8> {
        let mut request = p.http.get(url).header("Range", "bytes=0-4095");
        for (name, value) in &source.headers {
            request = request.header(name, value);
        }
        let mut response = p.http.send(ID, request).await.unwrap();
        response.chunk().await.unwrap().unwrap().to_vec()
    }

    #[tokio::test]
    async fn live_metadata_and_audio() {
        let p = provider();
        assert!(
            !p.search(&SearchRequest::tracks("flickermood", 3))
                .await
                .unwrap()
                .is_empty()
        );
        let track = p.track("forss/flickermood").await.unwrap();
        assert_eq!(track.id, "293");
        let source = p.resolve_audio(&track).await.unwrap();
        assert_eq!(source.delivery, Delivery::Hls);
        let playlist = fetch(&p, &source, &source.url).await;
        assert!(playlist.starts_with(b"#EXTM3U"));
        let text = p.http.text(ID, p.http.get(&source.url)).await.unwrap();
        let segment = text.lines().find(|l| l.starts_with("https://")).unwrap();
        assert!(!fetch(&p, &source, segment).await.is_empty());

        assert!(!p.related(&track, 3).await.unwrap().is_empty());
        let artist = p
            .collection(&Link::new(EntityKind::Artist, "forss"), 3)
            .await
            .unwrap();
        assert!(!artist.tracks.is_empty());
        let mut request = SearchRequest::tracks("discovery daft punk", 3);
        request.kind = EntityKind::Album;
        let albums = p.search(&request).await.unwrap();
        let Some(SearchHit::Collection(album)) = albums.first() else {
            panic!("no album hit");
        };
        let album = p
            .collection(&Link::new(album.kind, album.id.clone()), 8)
            .await
            .unwrap();
        assert!(!album.tracks.is_empty());
        p.health().await.unwrap();
    }
}
