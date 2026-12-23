//! Bandcamp: public pages carry the metadata and the stream the artist offers
//! for free listening (MP3 at 128 kbit/s). Nothing behind a purchase is used.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use url::Url;

use crate::cache::Bounded;
use crate::config::CacheSettings;
use crate::error::{Error, Result};
use crate::html::unescape;
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Bandcamp;
const SEARCH: &str = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic";
/// Pages of a discography read at once, and at most.
const PAGES_AT_ONCE: usize = 3;
const MAX_RELEASES: usize = 25;
/// Subdomains that belong to Bandcamp, not to an artist.
const RESERVED: &[&str] = &["www", "daily", "blog", "get", "help", "status", "m"];

pub struct Bandcamp {
    http: Http,
    /// The streams of tracks that were described and not yet played: both are
    /// on the same page.
    described: Bounded<String, MediaSource>,
}

/// The `data-tralbum` attribute of a track or album page.
#[derive(Deserialize)]
struct Page {
    url: String,
    artist: Option<String>,
    art_id: Option<u64>,
    #[serde(default)]
    trackinfo: Vec<Item>,
    current: Option<Current>,
}

#[derive(Deserialize)]
struct Current {
    title: Option<String>,
    isrc: Option<String>,
}

#[derive(Deserialize)]
struct Item {
    title: Option<String>,
    artist: Option<String>,
    /// Missing for tracks that are not out yet.
    title_link: Option<String>,
    duration: Option<f64>,
    file: Option<File>,
    streaming: Option<u8>,
    is_capped: Option<bool>,
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "mp3-128")]
    mp3: Option<String>,
}

/// The `data-embed` attribute, which names the album of a track.
#[derive(Deserialize)]
struct Embed {
    album_embed_data: Option<AlbumEmbed>,
}

#[derive(Deserialize)]
struct AlbumEmbed {
    album_title: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    page_url: String,
}

#[derive(Deserialize)]
struct Found {
    auto: Hits,
}

#[derive(Deserialize)]
struct Hits {
    results: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    band_name: Option<String>,
    album_name: Option<String>,
    art_id: Option<u64>,
    item_url_root: Option<String>,
    item_url_path: Option<String>,
}

impl Bandcamp {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Bounded::new(CacheSettings::new(120, 32), |id, source| {
                id.len() + source.url.len()
            }),
        }
    }

    async fn html(&self, url: &str) -> Result<String> {
        self.http.text(ID, self.http.get(url)).await
    }

    async fn page(&self, id: &str) -> Result<(Page, String)> {
        let html = self.html(&page_url(id)?).await?;
        let page = attribute(&html, "data-tralbum")?
            .ok_or_else(|| Error::NotFound(format!("{ID}: not a release")))?;
        Ok((page, html))
    }

    fn describe(&self, id: &str, page: Page, html: &str) -> Result<TrackInfo> {
        let item = page
            .trackinfo
            .first()
            .filter(|_| id.contains("/track/"))
            .ok_or_else(|| Error::NotFound(format!("{ID}: not a track")))?;
        let mut track =
            track_from(item, &page).ok_or_else(|| Error::NotFound(format!("{ID}: not a track")))?;
        if let Ok(source) = stream(item) {
            self.described.insert(track.id.clone(), source);
        }
        track.isrc = text(page.current.and_then(|c| c.isrc));
        track.album = attribute::<Embed>(html, "data-embed")?
            .and_then(|embed| embed.album_embed_data)
            .and_then(|album| text(album.album_title));
        Ok(track)
    }

    async fn discography(&self, id: &str, limit: usize) -> Result<Collection> {
        let url = page_url(id)?;
        let html = self.html(&format!("{url}/music")).await?;
        // With a single release its page takes the place of the list.
        if let Ok(Some(page)) = attribute::<Page>(&html, "data-tralbum")
            && !page.trackinfo.is_empty()
        {
            let mut only = album(page, id, limit)?;
            only.kind = EntityKind::Artist;
            only.url = url;
            only.title = only.author.clone().unwrap_or(only.title);
            return Ok(only);
        }
        let releases = releases(&html, id)?;
        let found = releases.len();
        let mut pages = futures_util::stream::iter(releases.into_iter().take(MAX_RELEASES))
            .map(|id| async move {
                let (page, _) = self.page(&id).await?;
                album(page, &id, limit)
            })
            .buffered(PAGES_AT_ONCE);
        let mut tracks = Vec::new();
        let (mut read, mut failure) = (0, None);
        while tracks.len() < limit
            && let Some(release) = pages.next().await
        {
            match release {
                Ok(release) => {
                    read += 1;
                    tracks.extend(release.tracks);
                }
                // The others are as good without this one.
                Err(error) => failure = Some(error),
            }
        }
        if let Some(error) = failure.filter(|_| read == 0) {
            return Err(error);
        }
        let cut = tracks.len() > limit;
        tracks.truncate(limit);
        let title = meta(&html, "og:title").ok_or_else(|| Error::parse(ID, "missing name"))?;
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Artist,
            id: id.to_owned(),
            url,
            author: Some(title.clone()),
            title,
            artwork: meta(&html, "og:image"),
            tracks,
            total: None,
            truncated: cut || read < found,
        })
    }
}

/// An id is the address without its scheme: `artist/track/name`, where the
/// artist is a subdomain of bandcamp.com or, with a dot, a domain of its own.
fn page_url(id: &str) -> Result<String> {
    let (host, path) = id.split_once('/').unwrap_or((id, ""));
    let plain = |s: &str, extra: &[u8]| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || extra.contains(&b))
    };
    let path_is_valid = match path.split_once('/') {
        Some(("track" | "album", slug)) => plain(slug, b"_%."),
        Some(_) => false,
        None => path.is_empty(),
    };
    if !plain(host, b".") || !path_is_valid {
        return Err(Error::NotFound(format!("{ID}: invalid id")));
    }
    let domain = if host.contains('.') {
        ""
    } else {
        ".bandcamp.com"
    };
    let slash = if path.is_empty() { "" } else { "/" };
    Ok(format!("https://{host}{domain}{slash}{path}"))
}

/// The id of a page on any host that search or a page of Bandcamp named.
fn id_of(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let host = host.strip_suffix(".bandcamp.com").unwrap_or(host);
    let path = url.path().trim_matches('/');
    let id = if path.is_empty() {
        host.to_owned()
    } else {
        format!("{host}/{path}")
    };
    page_url(&id).ok().map(|_| id)
}

fn parse_link(url: &Url) -> Option<Link> {
    let artist = url.host_str()?.strip_suffix(".bandcamp.com")?;
    if artist.contains('.') || RESERVED.contains(&artist) {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let (kind, id) = match segments.as_slice() {
        [] | ["music"] => (EntityKind::Artist, artist.to_owned()),
        ["track", slug] => (EntityKind::Track, format!("{artist}/track/{slug}")),
        ["album", slug] => (EntityKind::Album, format!("{artist}/album/{slug}")),
        _ => return None,
    };
    page_url(&id).ok()?;
    Some(Link::new(kind, id))
}

/// The JSON in the first attribute `name` of a page.
fn attribute<T: DeserializeOwned>(html: &str, name: &str) -> Result<Option<T>> {
    let Some((_, rest)) = html.split_once(&format!("{name}=\"")) else {
        return Ok(None);
    };
    let Some((value, _)) = rest.split_once('"') else {
        return Err(Error::parse(ID, format!("{name} does not end")));
    };
    serde_json::from_str(&unescape(value))
        .map(Some)
        .map_err(|e| Error::parse(ID, format!("{name}: {e}")))
}

fn meta(html: &str, property: &str) -> Option<String> {
    let (_, rest) = html.split_once(&format!("property=\"{property}\" content=\""))?;
    let (value, _) = rest.split_once('"')?;
    text(Some(unescape(value)))
}

fn text(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn artwork(art_id: Option<u64>) -> Option<String> {
    art_id.map(|id| format!("https://f4.bcbits.com/img/a{id:010}_10.jpg"))
}

/// The releases of a `/music` page: the first ones are in its markup, the rest
/// in an attribute.
fn releases(html: &str, artist: &str) -> Result<Vec<String>> {
    let base = Url::parse(&page_url(artist)?).map_err(|_| Error::parse(ID, "invalid address"))?;
    let mut paths: Vec<String> = html
        .split("<li data-item-id=\"")
        .skip(1)
        .filter_map(|item| item.split_once("href=\"")?.1.split_once('"'))
        .map(|(path, _)| unescape(path))
        .collect();
    if let Some(rest) = attribute::<Vec<Release>>(html, "data-client-items")? {
        paths.extend(rest.into_iter().map(|release| release.page_url));
    }
    let mut ids = Vec::new();
    for path in paths {
        if let Some(id) = base.join(&path).ok().and_then(|url| id_of(&url))
            && id.contains('/')
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Err(Error::NotFound(format!("{ID}: no releases")));
    }
    Ok(ids)
}

fn track_from(item: &Item, page: &Page) -> Option<TrackInfo> {
    let url = Url::parse(&page.url)
        .ok()?
        .join(item.title_link.as_deref()?)
        .ok()?;
    let mut track = TrackInfo::new(ID, id_of(&url)?, url, text(item.title.clone())?);
    track.artists = text(item.artist.clone())
        .or_else(|| text(page.artist.clone()))
        .into_iter()
        .collect();
    track.duration = item
        .duration
        .and_then(|s| Duration::try_from_secs_f64(s).ok())
        .filter(|d| !d.is_zero());
    track.artwork = artwork(page.art_id);
    Some(track)
}

fn album(page: Page, id: &str, limit: usize) -> Result<Collection> {
    let title = text(page.current.as_ref().and_then(|c| c.title.clone()))
        .ok_or_else(|| Error::parse(ID, "missing title"))?;
    let total = page.trackinfo.len();
    let tracks: Vec<TrackInfo> = page
        .trackinfo
        .iter()
        .filter_map(|item| track_from(item, &page))
        .take(limit)
        .map(|mut track| {
            track.album = Some(title.clone());
            track
        })
        .collect();
    Ok(Collection {
        provider: ID,
        kind: EntityKind::Album,
        id: id.to_owned(),
        url: page.url.clone(),
        title,
        author: text(page.artist.clone()),
        artwork: artwork(page.art_id),
        truncated: total > tracks.len(),
        total: Some(total),
        tracks,
    })
}

fn stream(item: &Item) -> Result<MediaSource> {
    if item.is_capped == Some(true) {
        return Err(Error::denied(ID, "free plays of this track are used up"));
    }
    let url = item
        .file
        .as_ref()
        .and_then(|file| file.mp3.as_deref())
        .filter(|_| item.streaming != Some(0))
        .ok_or_else(|| Error::denied(ID, "the artist does not stream this track"))?;
    let mut source = MediaSource::progressive(ID, url);
    source.container = Container::Mp3;
    source.codec = Codec::Mp3;
    source.bitrate_bps = Some(128_000);
    source.expires_at = expiry(url);
    Ok(source)
}

fn expiry(url: &str) -> Option<SystemTime> {
    let url = Url::parse(url).ok()?;
    let (_, at) = url.query_pairs().find(|(key, _)| key == "ts")?;
    UNIX_EPOCH.checked_add(Duration::from_secs(at.parse().ok()?))
}

fn hit(hit: Hit) -> Option<SearchHit> {
    let path = hit.item_url_path.or(hit.item_url_root)?;
    let url = Url::parse(&path).ok()?;
    let id = id_of(&url)?;
    let title = text(hit.name)?;
    let author = text(hit.band_name);
    let kind = match hit.kind.as_str() {
        "t" => {
            let mut track = TrackInfo::new(ID, id, url, title);
            track.artists = author.into_iter().collect();
            track.album = text(hit.album_name);
            track.artwork = artwork(hit.art_id);
            return Some(SearchHit::track(track));
        }
        "a" => EntityKind::Album,
        "b" => EntityKind::Artist,
        _ => return None,
    };
    Some(SearchHit::Collection(CollectionSummary {
        provider: ID,
        kind,
        id,
        url: path,
        title,
        author,
        track_count: None,
    }))
}

#[async_trait]
impl Provider for Bandcamp {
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
            collections: true,
            audio: true,
            ..Capabilities::default()
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let filter = match request.kind {
            EntityKind::Track => "t",
            EntityKind::Album => "a",
            EntityKind::Artist => "b",
            EntityKind::Playlist | EntityKind::Video => {
                return Err(Error::Unsupported(format!("{ID} playlists")));
            }
        };
        let body = json!({
            "search_text": request.query,
            "search_filter": filter,
            "full_page": false,
            "fan_id": null,
        });
        let found: Found = self
            .http
            .json(ID, self.http.post(SEARCH).json(&body))
            .await?;
        let hits = found.auto.results.into_iter().filter_map(hit);
        Ok(hits.take(request.limit).collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let (page, html) = self.page(id).await?;
        self.describe(id, page, &html)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        if link.kind == EntityKind::Artist {
            return self.discography(&link.id, limit).await;
        }
        let (page, _) = self.page(&link.id).await?;
        album(page, &link.id, limit)
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        // Used once: a second resolution means the first address failed.
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        let (page, _) = self.page(&track.id).await?;
        let item = page
            .trackinfo
            .first()
            .ok_or_else(|| Error::NotFound(format!("{ID}: not a track")))?;
        stream(item)
    }

    async fn health(&self) -> Result<()> {
        self.search(&SearchRequest::tracks("music", 1))
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ResonareConfig;
    use std::sync::Arc;

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    fn html(json: &str) -> String {
        let escaped = json.replace('&', "&amp;").replace('"', "&quot;");
        format!("<script data-tralbum=\"{escaped}\" data-x=\"\"></script>")
    }

    #[test]
    fn parses_links() {
        for (url, kind, id) in [
            (
                "https://c418.bandcamp.com/track/key?from=x",
                EntityKind::Track,
                "c418/track/key",
            ),
            (
                "http://c418.bandcamp.com/album/one/",
                EntityKind::Album,
                "c418/album/one",
            ),
            ("https://c418.bandcamp.com", EntityKind::Artist, "c418"),
            (
                "https://c418.bandcamp.com/music",
                EntityKind::Artist,
                "c418",
            ),
        ] {
            assert_eq!(link(url), Some(Link::new(kind, id)), "{url}");
        }
        for other in [
            "https://bandcamp.com/somefan",
            "https://daily.bandcamp.com/features/x",
            "https://c418.bandcamp.com/merch",
            "https://bandcamp.com.example.org/track/key",
            "https://example.org/track/key",
        ] {
            assert_eq!(link(other), None, "{other}");
        }
    }

    #[test]
    fn an_id_names_one_page_and_nothing_else() {
        assert_eq!(
            page_url("c418/track/key").unwrap(),
            "https://c418.bandcamp.com/track/key"
        );
        assert_eq!(
            page_url("music.band.org/album/x").unwrap(),
            "https://music.band.org/album/x"
        );
        for bad in [
            "",
            "a/b",
            "a/track/",
            "a/track/b/c",
            "a/track/b?c",
            "u@h/track/x",
            "h:1",
        ] {
            assert!(page_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_album_lists_what_is_out() {
        let html = html(
            r#"{"url":"https://a.bandcamp.com/album/b","artist":"Band & Co","art_id":42,
            "current":{"title":"B"},"trackinfo":[
            {"title":"One","title_link":"/track/one","duration":65.5},
            {"title":"Guest","artist":"Other","title_link":"/track/two","duration":0.0},
            {"title":"Not out","title_link":null}]}"#,
        );
        let page: Page = attribute(&html, "data-tralbum").unwrap().unwrap();
        let album = album(page, "a/album/b", 10).unwrap();
        assert_eq!((album.total, album.truncated), (Some(3), true));
        assert_eq!(album.author.as_deref(), Some("Band & Co"));
        let [one, two] = &album.tracks[..] else {
            panic!("{:?}", album.tracks);
        };
        assert_eq!(one.id, "a/track/one");
        assert_eq!(one.url, "https://a.bandcamp.com/track/one");
        assert_eq!(one.duration, Some(Duration::from_millis(65_500)));
        assert_eq!(one.album.as_deref(), Some("B"));
        assert_eq!(
            one.artwork.as_deref(),
            Some("https://f4.bcbits.com/img/a0000000042_10.jpg")
        );
        assert_eq!((two.artists[0].as_str(), two.duration), ("Other", None));
    }

    #[tokio::test]
    async fn a_track_is_described_and_played_from_one_page() {
        // Nothing may be asked for: every request fails.
        let provider = Bandcamp::new(&ProviderContext {
            http: Http::new(Duration::from_nanos(1), 1, 1 << 16, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let html = html(
            r#"{"url":"https://a.bandcamp.com/track/one","artist":"Band","trackinfo":[
            {"title":"One","title_link":"/track/one","file":{"mp3-128":"https://t4.bcbits.com/s"}}]}"#,
        );
        let page: Page = attribute(&html, "data-tralbum").unwrap().unwrap();
        let track = provider.describe("a/track/one", page, &html).unwrap();
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(source.url, "https://t4.bcbits.com/s");
        // Asked again, its address did not work: the page is read anew.
        assert!(provider.resolve_audio(&track).await.is_err());
    }

    #[test]
    fn a_discography_joins_both_lists_once() {
        let html = r#"<li data-item-id="album-1"><a href="/album/one"></a></li>
            <li data-item-id="track-2"><a href="/track/two"></a></li>
            <ol data-client-items="[{&quot;page_url&quot;:&quot;/album/one&quot;},
            {&quot;page_url&quot;:&quot;https://b.bandcamp.com/album/three?x=1&quot;},
            {&quot;page_url&quot;:&quot;/merch/shirt&quot;}]">"#;
        assert_eq!(
            releases(html, "a").unwrap(),
            ["a/album/one", "a/track/two", "b/album/three"]
        );
        assert!(releases("<html>", "a").is_err());
    }

    #[test]
    fn only_what_the_artist_streams_is_played() {
        let item = |json: &str| serde_json::from_str::<Item>(json).unwrap();
        let file = r#""file":{"mp3-128":"https://t4.bcbits.com/s?p=0&ts=1700000000&t=x"}"#;
        let source = stream(&item(&format!("{{{file},\"streaming\":1}}"))).unwrap();
        assert_eq!(
            source.expires_at,
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        for refused in [
            r#"{"file":null}"#.to_owned(),
            format!("{{{file},\"streaming\":0}}"),
            format!("{{{file},\"is_capped\":true}}"),
        ] {
            assert!(matches!(
                stream(&item(&refused)),
                Err(Error::AccessDenied { .. })
            ));
        }
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use std::sync::Arc;

    use super::*;
    use crate::config::ResonareConfig;

    #[tokio::test]
    async fn live_search_release_discography_and_audio() {
        let p = Bandcamp::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let mut request = SearchRequest::tracks("c418", 10);
        let hits = p.search(&request).await.unwrap();
        assert!(hits.into_iter().any(|h| h.into_track().is_some()));
        for kind in [EntityKind::Album, EntityKind::Artist] {
            request.kind = kind;
            assert!(!p.search(&request).await.unwrap().is_empty(), "{kind:?}");
        }
        let track = p.track("c418/track/key").await.unwrap();
        assert_eq!(track.album.as_deref(), Some("Minecraft - Volume Alpha"));
        assert!(track.duration.is_some() && track.artwork.is_some());
        let source = p.resolve_audio(&track).await.unwrap();
        assert!(source.expires_at.is_some());
        let request = p.http.get(&source.url).header("Range", "bytes=0-4095");
        let response = p.http.send(ID, request).await.unwrap();
        assert_eq!(response.status().as_u16(), 206);
        let album = Link::new(EntityKind::Album, "c418/album/minecraft-volume-alpha");
        let album = p.collection(&album, 100).await.unwrap();
        assert_eq!(album.tracks.len(), 24);
        let artist = Link::new(EntityKind::Artist, "c418");
        let artist = p.collection(&artist, 40).await.unwrap();
        assert!(artist.tracks.len() == 40 && artist.truncated);
        let missing = p.track("c418/track/no-such-track-here").await;
        assert!(matches!(missing, Err(Error::NotFound(_))));
        p.health().await.unwrap();
    }
}
