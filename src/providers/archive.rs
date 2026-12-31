//! Internet Archive. A track id is `identifier` (first audio file of the item)
//! or `identifier/file name`; an item link is an album of its audio files.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::join_all;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::Value;
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::matching::language;
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::InternetArchive;
const HOST: &str = "https://archive.org";
/// Items fetched to turn search hits into real tracks.
const SEARCH_EXPAND: usize = 5;
const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

pub struct InternetArchive {
    http: Http,
    described: Described<MediaSource>,
}

impl InternetArchive {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
        }
    }

    async fn item(&self, identifier: &str) -> Result<Item> {
        if !is_identifier(identifier) {
            return Err(Error::NotFound(format!("{ID}: invalid identifier")));
        }
        let request = self.http.get(format!("{HOST}/metadata/{identifier}"));
        let value: Value = self.http.json(ID, request).await?;
        Item::parse(identifier, &value)
    }

    fn describe(&self, id: &str, item: &Item) -> Result<TrackInfo> {
        let (_, file) = split_id(id);
        let mut track = item.track(item.find(file)?);
        track.id = id.to_owned();
        self.described.keep(id, item.source(file));
        Ok(track)
    }

    async fn documents(&self, query: &str, rows: usize) -> Result<Vec<Value>> {
        let terms = sanitize(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let query = format!("({terms}) AND mediatype:audio AND -access-restricted-item:true");
        let rows = rows.to_string();
        let request = self.http.get(format!("{HOST}/advancedsearch.php")).query(&[
            ("q", query.as_str()),
            ("fl[]", "identifier"),
            ("fl[]", "title"),
            ("fl[]", "creator"),
            ("fl[]", "downloads"),
            ("sort[]", "downloads desc"),
            ("rows", &rows),
            ("output", "json"),
        ]);
        let mut value: Value = self.http.json(ID, request).await?;
        match value["response"]["docs"].take() {
            Value::Array(docs) => Ok(docs),
            _ => Err(Error::parse(ID, "missing search documents")),
        }
    }
}

#[derive(Debug, Clone)]
struct AudioFile {
    name: String,
    length: Option<Duration>,
    size: Option<u64>,
    private: bool,
}

/// One recording with its encodings.
#[derive(Debug, Clone)]
struct Recording {
    /// Name of the original upload, the stable part of the track id.
    key: String,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    files: Vec<AudioFile>,
}

impl Recording {
    /// Compact encodings first.
    fn best(&self) -> Option<&AudioFile> {
        self.files
            .iter()
            .filter(|f| !f.private)
            .min_by_key(|f| preference(&f.name))
    }
}

#[derive(Debug)]
struct Item {
    identifier: String,
    title: String,
    creator: Option<String>,
    language: Option<String>,
    downloads: Option<u64>,
    restricted: bool,
    recordings: Vec<Recording>,
}

/// Metadata fields are a string or a list of strings.
fn text(v: &Value) -> Option<String> {
    let v = v.as_array().and_then(|a| a.first()).unwrap_or(v);
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn preference(name: &str) -> u8 {
    match extension(name).as_str() {
        "mp3" => 0,
        "ogg" | "oga" | "opus" => 1,
        "m4a" | "aac" => 2,
        "flac" => 3,
        _ => 4,
    }
}

fn is_audio(name: &str) -> bool {
    matches!(
        extension(name).as_str(),
        "mp3" | "ogg" | "oga" | "opus" | "m4a" | "aac" | "flac" | "wav"
    )
}

/// `104.65`, `03:32` or `1:02:03`.
fn parse_length(s: &str) -> Option<Duration> {
    let mut seconds = 0f64;
    for part in s.split(':') {
        seconds = seconds * 60.0 + part.trim().parse::<f64>().ok()?;
    }
    (seconds > 0.0)
        .then(|| Duration::try_from_secs_f64(seconds).ok())
        .flatten()
}

impl Item {
    fn parse(identifier: &str, value: &Value) -> Result<Self> {
        if value["is_dark"] == true {
            return Err(Error::NotFound(format!("{ID}: item is dark")));
        }
        let metadata = &value["metadata"];
        let Some(files) = value["files"].as_array().filter(|_| metadata.is_object()) else {
            return Err(Error::NotFound(format!("{ID}: no such item")));
        };
        let mut recordings: Vec<Recording> = Vec::new();
        for file in files {
            let Some(name) = file["name"].as_str().filter(|n| is_audio(n)) else {
                continue;
            };
            let key = file["original"]
                .as_str()
                .filter(|o| is_audio(o))
                .unwrap_or(name);
            let audio = AudioFile {
                name: name.to_owned(),
                length: file["length"].as_str().and_then(parse_length),
                size: file["size"].as_str().and_then(|s| s.parse().ok()),
                private: file["private"] == "true",
            };
            let index = match recordings.iter().position(|r| r.key == key) {
                Some(index) => index,
                None => {
                    recordings.push(Recording {
                        key: key.to_owned(),
                        title: None,
                        artist: None,
                        album: None,
                        files: Vec::new(),
                    });
                    recordings.len() - 1
                }
            };
            let recording = &mut recordings[index];
            recording.title = recording.title.take().or_else(|| text(&file["title"]));
            recording.artist = recording
                .artist
                .take()
                .or_else(|| text(&file["artist"]))
                .or_else(|| text(&file["creator"]));
            recording.album = recording.album.take().or_else(|| text(&file["album"]));
            recording.files.push(audio);
        }
        Ok(Self {
            identifier: identifier.to_owned(),
            title: text(&metadata["title"]).unwrap_or_else(|| identifier.to_owned()),
            creator: text(&metadata["creator"]),
            language: text(&metadata["language"])
                .and_then(|l| language::code(&l.to_ascii_lowercase()))
                .map(str::to_owned),
            downloads: value["item"]["downloads"].as_u64(),
            restricted: metadata["access-restricted-item"] == "true",
            recordings,
        })
    }

    fn url(&self) -> String {
        format!("{HOST}/details/{}", self.identifier)
    }

    fn artwork(&self) -> String {
        format!("{HOST}/services/img/{}", self.identifier)
    }

    fn track(&self, recording: &Recording) -> TrackInfo {
        let stem = recording
            .key
            .rsplit('/')
            .next()
            .and_then(|n| n.rsplit_once('.'))
            .map_or(recording.key.as_str(), |(stem, _)| stem);
        let single = self.recordings.len() == 1;
        let title = recording.title.clone().unwrap_or_else(|| {
            if single {
                self.title.clone()
            } else {
                stem.to_owned()
            }
        });
        let url = if single {
            self.url()
        } else {
            format!(
                "{}/{}",
                self.url(),
                utf8_percent_encode(&recording.key, PATH)
            )
        };
        let id = format!("{}/{}", self.identifier, recording.key);
        let mut track = TrackInfo::new(ID, id, url, title);
        track.artists = recording
            .artist
            .clone()
            .or_else(|| self.creator.clone())
            .into_iter()
            .collect();
        track.album = recording
            .album
            .clone()
            .or_else(|| (!single).then(|| self.title.clone()));
        track.duration = recording.files.iter().find_map(|f| f.length);
        track.artwork = Some(self.artwork());
        track.language.clone_from(&self.language);
        track.popularity = self.downloads;
        track
    }

    /// The recording named by a file name, or the first one.
    fn find(&self, file: Option<&str>) -> Result<&Recording> {
        let found = match file {
            Some(file) => self
                .recordings
                .iter()
                .find(|r| r.key == file || r.files.iter().any(|f| f.name == file)),
            None => self.recordings.first(),
        };
        found.ok_or_else(|| Error::NotFound(format!("{ID}: no such audio file in item")))
    }

    /// The best file of a recording.
    fn source(&self, file: Option<&str>) -> Result<MediaSource> {
        if self.restricted {
            return Err(Error::denied(ID, "item access is restricted"));
        }
        let audio = self
            .find(file)?
            .best()
            .ok_or_else(|| Error::denied(ID, "audio files are private"))?;
        let url = format!(
            "{HOST}/download/{}/{}",
            self.identifier,
            utf8_percent_encode(&audio.name, PATH)
        );
        let mut source = MediaSource::progressive(ID, url);
        (source.container, source.codec) = match extension(&audio.name).as_str() {
            "mp3" => (Container::Mp3, Codec::Mp3),
            "ogg" | "oga" => (Container::Ogg, Codec::Vorbis),
            "opus" => (Container::Ogg, Codec::Opus),
            "m4a" => (Container::Mp4, Codec::Aac),
            "aac" => (Container::Aac, Codec::Aac),
            "flac" => (Container::Flac, Codec::Flac),
            "wav" => (Container::Wav, Codec::Pcm),
            _ => (Container::Unknown, Codec::Unknown),
        };
        source.content_length = audio.size;
        Ok(source)
    }

    /// The recording whose title best answers `query`.
    fn closest(&self, query: &str) -> Option<&Recording> {
        let query = query.to_lowercase();
        let score = |r: &Recording| {
            let name = r.title.as_deref().unwrap_or(&r.key).to_lowercase();
            strsim::jaro_winkler(&query, &name)
        };
        let mut best: Option<(&Recording, f64)> = None;
        for recording in &self.recordings {
            let value = score(recording);
            if best.is_none_or(|(_, top)| value > top) {
                best = Some((recording, value));
            }
        }
        best.map(|(r, _)| r)
    }
}

fn is_identifier(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn sanitize(query: &str) -> String {
    query
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty() && !matches!(*w, "AND" | "OR" | "NOT"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once('/') {
        Some((identifier, file)) => (identifier, Some(file)),
        None => (id, None),
    }
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(host, "archive.org" | "www.archive.org") {
        return None;
    }
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let [section, identifier, rest @ ..] = segments.as_slice() else {
        return None;
    };
    if !is_identifier(identifier) || !matches!(*section, "details" | "download" | "embed") {
        return None;
    }
    if rest.is_empty() {
        return Some(Link::new(EntityKind::Album, *identifier));
    }
    let file = percent_decode_str(&rest.join("/"))
        .decode_utf8()
        .ok()?
        .into_owned();
    is_audio(&file).then(|| Link::new(EntityKind::Track, format!("{identifier}/{file}")))
}

#[async_trait]
impl Provider for InternetArchive {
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
            search_artists: false,
            search_playlists: false,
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
        let limit = request.limit.clamp(1, 50);
        match request.kind {
            EntityKind::Album => Ok(self
                .documents(&request.query, limit)
                .await?
                .iter()
                .filter_map(|doc| {
                    let identifier = doc["identifier"].as_str()?;
                    Some(SearchHit::Collection(CollectionSummary {
                        provider: ID,
                        kind: EntityKind::Album,
                        id: identifier.to_owned(),
                        url: format!("{HOST}/details/{identifier}"),
                        title: text(&doc["title"])?,
                        author: text(&doc["creator"]),
                        track_count: None,
                    }))
                })
                .collect()),
            EntityKind::Track | EntityKind::Video => {
                let docs = self
                    .documents(&request.query, limit.min(SEARCH_EXPAND))
                    .await?;
                let items = join_all(docs.iter().filter_map(|doc| {
                    let identifier = doc["identifier"].as_str()?;
                    let downloads = doc["downloads"].as_u64();
                    Some(async move {
                        let mut item = self.item(identifier).await?;
                        item.downloads = downloads;
                        Ok::<_, Error>(item)
                    })
                }))
                .await;
                let mut hits = Vec::new();
                let mut failure = None;
                for item in items {
                    match item {
                        Ok(item) if !item.restricted => {
                            if let Some(recording) = item.closest(&request.query) {
                                hits.push(SearchHit::track(item.track(recording)));
                            }
                        }
                        Ok(_) => {}
                        Err(error) => failure = Some(error),
                    }
                }
                match failure {
                    Some(error) if hits.is_empty() => Err(error),
                    _ => Ok(hits),
                }
            }
            _ => Err(Error::Unsupported(format!(
                "{ID} {:?} search",
                request.kind
            ))),
        }
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        let (identifier, _) = split_id(id);
        self.describe(id, &self.item(identifier).await?)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let item = self.item(&link.id).await?;
        if item.restricted {
            return Err(Error::denied(ID, "item access is restricted"));
        }
        let total = item.recordings.len();
        Ok(Collection {
            provider: ID,
            kind: EntityKind::Album,
            id: item.identifier.clone(),
            url: item.url(),
            title: item.title.clone(),
            author: item.creator.clone(),
            artwork: Some(item.artwork()),
            tracks: item
                .recordings
                .iter()
                .take(limit)
                .map(|r| item.track(r))
                .collect(),
            total: Some(total),
            truncated: total > limit,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        let (identifier, file) = split_id(&track.id);
        let item = self.item(identifier).await?;
        item.source(file)
    }

    async fn health(&self) -> Result<()> {
        let request = self.http.get(format!("{HOST}/advancedsearch.php")).query(&[
            ("q", "mediatype:audio"),
            ("fl[]", "identifier"),
            ("rows", "1"),
            ("output", "json"),
        ]);
        self.http.json::<Value>(ID, request).await.map(|_| ())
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
            link("https://archive.org/details/some_item-1.0"),
            Some(Link::new(EntityKind::Album, "some_item-1.0"))
        );
        assert_eq!(
            link("https://archive.org/download/item/disc%201/a%20b.flac"),
            Some(Link::new(EntityKind::Track, "item/disc 1/a b.flac"))
        );
        assert_eq!(link("https://archive.org/details/item/cover.jpg"), None);
        assert_eq!(link("https://archive.org/search?query=x"), None);
    }

    #[test]
    fn groups_encodings_and_respects_restrictions() {
        let value = json!({
            "metadata": {"title": "Album", "creator": ["Band"], "language": "eng"},
            "files": [
                {"name": "01.flac", "source": "original", "title": "One", "length": "03:32", "size": "10"},
                {"name": "01.mp3", "source": "derivative", "original": "01.flac", "length": "212.4"},
                {"name": "02.flac", "source": "original", "private": "true"},
                {"name": "cover.jpg", "source": "original"}
            ]
        });
        let item = Item::parse("item", &value).unwrap();
        assert_eq!(item.recordings.len(), 2);
        let first = item.find(Some("01.flac")).unwrap();
        assert_eq!(first.best().unwrap().name, "01.mp3");
        let track = item.track(first);
        assert_eq!(track.id, "item/01.flac");
        assert_eq!(track.title, "One");
        assert_eq!(track.artists, ["Band"]);
        assert_eq!(track.album.as_deref(), Some("Album"));
        assert_eq!(track.language.as_deref(), Some("en"));
        assert_eq!(track.duration, Some(Duration::from_secs(212)));
        assert!(item.find(Some("02.flac")).unwrap().best().is_none());
        assert!(matches!(
            Item::parse("x", &json!({})),
            Err(Error::NotFound(_))
        ));
        assert_eq!(sanitize("a\" OR (b:c) AND d"), "a b c d");
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_reply() {
        let provider = InternetArchive::new(&ProviderContext::offline());
        let value = json!({
            "metadata": {"title": "Album"},
            "files": [{"name": "1.mp3", "source": "original"}, {"name": "2.mp3", "source": "original"}]
        });
        let item = Item::parse("item", &value).unwrap();
        let track = provider.describe("item/2.mp3", &item).unwrap();
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(source.url, "https://archive.org/download/item/2.mp3");
        // Asked again, its address did not work: the track is looked up anew.
        assert!(provider.resolve_audio(&track).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn live_metadata_and_audio() {
        let p = InternetArchive::new(&ProviderContext {
            http: Http::new(Duration::from_secs(30), 4, 8 << 20, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        let hits = p
            .search(&SearchRequest::tracks("beethoven symphony", 3))
            .await
            .unwrap();
        assert!(!hits.is_empty());
        let identifier = "beeth-9-finale-pp-259-65-klemperer-1957-studio";
        let track = p.track(identifier).await.unwrap();
        assert!(track.duration.is_some());
        let album = p
            .collection(&Link::new(EntityKind::Album, identifier), 5)
            .await
            .unwrap();
        assert!(!album.tracks.is_empty());
        let source = p.resolve_audio(&track).await.unwrap();
        let request = p.http.get(&source.url).header("Range", "bytes=0-4095");
        let mut response = p.http.send(ID, request).await.unwrap();
        assert!(!response.chunk().await.unwrap().unwrap().is_empty());
        assert!(matches!(
            p.track("resonare-definitely-missing-item-000").await,
            Err(Error::NotFound(_))
        ));
        p.health().await.unwrap();
    }
}
