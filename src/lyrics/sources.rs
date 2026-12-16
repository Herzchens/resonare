//! Anonymous provider clients. Each one searches its catalog and downloads
//! lyrics; identity is decided by the engine, not here.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::engine::{Candidate, Payload, SearchQuery, Source};
use super::parse::{self, ParseError, Parsed};
use super::{FailureKind, LyricsFormat, LyricsProvider};
use crate::net::Http;
use crate::types::{ProviderId, TrackInfo};

#[derive(Clone)]
pub(crate) struct Client {
    pub http: Http,
    pub user_agent: Arc<str>,
}

impl Client {
    /// `Ok(None)` for "no such item".
    async fn json<T: DeserializeOwned>(
        &self,
        label: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<Option<T>, FailureKind> {
        let request = request.header(reqwest::header::USER_AGENT, &*self.user_agent);
        match self.http.json(label, request).await {
            Ok(value) => Ok(Some(value)),
            Err(crate::Error::NotFound(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn required<T: DeserializeOwned>(
        &self,
        label: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<T, FailureKind> {
        self.json(label, request)
            .await?
            .ok_or_else(|| FailureKind::Unavailable("endpoint not found".into()))
    }
}

pub(crate) fn source(provider: LyricsProvider, client: Client) -> Arc<dyn Source> {
    match provider {
        LyricsProvider::LrcLib => Arc::new(LrcLib(client)),
        LyricsProvider::NetEase => Arc::new(NetEase(client)),
        LyricsProvider::QqMusic => Arc::new(QqMusic(client)),
        LyricsProvider::KuGou => Arc::new(KuGou(client)),
        LyricsProvider::Kuwo => Arc::new(Kuwo(client)),
    }
}

/// `Http` labels errors with a catalog id; lyrics-only services have none and
/// the label is discarded when the error becomes a [`FailureKind`].
const UNLABELLED: ProviderId = ProviderId::Direct;

fn parse_failure(error: ParseError) -> FailureKind {
    match error {
        ParseError::TooLarge => FailureKind::TooLarge,
        ParseError::Malformed => FailureKind::Parse(error.reason().into()),
    }
}

/// Decodes the entities some catalogs leave in titles and lyrics.
fn unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest
            .bytes()
            .take(12)
            .position(|b| b == b';')
            .and_then(|end| {
                let c = match &rest[1..end] {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => ' ',
                    number => {
                        let number = number.strip_prefix('#')?;
                        let code = match number.strip_prefix(['x', 'X']) {
                            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                            None => number.parse().ok()?,
                        };
                        char::from_u32(code)?
                    }
                };
                Some((c, end + 1))
            });
        match decoded {
            Some((c, used)) => {
                out.push(c);
                rest = &rest[used..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn seconds(value: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(value)
        .ok()
        .filter(|d| !d.is_zero())
}

fn millis(value: u64) -> Option<Duration> {
    (value > 0).then(|| Duration::from_millis(value))
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// A candidate in a catalog that has no [`ProviderId`]; the prefixed id keeps
/// it from ever equalling a real catalog item.
fn foreign(provider: LyricsProvider, id: &str, title: String) -> TrackInfo {
    TrackInfo::new(
        ProviderId::Direct,
        format!("lyrics:{}:{id}", provider.key()),
        String::new(),
        title,
    )
}

fn parsed_or_none(parsed: Parsed) -> Option<Parsed> {
    (parsed.instrumental || !parsed.lines.is_empty() || !parsed.plain.is_empty()).then_some(parsed)
}

/// LRC when it carries timestamps, otherwise plain text.
fn lrc_or_plain(body: &str) -> Result<Option<Parsed>, FailureKind> {
    let mut parsed = parse::lrc(body).map_err(parse_failure)?;
    if parsed.lines.is_empty() && !parsed.instrumental && !body.trim_start().starts_with('[') {
        parsed.plain = parse::plain(body).map_err(parse_failure)?;
    }
    Ok(parsed_or_none(parsed))
}

struct LrcLib(Client);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcLibRecord {
    id: u64,
    track_name: Option<String>,
    artist_name: Option<String>,
    album_name: Option<String>,
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    plain_lyrics: Option<String>,
    synced_lyrics: Option<String>,
    lyricsfile: Option<String>,
}

impl LrcLib {
    async fn records(&self, query: &[(&str, &str)]) -> Result<Vec<LrcLibRecord>, FailureKind> {
        let request = self
            .0
            .http
            .get("https://lrclib.net/api/search")
            .query(query);
        self.0.required(UNLABELLED, request).await
    }
}

#[async_trait]
impl Source for LrcLib {
    fn id(&self) -> LyricsProvider {
        LyricsProvider::LrcLib
    }

    fn max_format(&self) -> LyricsFormat {
        LyricsFormat::Word
    }

    /// Lyrics arrive with the search, so every verified record can be compared.
    fn fetch_limit(&self) -> usize {
        20
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Candidate>, FailureKind> {
        let mut params = vec![("track_name", query.title.as_str())];
        if !query.artist.is_empty() {
            params.push(("artist_name", query.artist.as_str()));
        }
        let mut records = self.records(&params).await?;
        if records.is_empty() {
            records = self.records(&[("q", &query.keywords())]).await?;
        }
        Ok(records
            .into_iter()
            .filter_map(|r| {
                let mut track = foreign(self.id(), &r.id.to_string(), r.track_name?);
                track.artists = r.artist_name.into_iter().collect();
                track.album = non_empty(r.album_name);
                track.duration = r.duration.and_then(seconds);
                Some(Candidate {
                    track,
                    payload: Payload::Inline {
                        lyricsfile: r.lyricsfile,
                        synced: r.synced_lyrics,
                        plain: r.plain_lyrics,
                        instrumental: r.instrumental,
                    },
                })
            })
            .collect())
    }

    async fn lyrics(&self, candidate: &Candidate) -> Result<Option<Parsed>, FailureKind> {
        let Payload::Inline {
            lyricsfile,
            synced,
            plain,
            instrumental,
        } = &candidate.payload
        else {
            return Ok(None);
        };
        if *instrumental {
            return Ok(Some(Parsed {
                instrumental: true,
                ..Parsed::default()
            }));
        }
        // A broken Lyricsfile must not hide the legacy fields beside it.
        let file = lyricsfile
            .as_deref()
            .and_then(|doc| parse::lyricsfile(doc).ok())
            .unwrap_or_default();
        let mut parsed = Parsed {
            language: file.language.clone(),
            ..Parsed::default()
        };
        if file.lines.iter().any(|l| !l.words.is_empty()) {
            parsed.lines = file.lines;
        } else if let Some(synced) = synced {
            let lrc = parse::lrc(synced).map_err(parse_failure)?;
            parsed.lines = lrc.lines;
            parsed.instrumental = lrc.instrumental;
        } else {
            parsed.lines = file.lines;
        }
        parsed.plain = match plain {
            Some(text) => parse::plain(text).map_err(parse_failure)?,
            None => file.plain,
        };
        Ok(parsed_or_none(parsed))
    }
}

struct NetEase(Client);

#[derive(Deserialize)]
struct Named {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct NetEaseSong {
    id: u64,
    name: String,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    artists: Vec<Named>,
    album: Option<Named>,
}

#[derive(Deserialize)]
struct NetEaseResult {
    #[serde(default)]
    songs: Vec<NetEaseSong>,
}

#[derive(Deserialize)]
struct NetEaseSearch {
    code: i64,
    result: Option<NetEaseResult>,
}

#[derive(Deserialize)]
struct NetEaseText {
    lyric: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetEaseLyric {
    code: i64,
    #[serde(default)]
    pure_music: bool,
    lrc: Option<NetEaseText>,
    yrc: Option<NetEaseText>,
}

impl NetEase {
    fn request(&self, url: &str) -> reqwest::RequestBuilder {
        self.0
            .http
            .get(url)
            .header(reqwest::header::REFERER, "https://music.163.com/")
    }

    fn check(code: i64) -> Result<(), FailureKind> {
        if code == 200 {
            Ok(())
        } else {
            Err(FailureKind::Unavailable(format!("service code {code}")))
        }
    }
}

#[async_trait]
impl Source for NetEase {
    fn id(&self) -> LyricsProvider {
        LyricsProvider::NetEase
    }

    fn max_format(&self) -> LyricsFormat {
        LyricsFormat::Word
    }

    fn native(&self, reference: &TrackInfo) -> Option<Candidate> {
        (reference.provider == ProviderId::NetEase
            && !reference.id.is_empty()
            && reference.id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| Candidate {
            track: reference.clone(),
            payload: Payload::Id,
        })
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Candidate>, FailureKind> {
        let keywords = query.keywords();
        let request = self
            .request("https://interface.music.163.com/api/search/get")
            .query(&[("s", keywords.as_str()), ("type", "1"), ("limit", "20")]);
        let response: NetEaseSearch = self.0.required(ProviderId::NetEase, request).await?;
        Self::check(response.code)?;
        Ok(response
            .result
            .map_or_else(Vec::new, |r| r.songs)
            .into_iter()
            .map(|song| {
                let id = song.id.to_string();
                let url = format!("https://music.163.com/song?id={id}");
                let mut track = TrackInfo::new(ProviderId::NetEase, id, url, song.name);
                track.artists = song.artists.into_iter().filter_map(|a| a.name).collect();
                track.album = song.album.and_then(|a| non_empty(a.name));
                track.duration = millis(song.duration);
                Candidate {
                    track,
                    payload: Payload::Id,
                }
            })
            .collect())
    }

    async fn lyrics(&self, candidate: &Candidate) -> Result<Option<Parsed>, FailureKind> {
        let request = self
            .request("https://interface.music.163.com/api/song/lyric/v1")
            .query(&[
                ("id", candidate.track.id.as_str()),
                ("cp", "false"),
                ("lv", "0"),
                ("kv", "0"),
                ("tv", "0"),
                ("rv", "0"),
                ("yv", "0"),
                ("ytv", "0"),
                ("yrv", "0"),
            ]);
        let Some(response) = self
            .0
            .json::<NetEaseLyric>(ProviderId::NetEase, request)
            .await?
        else {
            return Ok(None);
        };
        Self::check(response.code)?;
        if response.pure_music {
            return Ok(Some(Parsed {
                instrumental: true,
                ..Parsed::default()
            }));
        }
        let words = response
            .yrc
            .and_then(|y| non_empty(y.lyric))
            .and_then(|body| parse::yrc(&body).ok())
            .filter(|p| p.instrumental || !p.lines.is_empty());
        if words.is_some() {
            return Ok(words);
        }
        match response.lrc.and_then(|l| non_empty(l.lyric)) {
            Some(body) => lrc_or_plain(&body),
            None => Ok(None),
        }
    }
}

struct QqMusic(Client);

#[derive(Deserialize)]
struct QqSuggestion {
    mid: String,
}

#[derive(Deserialize)]
struct QqTrack {
    mid: String,
    title: String,
    #[serde(default)]
    interval: u64,
    #[serde(default)]
    singer: Vec<Named>,
    album: Option<Named>,
}

#[derive(Deserialize)]
struct QqLyric {
    #[serde(default)]
    retcode: i64,
    lyric: Option<String>,
}

/// "No lyric for this song".
const QQ_NO_LYRIC: i64 = -1901;

impl QqMusic {
    fn referred(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.header(
            reqwest::header::REFERER,
            "https://y.qq.com/portal/player.html",
        )
    }

    /// The anonymous suggestion box; the full search requires request signing.
    async fn suggest(&self, key: &str) -> Result<Vec<String>, FailureKind> {
        let request = Self::referred(
            self.0
                .http
                .get("https://c.y.qq.com/splcloud/fcgi-bin/smartbox_new.fcg"),
        )
        .query(&[("key", key), ("format", "json")]);
        let response: Value = self.0.required(ProviderId::QqMusic, request).await?;
        if response["code"].as_i64() != Some(0) {
            return Err(FailureKind::Unavailable("suggestion rejected".into()));
        }
        let songs: Vec<QqSuggestion> =
            serde_json::from_value(response["data"]["song"]["itemlist"].clone())
                .unwrap_or_default();
        Ok(songs.into_iter().map(|s| s.mid).collect())
    }
}

#[async_trait]
impl Source for QqMusic {
    fn id(&self) -> LyricsProvider {
        LyricsProvider::QqMusic
    }

    fn max_format(&self) -> LyricsFormat {
        LyricsFormat::Line
    }

    fn native(&self, reference: &TrackInfo) -> Option<Candidate> {
        (reference.provider == ProviderId::QqMusic
            && !reference.id.is_empty()
            && reference.id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| Candidate {
            track: reference.clone(),
            payload: Payload::Id,
        })
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Candidate>, FailureKind> {
        let mut mids = self.suggest(&query.keywords()).await?;
        if mids.is_empty() && !query.artist.is_empty() {
            mids = self.suggest(&query.title).await?;
        }
        if mids.is_empty() {
            return Ok(Vec::new());
        }
        mids.truncate(10);
        let body = json!({
            "comm": { "ct": 24, "cv": 0 },
            "req": {
                "module": "music.trackInfo.UniformRuleCtrl",
                "method": "CgiGetTrackInfo",
                "param": { "mids": mids, "types": vec![0; mids.len()] },
            },
        });
        let request =
            Self::referred(self.0.http.post("https://u.y.qq.com/cgi-bin/musicu.fcg")).json(&body);
        let mut response: Value = self.0.required(ProviderId::QqMusic, request).await?;
        if response["req"]["code"].as_i64() != Some(0) {
            return Err(FailureKind::Unavailable("track lookup rejected".into()));
        }
        let tracks: Vec<QqTrack> = serde_json::from_value(response["req"]["data"]["tracks"].take())
            .map_err(|_| FailureKind::Parse("track list".into()))?;
        Ok(tracks
            .into_iter()
            .map(|song| {
                let url = format!("https://y.qq.com/n/ryqq/songDetail/{}", song.mid);
                let mut track =
                    TrackInfo::new(ProviderId::QqMusic, song.mid, url, unescape(&song.title));
                track.artists = song
                    .singer
                    .into_iter()
                    .filter_map(|a| a.name)
                    .map(|n| unescape(&n))
                    .collect();
                track.album = song.album.and_then(|a| non_empty(a.name));
                track.duration = seconds(song.interval as f64);
                Candidate {
                    track,
                    payload: Payload::Id,
                }
            })
            .collect())
    }

    async fn lyrics(&self, candidate: &Candidate) -> Result<Option<Parsed>, FailureKind> {
        let request = Self::referred(
            self.0
                .http
                .get("https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg"),
        )
        .query(&[
            ("songmid", candidate.track.id.as_str()),
            ("format", "json"),
            ("nobase64", "1"),
            ("g_tk", "5381"),
        ]);
        let Some(response) = self.0.json::<QqLyric>(ProviderId::QqMusic, request).await? else {
            return Ok(None);
        };
        match response.retcode {
            0 => {}
            QQ_NO_LYRIC => return Ok(None),
            code => return Err(FailureKind::Unavailable(format!("service code {code}"))),
        }
        match non_empty(response.lyric) {
            Some(body) => lrc_or_plain(&unescape(&body)),
            None => Ok(None),
        }
    }
}

struct KuGou(Client);

#[derive(Deserialize)]
struct KuGouCandidate {
    id: String,
    accesskey: String,
    song: String,
    #[serde(default)]
    singer: String,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    language: String,
}

#[derive(Deserialize)]
struct KuGouSearch {
    status: i64,
    #[serde(default)]
    candidates: Vec<KuGouCandidate>,
}

#[derive(Deserialize)]
struct KuGouDownload {
    status: i64,
    content: Option<String>,
}

fn kugou_language(label: &str) -> Option<String> {
    Some(
        match label {
            "国语" => "zh",
            "粤语" => "yue",
            "日语" => "ja",
            "韩语" => "ko",
            "英语" => "en",
            _ => return None,
        }
        .to_owned(),
    )
}

#[async_trait]
impl Source for KuGou {
    fn id(&self) -> LyricsProvider {
        LyricsProvider::KuGou
    }

    fn max_format(&self) -> LyricsFormat {
        LyricsFormat::Line
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Candidate>, FailureKind> {
        let keyword = if query.artist.is_empty() {
            query.title.clone()
        } else {
            format!("{} - {}", query.artist, query.title)
        };
        let duration = query
            .reference
            .duration
            .map_or_else(String::new, |d| d.as_millis().to_string());
        let request = self.0.http.get("https://lyrics.kugou.com/search").query(&[
            ("ver", "1"),
            ("man", "yes"),
            ("client", "pc"),
            ("keyword", keyword.as_str()),
            ("duration", duration.as_str()),
            ("hash", ""),
        ]);
        let response: KuGouSearch = self.0.required(UNLABELLED, request).await?;
        if response.status != 200 {
            return Err(FailureKind::Unavailable(format!(
                "service code {}",
                response.status
            )));
        }
        Ok(response
            .candidates
            .into_iter()
            .map(|c| {
                let mut track = foreign(self.id(), &c.id, unescape(&c.song));
                track.artists = vec![unescape(&c.singer)];
                track.duration = millis(c.duration);
                track.language = kugou_language(&c.language);
                // The catalog language is only comparable with a stated one.
                if query.reference.language.is_none() {
                    track.language = None;
                }
                Candidate {
                    track,
                    payload: Payload::AccessKey {
                        id: c.id,
                        key: c.accesskey,
                    },
                }
            })
            .collect())
    }

    async fn lyrics(&self, candidate: &Candidate) -> Result<Option<Parsed>, FailureKind> {
        let Payload::AccessKey { id, key } = &candidate.payload else {
            return Ok(None);
        };
        let request = self
            .0
            .http
            .get("https://lyrics.kugou.com/download")
            .query(&[
                ("ver", "1"),
                ("client", "pc"),
                ("id", id.as_str()),
                ("accesskey", key.as_str()),
                ("fmt", "lrc"),
                ("charset", "utf8"),
            ]);
        let Some(response) = self.0.json::<KuGouDownload>(UNLABELLED, request).await? else {
            return Ok(None);
        };
        if response.status != 200 {
            return Err(FailureKind::Unavailable(format!(
                "service code {}",
                response.status
            )));
        }
        let Some(content) = non_empty(response.content) else {
            return Ok(None);
        };
        if content.len() > parse::MAX_INPUT * 2 {
            return Err(FailureKind::TooLarge);
        }
        let bytes = STANDARD
            .decode(content.trim())
            .map_err(|_| FailureKind::Parse("lyrics encoding".into()))?;
        lrc_or_plain(&unescape(&String::from_utf8_lossy(&bytes)))
    }
}

struct Kuwo(Client);

#[derive(Deserialize)]
struct KuwoSong {
    #[serde(rename = "DC_TARGETID")]
    id: String,
    #[serde(rename = "NAME")]
    name: String,
    #[serde(rename = "ARTIST", default)]
    artist: String,
    #[serde(rename = "ALBUM", default)]
    album: String,
    #[serde(rename = "DURATION", default)]
    duration: String,
}

#[derive(Deserialize)]
struct KuwoSearch {
    #[serde(default)]
    abslist: Vec<KuwoSong>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KuwoLine {
    #[serde(default)]
    line_lyric: String,
    #[serde(default)]
    time: String,
}

#[derive(Deserialize)]
struct KuwoData {
    lrclist: Option<Vec<KuwoLine>>,
}

#[derive(Deserialize)]
struct KuwoLyric {
    #[serde(default)]
    status: i64,
    data: Option<KuwoData>,
}

/// Kuwo returns `{time: "seconds.fraction", lineLyric}` pairs; they are written
/// back as LRC so one parser owns validation and limits.
fn kuwo_lrc(lines: &[KuwoLine]) -> Result<String, FailureKind> {
    let mut out = String::new();
    for line in lines {
        let (whole, fraction) = line.time.split_once('.').unwrap_or((&line.time, "0"));
        let Ok(total) = whole.parse::<u32>() else {
            continue;
        };
        if !fraction.bytes().all(|b| b.is_ascii_digit()) || fraction.is_empty() {
            continue;
        }
        let fraction = &fraction[..fraction.len().min(3)];
        out.push_str(&format!(
            "[{}:{:02}.{fraction}]{}\n",
            total / 60,
            total % 60,
            unescape(&line.line_lyric).replace(['\n', '\r'], " ")
        ));
        if out.len() > parse::MAX_INPUT {
            return Err(FailureKind::TooLarge);
        }
    }
    Ok(out)
}

#[async_trait]
impl Source for Kuwo {
    fn id(&self) -> LyricsProvider {
        LyricsProvider::Kuwo
    }

    fn max_format(&self) -> LyricsFormat {
        LyricsFormat::Line
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Candidate>, FailureKind> {
        let keywords = query.keywords();
        let request = self.0.http.get("https://search.kuwo.cn/r.s").query(&[
            ("all", keywords.as_str()),
            ("ft", "music"),
            ("client", "kt"),
            ("pn", "0"),
            ("rn", "20"),
            ("rformat", "json"),
            ("encoding", "utf8"),
            ("vipver", "1"),
            ("mobi", "1"),
        ]);
        let response: KuwoSearch = self.0.required(UNLABELLED, request).await?;
        Ok(response
            .abslist
            .into_iter()
            .filter(|s| !s.id.is_empty() && s.id.bytes().all(|b| b.is_ascii_digit()))
            .map(|song| {
                let mut track = foreign(self.id(), &song.id, unescape(&song.name));
                track.artists = vec![unescape(&song.artist)];
                track.album = non_empty(Some(unescape(&song.album)));
                track.duration = song
                    .duration
                    .parse()
                    .ok()
                    .and_then(|s: u64| millis(s * 1000));
                Candidate {
                    track,
                    payload: Payload::AccessKey {
                        id: song.id,
                        key: String::new(),
                    },
                }
            })
            .collect())
    }

    async fn lyrics(&self, candidate: &Candidate) -> Result<Option<Parsed>, FailureKind> {
        let Payload::AccessKey { id, .. } = &candidate.payload else {
            return Ok(None);
        };
        let request = self
            .0
            .http
            .get("https://m.kuwo.cn/newh5/singles/songinfoandlrc")
            .query(&[("musicId", id.as_str())]);
        let Some(response) = self.0.json::<KuwoLyric>(UNLABELLED, request).await? else {
            return Ok(None);
        };
        let Some(lines) = response.data.and_then(|d| d.lrclist) else {
            // "Query failed" arrives with HTTP 200 and is often transient, so
            // it must not be remembered as a missing lyric.
            return match response.status {
                200 => Ok(None),
                code => Err(FailureKind::Unavailable(format!("service code {code}"))),
            };
        };
        lrc_or_plain(&kuwo_lrc(&lines)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_decode_and_stray_ampersands_survive() {
        assert_eq!(unescape("Jay&nbsp;Chou"), "Jay Chou");
        assert_eq!(unescape("don&apos;t &#32;&#x41;"), "don't  A");
        assert_eq!(
            unescape("A&B & C&; &#999999999; é&é"),
            "A&B & C&; &#999999999; é&é"
        );
    }

    #[test]
    fn kuwo_times_become_lrc() {
        let line = |time: &str| KuwoLine {
            line_lyric: "x".into(),
            time: time.into(),
        };
        let lrc = kuwo_lrc(&[line("62.5"), line("bad"), line("3.é")]).unwrap();
        assert_eq!(lrc, "[1:02.5]x\n");
    }
}
