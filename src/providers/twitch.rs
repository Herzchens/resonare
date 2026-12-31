//! Twitch through the endpoint its site uses: live channels, videos, clips and
//! collections. Only what an anonymous viewer may watch is played, or the
//! account whose token is configured.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use url::Url;

use crate::error::{Error, Result};
use crate::net::Http;
use crate::provider::{Capabilities, CollectionSummary, Link, Provider, SearchHit, SearchRequest};
use crate::providers::{ProviderContext, picture};
use crate::types::{
    Codec, Collection, Container, Delivery, EntityKind, MediaSource, ProviderId, TrackInfo,
    VideoSource,
};

const ID: ProviderId = ProviderId::Twitch;
const API: &str = "https://gql.twitch.tv/gql";
/// The id of the public site, which every visitor sends.
const CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
/// The most entries one answer may hold.
const PAGE: usize = 100;
/// First path segments of the site that are not channels.
const RESERVED: &[&str] = &[
    "directory",
    "downloads",
    "jobs",
    "p",
    "search",
    "settings",
    "store",
    "subscriptions",
    "turbo",
    "wallet",
    "login",
    "signup",
    "inventory",
    "drops",
    "popout",
    "embed",
    "user",
    "friends",
    "messages",
    "products",
    "team",
    "videos",
    "collections",
];

const CHANNEL: &str = "id login displayName stream{id title previewImageURL(width:640,height:360)}";
const VIDEO: &str =
    "id title lengthSeconds previewThumbnailURL(width:640,height:360) owner{login displayName}";
const CLIP: &str = "slug title durationSeconds thumbnailURL broadcaster{login displayName}";
/// The last argument of an access token, and what is wanted of it.
const ACCESS: &str =
    r#"params:{platform:"web",playerBackend:"mediaplayer",playerType:"site"}){value signature}"#;

pub struct Twitch {
    http: Http,
    account: Option<Account>,
}

/// Who watches. It is told only where the right to watch something is given.
struct Account {
    authorization: HeaderValue,
    /// Twitch does not know the token, or not any more.
    refused: AtomicBool,
}

impl Account {
    fn new(token: &str) -> Option<Self> {
        let mut authorization = HeaderValue::from_str(&format!("OAuth {token}")).ok()?;
        authorization.set_sensitive(true);
        Some(Self {
            authorization,
            refused: AtomicBool::new(false),
        })
    }

    /// What `ask` gets for the account, or for anybody once that is refused.
    async fn or_anybody<T, F: Future<Output = Result<T>>>(
        account: Option<&Self>,
        ask: impl Fn(Option<HeaderValue>) -> F,
    ) -> Result<T> {
        if let Some(account) = account.filter(|a| !a.refused.load(Ordering::Relaxed)) {
            match ask(Some(account.authorization.clone())).await {
                Err(Error::Auth { .. }) => {
                    account.refused.store(true, Ordering::Relaxed);
                    tracing::warn!("Twitch refuses the token of the account; watching without it");
                }
                answer => return answer,
            }
        }
        ask(None).await
    }
}

#[derive(Deserialize)]
struct Answer {
    data: Option<Value>,
    #[serde(default)]
    errors: Vec<Problem>,
}

#[derive(Deserialize)]
struct Problem {
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Channel {
    login: String,
    display_name: Option<String>,
    stream: Option<Stream>,
}

#[derive(Deserialize)]
struct Stream {
    title: Option<String>,
    #[serde(rename = "previewImageURL")]
    preview: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Owner {
    login: String,
    display_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Video {
    id: String,
    title: Option<String>,
    length_seconds: Option<u64>,
    #[serde(rename = "previewThumbnailURL")]
    preview: Option<String>,
    owner: Option<Owner>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Clip {
    slug: String,
    title: Option<String>,
    duration_seconds: Option<u64>,
    #[serde(rename = "thumbnailURL")]
    thumbnail: Option<String>,
    broadcaster: Option<Owner>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct List<T> {
    total_count: Option<usize>,
    // The default of a field of type `Vec<T>` would ask for `T: Default`.
    #[serde(default = "Vec::new")]
    edges: Vec<Edge<T>>,
}

#[derive(Deserialize)]
struct Edge<T> {
    #[serde(alias = "item")]
    node: Option<T>,
}

impl<T> List<T> {
    fn items(self) -> impl Iterator<Item = T> {
        self.edges.into_iter().filter_map(|edge| edge.node)
    }
}

/// What a list of a channel holds.
#[derive(Clone, Copy)]
enum Shelf {
    Videos(Option<&'static str>),
    Clips,
}

impl Shelf {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "videos" => Self::Videos(None),
            "archives" => Self::Videos(Some("ARCHIVE")),
            "highlights" => Self::Videos(Some("HIGHLIGHT")),
            "uploads" => Self::Videos(Some("UPLOAD")),
            "clips" => Self::Clips,
            _ => return None,
        })
    }
}

#[derive(Deserialize)]
struct Access {
    value: String,
    signature: String,
}

/// The part of an access token that says whether it opens anything.
#[derive(Deserialize)]
struct Grant {
    authorization: Option<Authorization>,
    /// The viewer paid for not seeing advertisements.
    #[serde(default)]
    hide_ads: bool,
    #[serde(default)]
    geoblock_reason: String,
    expires: Option<u64>,
}

#[derive(Deserialize)]
struct Authorization {
    #[serde(default)]
    forbidden: bool,
    #[serde(default)]
    reason: String,
}

impl Twitch {
    pub fn new(ctx: &ProviderContext) -> Self {
        Self {
            http: ctx.http.clone(),
            account: ctx
                .config
                .credentials
                .twitch_auth_token
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .and_then(Account::new),
        }
    }

    /// [`ask`](Self::ask), for the right to watch something.
    async fn ask_access<T: DeserializeOwned>(&self, query: &str, variables: &Value) -> Result<T> {
        Account::or_anybody(self.account.as_ref(), |authorization| async move {
            let body = json!({"query": query, "variables": variables});
            let mut request = self.http.post(API).header("Client-Id", CLIENT_ID);
            if let Some(authorization) = authorization {
                request = request.header(AUTHORIZATION, authorization);
            }
            let answer: Answer = self.http.json(ID, request.json(&body)).await?;
            answer.data()
        })
        .await
    }

    async fn ask<T: DeserializeOwned>(&self, query: String, variables: Value) -> Result<T> {
        let body = json!({"query": query, "variables": variables});
        let request = self.http.post(API).header("Client-Id", CLIENT_ID);
        let answer: Answer = self.http.json(ID, request.json(&body)).await?;
        answer.data()
    }

    async fn channel(&self, login: &str) -> Result<Channel> {
        #[derive(Deserialize)]
        struct Data {
            user: Option<Channel>,
        }
        let query = format!("query($id:String!){{user(login:$id){{{CHANNEL}}}}}");
        let data: Data = self.ask(query, json!({"id": login})).await?;
        data.user.ok_or_else(|| missing("channel"))
    }

    /// A video, or the recording of a broadcast that is still `live`.
    async fn video(&self, id: &str, live: bool) -> Result<(MediaSource, Streams)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Data {
            video_playback_access_token: Option<Access>,
        }
        let query = format!("query($id:ID!){{videoPlaybackAccessToken(id:$id,{ACCESS}}}");
        let data: Data = self.ask_access(&query, &json!({"id": id})).await?;
        let access = data.video_playback_access_token;
        let access = access.ok_or_else(|| missing("video"))?;
        let grant = grant(&access)?;
        let path = format!("vod/{id}.m3u8");
        self.playlist(&path, &access, live, &grant).await
    }

    /// The playlist of all renditions.
    async fn playlist(
        &self,
        path: &str,
        access: &Access,
        live: bool,
        grant: &Grant,
    ) -> Result<(MediaSource, Streams)> {
        let mut url = Url::parse("https://usher.ttvnw.net/")
            .and_then(|base| base.join(path))
            .map_err(|_| Error::parse(ID, "invalid address"))?;
        url.query_pairs_mut()
            .append_pair("sig", &access.signature)
            .append_pair("token", &access.value)
            .append_pair("allow_source", "true")
            .append_pair("allow_audio_only", "true");
        let text = match self.http.text(ID, self.http.get(url.as_str())).await {
            Err(Error::AccessDenied { .. }) => {
                return Err(Error::denied(ID, "not open to anonymous viewers"));
            }
            other => other?,
        };
        if audio_playlist(&text).is_none() {
            return Err(Error::parse(ID, "playlist without a stream"));
        }
        Ok((hls(url.into(), live, grant), Streams::Playlist(text)))
    }

    /// What there is of `track`, and how to ask for it. `fields` are those
    /// wanted of the files of a clip.
    async fn streams(&self, track: &TrackInfo, fields: &str) -> Result<(MediaSource, Streams)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Data {
            stream_playback_access_token: Option<Access>,
            user: Option<Broadcaster>,
            clip: Option<Files>,
        }
        #[derive(Deserialize)]
        struct Broadcaster {
            stream: Option<Broadcast>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Broadcast {
            archive_video: Option<Recording>,
        }
        #[derive(Deserialize)]
        struct Recording {
            id: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Files {
            playback_access_token: Option<Access>,
            #[serde(default)]
            video_qualities: Vec<File>,
        }
        let (query, id) = match track.id.split_once('/') {
            None => (
                format!(
                    "query($id:String!){{streamPlaybackAccessToken(channelName:$id,{ACCESS} \
                     user(login:$id){{stream{{archiveVideo{{id}}}}}}}}"
                ),
                track.id.as_str(),
            ),
            Some(("video", id)) => return self.video(id, false).await,
            Some(("clip", slug)) => (
                format!(
                    "query($id:ID!){{clip(slug:$id){{playbackAccessToken({ACCESS} \
                     videoQualities{{{fields}}}}}}}"
                ),
                slug,
            ),
            Some(_) => return Err(missing("video")),
        };
        let data: Data = self.ask_access(&query, &json!({"id": id})).await?;
        if let Some(access) = data.stream_playback_access_token {
            let grant = grant(&access)?;
            let stream = data.user.and_then(|user| user.stream);
            let recording = stream.and_then(|stream| stream.archive_video);
            // Half a minute of advertisements comes before the broadcast, and
            // none before its public recording, some seconds behind it.
            if let Some(recording) = recording.filter(|_| !grant.hide_ads) {
                match self.video(&recording.id, true).await {
                    Ok(found) => return Ok(found),
                    Err(error) => tracing::debug!(%error, "the recording is not public"),
                }
            }
            let path = format!("api/channel/hls/{id}.m3u8");
            return self.playlist(&path, &access, true, &grant).await;
        }
        let files = data.clip.ok_or_else(|| missing("video"))?;
        let access = files.playback_access_token.ok_or_else(|| missing("clip"))?;
        let grant = grant(&access)?;
        let mut source = hls(String::new(), false, &grant);
        source.delivery = Delivery::Progressive;
        source.container = Container::Mp4;
        let mut files = files.video_qualities;
        for url in files.iter_mut().filter_map(|file| file.url.as_mut()) {
            let mut signed = Url::parse(url).map_err(|_| Error::parse(ID, "address of a clip"))?;
            signed
                .query_pairs_mut()
                .append_pair("sig", &access.signature)
                .append_pair("token", &access.value);
            *url = signed.into();
        }
        Ok((source, Streams::Files(files)))
    }
}

impl Answer {
    /// What was asked for. A refused query has data too, with nothing in it:
    /// that is a failure, not the lack of a result.
    fn data<T: DeserializeOwned>(self) -> Result<T> {
        let empty = |data: &Value| {
            let mut fields = data.as_object().into_iter().flatten();
            fields.all(|(_, value)| value.is_null())
        };
        match (self.data, self.errors.into_iter().next()) {
            (Some(data), None) => Some(data),
            (Some(data), Some(_)) if !empty(&data) => Some(data),
            (_, Some(problem)) => return Err(Error::unavailable(ID, problem.message)),
            (None, None) => None,
        }
        .ok_or_else(|| Error::unavailable(ID, "no answer"))
        .and_then(|data| serde_json::from_value(data).map_err(|_| Error::parse(ID, "answer")))
    }
}

enum Streams {
    /// All renditions, as an HLS playlist.
    Playlist(String),
    /// From the largest picture to the smallest, with the same sound.
    Files(Vec<File>),
}

#[derive(Deserialize)]
struct File {
    #[serde(rename = "sourceURL")]
    url: Option<String>,
    /// The lines of the picture.
    quality: Option<String>,
}

fn missing(what: &str) -> Error {
    Error::NotFound(format!("{ID}: no such {what}"))
}

fn grant(access: &Access) -> Result<Grant> {
    let grant: Grant = serde_json::from_str(&access.value)
        .map_err(|e| Error::parse(ID, format!("access token: {e}")))?;
    if let Some(refused) = grant.authorization.as_ref().filter(|a| a.forbidden) {
        return Err(Error::denied(
            ID,
            format!("not playable: {}", refused.reason),
        ));
    }
    if !grant.geoblock_reason.is_empty() {
        return Err(Error::denied(ID, "not available in this region"));
    }
    Ok(grant)
}

fn audio_playlist(master: &str) -> Option<String> {
    let mut streams = Vec::new();
    let mut lines = master.lines();
    while let Some(line) = lines.next() {
        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let url = lines.next().filter(|url| url.starts_with("https://"))?;
            if attributes.contains("VIDEO=\"audio_only\"") {
                return Some(url.to_owned());
            }
            streams.push(url);
        }
    }
    // The list goes from the largest picture to the smallest.
    streams.last().map(|url| (*url).to_owned())
}

fn plain(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Ids are `login` for a live channel, `video/1`, `clip/slug`, `collection/id`
/// and `login/clips` for a list of a channel.
fn parse_link(url: &Url) -> Option<Link> {
    let host = url.host_str()?;
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let clip =
        |slug: &str| plain(slug).then(|| Link::new(EntityKind::Track, format!("clip/{slug}")));
    if host == "clips.twitch.tv" {
        return match segments.as_slice() {
            [slug] if *slug != "embed" => clip(slug),
            _ => None,
        };
    }
    if !matches!(host, "twitch.tv" | "www.twitch.tv" | "m.twitch.tv") {
        return None;
    }
    let video = |id: &str| number(id).then(|| Link::new(EntityKind::Track, format!("video/{id}")));
    match segments.as_slice() {
        ["videos", id] => video(id),
        ["collections", id] if plain(id) => {
            Some(Link::new(EntityKind::Playlist, format!("collection/{id}")))
        }
        [login, ..] if RESERVED.contains(login) || !plain(login) => None,
        [_, "clip", slug] => clip(slug),
        [_, "video" | "v", id] => video(id),
        [login] => Some(Link::new(EntityKind::Track, login.to_lowercase())),
        [login, list @ ("videos" | "clips")] => {
            let filter = url.query_pairs().find(|(key, _)| key == "filter");
            let filter = filter.as_ref().map(|(_, value)| value.as_ref());
            let list = filter
                .filter(|name| *list == "videos" && Shelf::named(name).is_some())
                .unwrap_or(list);
            let id = format!("{}/{list}", login.to_lowercase());
            Some(Link::new(EntityKind::Artist, id))
        }
        _ => None,
    }
}

fn text(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn name(owner: Option<Owner>) -> Vec<String> {
    let owner = owner.map(|o| text(o.display_name).unwrap_or(o.login));
    owner.into_iter().collect()
}

fn live(channel: Channel) -> Option<TrackInfo> {
    let stream = channel.stream?;
    let author = text(channel.display_name).unwrap_or_else(|| channel.login.clone());
    let url = format!("https://www.twitch.tv/{}", channel.login);
    let title = text(stream.title).unwrap_or_else(|| author.clone());
    let mut track = TrackInfo::new(ID, channel.login, url, title);
    track.artists = vec![author];
    track.artwork = stream.preview;
    track.live = true;
    Some(track)
}

fn video(video: Video) -> TrackInfo {
    let url = format!("https://www.twitch.tv/videos/{}", video.id);
    let title = text(video.title).unwrap_or_else(|| format!("Video {}", video.id));
    let mut track = TrackInfo::new(ID, format!("video/{}", video.id), url, title);
    track.artists = name(video.owner);
    track.duration = video
        .length_seconds
        .filter(|s| *s > 0)
        .map(Duration::from_secs);
    track.artwork = video.preview;
    track
}

fn clip(clip: Clip) -> TrackInfo {
    let url = format!("https://clips.twitch.tv/{}", clip.slug);
    let title = text(clip.title).unwrap_or_else(|| "Clip".into());
    let mut track = TrackInfo::new(ID, format!("clip/{}", clip.slug), url, title);
    track.artists = name(clip.broadcaster);
    track.duration = clip
        .duration_seconds
        .filter(|s| *s > 0)
        .map(Duration::from_secs);
    track.artwork = clip.thumbnail;
    track
}

fn hls(url: String, live: bool, grant: &Grant) -> MediaSource {
    let mut source = MediaSource::progressive(ID, url);
    source.delivery = Delivery::Hls;
    source.codec = Codec::Aac;
    source.seekable = !live;
    let expires = grant.expires.map(Duration::from_secs);
    source.expires_at = expires.and_then(|at| UNIX_EPOCH.checked_add(at));
    source
}

#[async_trait]
impl Provider for Twitch {
    fn id(&self) -> ProviderId {
        ID
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            search_artists: true,
            collections: true,
            audio: true,
            video: true,
            ..Capabilities::default()
        }
    }

    fn parse_url(&self, url: &Url) -> Option<Link> {
        parse_link(url)
    }

    /// Tracks are channels that are live and videos; artists are channels.
    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        #[derive(Deserialize)]
        struct Data {
            live: Option<Found>,
            recorded: Option<Found>,
        }
        #[derive(Deserialize)]
        struct Found {
            channels: Option<List<Channel>>,
            videos: Option<List<Video>>,
        }
        let videos = match request.kind {
            EntityKind::Track | EntityKind::Video => format!(
                r#"recorded:searchFor(userQuery:$q,platform:"web",target:{{index:VOD,limit:$n}})
                {{videos{{edges{{item{{...on Video{{{VIDEO}}}}}}}}}}}"#
            ),
            EntityKind::Artist => String::new(),
            EntityKind::Album | EntityKind::Playlist => {
                return Err(Error::Unsupported(format!("{ID} playlists")));
            }
        };
        let query = format!(
            r#"query($q:String!,$n:Int!){{
            live:searchFor(userQuery:$q,platform:"web",target:{{index:CHANNEL,limit:$n}})
            {{channels{{edges{{item{{...on User{{{CHANNEL}}}}}}}}}}} {videos}}}"#
        );
        let variables = json!({"q": request.query, "n": request.limit.min(PAGE)});
        let data: Data = self.ask(query, variables).await?;
        let channels = data.live.and_then(|found| found.channels);
        let channels = channels.into_iter().flat_map(List::items);
        if request.kind == EntityKind::Artist {
            let hits = channels.map(|channel| {
                SearchHit::Collection(CollectionSummary {
                    provider: ID,
                    kind: EntityKind::Artist,
                    url: format!("https://www.twitch.tv/{}/videos", channel.login),
                    title: text(channel.display_name).unwrap_or_else(|| channel.login.clone()),
                    id: format!("{}/videos", channel.login),
                    author: None,
                    track_count: None,
                })
            });
            return Ok(hits.take(request.limit).collect());
        }
        let videos = data.recorded.and_then(|found| found.videos);
        let videos = videos.into_iter().flat_map(List::items).map(video);
        // In turns, as either could fill the list.
        let (mut channels, mut videos) = (channels.filter_map(live), videos.fuse());
        let hits = std::iter::from_fn(|| {
            let pair = [channels.next(), videos.next()];
            pair.iter().any(Option::is_some).then_some(pair)
        })
        .flatten()
        .flatten();
        Ok(hits.take(request.limit).map(SearchHit::track).collect())
    }

    async fn track(&self, id: &str) -> Result<TrackInfo> {
        #[derive(Deserialize)]
        struct Data {
            video: Option<Video>,
            clip: Option<Clip>,
        }
        match id.split_once('/') {
            None => live(self.channel(id).await?)
                .ok_or_else(|| Error::NotFound(format!("{ID}: {id} is not live"))),
            Some(("video", id)) => {
                let query = format!("query($id:ID!){{video(id:$id){{{VIDEO}}}}}");
                let data: Data = self.ask(query, json!({"id": id})).await?;
                data.video.map(video).ok_or_else(|| missing("video"))
            }
            Some(("clip", slug)) => {
                let query = format!("query($id:ID!){{clip(slug:$id){{{CLIP}}}}}");
                let data: Data = self.ask(query, json!({"id": slug})).await?;
                data.clip.map(clip).ok_or_else(|| missing("clip"))
            }
            Some(_) => Err(missing("video")),
        }
    }

    async fn collection(&self, link: &Link, limit: usize) -> Result<Collection> {
        #[derive(Deserialize)]
        struct Data {
            collection: Option<Named>,
            user: Option<Shelves>,
        }
        #[derive(Deserialize)]
        struct Named {
            title: Option<String>,
            owner: Option<Owner>,
            items: Option<List<Video>>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Shelves {
            login: String,
            display_name: Option<String>,
            videos: Option<List<Video>>,
            clips: Option<List<Clip>>,
        }
        let count = limit.min(PAGE);
        let (first, second) = link.id.split_once('/').ok_or_else(|| missing("list"))?;
        if first == "collection" {
            let query = format!(
                "query($id:ID!,$n:Int!){{collection(id:$id){{title owner{{login displayName}} \
                 items(first:$n){{totalCount edges{{node{{...on Video{{{VIDEO}}}}}}}}}}}}}"
            );
            let data: Data = self.ask(query, json!({"id": second, "n": count})).await?;
            let found = data.collection.ok_or_else(|| missing("collection"))?;
            let total = found.items.as_ref().and_then(|items| items.total_count);
            let items = found.items.into_iter().flat_map(List::items);
            let tracks: Vec<TrackInfo> = items.map(video).take(limit).collect();
            return Ok(Collection {
                provider: ID,
                kind: link.kind,
                id: link.id.clone(),
                url: format!("https://www.twitch.tv/collections/{second}"),
                title: text(found.title).unwrap_or_else(|| "Collection".into()),
                author: name(found.owner).pop(),
                artwork: None,
                truncated: total.is_some_and(|total| total > tracks.len()),
                total,
                tracks,
            });
        }
        let shelf = Shelf::named(second).ok_or_else(|| missing("list"))?;
        let (list, kind) = match shelf {
            Shelf::Videos(kind) => (
                format!("videos(first:$n,type:$type){{totalCount edges{{node{{{VIDEO}}}}}}}"),
                kind,
            ),
            Shelf::Clips => (
                format!("clips(first:$n,criteria:{{period:ALL_TIME}}){{edges{{node{{{CLIP}}}}}}}"),
                None,
            ),
        };
        // A declared variable has to be used.
        let of_type = if matches!(shelf, Shelf::Videos(_)) {
            ",$type:BroadcastType"
        } else {
            ""
        };
        let query = format!(
            "query($id:String!,$n:Int!{of_type}){{user(login:$id){{login displayName {list}}}}}"
        );
        let variables = json!({"id": first, "n": count, "type": kind});
        let data: Data = self.ask(query, variables).await?;
        let user = data.user.ok_or_else(|| missing("channel"))?;
        let total = user.videos.as_ref().and_then(|videos| videos.total_count);
        let mut tracks: Vec<TrackInfo> = user
            .videos
            .into_iter()
            .flat_map(List::items)
            .map(video)
            .chain(user.clips.into_iter().flat_map(List::items).map(clip))
            .collect();
        tracks.truncate(limit);
        let author = text(user.display_name).unwrap_or_else(|| user.login.clone());
        let (path, filter) = match shelf {
            Shelf::Videos(Some(_)) => ("videos", format!("?filter={second}")),
            _ => (second, String::new()),
        };
        Ok(Collection {
            provider: ID,
            kind: link.kind,
            id: link.id.clone(),
            url: format!("https://www.twitch.tv/{}/{path}{filter}", user.login),
            title: format!("{author}: {second}"),
            author: Some(author),
            artwork: None,
            truncated: total.map_or(tracks.len() >= count, |total| total > tracks.len()),
            total,
            tracks,
        })
    }

    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        let (mut source, streams) = self.streams(track, "sourceURL").await?;
        let url = match streams {
            Streams::Playlist(master) => audio_playlist(&master),
            Streams::Files(files) => files.into_iter().filter_map(|f| f.url).next_back(),
        };
        source.url = url.ok_or_else(|| Error::parse(ID, "clip without a file"))?;
        Ok(source)
    }

    async fn resolve_video(
        &self,
        track: &TrackInfo,
        max_height: Option<u32>,
    ) -> Result<VideoSource> {
        let (source, streams) = self.streams(track, "sourceURL quality").await?;
        let all = match streams {
            Streams::Playlist(master) => picture::variants(&master, &source),
            Streams::Files(files) => {
                let video = |file: File| {
                    let mut video = VideoSource::from(source.clone());
                    video.url = file.url?;
                    video.height = file.quality.and_then(|lines| lines.parse().ok());
                    Some(video)
                };
                files.into_iter().filter_map(video).collect()
            }
        };
        picture::best(all, max_height, |video| video).ok_or_else(|| Error::NotPlayable {
            provider: ID,
            found: "a stream without a picture".into(),
        })
    }

    /// Whether links play. Twitch refuses searches at times, and links do not
    /// need any.
    async fn health(&self) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Data {
            stream_playback_access_token: Option<Access>,
        }
        // A channel need not be live for that.
        let query =
            format!("query($id:String!){{streamPlaybackAccessToken(channelName:$id,{ACCESS}}}");
        let data: Data = self.ask_access(&query, &json!({"id": "twitch"})).await?;
        let access = data.stream_playback_access_token;
        access.map(|_| ()).ok_or_else(|| missing("channel"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_that_is_refused_does_not_end_the_music() {
        let account = Account::new("secret").unwrap();
        assert!(!format!("{:?}", account.authorization).contains("secret"));
        let asked = std::cell::RefCell::new(Vec::new());
        let ask = |authorization: Option<HeaderValue>| {
            asked.borrow_mut().push(authorization.is_some());
            std::future::ready(match authorization {
                Some(_) => Err(Error::auth(ID, "HTTP 401")),
                None => Ok(()),
            })
        };
        for _ in 0..2 {
            Account::or_anybody(Some(&account), &ask).await.unwrap();
        }
        // It is not tried again.
        assert_eq!(asked.take(), [true, false, false]);
        Account::or_anybody(None, &ask).await.unwrap();
        assert_eq!(asked.take(), [false]);

        // Anything else is not the fault of the token.
        let account = Account::new("secret").unwrap();
        let failed = Account::or_anybody(Some(&account), |_| {
            std::future::ready(Err::<(), _>(Error::unavailable(ID, "down")))
        });
        assert!(matches!(failed.await, Err(Error::Unavailable { .. })));
        assert!(!account.refused.load(Ordering::Relaxed));
    }

    #[test]
    fn parses_links() {
        let link = |url: &str| parse_link(&Url::parse(url).unwrap()).map(|l| (l.kind, l.id));
        let (track, list) = (EntityKind::Track, EntityKind::Artist);
        for (url, kind, id) in [
            ("https://www.twitch.tv/LofiGirl", track, "lofigirl"),
            ("https://m.twitch.tv/lofigirl?x=1", track, "lofigirl"),
            (
                "https://www.twitch.tv/videos/1990742383?t=1h",
                track,
                "video/1990742383",
            ),
            ("https://www.twitch.tv/a_b/video/12", track, "video/12"),
            (
                "https://clips.twitch.tv/Some-Slug_1",
                track,
                "clip/Some-Slug_1",
            ),
            ("https://www.twitch.tv/abc/clip/Slug", track, "clip/Slug"),
            (
                "https://www.twitch.tv/collections/x-Y",
                EntityKind::Playlist,
                "collection/x-Y",
            ),
            ("https://www.twitch.tv/abc/videos", list, "abc/videos"),
            (
                "https://www.twitch.tv/abc/videos?filter=highlights&sort=time",
                list,
                "abc/highlights",
            ),
            (
                "https://www.twitch.tv/abc/clips?filter=clips&range=7d",
                list,
                "abc/clips",
            ),
        ] {
            assert_eq!(link(url), Some((kind, id.to_owned())), "{url}");
        }
        for url in [
            "https://www.twitch.tv/",
            "https://www.twitch.tv/directory",
            "https://www.twitch.tv/videos/abc",
            "https://www.twitch.tv/abc/about",
            "https://clips.twitch.tv/embed",
            "https://twitch.tv.example.com/abc",
        ] {
            assert_eq!(link(url), None, "{url}");
        }
    }

    #[test]
    fn a_refused_query_is_not_an_empty_result() {
        let data = |answer: Value| {
            let answer: Answer = serde_json::from_value(answer).unwrap();
            answer.data::<Value>()
        };
        let refusal = json!([{"message": "failed integrity check", "path": ["live"]}]);
        let refused = data(json!({"errors": refusal, "data": {"live": null, "recorded": null}}));
        assert!(
            matches!(&refused, Err(Error::Unavailable { reason, .. }) if reason.contains("integrity")),
            "{refused:?}"
        );
        assert!(data(json!({"errors": refusal, "data": null})).is_err());
        // Half an answer is one, and so is a channel that does not exist.
        assert!(data(json!({"errors": refusal, "data": {"live": null, "recorded": {}}})).is_ok());
        assert!(data(json!({"data": {"user": null}})).is_ok());
    }

    #[test]
    fn takes_the_audio_or_the_smallest_picture() {
        let entry = |name: &str| format!("#EXT-X-STREAM-INF:VIDEO=\"{name}\"\nhttps://h/{name}\n");
        let pictures = format!("#EXTM3U\n{}{}", entry("chunked"), entry("160p30"));
        assert_eq!(
            audio_playlist(&pictures).as_deref(),
            Some("https://h/160p30")
        );
        let all = format!("{}{}", entry("audio_only"), pictures);
        assert_eq!(
            audio_playlist(&all).as_deref(),
            Some("https://h/audio_only")
        );
        assert_eq!(audio_playlist("#EXTM3U\n"), None);
    }

    #[test]
    fn refuses_what_a_token_does_not_open() {
        let access = |value: &str| Access {
            value: value.into(),
            signature: String::new(),
        };
        let open =
            r#"{"authorization":{"forbidden":false,"reason":""},"geoblock_reason":"","expires":5}"#;
        assert_eq!(grant(&access(open)).unwrap().expires, Some(5));
        for closed in [
            r#"{"authorization":{"forbidden":true,"reason":"SUB_ONLY"}}"#,
            r#"{"geoblock_reason":"US"}"#,
        ] {
            assert!(matches!(
                grant(&access(closed)),
                Err(Error::AccessDenied { .. })
            ));
        }
    }

    #[test]
    fn only_live_channels_are_tracks() {
        let channel = |stream| Channel {
            login: "a".into(),
            display_name: Some("A".into()),
            stream,
        };
        assert!(live(channel(None)).is_none());
        let on = live(channel(Some(Stream {
            title: Some(" On ".into()),
            preview: None,
        })))
        .unwrap();
        assert!(on.live && on.duration.is_none());
        assert_eq!(
            (on.title.as_str(), on.artists),
            ("On", vec!["A".to_owned()])
        );
    }
}

#[cfg(all(test, feature = "live-tests"))]
mod live_tests {
    use super::*;
    use crate::{MatchMode, Resonare, ResonareConfig};

    /// Says so whether or not Twitch takes searches just then.
    #[tokio::test]
    async fn live_health_needs_no_search() {
        let engine = Resonare::new(ResonareConfig {
            providers: vec![ID],
            ..ResonareConfig::default()
        })
        .unwrap();
        engine.health_check(ID).await.unwrap();
    }

    /// Of whoever broadcasts music now, somebody has a public recording.
    #[tokio::test]
    async fn live_broadcasts_are_heard_from_their_recording() {
        #[derive(Debug, Deserialize)]
        struct Data {
            game: Value,
        }
        let engine = Resonare::new(ResonareConfig {
            providers: vec![ID],
            ..ResonareConfig::default()
        })
        .unwrap();
        let provider = Twitch::new(&ProviderContext {
            http: engine.http().clone(),
            config: ResonareConfig::default().into(),
        });
        let query =
            "query{game(name:\"Music\"){streams(first:10){edges{node{broadcaster{login}}}}}}";
        let data: Data = provider.ask(query.into(), json!({})).await.unwrap();
        let mut recorded = 0;
        for edge in data.game["streams"]["edges"].as_array().unwrap() {
            let login = edge["node"]["broadcaster"]["login"].as_str().unwrap();
            let track = provider.track(login).await.unwrap();
            let began = std::time::Instant::now();
            let source = provider.resolve_audio(&track).await.unwrap();
            assert!(!source.seekable);
            let recording = !source.host().contains("playlist");
            println!(
                "{login} {} {:?} {recording}",
                source.host(),
                began.elapsed()
            );
            recorded += u32::from(recording);
        }
        assert!(recorded > 0);
    }

    #[tokio::test]
    async fn live_search_lists_and_audio() {
        let engine = Resonare::new(ResonareConfig {
            providers: vec![ID],
            request_timeout_ms: 15_000,
            search_timeout_ms: 15_000,
            ..ResonareConfig::default()
        })
        .unwrap();
        let provider = Twitch::new(&ProviderContext {
            http: engine.http().clone(),
            config: ResonareConfig::default().into(),
        });
        let hits = provider
            .search(&SearchRequest::tracks("lofi", 20))
            .await
            .unwrap();
        let tracks: Vec<_> = hits.into_iter().filter_map(SearchHit::into_track).collect();
        let on = tracks.iter().find(|t| t.live).unwrap();
        let recorded = tracks.iter().find(|t| !t.live).unwrap();
        let mut play = vec![on.clone(), recorded.clone()];
        for list in [
            "monstercat/videos",
            "monstercat/highlights",
            "monstercat/clips",
            "collection/UdiPMoGIxhfwHg",
        ] {
            let link = Link::new(EntityKind::Artist, list);
            let found = provider.collection(&link, 5).await.unwrap();
            println!(
                "{} | {} | {:?} {}",
                found.title, found.url, found.total, found.truncated
            );
            assert!(!found.tracks.is_empty(), "{list}");
            play.push(found.tracks[0].clone());
        }
        for track in play {
            let same = provider.track(&track.id).await.unwrap();
            assert_eq!(same.title, track.title);
            let source = engine
                .resolve_audio(&track, MatchMode::Strict, &[])
                .await
                .unwrap()
                .source;
            println!(
                "{} | {:?} | {:?} {}",
                track.id,
                track.duration,
                source.delivery,
                source.host()
            );
        }
        assert!(provider.track("video/1").await.is_err());
    }
}
