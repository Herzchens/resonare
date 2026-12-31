//! Audiomack through its documented data API. Needs the consumer key and
//! secret that Audiomack gives to approved applications.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::Method;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::Value;
use sha1::Sha1;
use url::Url;

use crate::config::ResonareConfig;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Audiomack;
const API: &str = "https://api.audiomack.com/v1";
const SITE: &str = "https://audiomack.com";
const PAGE: usize = 50;
/// Uploads are songs and albums mixed, so that pages may hold no song at all.
const MAX_PAGES: usize = 20;
/// How long the address of a stream can be opened, according to the API.
const STREAM_LIFETIME: Duration = Duration::from_secs(10);
/// What OAuth leaves as it is, RFC 5849 section 3.6.
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');
/// First path segments that belong to the website, not to an artist.
const RESERVED: &[&str] = &[
    "about",
    "albums",
    "artists",
    "blog",
    "charts",
    "contact-us",
    "creators",
    "dashboard",
    "data-api",
    "discover",
    "feed",
    "help",
    "join",
    "login",
    "notifications",
    "playlists",
    "premium",
    "recent",
    "search",
    "settings",
    "songs",
    "trending-now",
    "upload",
    "world",
];

pub struct Audiomack {
    http: Http,
    config: Arc<ResonareConfig>,
}

impl Audiomack {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            config: ctx.config.clone(),
        }
    }

    fn consumer(&self) -> Option<(&str, &str)> {
        fn given(value: Option<&str>) -> Option<&str> {
            value.map(str::trim).filter(|value| !value.is_empty())
        }
        let credentials = &self.config.credentials;
        Some((
            given(credentials.audiomack_consumer_key.as_deref())?,
            given(credentials.audiomack_consumer_secret.as_deref())?,
        ))
    }

    async fn api(&self, method: Method, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let consumer = self.consumer().ok_or_else(|| {
            Error::auth(
                ID,
                "audiomack_consumer_key and audiomack_consumer_secret are not configured",
            )
        })?;
        let url = format!("{API}/{path}");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        // Differently seeded on every call.
        let random = RandomState::new().build_hasher().finish();
        let nonce = format!("{:x}{random:016x}", now.subsec_nanos());
        let signed = authorization(
            (method.as_str(), &url, query),
            consumer,
            now.as_secs(),
            &nonce,
        )?;
        let mut signed = HeaderValue::from_str(&signed)
            .map_err(|_| Error::auth(ID, "the consumer key is not valid"))?;
        signed.set_sensitive(true);
        let request = self.http.raw().request(method, url).query(query);
        self.http
            .json(ID, request.header(AUTHORIZATION, signed))
            .await
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let mut answer = self.api(Method::GET, path, query).await?;
        // The documentation shows some single items without the envelope.
        Ok(match answer.get_mut("results") {
            Some(results) => results.take(),
            None => answer,
        })
    }

    async fn object(&self, path: &str) -> Result<Value> {
        let value = self.get(path, &[]).await?;
        if value.is_object() {
            Ok(value)
        } else {
            Err(Error::NotFound(format!("{ID}: nothing at this address")))
        }
    }

    /// A song by its number, or by the artist and name in its address.
    async fn song(&self, id: &str) -> Result<Value> {
        let path = if is_number(id) {
            format!("music/{id}")
        } else {
            format!("music/song/{}", address(id)?)
        };
        let song = self.object(&path).await?;
        if song["type"].as_str().is_some_and(|kind| kind != "song") {
            return Err(Error::NotFound(format!("{ID}: not a song")));
        }
        Ok(song)
    }

    async fn artist(&self, id: &str, limit: usize) -> Result<Collection> {
        let artist = self.object(&format!("artist/{id}")).await?;
        let name = text(&artist["name"]).ok_or_else(|| Error::parse(ID, "missing name"))?;
        let count = PAGE.to_string();
        let (mut tracks, mut more) = (Vec::new(), true);
        for page in 1..=MAX_PAGES {
            let path = format!("artist/{id}/uploads/page/{page}");
            let items = list(self.get(&path, &[("limit", &count)]).await?)?;
            tracks.extend(items.iter().filter_map(|item| track_from(item, None)));
            more = items.len() >= PAGE;
            if !more || tracks.len() > limit {
                break;
            }
        }
        let truncated = more || tracks.len() > limit;
        tracks.truncate(limit);
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Artist,
            id: id.to_owned(),
            url: format!("{SITE}/{id}"),
            author: Some(name.clone()),
            title: name,
            artwork: text(&artist["image"]),
            truncated,
            // The number of uploads counts albums too.
            total: None,
            tracks,
        })
    }
}

fn encoded(text: &str) -> String {
    utf8_percent_encode(text, UNRESERVED).to_string()
}

/// The `Authorization` header of a request that acts for no user, RFC 5849.
fn authorization(
    (method, url, query): (&str, &str, &[(&str, &str)]),
    (key, secret): (&str, &str),
    timestamp: u64,
    nonce: &str,
) -> Result<String> {
    let timestamp = timestamp.to_string();
    let oauth = [
        ("oauth_consumer_key", key),
        ("oauth_nonce", nonce),
        ("oauth_signature_method", "HMAC-SHA1"),
        ("oauth_timestamp", &timestamp),
        ("oauth_version", "1.0"),
    ];
    let mut signed: Vec<_> = query
        .iter()
        .chain(&oauth)
        .map(|(name, value)| (encoded(name), encoded(value)))
        .collect();
    signed.sort_unstable();
    let signed: Vec<_> = signed.iter().map(|(n, v)| format!("{n}={v}")).collect();
    let base = format!("{method}&{}&{}", encoded(url), encoded(&signed.join("&")));
    let mut mac = Hmac::<Sha1>::new_from_slice(format!("{}&", encoded(secret)).as_bytes())
        .map_err(|_| Error::auth(ID, "the consumer secret is not valid"))?;
    mac.update(base.as_bytes());
    let signature = STANDARD.encode(mac.finalize().into_bytes());

    let mut header = String::from("OAuth ");
    for (name, value) in oauth {
        header.push_str(&format!("{name}=\"{}\", ", encoded(value)));
    }
    header.push_str(&format!("oauth_signature=\"{}\"", encoded(&signature)));
    Ok(header)
}

fn is_number(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn is_slug(s: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    !s.is_empty() && s.bytes().all(plain) && !s.bytes().all(|b| b == b'.')
}

/// `artist/name`, the two parts that name a song, album or playlist.
fn address(id: &str) -> Result<&str> {
    match id.split_once('/') {
        Some((artist, name)) if is_slug(artist) && is_slug(name) => Ok(id),
        _ => Err(Error::NotFound(format!("{ID}: invalid id"))),
    }
}

fn kind_of(segment: &str) -> Option<EntityKind> {
    Some(match segment {
        "song" => EntityKind::Track,
        "album" => EntityKind::Album,
        "playlist" => EntityKind::Playlist,
        _ => return None,
    })
}

fn parse_link(url: &Url) -> Option<Link> {
    if !matches!(url.host_str()?, "audiomack.com" | "www.audiomack.com") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let segments = match segments.as_slice() {
        ["embed", rest @ ..] => rest,
        all => all,
    };
    let (kind, artist, name) = match segments {
        [artist] if is_slug(artist) && !RESERVED.contains(artist) => {
            return Some(Link::new(EntityKind::Artist, *artist));
        }
        // The older addresses began with the kind.
        [kind, artist, name] if kind_of(kind).is_some() => (kind_of(kind)?, artist, name),
        [artist, kind, name] => (kind_of(kind)?, artist, name),
        _ => return None,
    };
    let id = format!("{artist}/{name}");
    address(&id).ok()?;
    Some(Link::new(kind, id))
}

fn list(value: Value) -> Result<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(Error::parse(ID, "not a list")),
    }
}

/// Ids and numbers come as strings, and not always.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn number(v: &Value) -> Option<u64> {
    text(v)?.parse().ok()
}

/// The artist and name in the address of an item.
fn slugs(v: &Value) -> Option<String> {
    let owner = [&v["uploader"], &v["artist"]]
        .into_iter()
        .find_map(|owner| text(&owner["url_slug"]))?;
    let id = format!("{owner}/{}", text(&v["url_slug"])?);
    address(&id).ok()?;
    Some(id)
}

/// `album` holds what its songs may leave out. Albums among songs are no song.
fn track_from(v: &Value, album: Option<&Value>) -> Option<TrackInfo> {
    if v["type"].as_str().is_some_and(|kind| kind != "song") {
        return None;
    }
    let id = text(&v["id"]).filter(|id| is_number(id))?;
    let url = match (slugs(v), album.and_then(slugs)) {
        (Some(song), _) => {
            let (artist, name) = song.split_once('/')?;
            format!("{SITE}/{artist}/song/{name}")
        }
        (None, Some(album)) => {
            let (artist, name) = album.split_once('/')?;
            format!("{SITE}/{artist}/album/{name}")
        }
        (None, None) => return None,
    };
    let field = |name: &str| text(&v[name]).or_else(|| text(&album?[name]));
    let mut track = TrackInfo::new(ID, id, url, text(&v["title"])?);
    track.artists = field("artist").into_iter().collect();
    track.artists.extend(
        text(&v["featuring"])
            .iter()
            .flat_map(|names| names.split(','))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
    );
    track.album = text(&v["album"]).or_else(|| text(&album?["title"]));
    track.artwork = field("image");
    track.isrc = text(&v["isrc"]);
    track.duration = number(&v["duration"])
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs);
    Some(track)
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let (id, url, title, author) = if kind == EntityKind::Artist {
        let id = text(&v["url_slug"]).filter(|slug| is_slug(slug))?;
        let url = format!("{SITE}/{id}");
        (id, url, text(&v["name"])?, None)
    } else {
        if v["type"].as_str().is_some_and(|kind| kind != "album") {
            return None;
        }
        let id = slugs(v)?;
        let (artist, name) = id.split_once('/')?;
        let url = format!("{SITE}/{artist}/album/{name}");
        (id, url, text(&v["title"])?, text(&v["artist"]))
    };
    let count = if kind == EntityKind::Artist {
        &v["upload_count"]
    } else {
        &v["track_count"]
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        id,
        url,
        title,
        author,
        track_count: number(count).and_then(|n| usize::try_from(n).ok()),
    })
}

/// The stream behind an address that can be opened for a few seconds only.
fn stream(address: &Value, now: SystemTime) -> Result<MediaSource> {
    let address = address
        .as_str()
        .ok_or_else(|| Error::parse(ID, "no stream address"))?;
    let url = Url::parse(address).map_err(|_| Error::parse(ID, "invalid stream address"))?;
    let (container, codec) = match url.path().rsplit_once('.').map(|(_, end)| end) {
        Some("mp3") => (Container::Mp3, Codec::Mp3),
        Some("m4a" | "mp4") => (Container::Mp4, Codec::Aac),
        _ => (Container::Unknown, Codec::Unknown),
    };
    let stated = url
        .query_pairs()
        .find(|(name, _)| name == "Expires")
        .and_then(|(_, at)| UNIX_EPOCH.checked_add(Duration::from_secs(at.parse().ok()?)));
    let mut source = MediaSource::progressive(ID, address);
    source.container = container;
    source.codec = codec;
    // So short that for a clock a few seconds ahead a fresh address seems old.
    source.expires_at = stated
        .filter(|at| *at > now)
        .or_else(|| now.checked_add(STREAM_LIFETIME));
    Ok(source)
}

#[async_trait]
impl Provider for Audiomack {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        let ready = self.consumer().is_some();
        Capabilities {
            search: ready,
            search_albums: ready,
            search_artists: ready,
            // Playlists open by link; the API has no search for them.
            search_playlists: false,
            collections: ready,
            audio: ready,
            video: false,
            related: false,
            requires_auth: true,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let show = match request.kind {
            EntityKind::Track => "songs",
            EntityKind::Album => "albums",
            EntityKind::Artist => "artists",
            EntityKind::Playlist | EntityKind::Video => {
                return Err(Error::Unsupported(format!("{ID} playlist search")));
            }
        };
        let limit = request.limit.clamp(1, PAGE).to_string();
        let query = [("q", &*request.query), ("show", show), ("limit", &limit)];
        let items = list(self.get("search", &query).await?)?;
        let hit = |v: &Value| match request.kind {
            EntityKind::Track => track_from(v, None).map(SearchHit::track),
            kind => summary_from(v, kind).map(SearchHit::Collection),
        };
        Ok(items.iter().filter_map(hit).take(request.limit).collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        track_from(&self.song(id).await?, None).ok_or_else(|| Error::parse(ID, "incomplete song"))
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let (path, segment) = match link.kind {
            EntityKind::Artist if is_slug(&link.id) => return self.artist(&link.id, limit).await,
            EntityKind::Album => ("music/album", "album"),
            EntityKind::Playlist => ("playlist", "playlist"),
            _ => return Err(Error::Unsupported(format!("{ID} collection kind"))),
        };
        let id = address(&link.id)?;
        let parent = self.object(&format!("{path}/{id}")).await?;
        let items = list(parent["tracks"].clone())?;
        let album = (link.kind == EntityKind::Album).then_some(&parent);
        let tracks: Vec<_> = items
            .iter()
            .filter_map(|item| track_from(item, album))
            .take(limit)
            .collect();
        let (artist, name) = id.split_once('/').unwrap_or_default();
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: id.to_owned(),
            url: format!("{SITE}/{artist}/{segment}/{name}"),
            title: text(&parent["title"]).ok_or_else(|| Error::parse(ID, "missing title"))?,
            // Of an album its artist, of a playlist the user who made it.
            author: text(&parent["artist"]).or_else(|| text(&parent["artist"]["name"])),
            artwork: text(&parent["image"]),
            truncated: items.len() > tracks.len(),
            total: Some(items.len()),
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        let id = if is_number(&track.id) {
            track.id.clone()
        } else {
            text(&self.song(&track.id).await?["id"])
                .filter(|id| is_number(id))
                .ok_or_else(|| Error::parse(ID, "missing id"))?
        };
        let path = format!("music/{id}/play");
        stream(
            &self.api(Method::POST, &path, &[]).await?,
            SystemTime::now(),
        )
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

    /// Signatures computed with OpenSSL, from base strings written by hand.
    #[test]
    fn signs_as_oauth_asks() {
        let query = [
            ("q", "L\u{1ea1}c tr\u{f4}i & (remix)"),
            ("show", "songs"),
            ("limit", "20"),
        ];
        for (method, path, query, expected) in [
            (
                "GET",
                "search",
                &query[..],
                "UXfqOnawWdOoPNrpjfk2qK5uo2Y%3D",
            ),
            (
                "POST",
                "music/162/play",
                &[][..],
                "bC62gKty2F737aTTc8iC%2BAYPw4s%3D",
            ),
        ] {
            let url = format!("{API}/{path}");
            let request = (method, url.as_str(), query);
            let header = authorization(request, ("key", "s3cr3t/+"), 1_411_644_853, "abc").unwrap();
            assert_eq!(
                header,
                format!(
                    "OAuth oauth_consumer_key=\"key\", oauth_nonce=\"abc\", \
                     oauth_signature_method=\"HMAC-SHA1\", oauth_timestamp=\"1411644853\", \
                     oauth_version=\"1.0\", oauth_signature=\"{expected}\""
                )
            );
            assert!(!header.contains("s3cr3t"));
        }
    }

    #[test]
    fn parses_links() {
        let link = |url: &str| parse_link(&Url::parse(url).unwrap());
        for (url, kind, id) in [
            ("/justa-test", EntityKind::Artist, "justa-test"),
            ("/a/song/b-c?key=1", EntityKind::Track, "a/b-c"),
            ("/a/album/b", EntityKind::Album, "a/b"),
            ("/a/playlist/b/", EntityKind::Playlist, "a/b"),
            ("/song/a/b", EntityKind::Track, "a/b"),
            ("/embed/album/a/b", EntityKind::Album, "a/b"),
            ("/embed/a/song/b", EntityKind::Track, "a/b"),
        ] {
            let found = link(&format!("{SITE}{url}"));
            assert_eq!(found, Some(Link::new(kind, id)), "{url}");
        }
        for other in [
            "https://audiomack.com/",
            "https://audiomack.com/search?q=x",
            "https://audiomack.com/a/song",
            "https://audiomack.com/a/video/b",
            "https://audiomack.com/a/song/b%2Fc",
            "https://audiomack.com.example.org/a/song/b",
        ] {
            assert_eq!(link(other), None, "{other}");
        }
    }

    #[test]
    fn an_id_cannot_leave_its_path() {
        for bad in [
            "", "a", "a/", "/b", "../x", "a/..", "a/b/c", "a/b?c", "a/%2e",
        ] {
            assert!(address(bad).is_err(), "{bad}");
        }
    }

    /// The song in the documentation, shortened.
    fn song() -> Value {
        json!({
            "id": "162", "type": "song", "title": "Last in Class", "artist": "Something",
            "featuring": "One, Two", "album": "", "url_slug": "last-in-class",
            "image": "https://assets.dev.audiomack.com/1.jpeg", "status": "complete",
            "uploader": {"id": "5", "url_slug": "justa-test", "name": "Justa Test"}
        })
    }

    #[test]
    fn reads_songs_and_leaves_albums_out() {
        let track = track_from(&song(), None).unwrap();
        assert_eq!((&*track.id, &*track.title), ("162", "Last in Class"));
        assert_eq!(
            track.url,
            "https://audiomack.com/justa-test/song/last-in-class"
        );
        assert_eq!(track.artists, ["Something", "One", "Two"]);
        assert_eq!((track.album, track.duration), (None, None));
        let mut album = song();
        album["type"] = json!("album");
        assert!(track_from(&album, None).is_none());
        let found = summary_from(&album, EntityKind::Album).unwrap();
        assert_eq!(found.id, "justa-test/last-in-class");
        assert!(summary_from(&song(), EntityKind::Album).is_none());
    }

    #[test]
    fn a_song_takes_what_it_lacks_from_its_album() {
        let mut album = song();
        album["type"] = json!("album");
        let bare = json!({"id": 7, "title": "Track", "duration": "61"});
        assert!(track_from(&bare, None).is_none());
        let track = track_from(&bare, Some(&album)).unwrap();
        assert_eq!(track.artists, ["Something"]);
        assert_eq!(track.album.as_deref(), Some("Last in Class"));
        assert_eq!(track.duration, Some(Duration::from_secs(61)));
        assert_eq!(
            track.url,
            "https://audiomack.com/justa-test/album/last-in-class"
        );
    }

    #[test]
    fn a_stream_expires_when_its_address_says_so() {
        let address = "https://songs.dev.audiomack.com/streaming/a/b.mp3?Expires=1000&Signature=x";
        let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
        let source = stream(&json!(address), at(995)).unwrap();
        assert_eq!(source.expires_at, Some(at(1000)));
        assert_eq!(
            (source.container, source.codec),
            (Container::Mp3, Codec::Mp3)
        );
        assert_eq!((source.url.as_str(), source.preview), (address, false));
        // A fresh address cannot be old: the clock here is ahead.
        for address in [address, "https://songs.dev.audiomack.com/a/b.mp3"] {
            let source = stream(&json!(address), at(1003)).unwrap();
            assert_eq!(source.expires_at, Some(at(1013)));
        }
        assert!(stream(&json!({"errorcode": 1005}), at(0)).is_err());
    }

    fn provider(key: &str, secret: &str) -> Audiomack {
        let mut config = ResonareConfig::default();
        config.credentials.audiomack_consumer_key = Some(key.into());
        config.credentials.audiomack_consumer_secret = Some(secret.into());
        Audiomack::new(&ProviderContext {
            http: Http::new(Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(config),
        })
    }

    #[tokio::test]
    async fn half_a_credential_is_reported_without_io() {
        assert!(provider("k", "s").capabilities().audio);
        for (key, secret) in [("k", " "), ("", "s")] {
            let provider = provider(key, secret);
            assert!(!provider.capabilities().search);
            assert!(matches!(provider.track("1").await, Err(Error::Auth { .. })));
        }
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    fn provider(key: String, secret: String) -> Audiomack {
        let mut config = ResonareConfig::default();
        config.credentials.audiomack_consumer_key = Some(key);
        config.credentials.audiomack_consumer_secret = Some(secret);
        Audiomack::new(&ProviderContext {
            http: Http::new(Duration::from_secs(20), 2, 8 << 20, false).unwrap(),
            config: Arc::new(config),
        })
    }

    #[tokio::test]
    async fn live_rejects_an_unknown_consumer() {
        let result = provider("nobody".into(), "nothing".into()).health().await;
        println!("audiomack with an unknown consumer: {result:?}");
        assert!(matches!(
            result,
            Err(Error::Auth { .. } | Error::AccessDenied { .. })
        ));
    }

    /// With `AUDIOMACK_CONSUMER_KEY` and `AUDIOMACK_CONSUMER_SECRET` set.
    #[tokio::test]
    #[ignore = "needs the credentials of an approved application"]
    async fn live_search_collections_and_audio() {
        let given = |name: &str| std::env::var(name).expect(name);
        let p = provider(
            given("AUDIOMACK_CONSUMER_KEY"),
            given("AUDIOMACK_CONSUMER_SECRET"),
        );
        let mut request = SearchRequest::tracks("afrobeats", 10);
        let mut found = Vec::new();
        for kind in [EntityKind::Artist, EntityKind::Album, EntityKind::Track] {
            request.kind = kind;
            found = p.search(&request).await.unwrap();
            assert!(!found.is_empty(), "{kind:?}");
            if let SearchHit::Collection(first) = &found[0] {
                let link = Link::new(kind, &*first.id);
                let opened = p.collection(&link, 20).await.unwrap();
                assert!(!opened.tracks.is_empty(), "{kind:?}");
            }
        }
        let SearchHit::Track(track) = &found[0] else {
            panic!("not a track");
        };
        let track = p.track(&track.id).await.unwrap();
        let by_address = p.parse_url(&Url::parse(&track.url).unwrap()).unwrap();
        assert_eq!(p.track(&by_address.id).await.unwrap().id, track.id);
        let source = p.resolve_audio(&track).await.unwrap();
        println!("{source:?}, expires {:?}", source.expires_at);
        let get = p.http.get(&source.url).header("Range", "bytes=0-4095");
        let response = p.http.send(ID, get).await.unwrap();
        assert_eq!(response.status().as_u16(), 206);
        println!("{:?}", response.headers().get("content-range"));
    }
}
