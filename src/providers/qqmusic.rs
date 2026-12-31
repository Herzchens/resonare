//! QQ Music web endpoints. Metadata is anonymous. Stream keys are only issued
//! to a signed-in session, so audio is advertised only with `qqmusic_cookie`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::{COOKIE, HeaderValue, REFERER, USER_AGENT};
use serde_json::{Value, json};
use url::Url;

use crate::cache::Described;
use crate::config::ResonareConfig;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::ProviderContext;
use crate::types::{Codec, Collection, Container, EntityKind, MediaSource, ProviderId, TrackInfo};

const ID: ProviderId = ProviderId::QqMusic;
const FCG: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const SMARTBOX: &str = "https://c.y.qq.com/splcloud/fcgi-bin/smartbox_new.fcg";
const PLAYLIST: &str = "https://i.y.qq.com/qzone-music/fcg-bin/fcg_ucc_getcdinfo_byids_cp.fcg";
const SITE: &str = "https://y.qq.com/";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const PAGE: usize = 80;

pub struct QqMusic {
    http: Http,
    described: Described<String>,
    config: Arc<ResonareConfig>,
}

impl QqMusic {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
            config: ctx.config.clone(),
        }
    }

    fn cookie(&self) -> Option<&str> {
        self.config
            .credentials
            .qqmusic_cookie
            .as_deref()
            .filter(|c| !c.trim().is_empty())
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let mut request = request.header(USER_AGENT, AGENT).header(REFERER, SITE);
        if let Some(cookie) = self.cookie() {
            let mut value = HeaderValue::from_str(cookie)
                .map_err(|_| Error::auth(ID, "qqmusic_cookie is not a valid header value"))?;
            value.set_sensitive(true);
            request = request.header(COOKIE, value);
        }
        self.http.json(ID, request).await
    }

    /// One `musicu.fcg` module call, returning its `data`.
    async fn call(&self, module: &str, method: &str, param: Value) -> Result<Value> {
        let uin = self.cookie().and_then(cookie_uin).unwrap_or_default();
        let body = json!({
            "comm": {"ct": 24, "cv": 0, "format": "json", "uin": uin},
            "req": {"module": module, "method": method, "param": param},
        });
        let value = self.send(self.http.post(FCG).json(&body)).await?;
        module_data(value)
    }

    /// Full metadata for song mids, preserving order.
    async fn details(&self, mids: &[String]) -> Result<Vec<TrackInfo>> {
        if mids.is_empty() {
            return Ok(Vec::new());
        }
        let data = self
            .call(
                "music.trackInfo.UniformRuleCtrl",
                "CgiGetTrackInfo",
                json!({"mids": mids, "types": vec![0; mids.len()]}),
            )
            .await?;
        let mut found: HashMap<String, TrackInfo> = data["tracks"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing tracks"))?
            .iter()
            .filter_map(track_from)
            .map(|t| (t.id.clone(), t))
            .collect();
        Ok(mids.iter().filter_map(|m| found.remove(m)).collect())
    }

    fn describe(&self, data: &Value) -> Result<TrackInfo> {
        let mut track = track_from(&data["track_info"])
            .ok_or_else(|| Error::NotFound(format!("{ID}: no such song")))?;
        track.language = data["info"]["lan"]["content"][0]["value"]
            .as_str()
            .and_then(language_code)
            .map(str::to_owned);
        self.described.keep(&track.id, media_mid(data));
        Ok(track)
    }

    async fn song(&self, mid: &str) -> Result<Value> {
        self.call(
            "music.pf_song_detail_svr",
            "get_song_detail_yqq",
            json!({"song_mid": mid, "song_type": 0}),
        )
        .await
    }
}

fn module_data(mut value: Value) -> Result<Value> {
    if value["code"] != 0 {
        return Err(Error::unavailable(ID, "request rejected"));
    }
    let code = value["req"]["code"].as_i64();
    match code {
        Some(0) => Ok(value["req"]["data"].take()),
        Some(1000 | 104_009) => Err(Error::auth(ID, "a signed-in session is required")),
        Some(2001) => Err(Error::denied(ID, "request signature required")),
        Some(code) => Err(Error::unavailable(ID, format!("module code {code}"))),
        None => Err(Error::parse(ID, "module response without code")),
    }
}

fn cookie_uin(cookie: &str) -> Option<String> {
    cookie.split(';').find_map(|part| {
        let (name, value) = part.trim().split_once('=')?;
        matches!(name, "uin" | "wxuin").then(|| value.trim_start_matches('o').to_owned())
    })
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_mid(s: &str) -> bool {
    (8..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn album_art(mid: &str) -> Option<String> {
    is_mid(mid).then(|| format!("https://y.gtimg.cn/music/photo_new/T002R500x500M000{mid}.jpg"))
}

fn song_url(mid: &str) -> String {
    format!("{SITE}n/ryqq/songDetail/{mid}")
}

/// Handles current track objects and the legacy playlist shape.
fn track_from(v: &Value) -> Option<TrackInfo> {
    let mid = text(&v["mid"]).or_else(|| text(&v["songmid"]))?;
    let title = text(&v["title"])
        .or_else(|| text(&v["name"]))
        .or_else(|| text(&v["songname"]))?;
    let mut track = TrackInfo::new(ID, &mid, song_url(&mid), title);
    track.artists = v["singer"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| text(&s["name"]))
        .collect();
    track.album = text(&v["album"]["name"]).or_else(|| text(&v["albumname"]));
    let album_mid = text(&v["album"]["pmid"])
        .map(|p| p.split('_').next().unwrap_or("").to_owned())
        .or_else(|| text(&v["album"]["mid"]))
        .or_else(|| text(&v["albummid"]));
    track.artwork = album_mid.as_deref().and_then(album_art);
    track.duration = v["interval"]
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_secs);
    track.official = true;
    Some(track)
}

/// The song page states the vocal language by its Chinese name.
fn language_code(name: &str) -> Option<&'static str> {
    Some(match name {
        "国语" => "zh",
        "粤语" => "yue",
        "闽南语" => "nan",
        "英语" => "en",
        "日语" => "ja",
        "韩语" => "ko",
        "法语" => "fr",
        "德语" => "de",
        "西班牙语" => "es",
        "俄语" => "ru",
        "泰语" => "th",
        "越南语" => "vi",
        _ => return None,
    })
}

fn tracks_from(items: &[Value], field: &str) -> Vec<TrackInfo> {
    items
        .iter()
        .filter_map(|item| track_from(item.get(field).unwrap_or(item)))
        .collect()
}

fn summaries(data: &Value, kind: EntityKind, limit: usize) -> Vec<SearchHit> {
    let (section, path) = if kind == EntityKind::Album {
        ("album", "albumDetail")
    } else {
        ("singer", "singer")
    };
    data[section]["itemlist"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let mid = text(&item["mid"])?;
            Some(SearchHit::Collection(CollectionSummary {
                provider: ID,
                kind,
                url: format!("{SITE}n/ryqq/{path}/{mid}"),
                id: mid,
                title: text(&item["name"])?,
                author: (kind == EntityKind::Album)
                    .then(|| text(&item["singer"]))
                    .flatten(),
                track_count: None,
            }))
        })
        .take(limit)
        .collect()
}

/// Reads the vkey answer for the requested file names, best first.
fn media_from(data: &Value) -> Result<MediaSource> {
    let entries = data["midurlinfo"]
        .as_array()
        .ok_or_else(|| Error::parse(ID, "missing stream info"))?;
    let Some((entry, path)) = entries
        .iter()
        .find_map(|e| Some((e, e["purl"].as_str().filter(|p| !p.is_empty())?)))
    else {
        return Err(Error::denied(
            ID,
            "no stream for this account: VIP, paid, region locked or expired login",
        ));
    };
    let base = data["sip"][0]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("https://dl.stream.qqmusic.qq.com/");
    let base = match base.strip_prefix("http://") {
        Some(rest) => format!("https://{rest}"),
        None => base.to_owned(),
    };
    let url = format!("{}/{path}", base.trim_end_matches('/'));
    let mut source = MediaSource::progressive(ID, url);
    let file = entry["filename"].as_str().unwrap_or("");
    (source.container, source.codec, source.bitrate_bps) = if file.starts_with("M500") {
        (Container::Mp3, Codec::Mp3, Some(128_000))
    } else {
        (Container::Mp4, Codec::Aac, Some(96_000))
    };
    // Stream keys stay valid for about a day; refresh well before that.
    source.expires_at = SystemTime::now().checked_add(Duration::from_secs(3600));
    source.headers = vec![
        ("User-Agent".into(), AGENT.into()),
        ("Referer".into(), SITE.into()),
    ];
    Ok(source)
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    if !matches!(host, "y.qq.com" | "i.y.qq.com" | "i2.y.qq.com") {
        return None;
    }
    let query = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let segments: Vec<&str> = url
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_suffix(".html").unwrap_or(s))
        .collect();
    let (kind, id) = match segments.as_slice() {
        ["n", "ryqq" | "ryqq_v2" | "yqq", section, id, ..] => {
            let kind = match *section {
                "songDetail" | "song" => EntityKind::Track,
                "albumDetail" | "album" => EntityKind::Album,
                "singer" => EntityKind::Artist,
                "playlist" => EntityKind::Playlist,
                _ => return None,
            };
            (kind, (*id).to_owned())
        }
        [.., "playsong"] => (EntityKind::Track, query("songmid")?),
        [.., "taoge" | "playlist"] => (EntityKind::Playlist, query("id")?),
        [.., "album"] => (EntityKind::Album, query("albummid")?),
        [.., "singer"] => (EntityKind::Artist, query("singermid")?),
        _ => return None,
    };
    let valid = if kind == EntityKind::Playlist {
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
    } else {
        is_mid(&id)
    };
    valid.then(|| Link::new(kind, id))
}

fn mid(id: &str) -> Result<&str> {
    if is_mid(id) {
        Ok(id)
    } else {
        Err(Error::NotFound(format!("{ID}: invalid id")))
    }
}

/// The name of a song's audio files.
fn media_mid(data: &Value) -> Result<String> {
    data["track_info"]["file"]["media_mid"]
        .as_str()
        .filter(|m| is_mid(m))
        .map(str::to_owned)
        .ok_or_else(|| Error::denied(ID, "no audio file for this song"))
}

#[async_trait]
impl Provider for QqMusic {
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
            search_playlists: false,
            collections: true,
            audio: self.cookie().is_some(),
            video: false,
            related: false,
            requires_auth: true,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn expand_url(&self, url: &Url) -> Result<Option<Url>> {
        if url.host_str() != Some("c6.y.qq.com") {
            return Ok(None);
        }
        let request = self.http.get(url.as_str()).header(USER_AGENT, AGENT);
        let response = self.http.send(ID, request).await?;
        Ok(Some(response.url().clone()))
    }

    /// Uses the suggestion endpoint, the one search surface that needs no
    /// request signature. It returns only a handful of results.
    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        if request.kind == EntityKind::Playlist {
            return Err(Error::Unsupported(format!("{ID} playlist search")));
        }
        let query = [("key", request.query.as_str()), ("format", "json")];
        let value = self.send(self.http.get(SMARTBOX).query(&query)).await?;
        if value["code"] != 0 {
            return Err(Error::unavailable(ID, "search rejected"));
        }
        let data = &value["data"];
        match request.kind {
            EntityKind::Track | EntityKind::Video => {
                let mids: Vec<String> = data["song"]["itemlist"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| text(&s["mid"]))
                    .take(request.limit)
                    .collect();
                Ok(self
                    .details(&mids)
                    .await?
                    .into_iter()
                    .map(SearchHit::track)
                    .collect())
            }
            kind => Ok(summaries(data, kind, request.limit)),
        }
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.describe(&self.song(mid(id)?).await?)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let page = limit.clamp(1, PAGE);
        let (url, title, author, artwork, mut tracks, total) = match link.kind {
            EntityKind::Album => {
                let id = mid(&link.id)?;
                let mut tracks = Vec::new();
                let mut total = 0;
                while tracks.len() < limit {
                    let data = self
                        .call(
                            "music.musichallAlbum.AlbumSongList",
                            "GetAlbumSongList",
                            json!({"albumMid": id, "begin": tracks.len(), "num": page, "order": 2}),
                        )
                        .await?;
                    total = data["totalNum"].as_u64().unwrap_or_default() as usize;
                    let songs = data["songList"].as_array().cloned().unwrap_or_default();
                    let batch = tracks_from(&songs, "songInfo");
                    if batch.is_empty() {
                        break;
                    }
                    tracks.extend(batch);
                    if tracks.len() >= total {
                        break;
                    }
                }
                (
                    format!("{SITE}n/ryqq/albumDetail/{id}"),
                    tracks.first().and_then(|t| t.album.clone()),
                    tracks.first().and_then(|t| t.artists.first().cloned()),
                    album_art(id),
                    tracks,
                    total,
                )
            }
            EntityKind::Artist => {
                let id = mid(&link.id)?;
                let data = self
                    .call(
                        "music.web_singer_info_svr",
                        "get_singer_detail_info",
                        json!({"sort": 5, "singermid": id, "sin": 0, "num": page}),
                    )
                    .await?;
                let songs = data["songlist"].as_array().cloned().unwrap_or_default();
                let name = text(&data["singer_info"]["name"]);
                (
                    format!("{SITE}n/ryqq/singer/{id}"),
                    name.clone(),
                    name,
                    None,
                    tracks_from(&songs, "songInfo"),
                    data["total_song"].as_u64().unwrap_or_default() as usize,
                )
            }
            EntityKind::Playlist => {
                let id = &link.id;
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(Error::NotFound(format!("{ID}: invalid playlist id")));
                }
                let query = [
                    ("type", "1"),
                    ("json", "1"),
                    ("utf8", "1"),
                    ("onlysong", "0"),
                    ("format", "json"),
                    ("disstid", id.as_str()),
                ];
                let value = self.send(self.http.get(PLAYLIST).query(&query)).await?;
                let list = &value["cdlist"][0];
                if list.is_null() {
                    return Err(Error::NotFound(format!("{ID}: no such public playlist")));
                }
                let songs = list["songlist"].as_array().cloned().unwrap_or_default();
                (
                    format!("{SITE}n/ryqq/playlist/{id}"),
                    text(&list["dissname"]),
                    text(&list["nickname"]).or_else(|| text(&list["nick"])),
                    text(&list["logo"]),
                    tracks_from(&songs, "songInfo"),
                    list["total_song_num"]
                        .as_u64()
                        .or_else(|| list["songnum"].as_u64())
                        .unwrap_or_default() as usize,
                )
            }
            _ => return Err(Error::Unsupported(format!("{ID} collection kind"))),
        };
        if tracks.is_empty() {
            return Err(Error::NotFound(format!("{ID}: empty collection")));
        }
        let total = total.max(tracks.len());
        tracks.truncate(limit);
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: link.id.clone(),
            url,
            title: title.ok_or_else(|| Error::parse(ID, "missing title"))?,
            author,
            artwork,
            truncated: total > tracks.len(),
            total: Some(total),
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        let cookie = self
            .cookie()
            .ok_or_else(|| Error::auth(ID, "qqmusic_cookie is required for streams"))?;
        let uin = cookie_uin(cookie).ok_or_else(|| Error::auth(ID, "cookie has no uin"))?;
        let id = mid(&track.id)?;
        let media = match self.described.take(id) {
            Some(media) => media,
            None => media_mid(&self.song(id).await?)?,
        };
        let files = [format!("M500{media}.mp3"), format!("C400{media}.m4a")];
        let guid = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() % 10_000_000_000)
            .to_string();
        let answer = self
            .call(
                "vkey.GetVkeyServer",
                "CgiGetVkey",
                json!({
                    "guid": guid, "songmid": [id, id], "songtype": [0, 0], "uin": uin,
                    "loginflag": 1, "platform": "20", "filename": files,
                }),
            )
            .await?;
        media_from(&answer)
    }

    async fn health(&self) -> Result<()> {
        self.song("0039MnYb0qxYhV").await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(url: &str) -> Option<Link> {
        parse_link(&Url::parse(url).unwrap())
    }

    #[test]
    fn parses_links() {
        let track = Some(Link::new(EntityKind::Track, "0039MnYb0qxYhV"));
        assert_eq!(
            link("https://y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV"),
            track
        );
        assert_eq!(
            link("https://y.qq.com/n/yqq/song/0039MnYb0qxYhV.html"),
            track
        );
        assert_eq!(
            link("https://i.y.qq.com/v8/playsong.html?songmid=0039MnYb0qxYhV&type=0"),
            track
        );
        assert_eq!(
            link("https://y.qq.com/n/ryqq/albumDetail/000MkMni19ClKG"),
            Some(Link::new(EntityKind::Album, "000MkMni19ClKG"))
        );
        assert_eq!(
            link("https://i.y.qq.com/n2/m/share/details/taoge.html?id=1374105607"),
            Some(Link::new(EntityKind::Playlist, "1374105607"))
        );
        assert_eq!(link("https://y.qq.com/n/ryqq/toplist/3"), None);
    }

    #[test]
    fn parses_tracks_and_codes() {
        let track = track_from(&json!({
            "mid": "0039MnYb0qxYhV", "title": "晴天", "interval": 269,
            "singer": [{"name": "周杰伦"}],
            "album": {"name": "叶惠美", "pmid": "000MkMni19ClKG_5"}
        }))
        .unwrap();
        assert!(track.artwork.unwrap().contains("000MkMni19ClKG.jpg"));
        let legacy = track_from(&json!({
            "songmid": "0039MnYb0qxYhV", "songname": "x", "albumname": "a", "interval": 1
        }))
        .unwrap();
        assert_eq!(legacy.album.as_deref(), Some("a"));
        assert_eq!(language_code("国语"), Some("zh"));
        assert_eq!(cookie_uin("a=1; uin=o0123; b=2").as_deref(), Some("0123"));
        assert!(matches!(
            module_data(json!({"code": 0, "req": {"code": 1000}})),
            Err(Error::Auth { .. })
        ));
    }

    #[test]
    fn builds_streams_only_from_issued_keys() {
        let empty = json!({"midurlinfo": [{"purl": ""}], "sip": []});
        assert!(matches!(
            media_from(&empty),
            Err(Error::AccessDenied { .. })
        ));
        let source = media_from(&json!({
            "sip": ["http://ws.stream.qqmusic.qq.com/"],
            "midurlinfo": [{"purl": "", "filename": "M500a.mp3"},
                           {"purl": "C400a.m4a?vkey=k", "filename": "C400a.m4a"}]
        }))
        .unwrap();
        assert!(
            source
                .url
                .starts_with("https://ws.stream.qqmusic.qq.com/C400a")
        );
        assert_eq!(source.codec, Codec::Aac);
    }

    #[tokio::test]
    async fn audio_needs_a_cookie() {
        let provider = QqMusic::new(&ProviderContext {
            http: Http::new(Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        assert!(!provider.capabilities().audio);
        let track = TrackInfo::new(ID, "0039MnYb0qxYhV", "u", "t");
        assert!(matches!(
            provider.resolve_audio(&track).await,
            Err(Error::Auth { .. })
        ));
    }

    #[test]
    fn a_description_keeps_what_playing_needs() {
        let provider = QqMusic::new(&ProviderContext::offline());
        let song = json!({"track_info": {
            "mid": "0039MnYb0qxYhV", "title": "t", "interval": 9,
            "singer": [{"name": "s"}], "file": {"media_mid": "002202B43Cq4V4"}
        }});
        let track = provider.describe(&song).unwrap();
        let kept = provider.described.take(&track.id);
        assert_eq!(kept.as_deref(), Some("002202B43Cq4V4"));
        assert!(provider.described.take(&track.id).is_none());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_metadata() {
        let p = QqMusic::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: Arc::new(ResonareConfig::default()),
        });
        let hits = p.search(&SearchRequest::tracks("晴天", 4)).await.unwrap();
        assert!(!hits.is_empty());
        let track = p.track("0039MnYb0qxYhV").await.unwrap();
        assert_eq!(track.language.as_deref(), Some("zh"));
        assert!(track.duration.is_some());
        let album = p
            .collection(&Link::new(EntityKind::Album, "000MkMni19ClKG"), 3)
            .await
            .unwrap();
        assert_eq!(album.tracks.len(), 3);
        let playlist = p
            .collection(&Link::new(EntityKind::Playlist, "1374105607"), 3)
            .await
            .unwrap();
        assert!(!playlist.tracks.is_empty());
        let artist = p
            .collection(&Link::new(EntityKind::Artist, "0025NhlN2yWrP4"), 3)
            .await
            .unwrap();
        assert!(!artist.tracks.is_empty());
        p.health().await.unwrap();
    }
}
