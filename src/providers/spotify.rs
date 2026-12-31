//! Spotify metadata. Audio is never offered: Spotify streams are DRM protected
//! and previews are not full tracks.
//!
//! Sources, tried in order for lookups and collections:
//! 1. the official Web API, when client credentials are configured;
//! 2. the web player's partner API, when an `sp_dc` cookie is configured;
//! 3. the public embed page, which needs no credentials.
//!
//! Search needs one of the two credentials. ISRC and popularity come only from
//! the official API.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::header::{
    ACCEPT, ACCEPT_LANGUAGE, COOKIE, DATE, HeaderValue, ORIGIN, REFERER, SET_COOKIE, USER_AGENT,
};
use serde_json::{Value, json};
use sha1::Sha1;
use url::Url;

use crate::cache::Bounded;
use crate::config::{CacheSettings, ResonareConfig};
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::{ProviderContext, first_market};
use crate::types::{Collection, EntityKind, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Spotify;
const SITE: &str = "https://open.spotify.com";
const HOME: &str = "https://open.spotify.com/";
const TOKEN_URL: &str = "https://open.spotify.com/api/token";
const CLIENT_TOKEN_URL: &str = "https://clienttoken.spotify.com/v1/clienttoken";
const APP_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const PARTNER_URL: &str = "https://api-partner.spotify.com/pathfinder/v1/query";
const WEB_API: &str = "https://api.spotify.com/v1";
const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const FALLBACK_CLIENT_VERSION: &str = "1.2.93.427.ge5dd628d";
const FALLBACK_DEVICE_ID: &str = "some_random_device_id";
/// What the player of an embed page describes its track with.
const METADATA_URL: &str = "https://spclient.wg.spotify.com/metadata/4/track";
const COVERS: &str = "https://i.scdn.co/image";
/// How long the description of a track may take before its embed page is read
/// as well. It mostly comes within a tenth of a second.
const PATIENCE: Duration = Duration::from_millis(250);
const SHORT_HOSTS: &[&str] = &["spotify.link", "spotify.app.link"];
const PROBE_TRACK: &str = "4cOdK2wGLETKBW3PvgPWqT";
const TOTP_VERSION: &str = "61";
const TOTP_CIPHER: [u8; 26] = [
    44, 55, 47, 42, 70, 40, 34, 114, 76, 74, 50, 111, 120, 97, 75, 76, 94, 102, 43, 69, 49, 120,
    118, 80, 64, 78,
];
/// Tracks per partner API page.
const PARTNER_PAGE: usize = 100;
/// Search results per request accepted by every Web API quota mode.
const SEARCH_MAX: usize = 10;
const MAX_PAGES: usize = 20;
/// The embed page lists at most this many playlist entries.
const EMBED_LIST_CAP: usize = 100;

const PLAYLIST_HASH: &str = "a65e12194ed5fc443a1cdebed5fabe33ca5b07b987185d63c72483867ad13cb4";
const ALBUM_HASH: &str = "b9bfabef66ed756e5e13f68a942deb60bd4125ec1f1be8cc42769dc0259b4b10";
const ARTIST_HASH: &str = "7f86ff63e38c24973a2842b672abe44c910c1973978dc8a4a0cb648edef34527";
const TRACK_HASH: &str = "612585ae06ba435ad26369870deaae23b5c8800a256cd8a57e08eddc25a37294";

#[derive(Debug, Clone)]
struct Token {
    access: String,
    client_id: String,
    expires_at: SystemTime,
}

#[derive(Debug, Clone)]
struct ClientToken {
    token: String,
    version: String,
    device_id: String,
}

fn token_weight((): &(), token: &Token) -> usize {
    token.access.len() + token.client_id.len()
}

fn token_lifetime(token: &Token) -> Option<Duration> {
    Some(
        token
            .expires_at
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .saturating_sub(Duration::from_secs(60)),
    )
}

pub struct Spotify {
    http: Http,
    config: Arc<ResonareConfig>,
    web_token: Bounded<(), Token>,
    app_token: Bounded<(), Token>,
    client_token: Bounded<(), ClientToken>,
    /// The anonymous one every embed page comes with, for its player.
    embed_token: Bounded<(), Token>,
    /// Replaced by tests only.
    app_token_url: String,
    /// Replaced by tests only.
    metadata_url: String,
    /// Replaced by tests only.
    site: String,
}

fn configured(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_id(s: &str) -> bool {
    s.len() == 22 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn kind_name(kind: EntityKind) -> Option<&'static str> {
    match kind {
        EntityKind::Track => Some("track"),
        EntityKind::Album => Some("album"),
        EntityKind::Artist => Some("artist"),
        EntityKind::Playlist => Some("playlist"),
        EntityKind::Video => None,
    }
}

fn kind_of(name: &str) -> Option<EntityKind> {
    match name {
        "track" => Some(EntityKind::Track),
        "album" => Some(EntityKind::Album),
        "artist" => Some(EntityKind::Artist),
        "playlist" => Some(EntityKind::Playlist),
        _ => None,
    }
}

fn page_url(kind: &str, id: &str) -> String {
    format!("{SITE}/{kind}/{id}")
}

/// Id of a `spotify:{kind}:{id}` URI of the wanted kind.
fn uri_id<'a>(uri: &'a Value, kind: &str) -> Option<&'a str> {
    uri.as_str()?
        .strip_prefix("spotify:")?
        .strip_prefix(kind)?
        .strip_prefix(':')
        .filter(|id| is_id(id))
}

fn new_track(id: &str, title: String) -> TrackInfo {
    let mut track = TrackInfo::new(ID, id, page_url("track", id), title);
    track.official = true;
    track
}

fn millis(v: &Value) -> Option<Duration> {
    v.as_u64().filter(|d| *d > 0).map(Duration::from_millis)
}

/// The first entry of an image list; Spotify lists the largest first.
fn first_image(list: &Value) -> Option<String> {
    text(&list[0]["url"])
}

// ---- links ---------------------------------------------------------------

fn parse_link(url: &Url) -> Option<Link> {
    let parts: Vec<&str> = if url.scheme() == "spotify" {
        url.path().split(':').collect()
    } else {
        if !matches!(url.host_str()?, "open.spotify.com" | "play.spotify.com") {
            return None;
        }
        url.path_segments()?
            .filter(|s| !s.is_empty() && !s.starts_with("intl-") && *s != "embed")
            .collect()
    };
    let parts = match parts.as_slice() {
        ["user", _, rest @ ..] => rest,
        all => all,
    };
    match parts {
        [kind, id] if is_id(id) => Some(Link::new(kind_of(kind)?, *id)),
        _ => None,
    }
}

/// First recognised Spotify page link inside an interstitial page.
fn embedded_link(html: &str) -> Option<Url> {
    html.match_indices("https://open.spotify.com/")
        .find_map(|(start, _)| {
            let rest = &html[start..];
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '\\'))
                .unwrap_or(rest.len());
            let url = Url::parse(&rest[..end].replace("&amp;", "&")).ok()?;
            parse_link(&url).map(|_| url)
        })
}

// ---- authentication helpers ----------------------------------------------

/// The web player's time based one-time password for `timestamp`.
fn totp(timestamp: u64) -> Result<String> {
    let secret: String = TOTP_CIPHER
        .iter()
        .enumerate()
        .map(|(index, byte)| (byte ^ ((index % 33) as u8 + 9)).to_string())
        .collect();
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes())
        .map_err(|_| Error::parse(ID, "invalid TOTP key"))?;
    mac.update(&(timestamp / 30).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[19] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[offset] & 0x7f,
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]);
    Ok(format!("{:06}", binary % 1_000_000))
}

/// `Fri, 04 Dec 2026 10:00:00 GMT` to unix seconds.
fn parse_http_date(value: &str) -> Option<u64> {
    let mut fields = value.split_once(", ")?.1.split(' ');
    let day: i64 = fields.next()?.parse().ok()?;
    let month_name = fields.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == month_name)? as i64
        + 1;
    let year: i64 = fields.next()?.parse().ok()?;
    let mut clock = fields.next()?.split(':').map(|p| p.parse::<i64>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    // Days since the unix epoch in the proleptic Gregorian calendar.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second).ok()
}

fn parse_web_token(value: &Value, now: SystemTime) -> Result<Token> {
    if value["isAnonymous"] == true {
        return Err(Error::auth(ID, "sp_dc cookie is invalid or expired"));
    }
    read_token(value, now)
}

fn read_token(value: &Value, now: SystemTime) -> Result<Token> {
    let access = text(&value["accessToken"])
        .or_else(|| text(&value["access_token"]))
        .ok_or_else(|| Error::parse(ID, "token response without access token"))?;
    let expires_at = match value["accessTokenExpirationTimestampMs"].as_u64() {
        Some(ms) => UNIX_EPOCH.checked_add(Duration::from_millis(ms)),
        None => now.checked_add(Duration::from_secs(
            value["expires_in"].as_u64().unwrap_or(3600),
        )),
    }
    .ok_or_else(|| Error::parse(ID, "token expiry out of range"))?;
    Ok(Token {
        access,
        client_id: text(&value["clientId"]).unwrap_or_default(),
        expires_at,
    })
}

fn client_version(html: &str) -> Option<String> {
    let rest = html
        .split_once("<script id=\"appServerConfig\" type=\"text/plain\">")?
        .1;
    let encoded = rest.split_once("</script>")?.0.trim();
    let decoded = STANDARD.decode(encoded).ok()?;
    let config: Value = serde_json::from_slice(&decoded).ok()?;
    text(&config["clientVersion"])
}

fn sensitive(value: String) -> Result<HeaderValue> {
    let mut header = HeaderValue::from_str(&value)
        .map_err(|_| Error::auth(ID, "credential contains invalid characters"))?;
    header.set_sensitive(true);
    Ok(header)
}

// ---- official Web API responses ------------------------------------------

fn api_artists(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| text(&a["name"]))
        .collect()
}

/// A Web API track object. `album` supplies album data that the album track
/// listing omits.
fn api_track(v: &Value, album: Option<&Value>) -> Option<TrackInfo> {
    if v["type"].as_str().is_some_and(|t| t != "track") || v["is_local"] == true {
        return None;
    }
    let id = v["id"].as_str().filter(|id| is_id(id))?;
    let mut track = new_track(id, text(&v["name"])?);
    track.artists = api_artists(&v["artists"]);
    track.duration = millis(&v["duration_ms"]);
    let album = if v["album"].is_object() {
        Some(&v["album"])
    } else {
        album
    };
    if let Some(album) = album {
        track.album = text(&album["name"]);
        track.artwork = first_image(&album["images"]);
    }
    track.isrc = text(&v["external_ids"]["isrc"]);
    track.explicit = v["explicit"].as_bool();
    track.popularity = v["popularity"].as_u64();
    Some(track)
}

fn api_hits(value: &Value, kind: EntityKind) -> Result<Vec<SearchHit>> {
    let name = kind_name(kind).ok_or_else(|| Error::Unsupported(format!("{ID} video search")))?;
    let items = value[format!("{name}s")]["items"]
        .as_array()
        .ok_or_else(|| Error::parse(ID, "missing search items"))?;
    Ok(items
        .iter()
        .filter_map(|item| {
            if kind == EntityKind::Track {
                return api_track(item, None).map(SearchHit::track);
            }
            let id = item["id"].as_str().filter(|id| is_id(id))?;
            Some(SearchHit::Collection(CollectionSummary {
                provider: ID,
                kind,
                id: id.to_owned(),
                url: page_url(name, id),
                title: text(&item["name"])?,
                author: text(&item["owner"]["display_name"])
                    .or_else(|| text(&item["artists"][0]["name"])),
                track_count: ["total_tracks", "tracks", "items"]
                    .iter()
                    .find_map(|key| item[*key].as_u64().or_else(|| item[*key]["total"].as_u64()))
                    .map(|n| n as usize),
            }))
        })
        .collect())
}

// ---- partner API responses -----------------------------------------------

fn partner_artists(v: &Value) -> Vec<String> {
    let names = |list: &Value| -> Vec<String> {
        list.as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| text(&a["profile"]["name"]).or_else(|| text(&a["name"])))
            .collect()
    };
    let mut first = names(&v["firstArtist"]["items"]);
    if !first.is_empty() {
        first.extend(names(&v["otherArtists"]["items"]));
        return first;
    }
    let artists = names(&v["artists"]["items"]);
    if artists.is_empty() {
        names(&v["identityTrait"]["contributors"]["items"])
    } else {
        artists
    }
}

/// A partner API track object; `id` is used when the object has no URI.
fn partner_track(v: &Value, id: Option<&str>) -> Option<TrackInfo> {
    let id = uri_id(&v["uri"], "track").or(id)?;
    let title = text(&v["name"]).or_else(|| text(&v["identityTrait"]["name"]))?;
    let mut track = new_track(id, title);
    track.artists = partner_artists(v);
    track.duration = millis(&v["trackDuration"]["totalMilliseconds"])
        .or_else(|| millis(&v["duration"]["totalMilliseconds"]))
        .or_else(|| millis(&v["duration_ms"]))
        .or_else(|| {
            v["consumptionExperienceTrait"]["duration"]["seconds"]
                .as_u64()
                .map(Duration::from_secs)
        });
    let album = if v["albumOfTrack"].is_object() {
        &v["albumOfTrack"]
    } else {
        &v["album"]
    };
    track.album = text(&album["name"]);
    track.artwork = text(&album["coverArt"]["sources"][0]["url"]).or_else(|| {
        text(&v["visualIdentityTrait"]["squareCoverImage"]["image"]["data"]["sources"][0]["url"])
    });
    track.explicit = v["contentRating"]["label"]
        .as_str()
        .map(|label| label == "EXPLICIT");
    Some(track)
}

fn partner_root<'a>(value: &'a Value, keys: &[&str]) -> Result<&'a Value> {
    let root = keys
        .iter()
        .map(|key| &value["data"][*key])
        .find(|v| v.is_object())
        .ok_or_else(|| Error::parse(ID, "unexpected partner response"))?;
    if root["__typename"] == "NotFound" || root["__typename"] == "GenericError" {
        Err(Error::NotFound(format!("{ID}: item not available")))
    } else {
        Ok(root)
    }
}

fn partner_playlist_items(content: &Value) -> Vec<TrackInfo> {
    content["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            ["itemV2", "itemV3"]
                .iter()
                .map(|key| &item[*key]["data"])
                .find_map(|data| partner_track(data, None))
        })
        .collect()
}

// ---- embed page -----------------------------------------------------------

/// The entity described by the `__NEXT_DATA__` script of an embed page, and the
/// token its player asks for more with.
fn embed_entity(html: &str) -> Result<(Value, Option<Token>)> {
    let json = html
        .split_once("<script id=\"__NEXT_DATA__\" type=\"application/json\">")
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map(|(json, _)| json)
        .ok_or_else(|| Error::parse(ID, "embed page without data"))?;
    let mut data: Value =
        serde_json::from_str(json).map_err(|_| Error::parse(ID, "invalid embed data"))?;
    let page = &mut data["props"]["pageProps"];
    if page["status"] == 404 {
        return Err(Error::NotFound(format!("{ID}: item not found")));
    }
    let entity = page["state"]["data"]["entity"].take();
    let session = &page["state"]["settings"]["session"];
    let token = read_token(session, SystemTime::now()).ok();
    if entity.is_object() {
        Ok((entity, token))
    } else {
        Err(Error::parse(ID, "embed page without entity"))
    }
}

/// The identifier of a track as its description is asked for: the number that
/// `id` is in base 62, in hexadecimal.
fn gid(id: &str) -> Option<String> {
    let number = id.bytes().try_fold(0u128, |number, byte| {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'z' => byte - b'a' + 10,
            b'A'..=b'Z' => byte - b'A' + 36,
            _ => return None,
        };
        number.checked_mul(62)?.checked_add(digit.into())
    })?;
    Some(format!("{number:032x}"))
}

fn metadata_track(id: &str, value: &Value) -> Option<TrackInfo> {
    let mut track = new_track(id, text(&value["name"])?);
    track.artists = api_artists(&value["artist"]);
    // Without these it cannot be found elsewhere.
    if track.artists.is_empty() {
        return None;
    }
    track.duration = Some(millis(&value["duration"])?);
    track.album = text(&value["album"]["name"]);
    track.explicit = Some(value["explicit"] == true);
    let codes = value["external_id"].as_array();
    let isrc = codes.and_then(|codes| codes.iter().find(|code| code["type"] == "isrc"));
    track.isrc = isrc.and_then(|code| text(&code["id"]));
    let covers = value["album"]["cover_group"]["image"].as_array();
    let cover = covers.and_then(|all| all.iter().max_by_key(|image| image["width"].as_u64()));
    track.artwork = cover
        .and_then(|image| text(&image["file_id"]))
        .map(|file| format!("{COVERS}/{file}"));
    Some(track)
}

fn embed_artwork(entity: &Value) -> Option<String> {
    first_image(&entity["coverArt"]["sources"]).or_else(|| {
        entity["visualIdentity"]["image"]
            .as_array()?
            .iter()
            .max_by_key(|image| image["maxWidth"].as_u64())
            .and_then(|image| text(&image["url"]))
    })
}

fn embed_track(entity: &Value) -> Result<TrackInfo> {
    let (Some(id), Some(title)) = (
        uri_id(&entity["uri"], "track"),
        text(&entity["name"]).or_else(|| text(&entity["title"])),
    ) else {
        return Err(Error::parse(ID, "incomplete embed track"));
    };
    let mut track = new_track(id, title);
    track.artists = api_artists(&entity["artists"]);
    track.duration = millis(&entity["duration"]);
    track.explicit = entity["isExplicit"].as_bool();
    track.artwork = embed_artwork(entity);
    Ok(track)
}

fn embed_collection(entity: &Value, link: &Link, limit: usize) -> Result<Collection> {
    let kind = kind_name(link.kind).ok_or_else(|| Error::Unsupported(format!("{ID} videos")))?;
    let title = text(&entity["name"])
        .or_else(|| text(&entity["title"]))
        .ok_or_else(|| Error::parse(ID, "embed collection without title"))?;
    let artwork = embed_artwork(entity);
    let list = entity["trackList"]
        .as_array()
        .ok_or_else(|| Error::parse(ID, "embed collection without tracks"))?;
    let mut tracks: Vec<TrackInfo> = list
        .iter()
        .filter_map(|item| {
            let id = uri_id(&item["uri"], "track")?;
            let mut track = new_track(id, text(&item["title"])?);
            // The subtitle joins artist names with a comma and a no-break space.
            track.artists = item["subtitle"]
                .as_str()
                .into_iter()
                .flat_map(|s| s.split(",\u{a0}"))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            track.duration = millis(&item["duration"]);
            track.explicit = item["isExplicit"].as_bool();
            if link.kind == EntityKind::Album {
                track.album = Some(title.clone());
                track.artwork = artwork.clone();
            }
            Some(track)
        })
        .collect();
    let truncated =
        tracks.len() > limit || (link.kind == EntityKind::Playlist && list.len() >= EMBED_LIST_CAP);
    tracks.truncate(limit);
    let author = match link.kind {
        EntityKind::Artist => Some(title.clone()),
        _ => text(&entity["subtitle"]),
    };
    Ok(Collection {
        provider: ID,
        kind: link.kind,
        id: link.id.clone(),
        url: page_url(kind, &link.id),
        title,
        author,
        artwork,
        tracks,
        total: None,
        truncated,
    })
}

// ---- provider --------------------------------------------------------------

struct Header {
    title: String,
    author: Option<String>,
    artwork: Option<String>,
    total: Option<usize>,
}

fn finish(link: &Link, header: Header, mut tracks: Vec<TrackInfo>, limit: usize) -> Collection {
    let more = tracks.len() > limit;
    tracks.truncate(limit);
    Collection {
        provider: ID,
        kind: link.kind,
        id: link.id.clone(),
        url: page_url(kind_name(link.kind).unwrap_or("playlist"), &link.id),
        title: header.title,
        author: header.author,
        artwork: header.artwork,
        truncated: more || header.total.is_some_and(|total| total > limit),
        total: header.total,
        tracks,
    }
}

impl Spotify {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            config: ctx.config.clone(),
            web_token: Bounded::with_lifetime(
                CacheSettings::new(3600, 1),
                token_weight,
                token_lifetime,
            ),
            app_token: Bounded::with_lifetime(
                CacheSettings::new(3600, 1),
                token_weight,
                token_lifetime,
            ),
            client_token: Bounded::new(CacheSettings::new(3600, 1), |_, t| t.token.len()),
            embed_token: Bounded::with_lifetime(
                CacheSettings::new(3600, 1),
                token_weight,
                token_lifetime,
            ),
            app_token_url: APP_TOKEN_URL.to_owned(),
            metadata_url: METADATA_URL.to_owned(),
            site: SITE.to_owned(),
        }
    }

    fn sp_dc(&self) -> Option<&str> {
        configured(&self.config.credentials.spotify_sp_dc)
    }

    fn app_credentials(&self) -> Option<(&str, &str)> {
        let credentials = &self.config.credentials;
        configured(&credentials.spotify_client_id)
            .zip(configured(&credentials.spotify_client_secret))
    }

    fn has_credentials(&self) -> bool {
        self.sp_dc().is_some() || self.app_credentials().is_some()
    }

    fn market(&self) -> String {
        self.config.primary_market()
    }

    async fn request_web_token(&self, sp_dc: &str, timestamp: u64) -> Result<Token> {
        let code = totp(timestamp)?;
        let cookie = sensitive(format!("sp_dc={sp_dc}"))?;
        let mut failure = Error::unavailable(ID, "web token refused");
        for reason in ["transport", "init"] {
            let request = self
                .http
                .get(TOKEN_URL)
                .query(&[
                    ("reason", reason),
                    ("productType", "web-player"),
                    ("totp", &code),
                    ("totpServer", &code),
                    ("totpVer", TOTP_VERSION),
                ])
                .header(COOKIE, cookie.clone())
                .header(USER_AGENT, BROWSER)
                .header(ACCEPT, "application/json")
                .header(REFERER, HOME)
                .header("App-Platform", "WebPlayer");
            match self.http.json::<Value>(ID, request).await {
                Ok(value) => return parse_web_token(&value, SystemTime::now()),
                Err(error @ Error::RateLimited { .. }) => return Err(error),
                // The one-time code or the client was turned away. A cookie that
                // is no good gets a token too, an anonymous one.
                Err(Error::Auth { .. }) => {
                    failure = Error::unavailable(ID, "web token refused");
                }
                Err(error) => failure = error,
            }
        }
        Err(failure)
    }

    /// Server clock, for hosts whose clock would invalidate the TOTP.
    async fn server_time(&self) -> Result<u64> {
        let request = self.http.raw().head(HOME).header(USER_AGENT, BROWSER);
        let response = self.http.send(ID, request).await?;
        response
            .headers()
            .get(DATE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_http_date)
            .ok_or_else(|| Error::parse(ID, "response without a usable date"))
    }

    async fn web_token(&self) -> Result<Token> {
        let sp_dc = self
            .sp_dc()
            .ok_or_else(|| Error::auth(ID, "sp_dc is not configured"))?;
        self.web_token
            .get_or_try((), async {
                let local = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                match self.request_web_token(sp_dc, local).await {
                    Err(error @ Error::RateLimited { .. }) => Err(error),
                    Err(error) => {
                        tracing::debug!(%error, "retrying Spotify token with server time");
                        let server = self.server_time().await?;
                        self.request_web_token(sp_dc, server).await
                    }
                    token => token,
                }
            })
            .await
    }

    async fn app_token(&self, id: &str, secret: &str) -> Result<Token> {
        self.app_token
            .get_or_try((), async {
                let request = self
                    .http
                    .post(&self.app_token_url)
                    .basic_auth(id, Some(secret))
                    .form(&[("grant_type", "client_credentials")]);
                let value: Value =
                    self.http
                        .json(ID, request)
                        .await
                        .map_err(|error| match error {
                            // How the token endpoint refuses a client; a 5xx
                            // says nothing about it.
                            Error::Unavailable { reason, .. } if reason == "HTTP 400" => {
                                Error::auth(ID, "client credentials rejected")
                            }
                            other => other,
                        })?;
                parse_web_token(&value, SystemTime::now())
            })
            .await
    }

    /// Bearer token for the official Web API.
    async fn bearer(&self) -> Result<Token> {
        match self.app_credentials() {
            Some((id, secret)) => self.app_token(id, secret).await,
            None if self.sp_dc().is_some() => self.web_token().await,
            None => Err(Error::auth(
                ID,
                "needs spotify_client_id and spotify_client_secret, or spotify_sp_dc",
            )),
        }
    }

    /// One request, repeated once with a new token if the cached one was
    /// refused (revoked or expired early).
    async fn web_api(&self, url: &str, query: &[(&str, &str)]) -> Result<Value> {
        let mut renewed = false;
        loop {
            let token = self.bearer().await?;
            let request = self.http.get(url).query(query).bearer_auth(&token.access);
            let result = self.http.json(ID, request).await;
            if matches!(result, Err(Error::Auth { .. })) {
                self.web_token.invalidate(&());
                self.app_token.invalidate(&());
                if !renewed {
                    renewed = true;
                    continue;
                }
            }
            return result;
        }
    }

    async fn fetch_client_token(&self, client_id: &str) -> Result<ClientToken> {
        let request = self.http.get(HOME).header(USER_AGENT, BROWSER);
        let (response, _permit) = self.http.dispatch(ID, request).await?;
        let device_id = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next()?.strip_prefix("sp_t="))
            .map(str::to_owned)
            .next()
            .unwrap_or_else(|| FALLBACK_DEVICE_ID.to_owned());
        let html = self.http.read_body(response).await?;
        let version = client_version(&String::from_utf8_lossy(&html))
            .unwrap_or_else(|| FALLBACK_CLIENT_VERSION.to_owned());

        let request = self
            .http
            .post(CLIENT_TOKEN_URL)
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, BROWSER)
            .json(&json!({"client_data": {
                "client_version": version,
                "client_id": client_id,
                "js_sdk_data": {
                    "device_brand": "unknown",
                    "device_model": "unknown",
                    "os": "windows",
                    "os_version": "NT 10.0",
                    "device_id": device_id,
                    "device_type": "computer"
                }
            }}));
        let value: Value = self.http.json(ID, request).await?;
        let token = text(&value["granted_token"]["token"])
            .ok_or_else(|| Error::parse(ID, "client token missing"))?;
        Ok(ClientToken {
            token,
            version,
            device_id,
        })
    }

    async fn partner_once(&self, body: &Value) -> Result<Value> {
        let sp_dc = self
            .sp_dc()
            .ok_or_else(|| Error::auth(ID, "sp_dc is not configured"))?;
        let web = self.web_token().await?;
        let client = self
            .client_token
            .get_or_try((), self.fetch_client_token(&web.client_id))
            .await?;
        let cookie = sensitive(format!("sp_dc={sp_dc}; sp_t={}", client.device_id))?;
        let request = self
            .http
            .post(PARTNER_URL)
            .bearer_auth(&web.access)
            .header("Client-Token", sensitive(client.token.clone())?)
            .header("Spotify-App-Version", &client.version)
            .header(ACCEPT, "application/json")
            .header(ACCEPT_LANGUAGE, "en")
            .header(USER_AGENT, BROWSER)
            .header(REFERER, HOME)
            .header(ORIGIN, SITE)
            .header(COOKIE, cookie)
            .json(body);
        let value: Value = self.http.json(ID, request).await?;
        if value["errors"].as_array().is_some_and(|e| !e.is_empty()) {
            return Err(Error::unavailable(ID, "partner query rejected"));
        }
        Ok(value)
    }

    /// A persisted partner query, retried with backoff on transient failures.
    async fn partner(&self, operation: &str, hash: &str, variables: Value) -> Result<Value> {
        let body = json!({
            "operationName": operation,
            "variables": variables,
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash}}
        });
        let mut attempt = 1;
        loop {
            match self.partner_once(&body).await {
                Err(Error::Auth { .. }) if attempt < 3 => {
                    self.web_token.invalidate(&());
                    self.client_token.invalidate(&());
                }
                Err(Error::Network { .. } | Error::Timeout | Error::Unavailable { .. })
                    if attempt < 3 => {}
                result => return result,
            }
            tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
            attempt += 1;
        }
    }

    async fn embed(&self, kind: &str, id: &str) -> Result<Value> {
        let request = self
            .http
            .get(format!("{}/embed/{kind}/{id}", self.site))
            .header(USER_AGENT, BROWSER)
            .header(ACCEPT_LANGUAGE, "en");
        let (entity, token) = embed_entity(&self.http.text(ID, request).await?)?;
        if let Some(token) = token {
            self.embed_token.insert((), token);
        }
        Ok(entity)
    }

    async fn embed_lookup(&self, id: &str) -> Result<TrackInfo> {
        embed_track(&self.embed("track", id).await?)
    }

    async fn metadata(&self, id: &str, token: &Token) -> Result<TrackInfo> {
        let Some(gid) = gid(id) else {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        };
        let request = self
            .http
            .get(format!("{}/{gid}", self.metadata_url))
            .query(&[("market", "from_token")])
            .header(USER_AGENT, BROWSER)
            .header(ACCEPT, "application/json")
            .bearer_auth(&token.access);
        let result = self.http.json(ID, request).await;
        if matches!(result, Err(Error::Auth { .. })) {
            self.embed_token.invalidate(&());
        }
        metadata_track(id, &result?).ok_or_else(|| Error::parse(ID, "incomplete track"))
    }

    /// Describes a track without an account: as the player of an embed page
    /// does while there is a token for it, and else, or when that takes long or
    /// fails, from the page.
    async fn public_lookup(&self, id: &str) -> Result<TrackInfo> {
        let Some(token) = self.embed_token.get(&()) else {
            return self.embed_lookup(id).await;
        };
        let described = self.metadata(id, &token);
        tokio::pin!(described);
        match tokio::time::timeout(PATIENCE, &mut described).await {
            Ok(Ok(track)) => return Ok(track),
            Ok(Err(error)) => {
                tracing::debug!(%error, "Spotify track description failed");
                return self.embed_lookup(id).await;
            }
            Err(_) => {}
        }
        let page = self.embed_lookup(id);
        tokio::pin!(page);
        tokio::select! {
            found = &mut described => match found {
                Ok(track) => Ok(track),
                Err(error) => {
                    tracing::debug!(%error, "Spotify track description failed");
                    page.await
                }
            },
            found = &mut page => match found {
                Ok(track) => Ok(track),
                // What the page says is what somebody should hear.
                Err(error) => described.await.map_err(|_| error),
            },
        }
    }

    async fn api_lookup(&self, id: &str) -> Result<TrackInfo> {
        let value = self
            .web_api(
                &format!("{WEB_API}/tracks/{id}"),
                &[("market", &self.market())],
            )
            .await?;
        api_track(&value, None).ok_or_else(|| Error::parse(ID, "incomplete track"))
    }

    async fn partner_lookup(&self, id: &str) -> Result<TrackInfo> {
        let value = self
            .partner(
                "getTrack",
                TRACK_HASH,
                json!({"uri": format!("spotify:track:{id}")}),
            )
            .await?;
        let root = partner_root(&value, &["trackUnion", "track"])?;
        partner_track(root, Some(id)).ok_or_else(|| Error::parse(ID, "incomplete track"))
    }

    /// Items of a Web API paging object, following `next` links.
    async fn api_pages(&self, mut page: Value, limit: usize) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        for _ in 0..MAX_PAGES {
            items.extend(page["items"].as_array().cloned().unwrap_or_default());
            let next = page["next"]
                .as_str()
                .filter(|next| next.starts_with(&format!("{WEB_API}/")));
            match next {
                Some(next) if items.len() <= limit => {
                    page = self.web_api(next, &[]).await?;
                }
                _ => break,
            }
        }
        Ok(items)
    }

    async fn api_collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let kind =
            kind_name(link.kind).ok_or_else(|| Error::Unsupported(format!("{ID} videos")))?;
        let url = format!("{WEB_API}/{kind}s/{}", link.id);
        let primary = self.market();
        let market = [("market", primary.as_str())];
        let mut value = self.web_api(&url, &market).await?;
        let title = text(&value["name"]).ok_or_else(|| Error::parse(ID, "missing name"))?;
        let artwork = first_image(&value["images"]);
        let (author, total, tracks) = match link.kind {
            EntityKind::Album => {
                let author = text(&value["artists"][0]["name"]);
                let total = value["total_tracks"].as_u64();
                let page = value["tracks"].take();
                let tracks: Vec<TrackInfo> = self
                    .api_pages(page, limit)
                    .await?
                    .iter()
                    .filter_map(|t| api_track(t, Some(&value)))
                    .collect();
                (author, total, tracks)
            }
            EntityKind::Playlist => {
                let author = text(&value["owner"]["display_name"]);
                let key = if value["tracks"].is_object() {
                    "tracks"
                } else {
                    "items"
                };
                let total = value[key]["total"].as_u64();
                let page = value[key].take();
                if !page.is_object() {
                    return Err(Error::denied(ID, "playlist items not visible to this app"));
                }
                let tracks = self
                    .api_pages(page, limit)
                    .await?
                    .iter()
                    .filter_map(|entry| {
                        let track = if entry["track"].is_object() {
                            &entry["track"]
                        } else {
                            &entry["item"]
                        };
                        api_track(track, None)
                    })
                    .collect();
                (author, total, tracks)
            }
            _ => {
                let top = self.web_api(&format!("{url}/top-tracks"), &market).await?;
                let tracks = top["tracks"]
                    .as_array()
                    .ok_or_else(|| Error::parse(ID, "missing top tracks"))?
                    .iter()
                    .filter_map(|t| api_track(t, None))
                    .collect();
                (Some(title.clone()), None, tracks)
            }
        };
        Ok(finish(
            link,
            Header {
                title,
                author,
                artwork,
                total: total.map(|t| t as usize),
            },
            tracks,
            limit,
        ))
    }

    async fn partner_collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let kind =
            kind_name(link.kind).ok_or_else(|| Error::Unsupported(format!("{ID} videos")))?;
        let uri = format!("spotify:{kind}:{}", link.id);
        if link.kind == EntityKind::Artist {
            let value = self
                .partner(
                    "queryArtistOverview",
                    ARTIST_HASH,
                    json!({"uri": uri, "locale": "en", "includePrerelease": false}),
                )
                .await?;
            let root = partner_root(&value, &["artistUnion", "artist"])?;
            let name = text(&root["profile"]["name"])
                .ok_or_else(|| Error::parse(ID, "artist without name"))?;
            let tracks = root["discography"]["topTracks"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| partner_track(&item["track"], None))
                .collect();
            let header = Header {
                title: name.clone(),
                author: Some(name),
                artwork: text(&root["visuals"]["avatarImage"]["sources"][0]["url"]),
                total: None,
            };
            return Ok(finish(link, header, tracks, limit));
        }

        let album = link.kind == EntityKind::Album;
        let page = limit.clamp(1, PARTNER_PAGE);
        let mut tracks = Vec::new();
        let mut header = None;
        for index in 0..MAX_PAGES {
            let offset = index * page;
            let (value, keys, list_key): (_, &[&str], _) = if album {
                let value = self
                    .partner(
                        "queryAlbumTracks",
                        ALBUM_HASH,
                        json!({"uri": uri, "offset": offset, "limit": page}),
                    )
                    .await?;
                (value, &["albumUnion", "album"], "tracks")
            } else {
                let value = self
                    .partner(
                        "fetchPlaylist",
                        PLAYLIST_HASH,
                        json!({"uri": uri, "offset": offset, "limit": page,
                               "enableWatchFeedEntrypoint": false}),
                    )
                    .await?;
                (value, &["playlistV2"], "content")
            };
            let root = partner_root(&value, keys)?;
            let list = &root[list_key];
            let total = list["totalCount"].as_u64().map(|t| t as usize);
            let artwork = text(&root["coverArt"]["sources"][0]["url"])
                .or_else(|| text(&root["images"]["items"][0]["sources"][0]["url"]));
            if album {
                for item in list["items"].as_array().into_iter().flatten() {
                    if let Some(mut track) = partner_track(&item["track"], None) {
                        track.album = text(&root["name"]);
                        track.artwork.clone_from(&artwork);
                        tracks.push(track);
                    }
                }
            } else {
                tracks.extend(partner_playlist_items(list));
            }
            if header.is_none() {
                header = Some(Header {
                    title: text(&root["name"])
                        .ok_or_else(|| Error::parse(ID, "collection without name"))?,
                    author: text(&root["ownerV2"]["data"]["name"])
                        .or_else(|| text(&root["artists"]["items"][0]["profile"]["name"])),
                    artwork,
                    total,
                });
            }
            if offset + page >= total.unwrap_or(0) || tracks.len() >= limit {
                break;
            }
        }
        let header = header.ok_or_else(|| Error::parse(ID, "collection without pages"))?;
        Ok(finish(link, header, tracks, limit))
    }
}

#[async_trait]
impl Provider for Spotify {
    async fn warm_up(&self) -> Result<()> {
        // With an account there is a better way to describe a track.
        if self.app_credentials().is_some() {
            return self.http.keep_open(WEB_API).await;
        }
        if self.sp_dc().is_some() {
            return self.http.keep_open(PARTNER_URL).await;
        }
        if self.embed_token.get(&()).is_none() {
            self.embed("track", PROBE_TRACK).await?;
        }
        self.http.keep_open(&self.metadata_url).await?;
        self.http.keep_open(&self.site).await
    }

    fn trim(&self) {
        self.embed_token.sweep();
        self.web_token.sweep();
        self.app_token.sweep();
        self.client_token.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        let search = self.has_credentials();
        Capabilities {
            search,
            search_albums: search,
            search_artists: search,
            search_playlists: search,
            collections: true,
            audio: false,
            video: false,
            related: false,
            requires_auth: true,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn expand_url(&self, url: &Url) -> Result<Option<Url>> {
        if !url.host_str().is_some_and(|h| SHORT_HOSTS.contains(&h)) {
            return Ok(None);
        }
        let request = self.http.get(url.as_str()).header(USER_AGENT, BROWSER);
        let (response, _permit) = self.http.dispatch(ID, request).await?;
        if parse_link(response.url()).is_some() {
            return Ok(Some(response.url().clone()));
        }
        let body = self.http.read_body(response).await?;
        embedded_link(&String::from_utf8_lossy(&body))
            .map(Some)
            .ok_or_else(|| Error::NotFound(format!("{ID}: short link has no target")))
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let kind = kind_name(request.kind)
            .ok_or_else(|| Error::Unsupported(format!("{ID} video search")))?;
        let limit = request.limit.clamp(1, SEARCH_MAX).to_string();
        let limit = limit.as_str();
        first_market(&self.config.market_codes(), |market| async move {
            let value = self
                .web_api(
                    &format!("{WEB_API}/search"),
                    &[
                        ("q", &request.query),
                        ("type", kind),
                        ("limit", limit),
                        ("market", &market),
                    ],
                )
                .await?;
            api_hits(&value, request.kind)
        })
        .await
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        if !is_id(id) {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        }
        if self.app_credentials().is_some() {
            match self.api_lookup(id).await {
                Ok(track) => return Ok(track),
                Err(error) => tracing::warn!(%error, "Spotify Web API lookup failed"),
            }
        }
        if self.sp_dc().is_some() {
            match self.partner_lookup(id).await {
                Ok(track) => return Ok(track),
                Err(error) => tracing::warn!(%error, "Spotify partner lookup failed"),
            }
        }
        self.public_lookup(id).await
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let kind = kind_name(link.kind)
            .filter(|_| link.kind != EntityKind::Track)
            .ok_or_else(|| Error::Unsupported(format!("{ID}: not a collection")))?;
        if !is_id(&link.id) {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        }
        // Spotify's own playlists are not served to third party API apps.
        let curated = link.kind == EntityKind::Playlist && link.id.starts_with("37i9dQZF");
        if self.app_credentials().is_some() && !curated {
            match self.api_collection(link, limit).await {
                Ok(collection) => return Ok(collection),
                Err(error) => tracing::warn!(%error, "Spotify Web API collection failed"),
            }
        }
        if self.sp_dc().is_some() && !curated {
            match self.partner_collection(link, limit).await {
                Ok(collection) => return Ok(collection),
                Err(error) => tracing::warn!(%error, "Spotify partner collection failed"),
            }
        }
        embed_collection(&self.embed(kind, &link.id).await?, link, limit)
    }

    /// Checks configured credentials, then a public lookup.
    async fn health(&self) -> Result<()> {
        if self.has_credentials() {
            self.bearer().await?;
        }
        self.track(PROBE_TRACK).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACK: &str = "4cOdK2wGLETKBW3PvgPWqT";

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    /// Serves the token endpoint and an API that only accepts `good`.
    fn api_server(good: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let mut buffer = [0; 4096];
                let read = socket.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_ascii_lowercase();
                let (status, body) = if request.starts_with("post /token") {
                    ("200 OK", r#"{"access_token":"fresh","expires_in":3600}"#)
                } else if request.contains(&format!("bearer {good}")) {
                    ("200 OK", r#"{"ok":true}"#)
                } else {
                    ("401 Unauthorized", "{}")
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        format!("http://{address}")
    }

    /// A token endpoint that answers `status` and nothing else.
    fn token_server(status: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let _ = socket.read(&mut [0; 4096]);
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
            }
        });
        format!("http://{address}")
    }

    async fn with_cached_token(base: &str) -> Spotify {
        let mut config = ResonareConfig::default();
        config.credentials.spotify_client_id = Some("id".into());
        config.credentials.spotify_client_secret = Some("secret".into());
        let mut spotify = Spotify::new(&ProviderContext {
            http: Http::new(Duration::from_secs(5), 2, 1 << 16, true).unwrap(),
            config: Arc::new(config),
        });
        spotify.app_token_url = format!("{base}/token");
        let token = Token {
            access: "revoked".into(),
            client_id: String::new(),
            expires_at: SystemTime::now() + Duration::from_secs(3600),
        };
        spotify.app_token.insert((), token);
        spotify
    }

    #[tokio::test]
    async fn a_revoked_token_is_replaced_within_the_same_request() {
        let base = api_server("fresh");
        let spotify = with_cached_token(&base).await;
        let value = spotify.web_api(&format!("{base}/api"), &[]).await;
        assert_eq!(value.unwrap()["ok"], true);
    }

    #[tokio::test]
    async fn rejected_credentials_fail_after_one_renewal() {
        let base = api_server("nothing");
        let spotify = with_cached_token(&base).await;
        let result = spotify.web_api(&format!("{base}/api"), &[]).await;
        assert!(matches!(result, Err(Error::Auth { .. })), "{result:?}");
    }

    #[tokio::test]
    async fn only_a_refusal_means_that_the_credentials_are_wrong() {
        for (status, refused) in [
            ("400 Bad Request", true),
            ("401 Unauthorized", true),
            ("500 Internal Server Error", false),
            ("503 Service Unavailable", false),
        ] {
            let base = token_server(status);
            let spotify = with_cached_token(&base).await;
            spotify.app_token.invalidate(&());
            let result = spotify.bearer().await.map(|_| ());
            assert_eq!(
                matches!(result, Err(Error::Auth { .. })),
                refused,
                "{status}: {result:?}"
            );
        }
    }

    #[test]
    fn parses_links() {
        for url in [
            format!("https://open.spotify.com/track/{TRACK}?si=x"),
            format!("https://open.spotify.com/intl-ja/track/{TRACK}"),
            format!("https://open.spotify.com/embed/track/{TRACK}"),
            format!("spotify:track:{TRACK}"),
        ] {
            assert_eq!(
                link(&url),
                Some(Link::new(EntityKind::Track, TRACK)),
                "{url}"
            );
        }
        assert_eq!(
            link(&format!("https://open.spotify.com/user/x/playlist/{TRACK}"))
                .unwrap()
                .kind,
            EntityKind::Playlist
        );
        assert_eq!(link("https://open.spotify.com/track/short"), None);
        assert_eq!(link(&format!("https://evil.example/track/{TRACK}")), None);
        let html = format!(r#"<a href="https://open.spotify.com/album/{TRACK}?x=1&amp;y=2">"#);
        assert_eq!(
            parse_link(&embedded_link(&html).unwrap()).unwrap().kind,
            EntityKind::Album
        );
    }

    #[test]
    fn totp_and_token_parsing() {
        // Cross-checked against an independent implementation of the algorithm.
        assert_eq!(totp(59).unwrap(), "332823");
        assert_eq!(totp(1_700_000_000).unwrap(), "371599");
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:01:00 GMT"), Some(60));
        assert_eq!(
            parse_http_date("Wed, 01 Mar 2000 00:00:00 GMT"),
            Some(951_868_800)
        );
        let token = parse_web_token(
            &json!({"accessToken": "a", "clientId": "c",
                    "accessTokenExpirationTimestampMs": 5000}),
            UNIX_EPOCH,
        )
        .unwrap();
        assert_eq!(token.expires_at, UNIX_EPOCH + Duration::from_secs(5));
        assert!(matches!(
            parse_web_token(
                &json!({"accessToken": "a", "isAnonymous": true}),
                UNIX_EPOCH
            ),
            Err(Error::Auth { .. })
        ));
        let config = STANDARD.encode(br#"{"clientVersion":"1.2.3"}"#);
        let html = format!("<script id=\"appServerConfig\" type=\"text/plain\">{config}</script>");
        assert_eq!(client_version(&html).as_deref(), Some("1.2.3"));
    }

    #[test]
    fn parses_web_api_and_partner_tracks() {
        let track = api_track(
            &json!({"type": "track", "id": TRACK, "name": "Song", "duration_ms": 1000,
                    "explicit": false, "popularity": 7,
                    "artists": [{"name": "A"}, {"name": "B"}],
                    "external_ids": {"isrc": "GBARL9300135"},
                    "album": {"name": "Al", "images": [{"url": "https://i/1"}]}}),
            None,
        )
        .unwrap();
        assert_eq!(track.isrc.as_deref(), Some("GBARL9300135"));
        assert_eq!(track.artists, ["A", "B"]);
        assert_eq!(track.album.as_deref(), Some("Al"));

        let hits = api_hits(
            &json!({"playlists": {"items": [null, {"id": TRACK, "name": "P",
                    "owner": {"display_name": "o"}, "tracks": {"total": 3}}]}}),
            EntityKind::Playlist,
        )
        .unwrap();
        assert!(matches!(&hits[..], [SearchHit::Collection(c)] if c.track_count == Some(3)));

        let items = partner_playlist_items(&json!({"items": [{"itemV2": {"data": {
            "uri": format!("spotify:track:{TRACK}"), "name": "S",
            "trackDuration": {"totalMilliseconds": 2000},
            "artists": {"items": [{"profile": {"name": "A"}}]},
            "albumOfTrack": {"coverArt": {"sources": [{"url": "https://i/2"}]}}
        }}}]}));
        assert_eq!(items[0].duration, Some(Duration::from_secs(2)));
        assert_eq!(items[0].artists, ["A"]);
        assert!(matches!(
            partner_root(
                &json!({"data": {"playlistV2": {"__typename": "NotFound"}}}),
                &["playlistV2"]
            ),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn parses_embed_pages() {
        let page = |props: Value| {
            format!(
                "<script id=\"__NEXT_DATA__\" type=\"application/json\">{}</script>",
                json!({"props": {"pageProps": props}})
            )
        };
        let (entity, _) = embed_entity(&page(json!({"state": {"data": {"entity": {
        "name": "Al", "subtitle": "Band",
        "trackList": [
            {"uri": format!("spotify:track:{TRACK}"), "title": "S1",
             "subtitle": "Tyler, The Creator,\u{a0}B", "duration": 3000},
            {"uri": "spotify:episode:x", "title": "skip"},
            {"uri": format!("spotify:track:{TRACK}"), "title": "S2"}
        ]}}}})))
        .unwrap();
        let album = embed_collection(&entity, &Link::new(EntityKind::Album, TRACK), 1).unwrap();
        assert_eq!(album.tracks.len(), 1);
        assert!(album.truncated);
        assert_eq!(album.tracks[0].artists, ["Tyler, The Creator", "B"]);
        assert_eq!(album.tracks[0].album.as_deref(), Some("Al"));
        assert!(matches!(
            embed_entity(&page(json!({"status": 404}))),
            Err(Error::NotFound(_))
        ));
    }

    const PAGE: &str = r#"<script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{
        "settings":{"session":{"accessToken":"anonymous","isAnonymous":true,"accessTokenExpirationTimestampMs":99999999999999}},
        "data":{"entity":{"uri":"spotify:track:4cOdK2wGLETKBW3PvgPWqT","name":"From the page","artists":[{"name":"A"}],"duration":213000}}}}}}</script>"#;
    const DESCRIPTION: &str = r#"{"name":"Described","artist":[{"name":"A"},{"name":"B"}],"duration":213573,
        "album":{"name":"C","cover_group":{"image":[{"file_id":"small","width":64},{"file_id":"large","width":640}]}},
        "external_id":[{"type":"isrc","id":"GBARL9300135"}]}"#;

    /// Answers with the page or the description, and counts the pages.
    fn embed_server(
        status: &'static str,
        wait: Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let pages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = pages.clone();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let count = count.clone();
                std::thread::spawn(move || {
                    use std::io::{Read, Write};
                    let mut request = [0; 4096];
                    let read = socket.read(&mut request).unwrap_or(0);
                    let request = String::from_utf8_lossy(&request[..read]).to_lowercase();
                    let (status, body) = if request.starts_with("get /embed/") {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        ("200 OK", PAGE)
                    } else if request.starts_with("head /generate_204") {
                        ("404 Not Found", "")
                    } else {
                        assert!(request.contains("authorization: bearer anonymous"));
                        std::thread::sleep(wait);
                        (status, DESCRIPTION)
                    };
                    let _ = write!(
                        socket,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        (format!("http://{address}"), pages)
    }

    fn without_account(base: &str) -> Spotify {
        let mut spotify = Spotify::new(&ProviderContext {
            http: Http::new(Duration::from_secs(5), 4, 1 << 16, true).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        spotify.site = base.to_owned();
        spotify.metadata_url = format!("{base}/metadata");
        spotify
    }

    #[tokio::test]
    async fn only_the_first_link_needs_the_page() {
        let (base, pages) = embed_server("200 OK", Duration::ZERO);
        let spotify = without_account(&base);
        assert_eq!(
            spotify.track(PROBE_TRACK).await.unwrap().title,
            "From the page"
        );
        let track = spotify.track(PROBE_TRACK).await.unwrap();
        assert_eq!(track.title, "Described");
        assert_eq!(track.artists, ["A", "B"]);
        assert_eq!(track.album.as_deref(), Some("C"));
        assert_eq!(track.duration, Some(Duration::from_millis(213_573)));
        assert_eq!(track.isrc.as_deref(), Some("GBARL9300135"));
        assert_eq!(
            track.artwork.as_deref(),
            Some("https://i.scdn.co/image/large")
        );
        assert_eq!(pages.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_description_that_fails_or_takes_long_leaves_the_page() {
        for (status, wait) in [
            ("401 Unauthorized", Duration::ZERO),
            ("404 Not Found", Duration::ZERO),
            ("503 Service Unavailable", Duration::ZERO),
            ("200 OK", Duration::from_secs(3)),
        ] {
            let (base, pages) = embed_server(status, wait);
            let spotify = without_account(&base);
            spotify.warm_up().await.unwrap();
            let track = spotify.track(PROBE_TRACK).await.unwrap();
            assert_eq!(track.title, "From the page", "{status}");
            assert_eq!(
                pages.load(std::sync::atomic::Ordering::SeqCst),
                2,
                "{status}"
            );
        }
    }

    #[test]
    fn a_track_is_asked_for_by_its_number() {
        assert_eq!(
            gid("1dGr1c8CrMLDpV6mPbImSI").as_deref(),
            Some("281be221a2f24b279e7c474c759a8608")
        );
        assert_eq!(gid("not an id"), None);
        assert_eq!(gid("ZZZZZZZZZZZZZZZZZZZZZZZZ"), None);
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    fn provider() -> Spotify {
        Spotify::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::default(),
        })
    }

    /// Anonymous embed pages only; credential paths are not exercised.
    #[tokio::test]
    async fn live_embed_metadata() {
        let p = provider();
        let track = p.track(PROBE_TRACK).await.unwrap();
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(track.artists, ["Rick Astley"]);
        assert!(track.duration.is_some() && track.artwork.is_some());
        // The page and what its player asks for say the same.
        for id in [PROBE_TRACK, "7KXjTSCq5nL1LoYtL7XAwS"] {
            let page = p.embed_lookup(id).await.unwrap();
            let token = p.embed_token.get(&()).unwrap();
            let described = p.metadata(id, &token).await.unwrap();
            assert_eq!(
                (&described.title, &described.artists),
                (&page.title, &page.artists)
            );
            // They round differently, by some milliseconds.
            let lengths = described.duration.zip(page.duration).unwrap();
            assert!(lengths.0.abs_diff(lengths.1) < Duration::from_millis(100));
            assert_eq!(described.explicit, page.explicit);
            assert!(described.isrc.is_some() && described.album.is_some());
            assert!(described.artwork.is_some());
        }
        for (kind, id) in [
            (EntityKind::Album, "4aawyAB9vmqN3uQ7FjRGTy"),
            (EntityKind::Playlist, "37i9dQZF1DXcBWIGoYBM5M"),
            (EntityKind::Artist, "4tZwfgrHOc3mvqYlEYSvVi"),
        ] {
            let collection = p.collection(&Link::new(kind, id), 5).await.unwrap();
            assert!(!collection.tracks.is_empty(), "{kind:?}");
            assert!(!collection.tracks[0].artists.is_empty(), "{kind:?}");
        }
        assert!(matches!(
            p.track("0000000000000000000000").await,
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            p.search(&SearchRequest::tracks("test", 1)).await,
            Err(Error::Auth { .. })
        ));
        p.health().await.unwrap();
    }
}
