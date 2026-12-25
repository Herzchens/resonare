//! Public Google Drive audio files, without an API key. A track id is the file
//! id, followed by `/resourcekey` when the link carried one. Folder listing
//! needs the Drive API and is not supported.

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::header::{CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, HeaderName, RANGE};
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::net::{Http, header_text};
use crate::provider::{Capabilities, Link, Provider};
use crate::providers::ProviderContext;
use crate::types::{Codec, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::GoogleDrive;
const DOWNLOAD: &str = "https://drive.usercontent.google.com/download";

pub struct GoogleDrive {
    http: Http,
    described: Described<MediaSource>,
}

#[derive(Debug)]
struct Probe {
    name: String,
    container: Container,
    codec: Codec,
    length: Option<u64>,
}

impl Probe {
    fn source(&self, id: &str) -> Result<MediaSource> {
        let (file, key) = split_id(id)?;
        let mut source = MediaSource::progressive(ID, download_url(file, key)?);
        source.container = self.container;
        source.codec = self.codec;
        source.content_length = self.length;
        Ok(source)
    }
}

fn is_file_id(s: &str) -> bool {
    s.len() >= 10
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_resource_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn split_id(id: &str) -> Result<(&str, Option<&str>)> {
    let (file, key) = match id.split_once('/') {
        Some((file, key)) => (file, Some(key)),
        None => (id, None),
    };
    if is_file_id(file) && key.is_none_or(is_resource_key) {
        Ok((file, key))
    } else {
        Err(Error::NotFound(format!("{ID}: invalid file id")))
    }
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(
        host,
        "drive.google.com" | "docs.google.com" | "drive.usercontent.google.com"
    ) {
        return None;
    }
    let query = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let file = match segments.as_slice() {
        ["file", "d", id, ..] | ["file", "u", _, "d", id, ..] => (*id).to_owned(),
        ["open" | "uc" | "download"] | ["u", _, "uc" | "open"] => query("id")?,
        _ => return None,
    };
    if !is_file_id(&file) {
        return None;
    }
    let id = match query("resourcekey").filter(|k| is_resource_key(k)) {
        Some(key) => format!("{file}/{key}"),
        None => file,
    };
    Some(Link::new(EntityKind::Track, id))
}

fn download_url(file: &str, key: Option<&str>) -> Result<String> {
    let mut url = Url::parse(DOWNLOAD).map_err(|_| Error::parse(ID, "invalid base URL"))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("id", file)
            .append_pair("export", "download")
            .append_pair("confirm", "t");
        if let Some(key) = key {
            query.append_pair("resourcekey", key);
        }
    }
    Ok(url.into())
}

/// `filename*` or `filename` of a Content-Disposition header.
fn disposition_name(value: &str) -> Option<String> {
    let mut plain = None;
    for part in value.split(';').map(str::trim) {
        let Some((key, raw)) = part.split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let encoded = raw.splitn(3, '\'').nth(2)?;
                return percent_decode_str(encoded)
                    .decode_utf8()
                    .ok()
                    .map(|s| s.into_owned());
            }
            "filename" => plain = Some(raw.trim_matches('"').to_owned()),
            _ => {}
        }
    }
    plain.filter(|s| !s.is_empty())
}

fn audio_format(content_type: &str, name: &str) -> Option<(Container, Codec)> {
    let extension = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let by_name = match extension.as_str() {
        "mp3" => Some((Container::Mp3, Codec::Mp3)),
        "ogg" | "oga" => Some((Container::Ogg, Codec::Unknown)),
        "opus" => Some((Container::Ogg, Codec::Opus)),
        "m4a" | "m4b" => Some((Container::Mp4, Codec::Aac)),
        "aac" => Some((Container::Aac, Codec::Aac)),
        "flac" => Some((Container::Flac, Codec::Flac)),
        "wav" => Some((Container::Wav, Codec::Pcm)),
        "weba" => Some((Container::WebM, Codec::Opus)),
        // Of a video, only the sound is played.
        "mp4" | "m4v" | "mov" => Some((Container::Mp4, Codec::Unknown)),
        "webm" | "mka" | "mkv" => Some((Container::WebM, Codec::Unknown)),
        _ => None,
    };
    by_name.or_else(|| match content_type.split(';').next()?.trim() {
        "video/mp4" | "video/quicktime" => Some((Container::Mp4, Codec::Unknown)),
        "video/webm" | "video/x-matroska" => Some((Container::WebM, Codec::Unknown)),
        "application/ogg" => Some((Container::Unknown, Codec::Unknown)),
        mime => mime
            .starts_with("audio/")
            .then_some((Container::Unknown, Codec::Unknown)),
    })
}

/// Why an HTML page was served instead of the file.
fn page_error(final_host: &str, body: &str) -> Error {
    if body.contains("Quota exceeded") || body.contains("download quota") {
        Error::RateLimited {
            provider: ID,
            retry_after: None,
        }
    } else if final_host == "accounts.google.com" {
        Error::denied(ID, "file is private")
    } else {
        Error::denied(ID, "file is not publicly downloadable")
    }
}

impl GoogleDrive {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
        }
    }

    fn describe(&self, id: &str, probe: &Probe) -> Result<TrackInfo> {
        let (file, key) = split_id(id)?;
        let mut url = format!("https://drive.google.com/file/d/{file}/view");
        if let Some(key) = key {
            url.push_str("?resourcekey=");
            url.push_str(key);
        }
        let title = probe
            .name
            .rsplit_once('.')
            .map_or(probe.name.as_str(), |(stem, _)| stem);
        self.described.keep(id, probe.source(id));
        Ok(TrackInfo::new(ID, id, url, title))
    }

    async fn probe(&self, id: &str) -> Result<Probe> {
        let (file, key) = split_id(id)?;
        let request = self
            .http
            .get(download_url(file, key)?)
            .header(RANGE, "bytes=0-4095");
        let mut response = self.http.send(ID, request).await?;
        let header = |name: HeaderName| response.headers().get(name).map(header_text);
        let content_type = header(CONTENT_TYPE).unwrap_or_default();
        let name = header(CONTENT_DISPOSITION).and_then(|v| disposition_name(&v));
        let length = header(CONTENT_RANGE).and_then(|r| r.rsplit_once('/')?.1.parse().ok());
        if content_type.starts_with("text/html") {
            let host = response.url().host_str().unwrap_or("").to_owned();
            let head = response
                .chunk()
                .await
                .map_err(Error::from_http)?
                .unwrap_or_default();
            return Err(page_error(&host, &String::from_utf8_lossy(&head)));
        }
        let name = name.ok_or_else(|| Error::parse(ID, "download without a file name"))?;
        let (container, codec) =
            audio_format(&content_type, &name).ok_or_else(|| Error::NotPlayable {
                provider: ID,
                found: format!("a file of type {content_type:?}"),
            })?;
        Ok(Probe {
            name,
            container,
            codec,
            length,
        })
    }
}

#[async_trait]
impl Provider for GoogleDrive {
    fn trim(&self) {
        self.described.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            audio: true,
            ..Capabilities::default()
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.describe(id, &self.probe(id).await?)
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        if let Some(source) = self.described.take(&track.id) {
            return Ok(source);
        }
        self.probe(&track.id).await?.source(&track.id)
    }

    /// A missing file must be answered with "not found".
    async fn health(&self) -> Result<()> {
        match self.probe("resonareHealthProbe000000000000").await {
            Err(Error::NotFound(_)) | Ok(_) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "0ByeS4oOUV-49Zzh4R1J6R09zazQ";

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    #[test]
    fn parses_links() {
        for url in [
            format!("https://drive.google.com/file/d/{FILE}/view?usp=sharing"),
            format!("https://drive.google.com/open?id={FILE}"),
            format!("https://docs.google.com/uc?export=download&id={FILE}"),
            format!("https://drive.usercontent.google.com/download?id={FILE}"),
        ] {
            assert_eq!(
                link(&url),
                Some(Link::new(EntityKind::Track, FILE)),
                "{url}"
            );
        }
        assert_eq!(
            link(&format!(
                "https://drive.google.com/file/d/{FILE}/view?resourcekey=0-abc"
            ))
            .unwrap()
            .id,
            format!("{FILE}/0-abc")
        );
        assert_eq!(
            link("https://drive.google.com/drive/folders/abcdefghijk"),
            None
        );
        assert_eq!(
            link("https://docs.google.com/document/d/abcdefghijk/edit"),
            None
        );
        assert!(split_id("../etc").is_err());
    }

    /// Drive sends the name as it is, in UTF-8, where the header should have
    /// been encoded.
    #[test]
    fn reads_a_file_name_that_is_not_ascii() {
        let value = "attachment; filename=\"Quỷ Khóc 14h.mp4\"".as_bytes();
        let value = reqwest::header::HeaderValue::from_bytes(value).unwrap();
        assert_eq!(
            disposition_name(&header_text(&value)).as_deref(),
            Some("Quỷ Khóc 14h.mp4")
        );
    }

    #[test]
    fn classifies_files_and_pages() {
        assert!(audio_format("application/octet-stream", "a.flac").is_some());
        assert!(audio_format("audio/mpeg", "noext").is_some());
        // The sound of a video is played.
        for name in ["Big Buck Bunny.mp4", "noext"] {
            let (container, _) = audio_format("video/mp4", name).unwrap();
            assert_eq!(container, Container::Mp4, "{name}");
        }
        assert!(audio_format("application/octet-stream", "a.MKV").is_some());
        assert!(audio_format("video/x-msvideo", "a.avi").is_none());
        assert!(audio_format("application/pdf", "a.pdf").is_none());
        assert!(matches!(
            page_error("drive.usercontent.google.com", "Quota exceeded"),
            Error::RateLimited { .. }
        ));
        assert!(matches!(
            page_error("accounts.google.com", ""),
            Error::AccessDenied { .. }
        ));
    }

    #[tokio::test]
    async fn a_link_is_described_and_played_from_one_reply() {
        let provider = GoogleDrive::new(&ProviderContext::offline());
        let probe = Probe {
            name: "song.mp3".into(),
            container: Container::Mp3,
            codec: Codec::Mp3,
            length: Some(7),
        };
        let track = provider.describe(FILE, &probe).unwrap();
        assert_eq!(track.title, "song");
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(source.content_length, Some(7));
        // Asked again, its address did not work: the file is looked at anew.
        assert!(provider.resolve_audio(&track).await.is_err());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;
    use std::time::Duration;

    /// Uses the public sample video yt-dlp tests with; no known stable public
    /// audio sample exists.
    #[tokio::test]
    async fn live_public_file_and_missing_file() {
        let p = GoogleDrive::new(&ProviderContext {
            http: Http::new(Duration::from_secs(30), 4, 8 << 20, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        let url = download_url("0ByeS4oOUV-49Zzh4R1J6R09zazQ", None).unwrap();
        let request = p.http.get(url).header(RANGE, "bytes=0-4095");
        let mut response = p.http.send(ID, request).await.unwrap();
        assert!(response.headers().contains_key(CONTENT_DISPOSITION));
        assert!(!response.chunk().await.unwrap().unwrap().is_empty());
        let video = p.track("0ByeS4oOUV-49Zzh4R1J6R09zazQ").await.unwrap();
        assert!(!video.title.is_empty());
        let source = p.resolve_audio(&video).await.unwrap();
        assert_ne!(source.container, Container::Unknown);
        p.health().await.unwrap();
    }
}
