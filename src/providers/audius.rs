//! Audius open API. Streams are public MP3 for ungated, streamable tracks.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use url::Url;

use crate::cache::Described;
use crate::config::ResonareConfig;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Audius;
const API: &str = "https://api.audius.co/v1";
const PAGE: usize = 100;
const RESERVED: &[&str] = &[
    "explore",
    "feed",
    "trending",
    "search",
    "upload",
    "settings",
    "download",
    "signup",
    "signin",
    "messages",
    "notifications",
    "library",
    "favorites",
    "history",
    "embed",
];

pub struct Audius {
    http: Http,
    described: Described<MediaSource>,
    config: Arc<ResonareConfig>,
}

impl Audius {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
            config: ctx.config.clone(),
        }
    }

    fn app_name(&self) -> &str {
        self.config
            .credentials
            .audius_app_name
            .as_deref()
            .unwrap_or("resonare")
    }

    /// Returns the `data` member of a response.
    async fn api(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let request = self
            .http
            .get(format!("{API}{path}"))
            .query(query)
            .query(&[("app_name", self.app_name())]);
        let mut value: Value = self.http.json(ID, request).await?;
        match value["data"].take() {
            Value::Null => Err(Error::NotFound(format!("{ID}: no data"))),
            data => Ok(data),
        }
    }

    fn describe(&self, value: &Value) -> Result<TrackInfo> {
        let track =
            track_from(value).ok_or_else(|| Error::NotFound(format!("{ID}: not a track")))?;
        self.described.keep(&track.id, self.source(value));
        Ok(track)
    }

    fn source(&self, value: &Value) -> Result<MediaSource> {
        check_streamable(value)?;
        let id = text(&value["id"])
            .filter(|id| is_hash(id))
            .ok_or_else(|| Error::parse(ID, "track without id"))?;
        // The stable API URL redirects to a freshly signed content node URL.
        let mut url = Url::parse(&format!("{API}/tracks/{id}/stream"))
            .map_err(|_| Error::parse(ID, "invalid stream url"))?;
        url.query_pairs_mut()
            .append_pair("app_name", self.app_name());
        let mut source = MediaSource::progressive(ID, url.as_str());
        source.container = Container::Mp3;
        source.codec = Codec::Mp3;
        Ok(source)
    }

    /// First entity for a hash id or a `handle/slug` permalink path.
    async fn entity(&self, kind: &str, id: &str) -> Result<Value> {
        let data = if id.contains('/') {
            let url = format!("https://audius.co/{id}");
            self.api("/resolve", &[("url", &url)]).await?
        } else if is_hash(id) {
            self.api(&format!("/{kind}/{id}"), &[]).await?
        } else {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        };
        first(data)
    }

    async fn user(&self, id: &str) -> Result<Value> {
        if is_hash(id) {
            // A bare path segment is a handle.
            let url = format!("https://audius.co/{id}");
            match self.api("/resolve", &[("url", &url)]).await {
                Ok(data) => first(data),
                Err(Error::NotFound(_)) => self.entity("users", id).await,
                Err(error) => Err(error),
            }
        } else {
            Err(Error::NotFound(format!("{ID}: invalid id")))
        }
    }
}

fn first(data: Value) -> Result<Value> {
    match data {
        Value::Array(mut items) if !items.is_empty() => Ok(items.swap_remove(0)),
        Value::Array(_) => Err(Error::NotFound(format!("{ID}: no data"))),
        other => Ok(other),
    }
}

fn is_hash(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        && id != "."
        && id != ".."
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn artwork(v: &Value) -> Option<String> {
    text(&v["1000x1000"]).or_else(|| text(&v["480x480"]))
}

fn page_url(permalink: &Value) -> Option<String> {
    let path = permalink.as_str()?.trim_start_matches('/');
    Some(format!("https://audius.co/{path}"))
}

fn track_from(v: &Value) -> Option<TrackInfo> {
    if v["is_delete"] == true {
        return None;
    }
    let id = text(&v["id"])?;
    let url = page_url(&v["permalink"])?;
    let mut track = TrackInfo::new(ID, id, url, text(&v["title"])?);
    track.artists = text(&v["user"]["name"]).into_iter().collect();
    track.album = text(&v["album_backlink"]["playlist_name"]);
    track.duration = v["duration"]
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_secs);
    track.isrc = text(&v["isrc"]);
    track.artwork = artwork(&v["artwork"]);
    track.language = text(&v["language"]);
    track.explicit = v["parental_warning_type"]
        .as_str()
        .map(|p| p.eq_ignore_ascii_case("explicit"));
    track.official = v["user"]["is_verified"].as_bool().unwrap_or(false);
    track.popularity = v["play_count"].as_u64();
    Some(track)
}

fn check_streamable(v: &Value) -> Result<()> {
    if v["is_delete"] == true || v["is_available"] == false {
        return Err(Error::NotFound(format!("{ID}: track removed")));
    }
    if v["is_stream_gated"] == true || v["access"]["stream"] == false {
        return Err(Error::denied(ID, "stream is gated by the artist"));
    }
    if v["is_streamable"] == false {
        return Err(Error::denied(ID, "track is not streamable"));
    }
    Ok(())
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let (title, url, author, count) = if kind == EntityKind::Artist {
        let handle = text(&v["handle"])?;
        (
            text(&v["name"])?,
            format!("https://audius.co/{handle}"),
            None,
            v["track_count"].as_u64(),
        )
    } else {
        (
            text(&v["playlist_name"])?,
            page_url(&v["permalink"])?,
            text(&v["user"]["name"]),
            v["track_count"].as_u64(),
        )
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        id: url.strip_prefix("https://audius.co/")?.to_owned(),
        url,
        title,
        author,
        track_count: count.map(|c| c as usize),
    })
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(host, "audius.co" | "www.audius.co") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if RESERVED.contains(segments.first()?) {
        return None;
    }
    let path = segments.join("/");
    match segments.as_slice() {
        [_] => Some(Link::new(EntityKind::Artist, path)),
        [_, "tracks" | "albums" | "playlists" | "reposts"] => None,
        [_, _] => Some(Link::new(EntityKind::Track, path)),
        [_, "album", _] => Some(Link::new(EntityKind::Album, path)),
        [_, "playlist", _] => Some(Link::new(EntityKind::Playlist, path)),
        _ => None,
    }
}

#[async_trait]
impl Provider for Audius {
    fn trim(&self) {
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
            related: false,
            requires_auth: false,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let path = match request.kind {
            EntityKind::Track | EntityKind::Video => "/tracks/search",
            EntityKind::Artist => "/users/search",
            EntityKind::Album | EntityKind::Playlist => "/playlists/search",
        };
        let limit = request.limit.clamp(1, PAGE).to_string();
        let data = self
            .api(path, &[("query", &request.query), ("limit", &limit)])
            .await?;
        let items = data
            .as_array()
            .ok_or_else(|| Error::parse(ID, "data is not a list"))?;
        Ok(match request.kind {
            EntityKind::Track | EntityKind::Video => items
                .iter()
                .filter_map(track_from)
                .map(SearchHit::track)
                .take(request.limit)
                .collect(),
            kind => items
                .iter()
                .filter(|v| match kind {
                    EntityKind::Album => v["is_album"] == true,
                    EntityKind::Playlist => v["is_album"] != true,
                    _ => true,
                })
                .filter_map(|v| summary_from(v, kind))
                .map(SearchHit::Collection)
                .take(request.limit)
                .collect(),
        })
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.describe(&self.entity("tracks", id).await?)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let count = limit.clamp(1, PAGE).to_string();
        if link.kind == EntityKind::Artist {
            let user = self.user(&link.id).await?;
            let user_id = text(&user["id"]).filter(|id| is_hash(id));
            let user_id = user_id.ok_or_else(|| Error::NotFound(format!("{ID}: not an artist")))?;
            let data = self
                .api(
                    &format!("/users/{user_id}/tracks"),
                    &[("limit", &count), ("sort", "plays")],
                )
                .await?;
            let tracks: Vec<_> = data
                .as_array()
                .ok_or_else(|| Error::parse(ID, "data is not a list"))?
                .iter()
                .filter_map(track_from)
                .take(limit)
                .collect();
            let name = text(&user["name"]).ok_or_else(|| Error::parse(ID, "missing name"))?;
            let total = user["track_count"].as_u64().map(|c| c as usize);
            return Ok(Collection {
                provider: ID,
                kind: link.kind,
                id: link.id.clone(),
                url: format!("https://audius.co/{}", link.id),
                title: name.clone(),
                author: Some(name),
                artwork: artwork(&user["profile_picture"]),
                truncated: total.is_some_and(|t| t > tracks.len()),
                total,
                tracks,
            });
        }
        let list = self.entity("playlists", &link.id).await?;
        let list_id = text(&list["id"])
            .filter(|id| is_hash(id))
            .ok_or_else(|| Error::NotFound(format!("{ID}: not a playlist")))?;
        let data = self
            .api(&format!("/playlists/{list_id}/tracks"), &[])
            .await?;
        let items = data
            .as_array()
            .ok_or_else(|| Error::parse(ID, "data is not a list"))?;
        let total = list["track_count"]
            .as_u64()
            .map_or(items.len(), |c| c as usize);
        let tracks: Vec<_> = items.iter().filter_map(track_from).take(limit).collect();
        Ok(Collection {
            provider: ID,
            kind: if list["is_album"] == true {
                EntityKind::Album
            } else {
                EntityKind::Playlist
            },
            id: link.id.clone(),
            url: page_url(&list["permalink"]).ok_or_else(|| Error::parse(ID, "missing url"))?,
            title: text(&list["playlist_name"]).ok_or_else(|| Error::parse(ID, "missing title"))?,
            author: text(&list["user"]["name"]),
            artwork: artwork(&list["artwork"]),
            truncated: total > tracks.len() && items.len() > tracks.len(),
            total: Some(total),
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        self.source(&self.entity("tracks", &track.id).await?)
    }

    async fn health(&self) -> Result<()> {
        self.api("/tracks/trending", &[("limit", "1")])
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
            link("https://audius.co/artist/song-123"),
            Some(Link::new(EntityKind::Track, "artist/song-123"))
        );
        assert_eq!(
            link("https://audius.co/artist/album/name-1"),
            Some(Link::new(EntityKind::Album, "artist/album/name-1"))
        );
        assert_eq!(
            link("https://audius.co/artist/playlist/name-1"),
            Some(Link::new(EntityKind::Playlist, "artist/playlist/name-1"))
        );
        assert_eq!(
            link("https://audius.co/artist"),
            Some(Link::new(EntityKind::Artist, "artist"))
        );
        assert_eq!(link("https://audius.co/trending"), None);
    }

    #[test]
    fn parses_track_and_gates() {
        let value = json!({
            "id": "abc", "title": "T", "duration": 71, "permalink": "/u/t-1",
            "play_count": 3, "is_streamable": true, "access": {"stream": true},
            "user": {"name": "U", "is_verified": true},
            "artwork": {"480x480": "https://c/480.jpg"}
        });
        let track = track_from(&value).unwrap();
        assert_eq!(track.url, "https://audius.co/u/t-1");
        assert!(track.official && track.isrc.is_none());
        assert!(check_streamable(&value).is_ok());
        for gated in [
            json!({"is_stream_gated": true}),
            json!({"access": {"stream": false}}),
            json!({"is_streamable": false}),
        ] {
            assert!(matches!(
                check_streamable(&gated),
                Err(Error::AccessDenied { .. })
            ));
        }
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_reply() {
        let provider = Audius::new(&ProviderContext::offline());
        let mut value = json!({
            "id": "abc", "title": "T", "permalink": "/u/t-1", "is_streamable": true,
            "user": {"name": "U"}
        });
        let track = provider.describe(&value).unwrap();
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(
            source.url,
            "https://api.audius.co/v1/tracks/abc/stream?app_name=resonare"
        );
        // Asked again, its address did not work: the track is looked up anew.
        assert!(provider.resolve_audio(&track).await.is_err());

        // Why a track cannot be played is not known from a description.
        value["is_streamable"] = json!(false);
        let gated = provider.describe(&value).unwrap();
        assert!(provider.resolve_audio(&gated).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_metadata_and_audio() {
        let p = Audius::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let hits = p.search(&SearchRequest::tracks("lofi", 10)).await.unwrap();
        assert!(!hits.is_empty());
        let mut played = false;
        for track in hits.into_iter().filter_map(SearchHit::into_track) {
            let by_path = p
                .track(track.url.strip_prefix("https://audius.co/").unwrap())
                .await
                .unwrap();
            assert_eq!(by_path.id, track.id);
            match p.resolve_audio(&track).await {
                Ok(source) => {
                    let request = p.http.get(&source.url).header("Range", "bytes=0-4095");
                    match p.http.send(ID, request).await {
                        Ok(mut response) => {
                            assert!(!response.chunk().await.unwrap().unwrap().is_empty());
                            played = true;
                            break;
                        }
                        Err(error) => println!("stream failed: {error}"),
                    }
                }
                Err(error) => println!("candidate refused: {error}"),
            }
        }
        assert!(played);
        let mut request = SearchRequest::tracks("lofi", 10);
        request.kind = EntityKind::Playlist;
        let lists = p.search(&request).await.unwrap();
        let Some(SearchHit::Collection(list)) = lists.first() else {
            panic!("no playlist hit");
        };
        let list = p
            .collection(&Link::new(list.kind, list.id.clone()), 3)
            .await
            .unwrap();
        assert!(!list.tracks.is_empty());
        request.kind = EntityKind::Artist;
        let artists = p.search(&request).await.unwrap();
        let Some(SearchHit::Collection(artist)) = artists.first() else {
            panic!("no artist hit");
        };
        let artist = p
            .collection(&Link::new(artist.kind, artist.id.clone()), 3)
            .await
            .unwrap();
        println!("artist tracks: {}", artist.tracks.len());
        p.health().await.unwrap();
    }
}
