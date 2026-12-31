//! NetEase Cloud Music through the web JSON endpoints. Free tracks are served
//! anonymously; VIP, paid and region locked tracks are refused, and trial clips
//! are never returned as full audio.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use reqwest::header::{COOKIE, HeaderValue, REFERER, USER_AGENT};
use serde_json::Value;
use url::Url;

use crate::config::ResonareConfig;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::NetEase;
/// The host of the apps. It answers from near the caller, where the host of the
/// site may not answer at all.
const API: &str = "https://interface.music.163.com/api";
const SITE: &str = "https://music.163.com/";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const BATCH: usize = 200;
/// Served audio may be this much shorter than the catalogue duration.
const PREVIEW_TOLERANCE: Duration = Duration::from_secs(10);

pub struct NetEase {
    http: Http,
    config: Arc<ResonareConfig>,
}

impl NetEase {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            config: ctx.config.clone(),
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let mut request = request.header(USER_AGENT, AGENT).header(REFERER, SITE);
        if let Some(cookie) = &self.config.credentials.netease_cookie {
            let mut value = HeaderValue::from_str(cookie)
                .map_err(|_| Error::auth(ID, "netease_cookie is not a valid header value"))?;
            value.set_sensitive(true);
            request = request.header(COOKIE, value);
        }
        check(self.http.json(ID, request).await?)
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.send(self.http.get(format!("{API}{path}")).query(query))
            .await
    }

    async fn post(&self, path: &str, form: &[(&str, &str)]) -> Result<Value> {
        self.send(self.http.post(format!("{API}{path}")).form(form))
            .await
    }

    async fn details(&self, ids: &[u64]) -> Result<Vec<TrackInfo>> {
        let mut tracks = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(BATCH) {
            let list = chunk
                .iter()
                .map(|id| format!("{{\"id\":{id}}}"))
                .collect::<Vec<_>>()
                .join(",");
            let value = self
                .post("/v3/song/detail", &[("c", &format!("[{list}]"))])
                .await?;
            let songs = value["songs"]
                .as_array()
                .ok_or_else(|| Error::parse(ID, "missing songs"))?;
            let mut found: HashMap<String, TrackInfo> = songs
                .iter()
                .filter_map(track_from)
                .map(|t| (t.id.clone(), t))
                .collect();
            tracks.extend(chunk.iter().filter_map(|id| found.remove(&id.to_string())));
        }
        Ok(tracks)
    }
}

fn check(value: Value) -> Result<Value> {
    match value["code"].as_i64() {
        Some(200) => Ok(value),
        Some(404) => Err(Error::NotFound(format!("{ID}: no such item"))),
        Some(-462 | 301) => Err(Error::auth(ID, "login required")),
        Some(-460 | 405) => Err(Error::RateLimited {
            provider: ID,
            retry_after: None,
        }),
        Some(401 | 403) => Err(Error::denied(ID, "item is not public")),
        Some(code) => Err(Error::unavailable(ID, format!("API code {code}"))),
        None => Err(Error::parse(ID, "response without code")),
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn id_of(v: &Value) -> Option<u64> {
    v.as_u64().filter(|id| *id > 0)
}

/// `alia` mixes real alternative titles with notes such as film credits.
fn is_title_alias(alias: &str) -> bool {
    ![
        "《",
        "主题曲",
        "插曲",
        "片尾曲",
        "片头曲",
        "原声",
        "推广曲",
        "广告",
    ]
    .iter()
    .any(|marker| alias.contains(marker))
}

fn https(url: &str) -> String {
    match url.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => url.to_owned(),
    }
}

/// Handles both the current (`ar`, `al`, `dt`) and the legacy field names.
fn track_from(v: &Value) -> Option<TrackInfo> {
    let id = id_of(&v["id"])?.to_string();
    let url = format!("{SITE}song?id={id}");
    let mut track = TrackInfo::new(ID, id, url, text(&v["name"])?);
    let pick = |a: &str, b: &str| {
        if v[a].is_null() { &v[b] } else { &v[a] }
    };
    let aliases = pick("alia", "alias");
    for (list, filter) in [
        (&v["tns"], false),
        (&v["transNames"], false),
        (aliases, true),
    ] {
        for alias in list.as_array().into_iter().flatten().filter_map(text) {
            if (!filter || is_title_alias(&alias)) && !track.aliases.contains(&alias) {
                track.aliases.push(alias);
            }
        }
    }
    track.artists = pick("ar", "artists")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| text(&a["name"]))
        .collect();
    let album = pick("al", "album");
    track.album = text(&album["name"]);
    track.artwork = text(&album["picUrl"]).map(|u| https(&u));
    track.duration = pick("dt", "duration")
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_millis);
    track.popularity = pick("pop", "popularity").as_f64().map(|p| p as u64);
    // Type 2 is a cover upload.
    track.official = v["originCoverType"] != 2;
    Some(track)
}

fn tracks_from(items: &Value) -> Vec<TrackInfo> {
    items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(track_from)
        .collect()
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let id = id_of(&v["id"])?.to_string();
    let (segment, author, count) = match kind {
        EntityKind::Album => ("album", &v["artist"]["name"], &v["size"]),
        EntityKind::Artist => ("artist", &Value::Null, &Value::Null),
        _ => ("playlist", &v["creator"]["nickname"], &v["trackCount"]),
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        url: format!("{SITE}{segment}?id={id}"),
        id,
        title: text(&v["name"])?,
        author: text(author),
        track_count: count.as_u64().map(|c| c as usize),
    })
}

/// Interprets one entry of the player URL response.
fn media_from(entry: &Value, duration: Option<Duration>) -> Result<MediaSource> {
    if !entry["freeTrialInfo"].is_null() {
        return Err(Error::denied(ID, "only a trial clip is available"));
    }
    let Some(url) = entry["url"].as_str().filter(|u| !u.is_empty()) else {
        let reason = match entry["fee"].as_u64() {
            Some(1 | 4) => "VIP or paid track",
            _ => "not available: removed, region locked or login required",
        };
        return Err(Error::denied(ID, reason));
    };
    let served = entry["time"].as_u64().map(Duration::from_millis);
    if let (Some(served), Some(full)) = (served, duration)
        && !served.is_zero()
        && served + PREVIEW_TOLERANCE < full
    {
        return Err(Error::denied(ID, "only a shortened clip is available"));
    }
    let mut source = MediaSource::progressive(ID, https(url));
    (source.container, source.codec) = match entry["type"]
        .as_str()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => (Container::Mp3, Codec::Mp3),
        Some("flac") => (Container::Flac, Codec::Flac),
        Some("m4a" | "mp4") => (Container::Mp4, Codec::Aac),
        Some("aac") => (Container::Aac, Codec::Aac),
        _ => (Container::Unknown, Codec::Unknown),
    };
    source.bitrate_bps = entry["br"].as_u64().and_then(|b| u32::try_from(b).ok());
    source.sample_rate = entry["sr"]
        .as_u64()
        .filter(|s| *s > 0)
        .and_then(|s| u32::try_from(s).ok());
    source.content_length = entry["size"].as_u64().filter(|s| *s > 0);
    source.expires_at = entry["expi"]
        .as_u64()
        .and_then(|s| SystemTime::now().checked_add(Duration::from_secs(s)));
    source.headers = vec![
        ("User-Agent".into(), AGENT.into()),
        ("Referer".into(), SITE.into()),
    ];
    Ok(source)
}

fn numeric(id: &str) -> Result<u64> {
    id.parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| Error::NotFound(format!("{ID}: invalid id")))
}

fn parse_link(url: &Url) -> Option<Link> {
    if !matches!(url.host_str()?, "music.163.com" | "y.music.163.com") {
        return None;
    }
    // The web player routes inside the fragment: `/#/song?id=1`.
    let routed = match url.fragment() {
        Some(fragment) if fragment.starts_with('/') => {
            url.join(fragment).ok().unwrap_or_else(|| url.clone())
        }
        _ => url.clone(),
    };
    let mut segments: Vec<&str> = routed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.first() == Some(&"m") {
        segments.remove(0);
    }
    let query_id = routed
        .query_pairs()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.into_owned());
    let (kind, path_id) = match segments.as_slice() {
        ["song", rest @ ..] => (EntityKind::Track, rest.first()),
        ["album", rest @ ..] => (EntityKind::Album, rest.first()),
        ["artist", rest @ ..] => (EntityKind::Artist, rest.first()),
        ["playlist", rest @ ..] => (EntityKind::Playlist, rest.first()),
        ["discover", "toplist"] => (EntityKind::Playlist, None),
        _ => return None,
    };
    let id = query_id.or_else(|| path_id.map(|s| (*s).to_owned()))?;
    numeric(&id).ok()?;
    Some(Link::new(kind, id))
}

#[async_trait]
impl Provider for NetEase {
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
            related: false,
            requires_auth: false,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn expand_url(&self, url: &Url) -> Result<Option<Url>> {
        if url.host_str() != Some("163cn.tv") {
            return Ok(None);
        }
        let request = self.http.get(url.as_str()).header(USER_AGENT, AGENT);
        let response = self.http.send(ID, request).await?;
        Ok(Some(response.url().clone()))
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let (kind, field) = match request.kind {
            EntityKind::Track | EntityKind::Video => ("1", "songs"),
            EntityKind::Album => ("10", "albums"),
            EntityKind::Artist => ("100", "artists"),
            EntityKind::Playlist => ("1000", "playlists"),
        };
        let limit = request.limit.clamp(1, 50).to_string();
        let value = self
            .post(
                "/cloudsearch/pc",
                &[
                    ("s", &request.query),
                    ("type", kind),
                    ("limit", &limit),
                    ("offset", "0"),
                ],
            )
            .await?;
        // A search without matches omits the list.
        let items = value["result"][field]
            .as_array()
            .cloned()
            .unwrap_or_default();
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
        self.details(&[numeric(id)?])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(format!("{ID}: no such song")))
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let id = numeric(&link.id)?;
        let (url, title, author, artwork, mut tracks, total) = match link.kind {
            EntityKind::Album => {
                let value = self.get(&format!("/v1/album/{id}"), &[]).await?;
                let tracks = tracks_from(&value["songs"]);
                let total = tracks.len();
                (
                    format!("{SITE}album?id={id}"),
                    text(&value["album"]["name"]),
                    text(&value["album"]["artist"]["name"]),
                    text(&value["album"]["picUrl"]),
                    tracks,
                    total,
                )
            }
            EntityKind::Artist => {
                let value = self.get(&format!("/v1/artist/{id}"), &[]).await?;
                let tracks = tracks_from(&value["hotSongs"]);
                let total = tracks.len();
                (
                    format!("{SITE}artist?id={id}"),
                    text(&value["artist"]["name"]),
                    text(&value["artist"]["name"]),
                    text(&value["artist"]["picUrl"]),
                    tracks,
                    total,
                )
            }
            EntityKind::Playlist => {
                let id_text = id.to_string();
                let value = self
                    .get("/v6/playlist/detail", &[("id", &id_text), ("n", "0")])
                    .await?;
                let list = &value["playlist"];
                let ids: Vec<u64> = list["trackIds"]
                    .as_array()
                    .ok_or_else(|| Error::parse(ID, "playlist without track ids"))?
                    .iter()
                    .filter_map(|t| id_of(&t["id"]))
                    .collect();
                let tracks = self.details(&ids[..ids.len().min(limit)]).await?;
                (
                    format!("{SITE}playlist?id={id}"),
                    text(&list["name"]),
                    text(&list["creator"]["nickname"]),
                    text(&list["coverImgUrl"]),
                    tracks,
                    list["trackCount"]
                        .as_u64()
                        .map_or(ids.len(), |c| c as usize),
                )
            }
            _ => return Err(Error::Unsupported(format!("{ID} collection kind"))),
        };
        tracks.truncate(limit);
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: link.id.clone(),
            url,
            title: title.ok_or_else(|| Error::parse(ID, "missing title"))?,
            author,
            artwork: artwork.map(|u| https(&u)),
            truncated: total > tracks.len(),
            total: Some(total),
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        let id = numeric(&track.id)?;
        let value = self
            .get(
                "/song/enhance/player/url/v1",
                &[
                    ("ids", &format!("[{id}]")),
                    ("level", "exhigh"),
                    ("encodeType", "flac"),
                ],
            )
            .await?;
        let entry = value["data"]
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| Error::parse(ID, "missing player data"))?;
        media_from(entry, track.duration)
    }

    async fn health(&self) -> Result<()> {
        self.details(&[186_016]).await.and_then(|tracks| {
            if tracks.is_empty() {
                Err(Error::unavailable(ID, "song detail returned nothing"))
            } else {
                Ok(())
            }
        })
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
        for url in [
            "https://music.163.com/song?id=186016",
            "https://music.163.com/#/song?id=186016",
            "https://y.music.163.com/m/song?id=186016&userid=1",
            "https://music.163.com/song/186016/",
        ] {
            assert_eq!(
                link(url),
                Some(Link::new(EntityKind::Track, "186016")),
                "{url}"
            );
        }
        assert_eq!(
            link("https://music.163.com/#/discover/toplist?id=3778678"),
            Some(Link::new(EntityKind::Playlist, "3778678"))
        );
        assert_eq!(
            link("https://music.163.com/#/album?id=18905"),
            Some(Link::new(EntityKind::Album, "18905"))
        );
        assert_eq!(link("https://music.163.com/#/song?id=abc"), None);
    }

    #[test]
    fn parses_song_aliases() {
        let track = track_from(&json!({
            "id": 1, "name": "晴天", "tns": ["Sunny Day"],
            "alia": ["电影《X》原声", "Qing Tian"],
            "ar": [{"name": "周杰伦"}], "al": {"name": "叶惠美", "picUrl": "http://p/x.jpg"},
            "dt": 269000, "pop": 100.0, "originCoverType": 1
        }))
        .unwrap();
        assert_eq!(track.aliases, ["Sunny Day", "Qing Tian"]);
        assert_eq!(track.duration, Some(Duration::from_secs(269)));
        assert_eq!(track.artwork.as_deref(), Some("https://p/x.jpg"));
        assert!(track.official && track.language.is_none());
        assert!(matches!(
            check(json!({"code": -462})),
            Err(Error::Auth { .. })
        ));
    }

    #[test]
    fn refuses_paid_and_trial_audio() {
        let full = Some(Duration::from_secs(200));
        let entry = json!({"url": "http://m.music.126.net/a.mp3", "type": "mp3",
                           "br": 128000, "time": 200000, "expi": 1200, "size": 5});
        let source = media_from(&entry, full).unwrap();
        assert!(source.url.starts_with("https://"));
        assert_eq!(source.codec, Codec::Mp3);
        assert!(source.expires_at.is_some() && !source.preview);
        for refused in [
            json!({"url": null, "fee": 1}),
            json!({"url": "http://x", "freeTrialInfo": {"start": 0}}),
            json!({"url": "http://x", "time": 30000}),
        ] {
            assert!(matches!(
                media_from(&refused, full),
                Err(Error::AccessDenied { .. })
            ));
        }
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_metadata_and_audio() {
        let p = NetEase::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let track = p.track("186016").await.unwrap();
        assert!(track.album.is_some() && track.duration.is_some());
        let album = p
            .collection(&Link::new(EntityKind::Album, "18905"), 3)
            .await
            .unwrap();
        assert_eq!(album.tracks.len(), 3);
        let playlist = p
            .collection(&Link::new(EntityKind::Playlist, "3778678"), 5)
            .await
            .unwrap();
        assert!(!playlist.tracks.is_empty() && playlist.truncated);
        let artist = p
            .collection(&Link::new(EntityKind::Artist, "6452"), 3)
            .await
            .unwrap();
        assert!(!artist.tracks.is_empty());

        let hits = p
            .search(&SearchRequest::tracks("纯音乐", 12))
            .await
            .unwrap();
        let mut played = false;
        for candidate in hits.into_iter().filter_map(SearchHit::into_track) {
            match p.resolve_audio(&candidate).await {
                Ok(source) => {
                    let mut request = p.http.get(&source.url).header("Range", "bytes=0-4095");
                    for (name, value) in &source.headers {
                        request = request.header(name, value);
                    }
                    let mut response = p.http.send(ID, request).await.unwrap();
                    assert!(!response.chunk().await.unwrap().unwrap().is_empty());
                    played = true;
                    break;
                }
                Err(error) => println!("candidate refused: {error}"),
            }
        }
        assert!(played, "no free track could be played");
        p.health().await.unwrap();
    }
}
