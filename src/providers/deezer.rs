//! Deezer public catalogue API. Metadata only: Deezer serves 30 second previews
//! to anonymous clients and full streams are DRM protected.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use url::Url;

use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Collection, EntityKind, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Deezer;
const API: &str = "https://api.deezer.com";
const PAGE: usize = 100;

pub struct Deezer {
    http: Http,
}

impl Deezer {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
        }
    }

    async fn api(&self, path: &str, query: &[(&str, String)]) -> Result<Value> {
        let request = self.http.get(format!("{API}{path}")).query(query);
        let value: Value = self.http.json(ID, request).await?;
        check(value)
    }

    /// Follows `index` pagination until `limit` entries or the last page.
    async fn paged(&self, path: &str, limit: usize) -> Result<(Vec<Value>, Option<usize>)> {
        let mut items = Vec::new();
        let mut total = None;
        let mut index = 0;
        while items.len() < limit {
            let page = self
                .api(
                    path,
                    &[
                        ("index", index.to_string()),
                        ("limit", PAGE.min(limit - items.len()).to_string()),
                    ],
                )
                .await?;
            total = total.or_else(|| page["total"].as_u64().map(|t| t as usize));
            let data = page["data"]
                .as_array()
                .ok_or_else(|| Error::parse(ID, "missing data"))?;
            if data.is_empty() {
                break;
            }
            index += data.len();
            items.extend(data.iter().cloned());
            if page["next"].as_str().is_none() {
                break;
            }
        }
        items.truncate(limit);
        Ok((items, total))
    }
}

/// Deezer reports errors with HTTP 200.
fn check(value: Value) -> Result<Value> {
    let Some(error) = value.get("error").filter(|e| e.is_object()) else {
        return Ok(value);
    };
    let code = error["code"].as_u64().unwrap_or_default();
    Err(match code {
        4 | 700 => Error::RateLimited {
            provider: ID,
            retry_after: None,
        },
        800 => Error::NotFound(format!("{ID}: no data")),
        200 | 300 => Error::denied(ID, "permission required"),
        _ => Error::unavailable(ID, format!("API error {code}")),
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn number(value: &Value) -> Option<String> {
    value.as_u64().map(|n| n.to_string())
}

fn track_from(v: &Value) -> Option<TrackInfo> {
    let id = number(&v["id"])?;
    let title = text(&v["title"])?;
    let mut track = TrackInfo::new(ID, &id, format!("https://www.deezer.com/track/{id}"), title);
    if let Some(contributors) = v["contributors"].as_array() {
        track.artists = contributors
            .iter()
            .filter_map(|a| text(&a["name"]))
            .collect();
    }
    if track.artists.is_empty() {
        track.artists.extend(text(&v["artist"]["name"]));
    }
    track.album = text(&v["album"]["title"]);
    track.duration = v["duration"]
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_secs);
    track.isrc = text(&v["isrc"]);
    track.artwork = text(&v["album"]["cover_xl"]).or_else(|| text(&v["album"]["cover_big"]));
    track.explicit = v["explicit_lyrics"].as_bool();
    track.popularity = v["rank"].as_u64();
    track.official = true;
    Some(track)
}

fn tracks_from(items: &[Value]) -> Vec<TrackInfo> {
    items.iter().filter_map(track_from).collect()
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let id = number(&v["id"])?;
    let (segment, title, author, count) = match kind {
        EntityKind::Album => ("album", &v["title"], &v["artist"]["name"], &v["nb_tracks"]),
        EntityKind::Artist => ("artist", &v["name"], &Value::Null, &Value::Null),
        _ => ("playlist", &v["title"], &v["user"]["name"], &v["nb_tracks"]),
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        url: format!("https://www.deezer.com/{segment}/{id}"),
        id,
        title: text(title)?,
        author: text(author),
        track_count: count.as_u64().map(|c| c as usize),
    })
}

fn is_short_host(host: &str) -> bool {
    matches!(
        host,
        "deezer.page.link" | "link.deezer.com" | "dzr.page.link"
    )
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(host, "deezer.com" | "www.deezer.com") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    // An optional two letter locale prefix precedes the entity.
    let rest = match segments.as_slice() {
        [locale, rest @ ..] if locale.len() == 2 => rest,
        rest => rest,
    };
    let [kind, id, ..] = rest else {
        return None;
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let kind = match *kind {
        "track" => EntityKind::Track,
        "album" => EntityKind::Album,
        "artist" => EntityKind::Artist,
        "playlist" => EntityKind::Playlist,
        _ => return None,
    };
    Some(Link::new(kind, *id))
}

fn numeric(id: &str) -> Result<&str> {
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(id)
    } else {
        Err(Error::NotFound(format!("{ID}: invalid id")))
    }
}

#[async_trait]
impl Provider for Deezer {
    fn id(&self) -> ProviderId {
        ID
    }

    async fn warm_up(&self) -> Result<()> {
        self.http.keep_open(API).await
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            search_albums: true,
            search_artists: true,
            search_playlists: true,
            collections: true,
            audio: false,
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
        let response = self.http.send(ID, self.http.get(url.as_str())).await?;
        Ok(Some(response.url().clone()))
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let path = match request.kind {
            EntityKind::Track | EntityKind::Video => "/search",
            EntityKind::Album => "/search/album",
            EntityKind::Artist => "/search/artist",
            EntityKind::Playlist => "/search/playlist",
        };
        let value = self
            .api(
                path,
                &[
                    ("q", request.query.clone()),
                    ("limit", request.limit.clamp(1, PAGE).to_string()),
                ],
            )
            .await?;
        let data = value["data"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing data"))?;
        Ok(match request.kind {
            EntityKind::Track | EntityKind::Video => data
                .iter()
                .filter_map(track_from)
                .map(SearchHit::track)
                .collect(),
            kind => data
                .iter()
                .filter_map(|v| summary_from(v, kind))
                .map(SearchHit::Collection)
                .collect(),
        })
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let value = self.api(&format!("/track/{}", numeric(id)?), &[]).await?;
        track_from(&value).ok_or_else(|| Error::parse(ID, "incomplete track"))
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let id = numeric(&link.id)?;
        let (url, title, author, artwork, items, total) = match link.kind {
            EntityKind::Album => {
                let album = self.api(&format!("/album/{id}"), &[]).await?;
                let (items, total) = self.paged(&format!("/album/{id}/tracks"), limit).await?;
                (
                    format!("https://www.deezer.com/album/{id}"),
                    text(&album["title"]),
                    text(&album["artist"]["name"]),
                    text(&album["cover_xl"]),
                    items,
                    total.or_else(|| album["nb_tracks"].as_u64().map(|n| n as usize)),
                )
            }
            EntityKind::Artist => {
                let artist = self.api(&format!("/artist/{id}"), &[]).await?;
                let (items, total) = self
                    .paged(&format!("/artist/{id}/top"), limit.min(PAGE))
                    .await?;
                (
                    format!("https://www.deezer.com/artist/{id}"),
                    text(&artist["name"]),
                    text(&artist["name"]),
                    text(&artist["picture_xl"]),
                    items,
                    total,
                )
            }
            EntityKind::Playlist => {
                let list = self
                    .api(&format!("/playlist/{id}"), &[("limit", "1".into())])
                    .await?;
                let (items, total) = self.paged(&format!("/playlist/{id}/tracks"), limit).await?;
                (
                    format!("https://www.deezer.com/playlist/{id}"),
                    text(&list["title"]),
                    text(&list["creator"]["name"]),
                    text(&list["picture_xl"]),
                    items,
                    total.or_else(|| list["nb_tracks"].as_u64().map(|n| n as usize)),
                )
            }
            _ => return Err(Error::Unsupported(format!("{ID} collection kind"))),
        };
        let mut tracks = tracks_from(&items);
        if link.kind == EntityKind::Album {
            // Album track entries omit the album itself.
            for track in &mut tracks {
                track.album.clone_from(&title);
                track.artwork = track.artwork.take().or_else(|| artwork.clone());
            }
        }
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: id.to_owned(),
            url,
            title: title.ok_or_else(|| Error::parse(ID, "missing title"))?,
            author,
            artwork,
            truncated: total.is_some_and(|t| t > items.len()),
            total,
            tracks,
        })
    }

    /// Continuation from the radio of the seed's main artist.
    async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
        let track = self
            .api(&format!("/track/{}", numeric(&seed.id)?), &[])
            .await?;
        let artist = number(&track["artist"]["id"])
            .ok_or_else(|| Error::parse(ID, "track without artist"))?;
        let radio = self.api(&format!("/artist/{artist}/radio"), &[]).await?;
        let data = radio["data"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing data"))?;
        Ok(tracks_from(data)
            .into_iter()
            .filter(|t| t.id != seed.id)
            .take(limit)
            .collect())
    }

    async fn health(&self) -> Result<()> {
        self.api("/track/3135553", &[]).await.map(|_| ())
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
            link("https://www.deezer.com/en/track/3135553?utm=x"),
            Some(Link::new(EntityKind::Track, "3135553"))
        );
        assert_eq!(
            link("https://deezer.com/album/302127"),
            Some(Link::new(EntityKind::Album, "302127"))
        );
        assert_eq!(
            link("https://www.deezer.com/fr/playlist/908622995"),
            Some(Link::new(EntityKind::Playlist, "908622995"))
        );
        assert_eq!(link("https://www.deezer.com/en/offers"), None);
        assert_eq!(link("https://example.com/track/1"), None);
    }

    #[test]
    fn parses_track_and_errors() {
        let track = track_from(&json!({
            "id": 5, "title": "Song", "duration": 200, "isrc": "AA0000000001",
            "rank": 42, "explicit_lyrics": true,
            "artist": {"name": "Main"},
            "contributors": [{"name": "Main"}, {"name": "Guest"}],
            "album": {"title": "Record", "cover_xl": "https://img/x.jpg"}
        }))
        .unwrap();
        assert_eq!(track.artists, ["Main", "Guest"]);
        assert_eq!(track.isrc.as_deref(), Some("AA0000000001"));
        assert_eq!(track.duration, Some(Duration::from_secs(200)));
        assert_eq!(track.album.as_deref(), Some("Record"));
        assert!(track.official && track.explicit == Some(true) && track.language.is_none());

        assert!(matches!(
            check(json!({"error": {"code": 800}})),
            Err(Error::NotFound(_))
        ));
        assert!(matches!(
            check(json!({"error": {"code": 4}})),
            Err(Error::RateLimited { .. })
        ));
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;
    use std::sync::Arc;

    fn provider() -> Deezer {
        Deezer::new(&ProviderContext {
            http: Http::new(Duration::from_secs(20), 4, 8 << 20, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        })
    }

    #[tokio::test]
    async fn live_metadata() {
        let p = provider();
        let hits = p
            .search(&SearchRequest::tracks("daft punk one more time", 3))
            .await
            .unwrap();
        assert!(!hits.is_empty());
        let track = p.track("3135553").await.unwrap();
        assert!(track.isrc.is_some() && track.duration.is_some());
        let album = p
            .collection(&Link::new(EntityKind::Album, "302127"), 5)
            .await
            .unwrap();
        assert_eq!(album.tracks.len(), 5);
        assert!(album.truncated);
        let artist = p
            .collection(&Link::new(EntityKind::Artist, "27"), 3)
            .await
            .unwrap();
        assert!(!artist.tracks.is_empty());
        assert!(!p.related(&track, 3).await.unwrap().is_empty());
        let mut request = SearchRequest::tracks("discovery", 2);
        request.kind = EntityKind::Playlist;
        assert!(!p.search(&request).await.unwrap().is_empty());
        p.health().await.unwrap();
    }
}
