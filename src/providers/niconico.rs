//! NicoNico video through the guest watch API. Free videos expose an HLS audio
//! rendition (standard AES-128 segments) bound to a short lived anonymous
//! cookie; paid, members-only and region locked videos are refused.
//!
//! Collection ids: `series:123`, `mylist:123`; artist ids are user numbers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::{COOKIE, REFERER, SET_COOKIE, USER_AGENT};
use serde_json::{Value, json};
use url::Url;

use crate::cache::Described;
use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, Link, Provider, SearchHit, SearchRequest};
use crate::providers::{ProviderContext, picture};
use crate::types::{
    Codec, Collection, Container, Delivery, EntityKind, MediaSource, ProviderId, TrackInfo,
    VideoSource,
};

const ID: ProviderId = ProviderId::NicoNico;
const SITE: &str = "https://www.nicovideo.jp";
const API: &str = "https://nvapi.nicovideo.jp";
const AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0 Safari/537.36";
const PAGE: usize = 100;
const MAX_PAGES: usize = 10;

pub struct NicoNico {
    http: Http,
    described: Described<Rights>,
}

impl NicoNico {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            described: Described::new(),
        }
    }

    fn frontend(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request
            .header(USER_AGENT, AGENT)
            .header("X-Frontend-ID", "6")
            .header("X-Frontend-Version", "0")
            .header("X-Request-With", SITE)
    }

    async fn api(&self, url: &str, query: &[(&str, &str)]) -> Result<Value> {
        let request = Self::frontend(self.http.get(url).query(query));
        data(self.http.json(ID, request).await?)
    }

    /// Guest watch data of one video.
    async fn watch(&self, id: &str) -> Result<Value> {
        if !is_video_id(id) {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        self.api(
            &format!("{SITE}/api/watch/v3_guest/{id}"),
            &[("actionTrackId", &format!("AAAAAAAAAA_{now}"))],
        )
        .await
        .map_err(|error| match error {
            // The API explains restrictions with a 400 status.
            Error::Unavailable { reason, .. } if reason == "HTTP 400" => {
                Error::denied(ID, "video is restricted or unavailable to guests")
            }
            other => other,
        })
    }

    fn describe(&self, watch: &Value) -> Result<TrackInfo> {
        let track = watch_track(watch)?;
        self.described.keep(&track.id, rights(watch, None));
        Ok(track)
    }

    async fn access(&self, id: &str, rights: &Rights) -> Result<Access> {
        let (video, audio) = &rights.outputs;
        let request = self
            .http
            .post(format!("{API}/v1/watch/{id}/access-rights/hls"));
        let request = Self::frontend(request)
            .query(&[("actionTrackId", &rights.track_id)])
            .header("X-Access-Right-Key", &rights.access_key)
            .json(&json!({"outputs": [[video, audio]]}));
        let (response, _permit) = self.http.dispatch(ID, request).await?;
        let cookie = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .find(|c| c.starts_with("domand_bid="))
            .map(str::to_owned)
            .ok_or_else(|| Error::parse(ID, "no delivery cookie issued"))?;
        let body = self.http.read_body(response).await?;
        let access =
            data(serde_json::from_slice(&body).map_err(|_| Error::parse(ID, "invalid JSON"))?)?;
        Ok(Access {
            url: text(&access["contentUrl"])
                .ok_or_else(|| Error::parse(ID, "missing content URL"))?,
            cookie,
            expires_at: access["expireTime"].as_str().and_then(parse_rfc3339),
        })
    }

    /// Items of a paged listing, following pages until `limit`.
    async fn paged(
        &self,
        url: &str,
        extra: &[(&str, &str)],
        limit: usize,
        items_of: fn(&Value) -> &Value,
    ) -> Result<(Value, Vec<TrackInfo>)> {
        let mut tracks = Vec::new();
        let mut first = Value::Null;
        let size = limit.clamp(1, PAGE);
        for page in 1..=MAX_PAGES {
            let size_text = size.to_string();
            let number = page.to_string();
            let mut query = vec![("pageSize", size_text.as_str()), ("page", &number)];
            query.extend_from_slice(extra);
            let value = self.api(url, &query).await?;
            let items = items_of(&value).as_array().cloned().unwrap_or_default();
            tracks.extend(items.iter().filter_map(listed_track));
            if page == 1 {
                first = value;
            }
            if items.len() < size || tracks.len() >= limit {
                break;
            }
        }
        tracks.truncate(limit);
        Ok((first, tracks))
    }
}

fn data(mut value: Value) -> Result<Value> {
    let status = value["meta"]["status"].as_u64();
    if !matches!(status, Some(200 | 201)) {
        return Err(Error::unavailable(ID, "request refused"));
    }
    let data = value["data"].take();
    if data.is_null() {
        Err(Error::parse(ID, "missing data"))
    } else {
        Ok(data)
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn is_numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_video_id(s: &str) -> bool {
    let digits = ["sm", "nm", "so"]
        .iter()
        .find_map(|p| s.strip_prefix(p))
        .unwrap_or(s);
    is_numeric(digits)
}

fn watch_url(id: &str) -> String {
    format!("{SITE}/watch/{id}")
}

/// Entries of search, user, series, mylist and recommendation listings.
fn listed_track(item: &Value) -> Option<TrackInfo> {
    let v = ["essential", "video", "content"]
        .iter()
        .map(|key| &item[*key])
        .find(|v| v.is_object())
        .unwrap_or(item);
    let id = text(&v["id"]).filter(|id| is_video_id(id))?;
    if v["isPaymentRequired"] == true {
        return None;
    }
    let mut track = TrackInfo::new(ID, &id, watch_url(&id), text(&v["title"])?);
    track.artists = text(&v["owner"]["name"]).into_iter().collect();
    track.duration = v["duration"]
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_secs);
    track.artwork = text(&v["thumbnail"]["largeUrl"]).or_else(|| text(&v["thumbnail"]["url"]));
    track.popularity = v["count"]["view"].as_u64();
    track.official = v["isChannelVideo"] == true;
    Some(track)
}

fn watch_track(data: &Value) -> Result<TrackInfo> {
    let video = &data["video"];
    if video["isDeleted"] == true {
        return Err(Error::NotFound(format!("{ID}: video deleted")));
    }
    let (Some(id), Some(title)) = (text(&video["id"]), text(&video["title"])) else {
        return Err(Error::parse(ID, "incomplete video"));
    };
    let mut track = TrackInfo::new(ID, &id, watch_url(&id), title);
    track.artists = text(&data["owner"]["nickname"])
        .or_else(|| text(&data["channel"]["name"]))
        .into_iter()
        .collect();
    track.duration = video["duration"]
        .as_u64()
        .filter(|d| *d > 0)
        .map(Duration::from_secs);
    let thumbnail = &video["thumbnail"];
    track.artwork = text(&thumbnail["largeUrl"]).or_else(|| text(&thumbnail["url"]));
    track.popularity = video["count"]["view"].as_u64();
    track.official = data["channel"].is_object();
    track.explicit = video["rating"]["isAdult"].as_bool();
    Ok(track)
}

/// Where a video is for as long as its cookie holds.
struct Access {
    url: String,
    cookie: String,
    expires_at: Option<SystemTime>,
}

impl Access {
    /// The playlist at `url`.
    fn source(self, url: String) -> MediaSource {
        let mut source = MediaSource::progressive(ID, url);
        source.delivery = Delivery::Hls;
        source.container = Container::Mp4;
        source.expires_at = self.expires_at;
        source.headers = vec![
            ("User-Agent".into(), AGENT.into()),
            (REFERER.as_str().into(), format!("{SITE}/")),
            ("Cookie".into(), self.cookie),
        ];
        source
    }
}

/// What is needed to request the HLS rendition.
#[derive(Clone)]
struct Rights {
    outputs: (String, String),
    /// Width, height and bits a second of the first.
    picture: [Option<u32>; 3],
    access_key: String,
    track_id: String,
}

/// `wanted` is the most lines of the picture, or `None` for the sound alone.
fn rights(data: &Value, wanted: Option<u32>) -> Result<Rights> {
    let payment = &data["payment"]["video"];
    if ["isPpv", "isAdmission", "isPremium", "isContinuationBenefit"]
        .iter()
        .any(|key| payment[*key] == true)
    {
        return Err(Error::denied(ID, "paid, premium or members-only video"));
    }
    let domand = &data["media"]["domand"];
    let best = |list: &str| {
        domand[list]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["isAvailable"] == true)
            .collect::<Vec<_>>()
    };
    let audio = best("audios")
        .into_iter()
        .max_by_key(|a| a["bitRate"].as_u64())
        .and_then(|a| text(&a["id"]));
    let videos = best("videos");
    let size = |video: &Value| {
        ["width", "height", "bitRate"].map(|key| video[key].as_u64()?.try_into().ok())
    };
    let video = match wanted {
        // The endpoint requires a video output; request the smallest.
        None => videos.last().copied(),
        Some(lines) => {
            let sized = videos.into_iter().map(|video| {
                let mut picture = VideoSource::from(MediaSource::progressive(ID, ""));
                [picture.width, picture.height, picture.bitrate_bps] = size(video);
                (picture, video)
            });
            picture::best(sized.collect(), Some(lines), |(picture, _)| picture).map(|v| v.1)
        }
    };
    let picture = video.map(size).unwrap_or_default();
    let video = video.and_then(|v| text(&v["id"]));
    match (
        audio,
        video,
        text(&domand["accessRightKey"]),
        text(&data["client"]["watchTrackId"]),
    ) {
        (Some(audio), Some(video), Some(access_key), Some(track_id)) => Ok(Rights {
            outputs: (video, audio),
            picture,
            access_key,
            track_id,
        }),
        _ => Err(Error::denied(ID, "no stream offered to guests")),
    }
}

/// URI of the audio rendition in a master playlist.
fn audio_rendition(master: &str, group: &str) -> Option<String> {
    let marker = format!("GROUP-ID=\"{group}\"");
    master
        .lines()
        .filter(|l| l.starts_with("#EXT-X-MEDIA:") && l.contains("TYPE=AUDIO"))
        .find(|l| l.contains(&marker))
        .and_then(|l| l.split_once("URI=\""))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(uri, _)| uri.to_owned())
}

/// `2026-12-05T21:17:24+09:00` to system time.
fn parse_rfc3339(value: &str) -> Option<SystemTime> {
    let number = |from: usize, to: usize| value.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let zone = value
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = if zone == "Z" {
        0
    } else {
        let sign = if zone.starts_with('-') { -1 } else { 1 };
        let hours: i64 = zone.get(1..3)?.parse().ok()?;
        let minutes: i64 = zone.get(4..6)?.parse().ok()?;
        sign * (hours * 3600 + minutes * 60)
    };
    // Days since the unix epoch in the proleptic Gregorian calendar.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second - offset;
    UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
}

fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let video = |id: &str| is_video_id(id).then(|| Link::new(EntityKind::Video, id));
    let list = |kind: &str, id: &str| {
        is_numeric(id).then(|| Link::new(EntityKind::Playlist, format!("{kind}:{id}")))
    };
    if host == "nico.ms" {
        return match segments.as_slice() {
            [id] => video(id),
            _ => None,
        };
    }
    if !matches!(
        host,
        "nicovideo.jp" | "www.nicovideo.jp" | "sp.nicovideo.jp" | "embed.nicovideo.jp"
    ) {
        return None;
    }
    match segments.as_slice() {
        ["watch" | "shorts", id] => video(id),
        ["mylist", id] | ["my" | "user", _, "mylist", id] | ["user", _, "mylist", id, ..] => {
            list("mylist", id)
        }
        ["series", id] | ["user", _, "series", id] => list("series", id),
        ["user", id] | ["user", id, "video"] => {
            is_numeric(id).then(|| Link::new(EntityKind::Artist, *id))
        }
        _ => None,
    }
}

#[async_trait]
impl Provider for NicoNico {
    fn trim(&self) {
        self.described.sweep();
    }

    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            search_albums: false,
            search_artists: false,
            search_playlists: false,
            collections: true,
            audio: true,
            video: true,
            related: true,
            requires_auth: false,
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        if !matches!(request.kind, EntityKind::Track | EntityKind::Video) {
            return Err(Error::Unsupported(format!(
                "{ID} {:?} search",
                request.kind
            )));
        }
        let size = request.limit.clamp(1, PAGE).to_string();
        let value = self
            .api(
                &format!("{API}/v2/search/video"),
                &[
                    ("keyword", &request.query),
                    ("sortKey", "hot"),
                    ("sortOrder", "none"),
                    ("pageSize", &size),
                    ("page", "1"),
                ],
            )
            .await?;
        Ok(value["items"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing items"))?
            .iter()
            .filter_map(listed_track)
            .map(SearchHit::track)
            .collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.describe(&self.watch(id).await?)
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        let invalid = || Error::NotFound(format!("{ID}: invalid collection id"));
        let (url, title, author, tracks, total) = if link.kind == EntityKind::Artist {
            let user = Some(link.id.as_str())
                .filter(|id| is_numeric(id))
                .ok_or_else(invalid)?;
            let (first, tracks) = self
                .paged(
                    &format!("{API}/v3/users/{user}/videos"),
                    &[("sortKey", "viewCount"), ("sortOrder", "desc")],
                    limit,
                    |v| &v["items"],
                )
                .await?;
            let name = tracks.first().and_then(|t| t.artists.first().cloned());
            (
                format!("{SITE}/user/{user}"),
                name.clone(),
                name,
                tracks,
                first["totalCount"].as_u64(),
            )
        } else {
            let (kind, number) = link
                .id
                .split_once(':')
                .filter(|(_, n)| is_numeric(n))
                .ok_or_else(invalid)?;
            match kind {
                "series" => {
                    let (first, tracks) = self
                        .paged(
                            &format!("{API}/v2/series/{number}"),
                            &[],
                            limit,
                            |v| &v["items"],
                        )
                        .await?;
                    let detail = &first["detail"];
                    (
                        format!("{SITE}/series/{number}"),
                        text(&detail["title"]),
                        text(&detail["owner"]["user"]["nickname"])
                            .or_else(|| text(&detail["owner"]["channel"]["name"])),
                        tracks,
                        first["totalCount"].as_u64(),
                    )
                }
                "mylist" => {
                    let (first, tracks) = self
                        .paged(&format!("{API}/v2/mylists/{number}"), &[], limit, |v| {
                            &v["mylist"]["items"]
                        })
                        .await?;
                    let mylist = &first["mylist"];
                    (
                        format!("{SITE}/mylist/{number}"),
                        text(&mylist["name"]),
                        text(&mylist["owner"]["name"]),
                        tracks,
                        mylist["totalItemCount"].as_u64(),
                    )
                }
                _ => return Err(invalid()),
            }
        };
        if tracks.is_empty() {
            return Err(Error::NotFound(format!("{ID}: empty collection")));
        }
        let total = total.map(|t| t as usize);
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: link.id.clone(),
            url,
            title: title.ok_or_else(|| Error::parse(ID, "missing title"))?,
            author,
            artwork: tracks.first().and_then(|t| t.artwork.clone()),
            truncated: total.is_some_and(|t| t > tracks.len()),
            total,
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        let rights = match self.described.take(&track.id) {
            Some(rights) => rights,
            None => rights(&self.watch(&track.id).await?, None)?,
        };
        let access = self.access(&track.id, &rights).await?;
        let master = self.http.get(&access.url).header(USER_AGENT, AGENT);
        let master = master.header(COOKIE, &access.cookie);
        let master = self.http.text(ID, master).await?;
        let audio = &rights.outputs.1;
        let url = audio_rendition(&master, audio)
            .ok_or_else(|| Error::parse(ID, "playlist without audio rendition"))?;
        let mut source = access.source(url);
        source.codec = Codec::Aac;
        source.bitrate_bps = audio
            .rsplit('-')
            .next()
            .and_then(|s| s.strip_suffix("kbps")?.parse::<u32>().ok())
            .map(|k| k * 1000);
        Ok(source)
    }

    async fn resolve_video(
        &self,
        track: &TrackInfo,
        max_height: Option<u32>,
    ) -> Result<VideoSource> {
        let watch = self.watch(&track.id).await?;
        let rights = rights(&watch, Some(max_height.unwrap_or(u32::MAX)))?;
        let access = self.access(&track.id, &rights).await?;
        let url = access.url.clone();
        // It names the one picture and the sound.
        let mut video = VideoSource::from(access.source(url));
        video.codec = picture::codec(&rights.outputs.0);
        [video.width, video.height, video.bitrate_bps] = rights.picture;
        Ok(video)
    }

    async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
        if !is_video_id(&seed.id) {
            return Err(Error::NotFound(format!("{ID}: invalid id")));
        }
        let count = limit.clamp(1, 25).to_string();
        let value = self
            .api(
                &format!("{API}/v1/recommend"),
                &[
                    ("recipeId", "video_watch_recommendation"),
                    ("videoId", &seed.id),
                    ("limit", &count),
                    ("site", "nicovideo"),
                ],
            )
            .await?;
        Ok(value["items"]
            .as_array()
            .ok_or_else(|| Error::parse(ID, "missing items"))?
            .iter()
            .filter(|i| i["contentType"] == "video")
            .filter_map(listed_track)
            .filter(|t| t.id != seed.id)
            .take(limit)
            .collect())
    }

    async fn health(&self) -> Result<()> {
        self.watch("sm9").await.map(|_| ())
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
        for url in [
            "https://www.nicovideo.jp/watch/sm9?ref=x",
            "https://sp.nicovideo.jp/watch/sm9",
            "https://nico.ms/sm9",
        ] {
            assert_eq!(
                link(url),
                Some(Link::new(EntityKind::Video, "sm9")),
                "{url}"
            );
        }
        assert_eq!(
            link("https://www.nicovideo.jp/user/4/mylist/123"),
            Some(Link::new(EntityKind::Playlist, "mylist:123"))
        );
        assert_eq!(
            link("https://www.nicovideo.jp/series/110226"),
            Some(Link::new(EntityKind::Playlist, "series:110226"))
        );
        assert_eq!(
            link("https://www.nicovideo.jp/user/4/video"),
            Some(Link::new(EntityKind::Artist, "4"))
        );
        assert_eq!(link("https://nico.ms/lv123"), None);
    }

    #[test]
    fn parses_rights_and_playlists() {
        let data = json!({
            "payment": {"video": {"isPpv": false}},
            "client": {"watchTrackId": "t"},
            "media": {"domand": {"accessRightKey": "k",
                "audios": [{"id": "audio-aac-64kbps", "isAvailable": true, "bitRate": 64},
                           {"id": "audio-aac-128kbps", "isAvailable": true, "bitRate": 128}],
                "videos": [{"id": "v1080", "isAvailable": false, "width": 1920, "height": 1080},
                           {"id": "v720", "isAvailable": true, "width": 1280, "height": 720},
                           {"id": "v360", "isAvailable": true, "width": 640, "height": 360},
                           {"id": "vlow", "isAvailable": true}]}}
        });
        let found = rights(&data, None).unwrap();
        assert_eq!(found.outputs, ("vlow".into(), "audio-aac-128kbps".into()));
        for (lines, id) in [(u32::MAX, "v720"), (480, "v360")] {
            assert_eq!(rights(&data, Some(lines)).unwrap().outputs.0, id);
        }
        assert!(matches!(
            rights(&json!({"payment": {"video": {"isPremium": true}}}), None),
            Err(Error::AccessDenied { .. })
        ));
        let master =
            "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a1\",URI=\"https://d/a.m3u8?x=1\"\n";
        assert_eq!(
            audio_rendition(master, "a1").as_deref(),
            Some("https://d/a.m3u8?x=1")
        );
        assert_eq!(
            parse_rfc3339("1970-01-02T09:00:00+09:00"),
            Some(UNIX_EPOCH + Duration::from_secs(86_400))
        );
        assert_eq!(
            parse_rfc3339("2000-03-01T00:00:00Z"),
            Some(UNIX_EPOCH + Duration::from_secs(951_868_800))
        );
        let listed = listed_track(&json!({"essential": {
            "id": "sm1", "title": "t", "duration": 99, "owner": {"name": "o"},
            "count": {"view": 3}
        }}))
        .unwrap();
        assert_eq!(listed.artists, ["o"]);
    }

    #[test]
    fn a_description_keeps_what_playing_needs() {
        let provider = NicoNico::new(&ProviderContext::offline());
        let watch = json!({
            "video": {"id": "sm9", "title": "t", "duration": 9},
            "client": {"watchTrackId": "t"},
            "media": {"domand": {"accessRightKey": "k",
                "audios": [{"id": "a", "isAvailable": true, "bitRate": 64}],
                "videos": [{"id": "v", "isAvailable": true}]}}
        });
        let track = provider.describe(&watch).unwrap();
        let kept = provider.described.take(&track.id).unwrap();
        assert_eq!((&*kept.access_key, &*kept.track_id), ("k", "t"));
        assert!(provider.described.take(&track.id).is_none());
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live {
    use super::*;

    #[tokio::test]
    async fn live_metadata_and_audio() {
        let p = NicoNico::new(&ProviderContext {
            http: Http::new(Duration::from_secs(25), 4, 8 << 20, false).unwrap(),
            config: std::sync::Arc::default(),
        });
        let track = p.track("sm9").await.unwrap();
        assert!(track.duration.is_some());
        assert!(
            !p.search(&SearchRequest::tracks("千本桜", 3))
                .await
                .unwrap()
                .is_empty()
        );
        let source = p.resolve_audio(&track).await.unwrap();
        let get = |url: &str| {
            let mut request = p.http.get(url);
            for (name, value) in &source.headers {
                request = request.header(name, value);
            }
            request
        };
        let playlist = p.http.text(ID, get(&source.url)).await.unwrap();
        assert!(playlist.starts_with("#EXTM3U"));
        let segment = playlist
            .lines()
            .find(|l| l.starts_with("https://"))
            .unwrap();
        let request = get(segment).header("Range", "bytes=0-4095");
        let mut response = p.http.send(ID, request).await.unwrap();
        assert!(!response.chunk().await.unwrap().unwrap().is_empty());

        assert!(!p.related(&track, 3).await.unwrap().is_empty());
        let series = p
            .collection(&Link::new(EntityKind::Playlist, "series:110226"), 3)
            .await
            .unwrap();
        assert!(!series.tracks.is_empty());
        let user = p
            .collection(&Link::new(EntityKind::Artist, "4"), 3)
            .await
            .unwrap();
        assert!(!user.tracks.is_empty());
        p.health().await.unwrap();
    }
}
