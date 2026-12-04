//! Plain public audio URLs, chat attachments included. The URL is the id.
//! Every request goes through the guarded client, so private destinations and
//! redirects into them are refused.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderName,
    RANGE,
};
use url::Url;

use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider};
use crate::providers::ProviderContext;
use crate::types::{Codec, Container, Delivery, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Direct;
const MAX_URL: usize = 2000;
/// Hosts left unclaimed so that their provider can expand them first: links are
/// matched against every `parse_url` before any `expand_url`.
const SHORT_HOSTS: &[&str] = &[
    "163cn.tv",
    "b23.tv",
    "bili2233.cn",
    "c6.y.qq.com",
    "deezer.page.link",
    "dzr.page.link",
    "link.deezer.com",
    "on.soundcloud.com",
    "snd.sc",
    "spotify.app.link",
    "spotify.link",
];

pub struct Direct {
    http: Http,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Format {
    delivery: Delivery,
    container: Container,
    codec: Codec,
}

const fn progressive(container: Container, codec: Codec) -> Format {
    Format {
        delivery: Delivery::Progressive,
        container,
        codec,
    }
}

const HLS: Format = Format {
    delivery: Delivery::Hls,
    container: Container::Unknown,
    codec: Codec::Unknown,
};

fn by_extension(name: &str) -> Option<Format> {
    let extension = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match extension.as_str() {
        "mp3" | "mp2" | "mp1" | "mpga" => progressive(Container::Mp3, Codec::Mp3),
        "ogg" => progressive(Container::Ogg, Codec::Unknown),
        "oga" => progressive(Container::Ogg, Codec::Vorbis),
        "opus" => progressive(Container::Ogg, Codec::Opus),
        "m4a" | "m4b" => progressive(Container::Mp4, Codec::Aac),
        "aac" => progressive(Container::Aac, Codec::Aac),
        "flac" => progressive(Container::Flac, Codec::Flac),
        "wav" | "wave" => progressive(Container::Wav, Codec::Pcm),
        "aif" | "aiff" | "aifc" => progressive(Container::Aiff, Codec::Pcm),
        "caf" => progressive(Container::Caf, Codec::Unknown),
        "mka" | "mkv" | "webm" => progressive(Container::WebM, Codec::Unknown),
        "weba" => progressive(Container::WebM, Codec::Opus),
        "m3u8" => HLS,
        _ => return None,
    })
}

fn by_content_type(mime: &str) -> Option<Format> {
    Some(match mime {
        "audio/mpeg" | "audio/mp3" | "audio/mp2" | "audio/mp1" => {
            progressive(Container::Mp3, Codec::Mp3)
        }
        "audio/ogg" | "application/ogg" => progressive(Container::Ogg, Codec::Unknown),
        "audio/opus" => progressive(Container::Ogg, Codec::Opus),
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" | "audio/x-m4b" => {
            progressive(Container::Mp4, Codec::Aac)
        }
        "audio/aac" | "audio/aacp" => progressive(Container::Aac, Codec::Aac),
        "audio/flac" | "audio/x-flac" => progressive(Container::Flac, Codec::Flac),
        "audio/wav" | "audio/wave" | "audio/x-wav" => progressive(Container::Wav, Codec::Pcm),
        "audio/webm" | "audio/x-matroska" | "audio/matroska" => {
            progressive(Container::WebM, Codec::Unknown)
        }
        "audio/aiff" | "audio/x-aiff" => progressive(Container::Aiff, Codec::Pcm),
        "audio/x-caf" | "audio/caf" => progressive(Container::Caf, Codec::Unknown),
        "application/vnd.apple.mpegurl"
        | "application/x-mpegurl"
        | "audio/mpegurl"
        | "audio/x-mpegurl" => HLS,
        other if other.starts_with("audio/") => progressive(Container::Unknown, Codec::Unknown),
        _ => return None,
    })
}

/// Magic numbers, for servers that send a generic content type.
fn sniff(head: &[u8]) -> Option<Format> {
    Some(match head {
        [b'I', b'D', b'3', ..] => progressive(Container::Mp3, Codec::Mp3),
        [b'f', b'L', b'a', b'C', ..] => progressive(Container::Flac, Codec::Flac),
        [b'O', b'g', b'g', b'S', ..] => progressive(Container::Ogg, Codec::Unknown),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'A',
            b'V',
            b'E',
            ..,
        ] => progressive(Container::Wav, Codec::Pcm),
        [
            b'F',
            b'O',
            b'R',
            b'M',
            _,
            _,
            _,
            _,
            b'A',
            b'I',
            b'F',
            b'F' | b'C',
            ..,
        ] => progressive(Container::Aiff, Codec::Pcm),
        [b'c', b'a', b'f', b'f', ..] => progressive(Container::Caf, Codec::Unknown),
        // EBML: Matroska and WebM.
        [0x1a, 0x45, 0xdf, 0xa3, ..] => progressive(Container::WebM, Codec::Unknown),
        // Any brand: the demuxer picks the audio track.
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => progressive(Container::Mp4, Codec::Unknown),
        [0xff, 0xf1 | 0xf9, ..] => progressive(Container::Aac, Codec::Aac),
        [
            0xff,
            0xfd | 0xfc | 0xfb | 0xfa | 0xf5 | 0xf4 | 0xf3 | 0xf2,
            ..,
        ] => progressive(Container::Mp3, Codec::Mp3),
        _ => return None,
    })
}

/// Decides whether a response is audio, from its type, name and first bytes.
fn classify(content_type: &str, name: &str, head: &[u8]) -> Result<Format> {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let refused = |reason: &str| Err(Error::Unsupported(format!("{ID}: {reason}")));
    if matches!(mime.as_str(), "text/html" | "application/xhtml+xml") {
        return refused("the link is a web page, not audio");
    }
    if let Some(format) = by_content_type(&mime) {
        // A file name is more precise than a generic audio type.
        return Ok(match by_extension(name) {
            Some(named) if format.container == Container::Unknown => named,
            _ => format,
        });
    }
    let generic = matches!(
        mime.as_str(),
        "" | "application/octet-stream"
            | "binary/octet-stream"
            | "application/download"
            | "application/x-download"
    );
    // Audio-only MP4 files are often labelled as video.
    let mp4_audio =
        mime == "video/mp4" && by_extension(name).is_some_and(|f| f.container == Container::Mp4);
    if (generic || mp4_audio)
        && let Some(format) = by_extension(name).or_else(|| sniff(head))
    {
        return Ok(format);
    }
    refused("the link is not audio")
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

fn file_name(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut s| s.rfind(|p| !p.is_empty()))
        .map(|p| percent_decode_str(p).decode_utf8_lossy().into_owned())
        .unwrap_or_default()
}

fn title_of(name: &str, url: &Url) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if by_extension(name).is_some() && !stem.is_empty() => stem,
        _ => name,
    };
    if stem.trim().is_empty() {
        url.host_str().unwrap_or("audio").to_owned()
    } else {
        stem.trim().to_owned()
    }
}

/// Discord attachment links expire at the hexadecimal unix time in `ex`.
fn expiry(url: &Url) -> Option<SystemTime> {
    if !matches!(
        url.host_str()?,
        "cdn.discordapp.com" | "media.discordapp.net"
    ) {
        return None;
    }
    let (_, value) = url.query_pairs().find(|(k, _)| k == "ex")?;
    let seconds = u64::from_str_radix(&value, 16).ok()?;
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

struct Probe {
    format: Format,
    name: String,
    length: Option<u64>,
    seekable: bool,
}

impl Direct {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
        }
    }

    /// Reads only the first chunk of a ranged request.
    async fn probe(&self, url: &Url) -> Result<Probe> {
        let request = self.http.get(url.as_str()).header(RANGE, "bytes=0-4095");
        let mut response = self.http.send(ID, request).await?;
        let header = |name: HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let partial = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let content_type = header(CONTENT_TYPE).unwrap_or_default();
        let length = if partial {
            header(CONTENT_RANGE).and_then(|r| r.rsplit_once('/')?.1.parse().ok())
        } else {
            header(CONTENT_LENGTH).and_then(|l| l.parse().ok())
        };
        let seekable = partial || header(ACCEPT_RANGES).is_some_and(|v| v == "bytes");
        let name = header(CONTENT_DISPOSITION)
            .and_then(|v| disposition_name(&v))
            .unwrap_or_else(|| file_name(url));
        let head = response.chunk().await?.unwrap_or_default();
        let format = classify(&content_type, &name, &head)?;
        Ok(Probe {
            format,
            name,
            length,
            seekable: seekable || format.delivery == Delivery::Hls,
        })
    }

    fn check(&self, id: &str) -> Result<Url> {
        if id.len() > MAX_URL {
            return Err(Error::Unsupported(format!("{ID}: URL too long")));
        }
        self.http.check_url(id)
    }
}

fn parse_link(url: &Url) -> Option<Link> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none_or(|h| SHORT_HOSTS.contains(&h))
        || url.as_str().len() > MAX_URL
    {
        return None;
    }
    Some(Link::new(EntityKind::Track, url.as_str()))
}

#[async_trait]
impl Provider for Direct {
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
        let url = self.check(id)?;
        let probe = self.probe(&url).await?;
        Ok(TrackInfo::new(ID, id, id, title_of(&probe.name, &url)))
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        let url = self.check(&track.id)?;
        let expires_at = expiry(&url);
        if expires_at.is_some_and(|at| at <= SystemTime::now()) {
            return Err(Error::NotFound(format!(
                "{ID}: attachment link has expired"
            )));
        }
        let probe = self.probe(&url).await?;
        let mut source = MediaSource::progressive(ID, track.id.clone());
        source.delivery = probe.format.delivery;
        source.container = probe.format.container;
        source.codec = probe.format.codec;
        source.content_length = probe
            .length
            .filter(|_| source.delivery == Delivery::Progressive);
        source.seekable = probe.seekable;
        source.expires_at = expires_at;
        Ok(source)
    }

    /// There is no remote service to probe.
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn claims_http_urls_except_short_links() {
        let link = parse_link(&url(
            "https://cdn.discordapp.com/attachments/1/2/a.ogg?ex=1",
        ));
        assert_eq!(link.unwrap().kind, EntityKind::Track);
        assert!(parse_link(&url("https://on.soundcloud.com/x")).is_none());
        assert!(parse_link(&url("ftp://example.com/a.mp3")).is_none());
    }

    #[test]
    fn classifies_responses() {
        let mp3 = classify("audio/mpeg", "a", b"").unwrap();
        assert_eq!(mp3.codec, Codec::Mp3);
        let flac = classify("application/octet-stream", "a.flac", b"").unwrap();
        assert_eq!(flac.container, Container::Flac);
        let sniffed = classify("", "download", b"OggS....").unwrap();
        assert_eq!(sniffed.container, Container::Ogg);
        let hls = classify("application/vnd.apple.mpegurl", "x.m3u8", b"#EXTM3U").unwrap();
        assert_eq!(hls.delivery, Delivery::Hls);
        assert!(classify("video/mp4", "a.m4a", b"").is_ok());
        for (mime, name) in [
            ("text/html; charset=utf-8", "song.mp3"),
            ("video/mp4", "clip.mp4"),
            ("image/png", "a.png"),
            ("application/octet-stream", "setup.exe"),
        ] {
            assert!(classify(mime, name, b"MZ").is_err(), "{mime} {name}");
        }
    }

    #[test]
    fn classifies_every_decodable_format() {
        let by_name = |name| {
            classify("application/octet-stream", name, b"")
                .unwrap()
                .container
        };
        let by_head = |head: &[u8]| classify("", "download", head).unwrap().container;
        let by_type = |mime| classify(mime, "download", b"").unwrap().container;
        assert_eq!(by_name("a.aif"), Container::Aiff);
        assert_eq!(by_name("a.caf"), Container::Caf);
        assert_eq!(by_name("a.mka"), Container::WebM);
        assert_eq!(by_name("a.mp2"), Container::Mp3);
        assert_eq!(by_type("audio/x-aiff"), Container::Aiff);
        assert_eq!(by_type("audio/x-caf"), Container::Caf);
        assert_eq!(by_type("audio/x-matroska"), Container::WebM);
        assert_eq!(by_head(b"FORM\x00\x00\x00\x04AIFC...."), Container::Aiff);
        assert_eq!(by_head(b"caff\x00\x01\x00\x00"), Container::Caf);
        assert_eq!(by_head(&[0x1a, 0x45, 0xdf, 0xa3, 0x9f]), Container::WebM);
        assert_eq!(by_head(b"\x00\x00\x00\x18ftypisom"), Container::Mp4);
        assert_eq!(by_head(&[0xff, 0xfd, 0x90, 0x00]), Container::Mp3);
    }

    #[test]
    fn derives_titles_and_expiry() {
        let u = url("https://example.com/music/My%20Song.mp3?sig=1");
        assert_eq!(title_of(&file_name(&u), &u), "My Song");
        assert_eq!(
            disposition_name("attachment; filename=\"a.mp3\""),
            Some("a.mp3".into())
        );
        assert_eq!(
            disposition_name("inline; filename*=UTF-8''%E6%99%B4.mp3; filename=\"x\""),
            Some("\u{6674}.mp3".into())
        );
        let discord = url("https://cdn.discordapp.com/attachments/1/2/a.mp3?ex=64&is=1&hm=2");
        assert_eq!(
            expiry(&discord),
            Some(UNIX_EPOCH + Duration::from_secs(100))
        );
        assert_eq!(expiry(&u), None);
    }

    #[tokio::test]
    async fn refuses_private_destinations() {
        let provider = Direct::new(&ProviderContext {
            http: Http::new(Duration::from_secs(1), 1, 16, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        for target in [
            "http://127.0.0.1/a.mp3",
            "http://169.254.169.254/a.mp3",
            "http://localhost/a.mp3",
        ] {
            assert!(matches!(
                provider.track(target).await,
                Err(Error::Blocked(_))
            ));
        }
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_probe_and_reject_html() {
        let p = Direct::new(&ProviderContext {
            http: Http::new(Duration::from_secs(30), 4, 8 << 20, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        let url = "https://archive.org/download/beeth-9-finale-pp-259-65-klemperer-1957-studio/beeth%209%20finale%20pp259-65%20%28klemperer%201957%20studio%29.mp3";
        let track = p.track(url).await.unwrap();
        assert!(track.title.starts_with("beeth 9 finale"));
        let source = p.resolve_audio(&track).await.unwrap();
        assert_eq!(source.codec, Codec::Mp3);
        assert!(source.seekable && source.content_length.is_some());
        let request = p.http.get(&source.url).header(RANGE, "bytes=0-4095");
        let mut response = p.http.send(ID, request).await.unwrap();
        assert!(!response.chunk().await.unwrap().unwrap().is_empty());
        assert!(matches!(
            p.track("https://example.com/").await,
            Err(Error::Unsupported(_))
        ));
    }
}
