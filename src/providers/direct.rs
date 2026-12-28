//! Plain public audio URLs, chat attachments included. The URL is the id.
//! Every request goes through the guarded client, so private destinations and
//! redirects into them are refused. An address that broadcasts, or a station
//! file that names one, plays as a live stream.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap,
    HeaderName, RANGE, SERVER, USER_AGENT,
};
use url::Url;

use crate::error::{Error, Result};
use crate::net::{Http, header_text};
use crate::provider::{Capabilities, Link, Provider};
use crate::providers::ProviderContext;
use crate::types::{Codec, Container, Delivery, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::Direct;
/// Some servers refuse a client that does not say what it is.
const AGENT: &str = concat!("resonare/", env!("CARGO_PKG_VERSION"));
const MAX_URL: usize = 2000;
/// Station files followed before giving up.
const MAX_HOPS: usize = 3;
/// How much of a response is looked at.
const HEAD: usize = 4096;
/// Some servers announce an absurd length for a body without an end.
const ENDLESS: u64 = 8 << 30;
/// Hosts left unclaimed so that their provider can expand them first: links are
/// matched against every `parse_url` before any `expand_url`.
const SHORT_HOSTS: &[&str] = &[
    "163cn.tv",
    "b23.tv",
    "bili2233.cn",
    "c6.y.qq.com",
    "deezer.page.link",
    "dzr.page.link",
    "facebook.com",
    "fb.watch",
    "link.deezer.com",
    "on.soundcloud.com",
    "snd.sc",
    "spotify.app.link",
    "spotify.link",
    "tiktok.com",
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

/// Whether the response is a broadcast (Icecast, SHOUTcast and the like).
fn is_broadcast(headers: &HeaderMap) -> bool {
    let icy = |name: &HeaderName| {
        let name = name.as_str();
        name.starts_with("icy-") || name == "ice-audio-info"
    };
    headers.keys().any(icy)
        || headers.get(SERVER).is_some_and(|server| {
            let server = server.as_bytes().to_ascii_lowercase();
            server.starts_with(b"icecast") || server.starts_with(b"shoutcast")
        })
}

/// Whether these bytes read as text, but for a character cut off at the end.
fn is_text(head: &[u8]) -> bool {
    let valid = match str::from_utf8(head) {
        Ok(_) => head,
        Err(error) if error.error_len().is_none() => &head[..error.valid_up_to()],
        Err(_) => return false,
    };
    !valid
        .iter()
        .any(|byte| byte.is_ascii_control() && !byte.is_ascii_whitespace())
}

/// The lines of `head` that are complete.
fn whole_lines(head: &[u8], ended: bool) -> &str {
    let end = match head.iter().rposition(|byte| *byte == b'\n') {
        _ if ended => head.len(),
        Some(last) => last,
        None => 0,
    };
    str::from_utf8(&head[..end]).unwrap_or_default()
}

/// The first address in a station file (PLS or M3U), or `None` when the text
/// is something else, such as an HLS playlist.
fn station_file(text: &str) -> Option<&str> {
    if text.contains("#EXT-X-") {
        return None;
    }
    text.lines().map(str::trim).find_map(|line| {
        let address = match line.split_once('=') {
            Some((key, value)) if key.to_ascii_lowercase().starts_with("file") => value.trim(),
            _ => line,
        };
        (address.starts_with("http://") || address.starts_with("https://")).then_some(address)
    })
}

/// Decides whether a response is audio, from its type, name and first bytes.
fn classify(content_type: &str, name: &str, head: &[u8]) -> Result<Format> {
    let mut format = container(content_type, name, head)?;
    // These hold Opus or something else; only Opus plays without re-encoding.
    let names = |codec: &[u8]| head.windows(codec.len()).any(|bytes| bytes == codec);
    if format.codec == Codec::Unknown
        && match format.container {
            Container::WebM => names(b"A_OPUS"),
            Container::Ogg => names(b"OpusHead"),
            _ => false,
        }
    {
        format.codec = Codec::Opus;
    }
    Ok(format)
}

fn container(content_type: &str, name: &str, head: &[u8]) -> Result<Format> {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let refused = |found: &str| {
        Err(Error::NotPlayable {
            provider: ID,
            found: found.into(),
        })
    };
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
    /// Where the audio is, if a station file led there.
    url: Option<Url>,
    format: Format,
    name: String,
    /// What the broadcaster calls itself, for a broadcast.
    station: Option<String>,
    length: Option<u64>,
    seekable: bool,
}

enum Found {
    Audio(Box<Probe>),
    Station(String),
}

impl Probe {
    fn into_source(self, asked: &Url) -> MediaSource {
        let url = self.url.as_ref().unwrap_or(asked);
        let mut source = MediaSource::progressive(ID, url.as_str());
        source.container = self.format.container;
        source.codec = self.format.codec;
        source.delivery = self.format.delivery;
        source.seekable = self.seekable;
        source.headers = vec![("User-Agent".into(), AGENT.into())];
        if source.delivery == Delivery::Progressive {
            source.content_length = self.length;
            if self.station.is_some() {
                source.delivery = Delivery::Broadcast;
                source.seekable = false;
            }
        }
        source
    }
}

impl Direct {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
        }
    }

    /// Looks at `url`, or at what the station file there names.
    async fn probe(&self, url: &Url) -> Result<Probe> {
        let mut next: Option<Url> = None;
        for _ in 0..=MAX_HOPS {
            match self.look(next.as_ref().unwrap_or(url)).await? {
                Found::Audio(mut probe) => {
                    probe.url = next;
                    return Ok(*probe);
                }
                Found::Station(address) => next = Some(self.check(&address)?),
            }
        }
        Err(Error::Unsupported(format!("{ID}: too many station files")))
    }

    /// Resolves an address known to broadcast.
    #[cfg(feature = "radio")]
    pub(crate) async fn broadcast(&self, address: &str) -> Result<MediaSource> {
        let url = self.check(address)?;
        let mut probe = self.probe(&url).await?;
        // Whatever length the server makes up.
        probe.station.get_or_insert_default();
        let mut source = probe.into_source(&url);
        source.seekable = false;
        Ok(source)
    }

    /// Reads only the start of a response: its first chunk, or all of a text.
    async fn look(&self, url: &Url) -> Result<Found> {
        let range = format!("bytes=0-{}", HEAD - 1);
        let request = self
            .http
            .get(url.as_str())
            .header(USER_AGENT, AGENT)
            .header(RANGE, range);
        let mut response = self.http.send(ID, request).await?;
        let header = |name: HeaderName| response.headers().get(name).map(header_text);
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
        let length = length.filter(|length| *length < ENDLESS);
        let station = (length.is_none() && is_broadcast(response.headers())).then(|| {
            let name = response.headers().get("icy-name");
            name.map(|name| String::from_utf8_lossy(name.as_bytes()).trim().to_owned())
                .unwrap_or_default()
        });
        let mut head = response
            .chunk()
            .await
            .map_err(Error::from_http)?
            .unwrap_or_default()
            .to_vec();
        // A station file may come in pieces; sound is never text.
        let mut ended = false;
        while !ended && head.len() < HEAD && is_text(&head) {
            match response.chunk().await.map_err(Error::from_http)? {
                Some(more) => head.extend_from_slice(&more),
                None => ended = true,
            }
        }
        if is_text(&head)
            && let Some(address) = station_file(whole_lines(&head, ended))
        {
            return Ok(Found::Station(address.to_owned()));
        }
        let format = classify(&content_type, &name, &head)?;
        Ok(Found::Audio(Box::new(Probe {
            url: None,
            format,
            name,
            station,
            length,
            seekable: seekable || format.delivery == Delivery::Hls,
        })))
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
        || url.host_str().is_none_or(|h| {
            let page = [".facebook.com", ".tiktok.com"]
                .iter()
                .any(|s| h.ends_with(s));
            page || SHORT_HOSTS.contains(&h)
        })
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
        let title = match &probe.station {
            Some(station) if !station.is_empty() => station.clone(),
            _ => title_of(&probe.name, &url),
        };
        let mut track = TrackInfo::new(ID, id, id, title);
        track.live = probe.station.is_some();
        Ok(track)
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
        let mut source = probe.into_source(&url);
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
        for short in [
            "https://on.soundcloud.com/x",
            "https://fb.watch/x/",
            "https://www.facebook.com/share/r/x/",
            "https://vm.tiktok.com/x/",
        ] {
            assert!(parse_link(&url(short)).is_none(), "{short}");
        }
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
            let refused = classify(mime, name, b"MZ");
            assert!(
                matches!(refused, Err(Error::NotPlayable { .. })),
                "{mime} {name}"
            );
        }
    }

    #[test]
    fn names_opus_found_in_a_container() {
        let webm = b"\x1a\x45\xdf\xa3 .. \x86\x86A_OPUS .. OpusHead";
        let ogg = b"OggS\0\x02 .. \x13OpusHead\x01\x02";
        for (mime, name, head) in [
            ("audio/webm", "a.webm", &webm[..]),
            ("application/octet-stream", "a.webm", &webm[..]),
            ("", "download", &webm[..]),
            ("audio/ogg", "a.ogg", &ogg[..]),
            ("", "download", &ogg[..]),
        ] {
            let codec = classify(mime, name, head).unwrap().codec;
            assert_eq!(codec, Codec::Opus, "{mime} {name}");
        }
        let vorbis = classify("audio/ogg", "a.ogg", b"OggS\0\x02 .. \x01vorbis").unwrap();
        assert_eq!(vorbis.codec, Codec::Unknown);
        // Only the container's own header names a codec.
        let mp3 = classify("audio/mpeg", "a.mp3", b"ID3 OpusHead").unwrap();
        assert_eq!(mp3.codec, Codec::Mp3);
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
    fn a_station_file_names_the_stream() {
        let pls =
            "[playlist]\nnumberofentries=2\nFile1=https://a.example/1\nFile2=https://b.example/";
        assert_eq!(station_file(pls), Some("https://a.example/1"));
        let m3u = "#EXTM3U\r\n#EXTINF:-1,Radio\r\nhttp://a.example:8000/live\r\n";
        assert_eq!(station_file(m3u), Some("http://a.example:8000/live"));
        let hls = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nhttps://a.example/x.m3u8";
        assert_eq!(station_file(hls), None);
        assert_eq!(station_file("<html>http://a.example"), None);
    }

    /// Serves `bodies` in turn, each with its headers.
    async fn serve(bodies: Vec<&'static str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let address = base.clone();
        tokio::spawn(async move {
            for body in bodies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 2048];
                let read = stream.read(&mut request).await.unwrap();
                // As stations behind some proxies do.
                let named = String::from_utf8_lossy(&request[..read])
                    .to_ascii_lowercase()
                    .contains("\r\nuser-agent: ");
                let body = if named {
                    body
                } else {
                    "HTTP/1.0 520 X\r\n\r\n"
                };
                // Each `~` is a pause, for a response that comes in pieces.
                for piece in body.replace("BASE", &address).split('~') {
                    stream.write_all(piece.as_bytes()).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        });
        base
    }

    #[tokio::test]
    async fn a_broadcast_is_live_wherever_it_was_found() {
        const FILE: &str =
            "HTTP/1.0 200 OK\r\nContent-Type: audio/x-scpls\r\n\r\n[playlist]\nFile1=BASE/live\n";
        const LIVE: &str =
            "HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-name: Some Radio\r\n\r\nxxxx";
        const PIECES: &str =
            "HTTP/1.0 200 OK\r\nContent-Type: audio/x-scpls\r\n\r\n[play~list]\nFile1=BASE/li~ve\n";
        let base = serve(vec![FILE, LIVE, PIECES, LIVE]).await;
        let provider = Direct::new(&ProviderContext {
            http: Http::new(Duration::from_secs(5), 1, 4096, true).unwrap(),
            config: std::sync::Arc::default(),
        });
        let track = provider.track(&format!("{base}/a.pls")).await.unwrap();
        assert_eq!((track.title.as_str(), track.live), ("Some Radio", true));
        let source = provider.resolve_audio(&track).await.unwrap();
        assert_eq!(source.url, format!("{base}/live"));
        assert_eq!(source.delivery, Delivery::Broadcast);
        assert!(!source.seekable && source.codec == Codec::Mp3);
        // Whoever fetches the stream has to say it as well.
        assert!(source.headers.iter().any(|(name, _)| name == "User-Agent"));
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
            Err(Error::NotPlayable { .. })
        ));
    }
}
