//! Apple Music metadata through the public iTunes Search/Lookup API and public
//! playlist pages. Metadata only: full playback is FairPlay protected.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use url::Url;

use crate::config::ResonareConfig;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::{ProviderContext, first_market};
use crate::types::{Collection, EntityKind, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::AppleMusic;
const API: &str = "https://itunes.apple.com";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const LOOKUP_BATCH: usize = 100;

pub struct AppleMusic {
    http: Http,
    config: Arc<ResonareConfig>,
}

impl AppleMusic {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            config: ctx.config.clone(),
        }
    }

    fn market(&self) -> String {
        self.config.primary_market().to_ascii_lowercase()
    }

    async fn results(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>> {
        let request = self.http.get(format!("{API}{path}")).query(query);
        let mut value: Value = self.http.json(ID, request).await?;
        match value["results"].take() {
            Value::Array(items) => Ok(items),
            _ => Err(Error::parse(ID, "missing results")),
        }
    }

    async fn lookup(
        &self,
        ids: &str,
        country: &str,
        entity: bool,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let limit = limit.clamp(1, 200).to_string();
        let mut query = vec![("id", ids), ("country", country)];
        if entity {
            query.push(("entity", "song"));
            query.push(("limit", &limit));
        }
        self.results("/lookup", &query).await
    }

    /// Public playlist pages embed their track list; the catalogue ids are then
    /// resolved through lookup for complete metadata.
    async fn playlist(&self, link: &Link, limit: usize) -> Result<Collection> {
        let (country, id) = split_id(&link.id, &self.market());
        if !is_playlist_id(id) {
            return Err(Error::NotFound(format!("{ID}: invalid playlist id")));
        }
        let url = format!("https://music.apple.com/{country}/playlist/{id}");
        let request = self
            .http
            .get(&url)
            .header(reqwest::header::USER_AGENT, USER_AGENT);
        let html = self.http.text(ID, request).await?;
        let page = parse_playlist_page(&html)?;
        let total = page.total.max(page.entries.len());
        let entries: Vec<_> = page.entries.into_iter().take(limit).collect();

        let mut found = std::collections::HashMap::new();
        for chunk in entries.chunks(LOOKUP_BATCH) {
            let ids = chunk
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>()
                .join(",");
            // A failed enrichment keeps the page metadata.
            match self.lookup(&ids, &country, false, LOOKUP_BATCH).await {
                Ok(items) => {
                    for track in items.iter().filter_map(track_from) {
                        found.insert(track.id.clone(), track);
                    }
                }
                Err(error) => tracing::debug!(%error, "apple playlist enrichment failed"),
            }
        }
        let tracks: Vec<TrackInfo> = entries
            .into_iter()
            .map(|entry| {
                let mut track = found.remove(&entry.id).unwrap_or(entry);
                track.id = join_id(&country, &track.id, &self.market());
                track
            })
            .collect();
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Playlist,
            id: link.id.clone(),
            url,
            title: page.title,
            author: page.author,
            artwork: tracks.first().and_then(|t| t.artwork.clone()),
            truncated: total > tracks.len(),
            total: Some(total),
            tracks,
        })
    }
}

struct PlaylistPage {
    title: String,
    author: Option<String>,
    total: usize,
    entries: Vec<TrackInfo>,
}

fn script_body<'a>(html: &'a str, marker: &str) -> Option<&'a str> {
    let at = html.find(marker)?;
    let start = at + html[at..].find('>')? + 1;
    let end = start + html[start..].find("</script>")?;
    Some(html[start..end].trim())
}

fn parse_playlist_page(html: &str) -> Result<PlaylistPage> {
    let ld: Value = script_body(html, "schema:music-playlist")
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let data: Value = script_body(html, "id=\"serialized-server-data\"")
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| Error::parse(ID, "playlist page without embedded data"))?;
    let root = if data.is_array() {
        &data
    } else {
        &data["data"]
    };
    let sections = root[0]["data"]["sections"]
        .as_array()
        .ok_or_else(|| Error::parse(ID, "playlist page layout changed"))?;
    let entries: Vec<TrackInfo> = sections
        .iter()
        .filter(|s| s["itemKind"] == "trackLockup")
        .filter_map(|s| s["items"].as_array())
        .flatten()
        .filter_map(|item| {
            let id = item["contentDescriptor"]["identifiers"]["storeAdamID"].as_str()?;
            let url = item["contentDescriptor"]["url"].as_str()?;
            let mut track = TrackInfo::new(ID, id, url, item["title"].as_str()?);
            track.artists = item["subtitleLinks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| a["title"].as_str().map(str::to_owned))
                .collect();
            track.album = item["tertiaryLinks"][0]["title"]
                .as_str()
                .map(str::to_owned);
            track.duration = item["duration"].as_u64().map(Duration::from_millis);
            track.official = true;
            Some(track)
        })
        .collect();
    let title = ld["name"]
        .as_str()
        .or_else(|| {
            sections
                .iter()
                .find(|s| s["itemKind"] == "containerDetailHeaderLockup")
                .and_then(|s| s["items"][0]["title"].as_str())
        })
        .ok_or_else(|| Error::parse(ID, "playlist without title"))?
        .to_owned();
    let author = ld["author"]["name"]
        .as_str()
        .or_else(|| ld["author"][0]["name"].as_str())
        .map(str::to_owned);
    let total = ld["numTracks"].as_u64().unwrap_or_default() as usize;
    Ok(PlaylistPage {
        title,
        author,
        total,
        entries,
    })
}

fn artwork(url: &str) -> String {
    url.replace("100x100bb", "600x600bb")
}

fn track_from(v: &Value) -> Option<TrackInfo> {
    if v["kind"] != "song" && v["kind"] != "music-video" {
        return None;
    }
    let id = v["trackId"].as_u64()?.to_string();
    let url = v["trackViewUrl"]
        .as_str()
        .map(|u| u.split("&uo=").next().unwrap_or(u).to_owned())
        .unwrap_or_else(|| format!("https://music.apple.com/song/{id}"));
    let mut track = TrackInfo::new(ID, id, url, v["trackName"].as_str()?);
    track.artists = v["artistName"]
        .as_str()
        .map(str::to_owned)
        .into_iter()
        .collect();
    track.album = v["collectionName"].as_str().map(str::to_owned);
    track.duration = v["trackTimeMillis"]
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_millis);
    track.artwork = v["artworkUrl100"].as_str().map(artwork);
    track.explicit = v["trackExplicitness"].as_str().map(|e| e == "explicit");
    track.official = true;
    Some(track)
}

fn summary_from(v: &Value, kind: EntityKind) -> Option<CollectionSummary> {
    let (id, url, title, author) = match kind {
        EntityKind::Album => (
            &v["collectionId"],
            &v["collectionViewUrl"],
            &v["collectionName"],
            &v["artistName"],
        ),
        _ => (
            &v["artistId"],
            &v["artistLinkUrl"],
            &v["artistName"],
            &Value::Null,
        ),
    };
    Some(CollectionSummary {
        provider: ID,
        kind,
        id: id.as_u64()?.to_string(),
        url: url.as_str()?.split('?').next()?.to_owned(),
        title: title.as_str()?.to_owned(),
        author: author.as_str().map(str::to_owned),
        track_count: v["trackCount"].as_u64().map(|c| c as usize),
    })
}

/// Ids outside the configured market carry their storefront: `jp/123`.
fn split_id<'a>(id: &'a str, market: &str) -> (String, &'a str) {
    match id.split_once('/') {
        Some((country, rest))
            if country.len() == 2 && country.bytes().all(|b| b.is_ascii_lowercase()) =>
        {
            (country.to_owned(), rest)
        }
        _ => (market.to_owned(), id),
    }
}

fn join_id(country: &str, id: &str, market: &str) -> String {
    if country == market {
        id.to_owned()
    } else {
        format!("{country}/{id}")
    }
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_playlist_id(s: &str) -> bool {
    s.strip_prefix("pl.").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn parse_link(url: &Url, market: &str) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(
        host,
        "music.apple.com" | "itunes.apple.com" | "geo.music.apple.com"
    ) {
        return None;
    }
    let mut segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let mut country = market.to_owned();
    if segments.first().is_some_and(|s| s.len() == 2) {
        country = segments.remove(0).to_ascii_lowercase();
    }
    let kind = *segments.first()?;
    let last = *segments.last()?;
    let id = last
        .strip_prefix("id")
        .filter(|s| is_numeric(s))
        .unwrap_or(last);
    let link = |kind, id: &str| Some(Link::new(kind, join_id(&country, id, market)));
    match kind {
        "album" => {
            let song = url.query_pairs().find(|(k, _)| k == "i").map(|(_, v)| v);
            match song {
                Some(song) if is_numeric(&song) => link(EntityKind::Track, &song),
                _ if is_numeric(id) => link(EntityKind::Album, id),
                _ => None,
            }
        }
        "song" if is_numeric(id) => link(EntityKind::Track, id),
        "artist" if is_numeric(id) => link(EntityKind::Artist, id),
        "playlist" if is_playlist_id(id) => link(EntityKind::Playlist, id),
        _ => None,
    }
}

#[async_trait]
impl Provider for AppleMusic {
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
            search_playlists: false,
            collections: true,
            audio: false,
            video: false,
            related: false,
            requires_auth: false,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url, &self.market())
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let entity = match request.kind {
            EntityKind::Track | EntityKind::Video => "song",
            EntityKind::Album => "album",
            EntityKind::Artist => "musicArtist",
            EntityKind::Playlist => {
                return Err(Error::Unsupported(format!("{ID} playlist search")));
            }
        };
        let limit = request.limit.clamp(1, 50).to_string();
        let primary = self.market();
        let (limit, primary) = (limit.as_str(), primary.as_str());
        first_market(&self.config.market_codes(), |market| async move {
            let country = market.to_ascii_lowercase();
            let items = self
                .results(
                    "/search",
                    &[
                        ("term", &request.query),
                        ("media", "music"),
                        ("entity", entity),
                        ("limit", limit),
                        ("country", &country),
                    ],
                )
                .await?;
            Ok(match request.kind {
                EntityKind::Track | EntityKind::Video => items
                    .iter()
                    .filter_map(track_from)
                    .map(|mut track| {
                        // Later lookups must go to the catalogue that had it.
                        track.id = join_id(&country, &track.id, primary);
                        SearchHit::track(track)
                    })
                    .collect(),
                kind => items
                    .iter()
                    .filter_map(|v| summary_from(v, kind))
                    .map(SearchHit::Collection)
                    .collect(),
            })
        })
        .await
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let (country, number) = split_id(id, &self.market());
        if !is_numeric(number) {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        }
        let items = self.lookup(number, &country, false, 1).await?;
        let mut track = items
            .iter()
            .find_map(track_from)
            .ok_or_else(|| Error::NotFound(format!("{ID}: track not in {country} catalogue")))?;
        track.id = id.to_owned();
        Ok(track)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        if link.kind == EntityKind::Playlist {
            return self.playlist(link, limit).await;
        }
        if !matches!(link.kind, EntityKind::Album | EntityKind::Artist) {
            return Err(Error::Unsupported(format!("{ID} collection kind")));
        }
        let market = self.market();
        let (country, number) = split_id(&link.id, &market);
        if !is_numeric(number) {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        }
        // The lookup limit applies to songs only; albums are bounded by size.
        let request_limit = if link.kind == EntityKind::Album {
            200
        } else {
            limit
        };
        let items = self.lookup(number, &country, true, request_limit).await?;
        let head = items
            .first()
            .ok_or_else(|| Error::NotFound(format!("{ID}: not in {country} catalogue")))?;
        let mut tracks: Vec<TrackInfo> = items
            .iter()
            .filter(|v| v["wrapperType"] == "track")
            .filter_map(track_from)
            .collect();
        let total = if link.kind == EntityKind::Album {
            head["trackCount"].as_u64().map(|c| c as usize)
        } else {
            None
        };
        let found = tracks.len();
        tracks.truncate(limit);
        for track in &mut tracks {
            track.id = join_id(&country, &track.id, &market);
        }
        let (title, url) = if link.kind == EntityKind::Album {
            (&head["collectionName"], &head["collectionViewUrl"])
        } else {
            (&head["artistName"], &head["artistLinkUrl"])
        };
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: link.id.clone(),
            url: url
                .as_str()
                .and_then(|u| u.split('?').next())
                .ok_or_else(|| Error::parse(ID, "missing url"))?
                .to_owned(),
            title: title
                .as_str()
                .ok_or_else(|| Error::parse(ID, "missing title"))?
                .to_owned(),
            author: head["artistName"].as_str().map(str::to_owned),
            artwork: head["artworkUrl100"].as_str().map(artwork),
            truncated: found > tracks.len() || total.is_some_and(|t| t > tracks.len()),
            total,
            tracks,
        })
    }

    async fn health(&self) -> Result<()> {
        let market = self.market();
        let items = self.lookup("697195462", &market, false, 1).await?;
        if items.is_empty() && market == "us" {
            return Err(Error::unavailable(ID, "lookup returned nothing"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap(), "us")
    }

    #[test]
    fn parses_links() {
        assert_eq!(
            link("https://music.apple.com/us/album/one-more-time/697194953?i=697195462"),
            Some(Link::new(EntityKind::Track, "697195462"))
        );
        assert_eq!(
            link("https://music.apple.com/jp/album/x/697194953"),
            Some(Link::new(EntityKind::Album, "jp/697194953"))
        );
        assert_eq!(
            link("https://music.apple.com/us/song/housewife/6822497774"),
            Some(Link::new(EntityKind::Track, "6822497774"))
        );
        assert_eq!(
            link("https://itunes.apple.com/us/artist/daft-punk/id5468295"),
            Some(Link::new(EntityKind::Artist, "5468295"))
        );
        assert_eq!(
            link(
                "https://music.apple.com/us/playlist/todays-hits/pl.f4d106fed2bd41149aaacabb233eb5eb"
            ),
            Some(Link::new(
                EntityKind::Playlist,
                "pl.f4d106fed2bd41149aaacabb233eb5eb"
            ))
        );
        assert_eq!(link("https://music.apple.com/us/browse"), None);
    }

    #[test]
    fn parses_track_and_playlist_page() {
        let track = track_from(&json!({
            "wrapperType": "track", "kind": "song", "trackId": 7, "trackName": "T",
            "artistName": "A", "collectionName": "C", "trackTimeMillis": 1500,
            "trackExplicitness": "explicit", "artworkUrl100": "https://i/100x100bb.jpg",
            "trackViewUrl": "https://music.apple.com/us/album/c/1?i=7&uo=4",
            "previewUrl": "https://preview"
        }))
        .unwrap();
        assert_eq!(track.url, "https://music.apple.com/us/album/c/1?i=7");
        assert_eq!(track.artwork.as_deref(), Some("https://i/600x600bb.jpg"));
        assert_eq!(track.explicit, Some(true));
        assert!(track.isrc.is_none());

        let html = r#"<script id=schema:music-playlist type="application/ld+json">
{"name":"Mix","numTracks":3,"author":{"name":"Apple"}}</script>
<script type="application/json" id="serialized-server-data">
{"data":[{"data":{"sections":[{"itemKind":"trackLockup","items":[{"title":"One",
"duration":1000,"subtitleLinks":[{"title":"A"}],"tertiaryLinks":[{"title":"Al"}],
"contentDescriptor":{"identifiers":{"storeAdamID":"9"},"url":"https://music.apple.com/us/album/a/1?i=9"}}]}]}}]}</script>"#;
        let page = parse_playlist_page(html).unwrap();
        assert_eq!((page.title.as_str(), page.total), ("Mix", 3));
        assert_eq!(page.entries[0].id, "9");
        assert_eq!(page.entries[0].artists, ["A"]);
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    fn provider() -> AppleMusic {
        AppleMusic::new(&ProviderContext {
            http: Http::new(Duration::from_secs(20), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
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
        let track = p.track("697195462").await.unwrap();
        assert!(track.duration.is_some() && track.album.is_some());
        let album = p
            .collection(&Link::new(EntityKind::Album, "697194953"), 4)
            .await
            .unwrap();
        assert_eq!(album.tracks.len(), 4);
        let playlist = p
            .collection(
                &Link::new(EntityKind::Playlist, "pl.f4d106fed2bd41149aaacabb233eb5eb"),
                5,
            )
            .await
            .unwrap();
        assert_eq!(playlist.tracks.len(), 5);
        p.health().await.unwrap();
    }
}
