//! Jamendo API v3. Requires the operator's own `jamendo_client_id`; streams are
//! the full-length MP3 the API offers for streaming.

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

const ID: ProviderId = ProviderId::Jamendo;
const API: &str = "https://api.jamendo.com/v3.0";
const PAGE: usize = 200;

pub struct Jamendo {
    http: Http,
    described: Described<MediaSource>,
    config: Arc<ResonareConfig>,
}

impl Jamendo {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
            config: ctx.config.clone(),
        }
    }

    fn client_id(&self) -> Option<&str> {
        self.config
            .credentials
            .jamendo_client_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
    }

    async fn api(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let client_id = self
            .client_id()
            .ok_or_else(|| Error::auth(ID, "jamendo_client_id is not configured"))?;
        let request = self
            .http
            .get(format!("{API}{path}"))
            .query(&[("client_id", client_id), ("format", "json")])
            .query(query);
        results(self.http.json(ID, request).await?)
    }

    fn describe(&self, value: &Value) -> Result<TrackInfo> {
        let track = track_from(value).ok_or_else(|| Error::parse(ID, "incomplete track"))?;
        self.described.keep(&track.id, stream(value));
        Ok(track)
    }

    async fn raw_track(&self, id: &str) -> Result<Value> {
        let items = self
            .api(
                "/tracks/",
                &[
                    ("id", numeric(id)?),
                    ("include", "musicinfo+stats"),
                    ("audioformat", "mp32"),
                ],
            )
            .await?;
        items
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(format!("{ID}: no such track")))
    }
}

/// Jamendo reports failures inside a successful HTTP response.
fn results(mut value: Value) -> Result<Vec<Value>> {
    let headers = &value["headers"];
    if headers["status"] != "success" {
        let code = headers["code"].as_u64().unwrap_or_default();
        return Err(match code {
            5 => Error::auth(ID, "client id rejected"),
            6 => Error::RateLimited {
                provider: ID,
                retry_after: None,
            },
            11 | 12 => Error::auth(ID, "client id suspended or access denied"),
            _ => Error::unavailable(ID, format!("API error {code}")),
        });
    }
    match value["results"].take() {
        Value::Array(items) => Ok(items),
        _ => Err(Error::parse(ID, "missing results")),
    }
}

fn numeric(id: &str) -> Result<&str> {
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(id)
    } else {
        Err(Error::NotFound(format!("{ID}: invalid id")))
    }
}

/// The API returns ids and counts as either strings or numbers.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn count(v: &Value) -> Option<u64> {
    text(v)?.parse().ok()
}

fn track_from(v: &Value) -> Option<TrackInfo> {
    let id = text(&v["id"])?;
    let url = format!("https://www.jamendo.com/track/{id}");
    let mut track = TrackInfo::new(ID, id, url, text(&v["name"])?);
    track.artists = text(&v["artist_name"]).into_iter().collect();
    track.album = text(&v["album_name"]);
    track.duration = count(&v["duration"])
        .filter(|d| *d > 0)
        .map(Duration::from_secs);
    track.artwork = text(&v["album_image"]).or_else(|| text(&v["image"]));
    track.language = text(&v["musicinfo"]["lang"]);
    track.popularity = count(&v["stats"]["rate_listened_total"]);
    track.official = true;
    Some(track)
}

/// Playlist and album track entries omit shared fields kept on the parent.
fn member_tracks(parent: &Value) -> Vec<TrackInfo> {
    parent["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.is_object())
        .filter_map(|item| {
            let mut item = item.clone();
            for (field, from) in [
                ("artist_name", "artist_name"),
                ("album_image", "image"),
                ("album_name", "album_name"),
            ] {
                if item[field].is_null() && !parent[from].is_null() {
                    item[field] = parent[from].clone();
                }
            }
            track_from(&item)
        })
        .collect()
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let id = text(&v["id"])?;
    let segment = match kind {
        EntityKind::Album => "album",
        EntityKind::Artist => "artist",
        _ => "playlist",
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        url: format!("https://www.jamendo.com/{segment}/{id}"),
        id,
        title: text(&v["name"])?,
        author: text(&v["artist_name"]).or_else(|| text(&v["user_name"])),
        track_count: None,
    })
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(host, "jamendo.com" | "www.jamendo.com") {
        return None;
    }
    let mut segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segments.first().is_some_and(|s| s.len() == 2) {
        segments.remove(0);
    }
    let (kind, id) = match segments.as_slice() {
        ["track", id, ..] => (EntityKind::Track, *id),
        ["album", id, ..] => (EntityKind::Album, *id),
        ["artist", id, ..] => (EntityKind::Artist, *id),
        ["playlist", id, ..] => (EntityKind::Playlist, *id),
        ["list", id, ..] => (EntityKind::Playlist, id.strip_prefix('p')?),
        _ => return None,
    };
    numeric(id).ok().map(|id| Link::new(kind, id))
}

fn stream(value: &Value) -> Result<MediaSource> {
    let url = text(&value["audio"])
        .ok_or_else(|| Error::denied(ID, "no streaming URL for this track"))?;
    let mut source = MediaSource::progressive(ID, url);
    source.container = Container::Mp3;
    source.codec = Codec::Mp3;
    Ok(source)
}

#[async_trait]
impl Provider for Jamendo {
    fn trim(&self) {
        self.described.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        let ready = self.client_id().is_some();
        Capabilities {
            search: ready,
            search_albums: ready,
            search_artists: ready,
            search_playlists: ready,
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
        let (path, field) = match request.kind {
            EntityKind::Track | EntityKind::Video => ("/tracks/", "search"),
            EntityKind::Album => ("/albums/", "namesearch"),
            EntityKind::Artist => ("/artists/", "namesearch"),
            EntityKind::Playlist => ("/playlists/", "namesearch"),
        };
        let limit = request.limit.clamp(1, PAGE).to_string();
        let mut query = vec![(field, request.query.as_str()), ("limit", &limit)];
        let tracks = matches!(request.kind, EntityKind::Track | EntityKind::Video);
        if tracks {
            query.push(("include", "musicinfo+stats"));
        }
        let items = self.api(path, &query).await?;
        Ok(if tracks {
            items
                .iter()
                .filter_map(track_from)
                .map(SearchHit::track)
                .collect()
        } else {
            items
                .iter()
                .filter_map(|v| summary_from(v, request.kind))
                .map(SearchHit::Collection)
                .collect()
        })
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.describe(&self.raw_track(id).await?)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let id = numeric(&link.id)?;
        let (path, segment) = match link.kind {
            EntityKind::Album => ("/albums/tracks/", "album"),
            EntityKind::Artist => ("/artists/tracks/", "artist"),
            EntityKind::Playlist => ("/playlists/tracks/", "playlist"),
            _ => return Err(Error::Unsupported(format!("{ID} collection kind"))),
        };
        let page = limit.clamp(1, PAGE).to_string();
        let parent = self
            .api(path, &[("id", id), ("limit", &page)])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Error::NotFound(format!("{ID}: no such {segment}")))?;
        let mut tracks = member_tracks(&parent);
        let truncated = tracks.len() > limit || tracks.len() >= PAGE;
        tracks.truncate(limit);
        if link.kind == EntityKind::Album {
            for track in &mut tracks {
                track.album = text(&parent["name"]);
            }
        }
        if link.kind == EntityKind::Artist {
            for track in &mut tracks {
                track.artists = text(&parent["name"]).into_iter().collect();
            }
        }
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: id.to_owned(),
            url: format!("https://www.jamendo.com/{segment}/{id}"),
            title: text(&parent["name"]).ok_or_else(|| Error::parse(ID, "missing name"))?,
            author: text(&parent["artist_name"]).or_else(|| text(&parent["user_name"])),
            artwork: text(&parent["image"]),
            truncated,
            total: None,
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        stream(&self.raw_track(&track.id).await?)
    }

    async fn health(&self) -> Result<()> {
        self.api("/tracks/", &[("limit", "1")]).await.map(|_| ())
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
            link("https://www.jamendo.com/track/1848357/name"),
            Some(Link::new(EntityKind::Track, "1848357"))
        );
        assert_eq!(
            link("https://www.jamendo.com/en/album/42/name"),
            Some(Link::new(EntityKind::Album, "42"))
        );
        assert_eq!(
            link("https://www.jamendo.com/list/p500/name"),
            Some(Link::new(EntityKind::Playlist, "500"))
        );
        assert_eq!(link("https://www.jamendo.com/track/abc"), None);
    }

    #[test]
    fn a_member_that_is_no_track_is_left_out() {
        let album = json!({
            "artist_name": "A",
            "tracks": [5, "x", null, {"id": "9", "name": "T"}],
        });
        let tracks = member_tracks(&album);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "9");
    }

    #[test]
    fn parses_results_and_errors() {
        let items = results(json!({
            "headers": {"status": "success", "code": 0},
            "results": [{"id": "9", "name": "T", "duration": 100, "artist_name": "A",
                         "musicinfo": {"lang": "fr"}, "audio": "https://x/stream"}]
        }))
        .unwrap();
        let track = track_from(&items[0]).unwrap();
        assert_eq!(track.language.as_deref(), Some("fr"));
        assert_eq!(track.duration, Some(Duration::from_secs(100)));
        assert!(matches!(
            results(json!({"headers": {"status": "failed", "code": 5}, "results": []})),
            Err(Error::Auth { .. })
        ));
        assert!(matches!(
            results(json!({"headers": {"status": "failed", "code": 11}, "results": []})),
            Err(Error::Auth { .. })
        ));
        let members = member_tracks(&json!({
            "artist_name": "A", "image": "https://i", "tracks": [{"id": 1, "name": "x"}]
        }));
        assert_eq!(members[0].artists, ["A"]);
    }

    #[tokio::test]
    async fn missing_credentials_are_reported_without_io() {
        let provider = Jamendo::new(&ProviderContext {
            http: Http::new(Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        assert!(!provider.capabilities().search && provider.capabilities().requires_auth);
        assert!(matches!(provider.track("1").await, Err(Error::Auth { .. })));
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_reply() {
        let provider = Jamendo::new(&ProviderContext::offline());
        let value = json!({"id": "9", "name": "T", "artist_name": "A", "audio": "https://x/s"});
        let track = provider.describe(&value).unwrap();
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(source.url, "https://x/s");
        // Asked again, its address did not work: the track is looked up anew.
        assert!(provider.resolve_audio(&track).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    /// Without an account only the rejection path can be verified.
    #[tokio::test]
    async fn live_rejects_invalid_client_id() {
        let mut config = ResonareConfig::default();
        config.credentials.jamendo_client_id = Some("00000000".into());
        let p = Jamendo::new(&ProviderContext {
            http: Http::new(Duration::from_secs(20), 2, 8 << 20, false).unwrap(),
            config: Arc::new(config),
        });
        let result = p.health().await;
        println!("jamendo with invalid id: {result:?}");
        assert!(matches!(
            result,
            Err(Error::Auth { .. } | Error::AccessDenied { .. })
        ));
    }
}
