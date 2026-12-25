//! hearthis.at: mixes, remixes and podcasts, through its public API.
//!
//! Only the API host is contacted. The `stream_url` of a track leads to the
//! website, which wants a browser; the same path on the API leads to the audio.

use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::Value;
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::HearThis;
const API: &str = "https://api-v2.hearthis.at";
const SITE: &str = "https://hearthis.at";
/// The API asks its clients to name themselves.
const USER_AGENT: &str = concat!("resonare/", env!("CARGO_PKG_VERSION"));
/// A track takes about 10 KiB, so that a full page stays below 1 MiB.
const PAGE: usize = 50;
/// First path segments that belong to the website, not to an artist.
const RESERVED: &[&str] = &[
    "api",
    "categories",
    "charts",
    "events",
    "feed",
    "groups",
    "help",
    "login",
    "maps",
    "my",
    "news",
    "premium",
    "register",
    "search",
    "set",
    "sets",
    "settings",
    "tracks",
    "upload",
    "wishlist",
];

pub struct HearThis {
    http: Http,
    described: Described<MediaSource>,
}

impl HearThis {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
        }
    }

    async fn api<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let request = self.http.get(format!("{API}/{path}")).query(query);
        let request = request.header(reqwest::header::USER_AGENT, USER_AGENT);
        self.http.json(ID, request).await
    }

    fn describe(&self, value: &Value) -> Result<TrackInfo> {
        let track =
            track_from(value).ok_or_else(|| Error::NotFound(format!("{ID}: not a track")))?;
        self.described.keep(&track.id, stream(value, &track.id));
        Ok(track)
    }

    async fn object(&self, id: &str) -> Result<Value> {
        let value: Value = self.api(&format!("{}/", checked(id)?), &[]).await?;
        // A private track without its secret is an empty list.
        if text(&value["id"]).is_none() {
            return Err(Error::NotFound(format!("{ID}: nothing at this address")));
        }
        Ok(value)
    }

    async fn artist(&self, id: &str, limit: usize) -> Result<Collection> {
        let user = self.object(id).await?;
        let name = text(&user["username"]).ok_or_else(|| Error::parse(ID, "missing name"))?;
        let total = number(&user["track_count"]).map(|n| n as usize);
        let count = limit.clamp(1, PAGE).to_string();
        let (mut tracks, mut seen) = (Vec::new(), 0);
        for page in 1.. {
            let page = page.to_string();
            let query = [("type", "tracks"), ("page", &*page), ("count", &*count)];
            let items = list(self.api(&format!("{id}/"), &query).await?)?;
            seen += items.len();
            tracks.extend(items.iter().filter_map(track_from));
            if items.is_empty() || tracks.len() >= limit || total.is_none_or(|n| seen >= n) {
                break;
            }
        }
        tracks.truncate(limit);
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Artist,
            id: id.to_owned(),
            url: format!("{SITE}/{id}/"),
            author: Some(name.clone()),
            title: name,
            artwork: text(&user["avatar_url"]),
            truncated: total.is_some_and(|n| n > tracks.len()),
            total,
            tracks,
        })
    }

    /// The API has no object for a set, only its tracks, and all of them.
    async fn set(&self, id: &str, limit: usize) -> Result<Collection> {
        let items = list(self.api(&format!("{}/", checked(id)?), &[]).await?)?;
        if items.is_empty() {
            return Err(Error::NotFound(format!("{ID}: no such set, or empty")));
        }
        let tracks: Vec<_> = items.iter().filter_map(track_from).take(limit).collect();
        let slug = id.rsplit('/').next().unwrap_or(id);
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Playlist,
            id: id.to_owned(),
            url: format!("{SITE}/{id}/"),
            title: slug.to_owned(),
            author: None,
            artwork: tracks.first().and_then(|track| track.artwork.clone()),
            truncated: items.len() > tracks.len(),
            total: Some(items.len()),
            tracks,
        })
    }
}

/// An id is a path on the site: `artist`, `artist/track` or `set/name`.
fn checked(id: &str) -> Result<&str> {
    let mut segments = id.split('/');
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if segments.clone().count() <= 2 && segments.all(plain) {
        Ok(id)
    } else {
        Err(Error::NotFound(format!("{ID}: invalid id")))
    }
}

fn parse_link(url: &Url) -> Option<Link> {
    if !matches!(url.host_str()?, "hearthis.at" | "www.hearthis.at") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let kind = match segments.as_slice() {
        ["set", _] => EntityKind::Playlist,
        [first, ..] if RESERVED.contains(first) => return None,
        [_] => EntityKind::Artist,
        [
            _,
            "tracks" | "sets" | "groups" | "likes" | "following" | "follower" | "live",
        ] => {
            return None;
        }
        [_, _] => EntityKind::Track,
        _ => return None,
    };
    let id = segments.join("/");
    checked(&id).ok()?;
    Some(Link::new(kind, id))
}

/// The items of an answer. A search without any is an object instead.
fn list(value: Value) -> Result<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items),
        Value::Object(answer) if answer.get("success") == Some(&Value::Bool(false)) => {
            Ok(Vec::new())
        }
        _ => Err(Error::parse(ID, "not a list")),
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Most numbers come as strings.
fn number(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn is_set(v: &Value) -> bool {
    v.as_bool().unwrap_or(false) || number(v).is_some_and(|n| n != 0)
}

/// The id in the address of an item, and that address on the site.
fn address(v: &Value) -> Option<(String, String)> {
    let path = v["permalink_url"].as_str()?.strip_prefix(SITE)?;
    let id = path.trim_matches('/');
    checked(id).ok()?;
    Some((id.to_owned(), format!("{SITE}/{id}/")))
}

fn track_from(v: &Value) -> Option<TrackInfo> {
    let (id, url) = address(v)?;
    let mut track = TrackInfo::new(ID, id, url, text(&v["title"])?);
    track.artists = text(&v["user"]["username"]).into_iter().collect();
    track.duration = number(&v["duration"])
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs);
    track.artwork = text(&v["artwork_url"]);
    track.popularity = number(&v["playback_count"]);
    Some(track)
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let (id, url) = address(v)?;
    let (title, author) = if kind == EntityKind::Artist {
        (text(&v["username"])?, None)
    } else {
        (text(&v["title"])?, text(&v["user"]["username"]))
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        id,
        url,
        title,
        author,
        track_count: number(&v["track_count"]).map(|n| n as usize),
    })
}

fn stream(v: &Value, id: &str) -> Result<MediaSource> {
    if is_set(&v["fan_exclusive_play"]) {
        return Err(Error::denied(ID, "only for fans of the artist"));
    }
    if is_set(&v["private"]) {
        return Err(Error::denied(ID, "the track is private"));
    }
    if is_set(&v["is_live"]) {
        return Err(Error::Unsupported(format!("{ID} live broadcasts")));
    }
    let mut source = MediaSource::progressive(ID, format!("{API}/{id}/listen/"));
    source.container = Container::Mp3;
    source.codec = Codec::Mp3;
    source.headers = vec![("User-Agent".into(), USER_AGENT.into())];
    source.bitrate_bps =
        number(&v["stream_quality"]).and_then(|kbps| u32::try_from(kbps).ok()?.checked_mul(1000));
    Ok(source)
}

#[async_trait]
impl Provider for HearThis {
    fn trim(&self) {
        self.described.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            search_artists: true,
            search_playlists: true,
            collections: true,
            audio: true,
            ..Capabilities::default()
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let wanted = match request.kind {
            EntityKind::Track => "tracks",
            EntityKind::Artist => "user",
            EntityKind::Playlist => "playlists",
            EntityKind::Album | EntityKind::Video => {
                return Err(Error::Unsupported(format!("{ID} albums")));
            }
        };
        let count = request.limit.clamp(1, PAGE).to_string();
        let query = [
            ("t", &*request.query),
            ("type", wanted),
            ("page", "1"),
            ("count", &*count),
        ];
        let items = list(self.api("search", &query).await?)?;
        let hit = |v: &Value| match request.kind {
            EntityKind::Track => track_from(v).map(SearchHit::track),
            kind => summary_from(v, kind).map(SearchHit::Collection),
        };
        Ok(items.iter().filter_map(hit).take(request.limit).collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.describe(&self.object(id).await?)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        if link.kind == EntityKind::Artist {
            self.artist(&link.id, limit).await
        } else {
            self.set(&link.id, limit).await
        }
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        stream(&self.object(&track.id).await?, &track.id)
    }

    async fn health(&self) -> Result<()> {
        self.search(&SearchRequest::tracks("music", 1))
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_links() {
        let link = |url: &str| parse_link(&Url::parse(url).unwrap());
        for (url, kind, id) in [
            (
                "https://hearthis.at/dj/mix-1/?x=1",
                EntityKind::Track,
                "dj/mix-1",
            ),
            ("https://www.hearthis.at/dj", EntityKind::Artist, "dj"),
            (
                "https://hearthis.at/set/44-17/",
                EntityKind::Playlist,
                "set/44-17",
            ),
        ] {
            assert_eq!(link(url), Some(Link::new(kind, id)), "{url}");
        }
        for other in [
            "https://hearthis.at/",
            "https://hearthis.at/api/",
            "https://hearthis.at/search/x",
            "https://hearthis.at/dj/likes/",
            // The third segment is the secret of a private track.
            "https://hearthis.at/dj/mix-1/secret/",
            "https://hearthis.at.example.org/dj/mix-1/",
        ] {
            assert_eq!(link(other), None, "{other}");
        }
    }

    #[test]
    fn an_id_cannot_leave_its_path() {
        for bad in ["", "a/", "a/b/c", "../x", "a/b?c", "a/%2e%2e", "a/b#c"] {
            assert!(checked(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_search_without_results_is_empty_and_other_answers_are_errors() {
        let none = json!({"success": false, "message": "No results found"});
        assert!(list(none).unwrap().is_empty());
        assert!(list(json!({"status": "error"})).is_err());
    }

    fn item() -> Value {
        json!({
            "id": "1", "private": "0", "duration": "258", "stream_quality": "320",
            "title": " Mix ", "permalink_url": "https://hearthis.at/dj/mix-1/",
            "user": {"username": "DJ"}, "playback_count": "12",
            "artwork_url": "https://img.hearthis.at/1.jpg",
            "fan_exclusive_play": "0", "is_live": false
        })
    }

    #[test]
    fn reads_numbers_that_are_strings() {
        let track = track_from(&item()).unwrap();
        assert_eq!((&*track.id, &*track.title), ("dj/mix-1", "Mix"));
        assert_eq!(track.artists, ["DJ"]);
        assert_eq!(track.duration, Some(Duration::from_secs(258)));
        assert_eq!(track.popularity, Some(12));
        let mut unknown = item();
        unknown["duration"] = json!("0");
        assert_eq!(track_from(&unknown).unwrap().duration, None);
        unknown["permalink_url"] = json!("https://example.org/dj/mix-1/");
        assert!(track_from(&unknown).is_none());
    }

    #[test]
    fn streams_only_what_everybody_may_hear() {
        let source = stream(&item(), "dj/mix-1").unwrap();
        assert_eq!(source.url, "https://api-v2.hearthis.at/dj/mix-1/listen/");
        assert_eq!(source.bitrate_bps, Some(320_000));
        for (key, value) in [
            ("fan_exclusive_play", json!("1")),
            ("fan_exclusive_play", json!(1)),
            ("private", json!("1")),
        ] {
            let mut refused = item();
            refused[key] = value;
            let answer = stream(&refused, "dj/mix-1");
            assert!(matches!(answer, Err(Error::AccessDenied { .. })), "{key}");
        }
        let mut live = item();
        live["is_live"] = json!(true);
        assert!(matches!(stream(&live, "a/b"), Err(Error::Unsupported(_))));
        let mut named = item();
        named["stream_quality"] = json!("lossless");
        assert_eq!(stream(&named, "a/b").unwrap().bitrate_bps, None);
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_reply() {
        let provider = HearThis::new(&ProviderContext::offline());
        let track = provider.describe(&item()).unwrap();
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(source.url, "https://api-v2.hearthis.at/dj/mix-1/listen/");
        // Asked again, its address did not work: the track is looked up anew.
        assert!(provider.resolve_audio(&track).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use std::sync::Arc;

    use super::*;
    use crate::config::ResonareConfig;

    #[tokio::test]
    async fn live_search_artist_set_and_audio() {
        let p = HearThis::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let mut request = SearchRequest::tracks("house", 10);
        for kind in [EntityKind::Track, EntityKind::Artist, EntityKind::Playlist] {
            request.kind = kind;
            assert!(!p.search(&request).await.unwrap().is_empty(), "{kind:?}");
        }
        let nothing = SearchRequest::tracks("zzqxjkvwpy", 10);
        assert!(p.search(&nothing).await.unwrap().is_empty());

        let artist = Link::new(EntityKind::Artist, "djxxx");
        let artist = p.collection(&artist, 60).await.unwrap();
        assert!(artist.tracks.len() == 60 && artist.truncated);
        let set = Link::new(EntityKind::Playlist, "set/44353-1702678");
        assert_eq!(p.collection(&set, 20).await.unwrap().tracks.len(), 20);

        let track = p.track(&artist.tracks[0].id).await.unwrap();
        let source = p.resolve_audio(&track).await.unwrap();
        // From the middle, which is how a seek reads it.
        let mut get = p
            .http
            .get(&source.url)
            .header("Range", "bytes=1000000-1004095");
        for (name, value) in &source.headers {
            get = get.header(name, value);
        }
        let response = p.http.send(ID, get).await.unwrap();
        assert_eq!(response.status().as_u16(), 206);
        assert_eq!(response.headers()["content-type"], "audio/mpeg");
        assert!(matches!(
            p.track("nobody-here-at-all/nothing").await,
            Err(Error::NotFound(_))
        ));
        p.health().await.unwrap();
    }
}
