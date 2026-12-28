//! Metadata operations: search, single items, collections and radio queues.

use std::collections::HashSet;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use super::client::{MUSIC, Profile, VISIONOS, WEB};
use super::parse::{self, Item};
use super::player::{self, Playability};
use super::session::Shared;
use super::urls;
use crate::error::{Error, Result};
use crate::matching::{self, Identity, Verdict};
use crate::provider::{Link, SearchHit, SearchRequest};
use crate::types::{Collection, EntityKind, ProviderId, TrackInfo};

const MAX_QUERY_CHARS: usize = 300;
const MAX_PAGES: usize = 100;
const MAX_RADIO_PAGES: usize = 4;

// Search filter tokens of the web clients.
const WEB_VIDEOS: &str = "EgIQAQ==";
const WEB_PLAYLISTS: &str = "EgIQAw==";
const MUSIC_SONGS: &str = "EgWKAQIIAWoMEA4QChADEAQQCRAF";
const MUSIC_VIDEOS: &str = "EgWKAQIQAWoMEA4QChADEAQQCRAF";
const MUSIC_ALBUMS: &str = "EgWKAQIYAWoMEA4QChADEAQQCRAF";
const MUSIC_PLAYLISTS: &str = "EgeKAQQoAEABagwQDhAKEAMQBBAJEAU=";

fn is_music(provider: ProviderId) -> bool {
    provider == ProviderId::YouTubeMusic
}

fn profile(music: bool) -> &'static Profile {
    if music { &MUSIC } else { &WEB }
}

/// Composes decomposed input (common from some keyboards for Vietnamese and
/// Japanese), drops control characters and bounds the length.
pub(super) fn clean_query(query: &str) -> String {
    let composed: String = query
        .nfc()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = composed.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_QUERY_CHARS).collect()
}

/// An empty result is only trusted when the reply has a recognised layout.
fn check_layout(provider: ProviderId, response: &Value) -> Result<()> {
    let known = [
        "sectionListRenderer",
        "musicShelfRenderer",
        "itemSectionRenderer",
        "richGridRenderer",
        "messageRenderer",
    ]
    .iter()
    .any(|key| parse::find(response, key).is_some());
    if known {
        Ok(())
    } else {
        Err(Error::parse(provider, "unrecognised search layout"))
    }
}

fn select(
    provider: ProviderId,
    response: &Value,
    kind: EntityKind,
    limit: usize,
) -> Vec<SearchHit> {
    let mut seen = HashSet::new();
    parse::items(provider, response)
        .into_iter()
        .filter_map(|item| match (kind, item) {
            (EntityKind::Track | EntityKind::Video, Item::Track(track)) => seen
                .insert(track.id.clone())
                .then_some(SearchHit::Track(track)),
            (wanted, Item::Collection(summary)) if wanted == summary.kind => seen
                .insert(summary.id.clone())
                .then_some(SearchHit::Collection(summary)),
            _ => None,
        })
        .take(limit)
        .collect()
}

/// The filtered searches to try, in order, until one finds something.
///
/// A filtered music search can answer "No results" for a query that has some,
/// independently per request (measured from a server host, where about every
/// other one did; the same request repeated then succeeds). So the preferred
/// filter is asked twice before a weaker one.
fn attempts(music: bool, kind: EntityKind) -> Option<&'static [&'static str]> {
    Some(match (music, kind) {
        (false, EntityKind::Track | EntityKind::Video) => &[WEB_VIDEOS],
        (false, EntityKind::Playlist) => &[WEB_PLAYLISTS],
        // Songs are catalogue audio; videos cover what has no song entry.
        (true, EntityKind::Track) => &[MUSIC_SONGS, MUSIC_SONGS, MUSIC_VIDEOS],
        (true, EntityKind::Video) => &[MUSIC_VIDEOS, MUSIC_VIDEOS],
        (true, EntityKind::Album) => &[MUSIC_ALBUMS, MUSIC_ALBUMS],
        (true, EntityKind::Playlist) => &[MUSIC_PLAYLISTS, MUSIC_PLAYLISTS],
        _ => return None,
    })
}

pub(super) async fn expect_search(shared: &Shared, provider: ProviderId) -> Result<()> {
    shared
        .connect(provider, profile(is_music(provider)).host)
        .await
}

/// Keeps the connections of searches and of streams open.
pub(super) async fn keep_open(shared: &Shared, provider: ProviderId) -> Result<()> {
    let search = profile(is_music(provider)).host;
    shared.keep_open(search).await?;
    if search != VISIONOS.host {
        shared.keep_open(VISIONOS.host).await?;
    }
    Ok(())
}

pub(super) async fn search(
    shared: &Shared,
    provider: ProviderId,
    request: &SearchRequest,
) -> Result<Vec<SearchHit>> {
    let music = is_music(provider);
    let Some(filters) = attempts(music, request.kind) else {
        return Err(Error::Unsupported(format!(
            "{provider} {:?} search",
            request.kind
        )));
    };
    let query = clean_query(&request.query);
    if query.is_empty() || request.limit == 0 {
        return Ok(Vec::new());
    }
    for filter in filters {
        let body = json!({ "query": query, "params": filter });
        let response = shared
            .call(provider, profile(music), "search", body, None, false)
            .await?;
        let hits = select(provider, &response, request.kind, request.limit);
        if !hits.is_empty() {
            return Ok(hits);
        }
        check_layout(provider, &response)?;
    }
    Ok(Vec::new())
}

/// Songs that YouTube Music offers while somebody types, four times as fast as
/// it searches. Only entries of its catalogue count, and only those that the
/// name and the performers already say are `wanted`; the reply that gives the
/// length is the one a stream is made from.
pub(super) async fn guess(
    shared: &Shared,
    provider: ProviderId,
    wanted: &TrackInfo,
) -> Result<Vec<TrackInfo>> {
    let (Some(first), Some(duration)) = (wanted.artists.first(), wanted.duration) else {
        return Ok(Vec::new());
    };
    if !is_music(provider) {
        return Ok(Vec::new());
    }
    let mut offers: FuturesUnordered<_> = inputs(wanted, first)
        .into_iter()
        .map(|input| offered(shared, provider, input))
        .collect();
    let identity = Identity::new(wanted);
    let mut fault = None;
    let likely = loop {
        match offers.next().await {
            Some(Ok(songs)) => {
                if let Some(likely) = likely(&identity, duration, songs) {
                    break likely;
                }
            }
            Some(Err(error)) => fault = Some(error),
            None => return fault.map_or(Ok(Vec::new()), Err),
        }
    };
    drop(offers);
    let described = player_metadata(shared, provider, &likely.id).await?;
    Ok(vec![TrackInfo {
        duration: described.duration,
        live: described.live,
        artwork: described.artwork.or(likely.artwork),
        ..likely
    }])
}

/// What somebody who looks for `wanted` might type. What stands in brackets is
/// seldom typed, and nothing is offered for it.
fn inputs(wanted: &TrackInfo, performer: &str) -> Vec<String> {
    let name = matching::parsed(wanted);
    let both = format!("{performer} {}", name.core);
    [name.core, both]
        .into_iter()
        .chain(name.aliases.into_iter().next())
        .map(|input| clean_query(&input))
        .filter(|input| !input.is_empty())
        .collect()
}

/// The first of `songs` that is the wanted one by all that is known about it. An
/// offer does not say how long it is, so that is not held against it.
fn likely(identity: &Identity, wanted: Duration, songs: Vec<TrackInfo>) -> Option<TrackInfo> {
    songs.into_iter().find(|song| {
        let mut song = song.clone();
        song.duration = Some(wanted);
        identity.assess(&Identity::of(song)).verdict == Verdict::Same
    })
}

async fn offered(shared: &Shared, provider: ProviderId, input: String) -> Result<Vec<TrackInfo>> {
    let body = json!({ "input": input });
    let response = shared
        .call(
            provider,
            &MUSIC,
            "music/get_search_suggestions",
            body,
            None,
            false,
        )
        .await?;
    Ok(parse::songs(&response))
}

async fn next(shared: &Shared, provider: ProviderId, music: bool, body: Value) -> Result<Value> {
    shared
        .call(provider, profile(music), "next", body, None, false)
        .await
}

/// Tracks of the queue panel of a `next` reply, without suggestions.
fn queue(provider: ProviderId, response: &Value) -> Vec<TrackInfo> {
    response
        .pointer("/contents/twoColumnWatchNextResults/playlist")
        .or_else(|| parse::find(response, "playlistPanelRenderer"))
        .or_else(|| parse::find(response, "playlistPanelContinuation"))
        .map(|panel| parse::tracks(provider, panel))
        .unwrap_or_default()
}

/// What kind of upload `id` is by the queue of a `next` reply.
fn upload_kind<'a>(response: &'a Value, id: &str) -> Option<&'a str> {
    let mut kind = None;
    parse::walk(response, &mut |key, value| {
        if key == "playlistPanelVideoRenderer" && kind.is_none() && value["videoId"] == id {
            kind = parse::find(value, "musicVideoType").and_then(Value::as_str);
        }
        false
    });
    kind
}

/// Sends a request to an endpoint of YouTube Music.
type Ask<'a> = dyn Fn(&'static str, Value) -> BoxFuture<'a, Result<Value>> + Sync + 'a;

fn radio(id: &str) -> Value {
    json!({ "videoId": id, "playlistId": format!("RDAMVM{id}"), "isAudioOnly": true })
}

/// The start of the radio of `seed` at YouTube Music and the entry it is of.
/// What follows a music video is music videos, with everything in them that is
/// not music, so the radio of the song itself is preferred. `known` has the
/// song of a video that was looked up before. `None` if `seed` is no music, which
/// is only asked where `any` upload does not count as some.
async fn song_radio(
    ask: &Ask<'_>,
    seed: &TrackInfo,
    known: Option<String>,
    any: bool,
) -> Result<Option<(Value, String)>> {
    if let Some(song) = known {
        let response = ask("next", radio(&song)).await?;
        return Ok(Some((response, song)));
    }
    let response = ask("next", radio(&seed.id)).await?;
    let kind = upload_kind(&response, &seed.id);
    if kind == Some(parse::SONG) {
        return Ok(Some((response, seed.id.clone())));
    }
    // The queue names the performers, the title of a video often does not.
    let named = queue(ProviderId::YouTubeMusic, &response)
        .into_iter()
        .find(|track| track.id == seed.id);
    let wanted = named.as_ref().unwrap_or(seed);
    match song_of(ask, wanted).await {
        Ok(Some(song)) => match ask("next", radio(&song)).await {
            Ok(response) => return Ok(Some((response, song))),
            Err(error) => tracing::debug!(%error, "cannot read the radio of a song"),
        },
        Ok(None) => {}
        Err(error) => tracing::debug!(%error, "cannot look for the song of a video"),
    }
    let is_music = any || kind.is_some_and(parse::is_official_type);
    Ok(is_music.then(|| (response, seed.id.clone())))
}

/// The catalogue entry of the song in a video. How long they are says nothing:
/// the video may have a story around the song.
async fn song_of(ask: &Ask<'_>, video: &TrackInfo) -> Result<Option<String>> {
    let Some(performer) = video.artists.first() else {
        return Ok(None);
    };
    let name = matching::parsed(video).core;
    let query = clean_query(&format!("{performer} {name}"));
    let identity = Identity::new(video);
    // See `attempts` for why it is asked twice.
    for _ in 0..2 {
        let body = json!({ "query": query, "params": MUSIC_SONGS });
        let response = ask("search", body).await?;
        let songs = parse::songs(&response);
        if !songs.is_empty() {
            let length = video.duration.unwrap_or_default();
            return Ok(likely(&identity, length, songs).map(|song| song.id));
        }
    }
    Ok(None)
}

fn radio_token(response: &Value) -> Option<String> {
    parse::find(response, "nextRadioContinuationData")
        .and_then(|data| data.get("continuation"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn player_metadata(shared: &Shared, provider: ProviderId, id: &str) -> Result<TrackInfo> {
    let visitor = shared.visitor(provider).await;
    let response = shared
        .call(
            provider,
            &VISIONOS,
            "player",
            player::request(id, None),
            visitor.as_deref(),
            false,
        )
        .await?;
    if let Some(track) = player::track(provider, id, &response) {
        shared.keep_reply(id, visitor, response);
        return Ok(track);
    }
    let playability = Playability::of(&response);
    if playability == Playability::BotCheck {
        shared.forget_visitor();
    }
    Err(playability
        .error(provider)
        .unwrap_or_else(|| Error::parse(provider, "player reply has no video details")))
}

pub(super) async fn track(shared: &Shared, provider: ProviderId, id: &str) -> Result<TrackInfo> {
    if !urls::is_video_id(id) {
        return Err(Error::NotFound(format!("{provider}: invalid video id")));
    }
    // The music queue carries separate artists and the album, which the player
    // reply does not.
    if is_music(provider) {
        let body = json!({ "videoId": id, "isAudioOnly": true });
        match next(shared, provider, true, body).await {
            Ok(response) => {
                let found = queue(provider, &response)
                    .into_iter()
                    .find(|t| t.id == id && t.duration.is_some() && !t.artists.is_empty());
                if let Some(track) = found {
                    return Ok(track);
                }
            }
            Err(error) => tracing::debug!(%error, "music queue unavailable"),
        }
    }
    player_metadata(shared, provider, id).await
}

/// InnerTube answers 400 for identifiers that do not exist.
fn missing_collection(provider: ProviderId, error: Error) -> Error {
    match error {
        Error::Unavailable { reason, .. } if reason == "HTTP 400" => {
            Error::NotFound(format!("{provider}: no such collection"))
        }
        other => other,
    }
}

fn assemble(
    provider: ProviderId,
    link: &Link,
    header: parse::Header,
    mut tracks: Vec<TrackInfo>,
    limit: usize,
    more: bool,
) -> Result<Collection> {
    if tracks.is_empty() && header.title.is_none() {
        return Err(Error::parse(provider, "unrecognised collection layout"));
    }
    let truncated = more || tracks.len() > limit;
    tracks.truncate(limit);
    let title = header.title.unwrap_or_else(|| link.id.clone());
    if link.kind == EntityKind::Album {
        // Album rows omit what the page header already states.
        for track in &mut tracks {
            if track.artists.is_empty() {
                track.artists.extend(header.author.clone());
            }
            track.album.get_or_insert_with(|| title.clone());
            if track.artwork.is_none() {
                track.artwork.clone_from(&header.artwork);
            }
        }
    }
    Ok(Collection {
        provider,
        kind: link.kind,
        id: link.id.clone(),
        url: urls::playlist_url(is_music(provider), &link.id),
        title,
        author: header.author,
        artwork: header.artwork,
        total: header.total,
        tracks,
        truncated,
    })
}

/// Radio mixes cannot be browsed; their queue is read instead.
async fn mix(
    shared: &Shared,
    provider: ProviderId,
    link: &Link,
    limit: usize,
) -> Result<Collection> {
    let music = is_music(provider);
    let mut body = json!({ "playlistId": link.id });
    let seed = link
        .id
        .len()
        .checked_sub(11)
        .and_then(|at| link.id.get(at..));
    if let Some(seed) = seed.filter(|s| urls::is_video_id(s)) {
        body["videoId"] = json!(seed);
    }
    let response = next(shared, provider, music, body).await?;
    let tracks = queue(provider, &response);
    if tracks.is_empty() {
        return Err(Error::NotFound(format!("{provider}: mix is unavailable")));
    }
    let title = parse::find(&response, "playlist")
        .and_then(|p| p.get("title"))
        .and_then(parse::text);
    let header = parse::Header {
        title: title.or_else(|| Some("Mix".into())),
        ..parse::Header::default()
    };
    assemble(provider, link, header, tracks, limit, false)
}

pub(super) async fn collection(
    shared: &Shared,
    provider: ProviderId,
    link: &Link,
    limit: usize,
) -> Result<Collection> {
    if !matches!(link.kind, EntityKind::Playlist | EntityKind::Album) {
        return Err(Error::Unsupported(format!(
            "{provider} {:?} collections",
            link.kind
        )));
    }
    if !urls::is_list_id(&link.id) {
        return Err(Error::NotFound(format!("{provider}: invalid list id")));
    }
    let album_page = link.id.starts_with(urls::ALBUM_PREFIX);
    // Album browse ids only exist on the music host.
    let music = is_music(provider) || album_page;
    let browse_id = if album_page {
        link.id.clone()
    } else {
        format!("VL{}", link.id)
    };
    let first = shared
        .call(
            provider,
            profile(music),
            "browse",
            json!({ "browseId": browse_id }),
            None,
            true,
        )
        .await
        .map_err(|e| missing_collection(provider, e));
    let first = match first {
        Err(_) if urls::is_mix_id(&link.id) => return mix(shared, provider, link, limit).await,
        other => other?,
    };
    let (mut tracks, mut token) = parse::track_page(provider, &first);
    if tracks.is_empty() {
        if urls::is_mix_id(&link.id) {
            return mix(shared, provider, link, limit).await;
        }
        if let Some(alert) = parse::alert(&first) {
            return Err(Error::NotFound(format!("{provider}: {alert}")));
        }
        if parse::is_empty(&first) {
            return Err(Error::NotFound(format!("{provider}: an empty page")));
        }
    }
    let header = parse::header(&first);
    // Not needed while the other pages are read, and as large as each of them.
    drop(first);

    let mut seen_tokens = HashSet::new();
    let mut pages = 1;
    while tracks.len() < limit && pages < MAX_PAGES {
        let Some(current) = token.take() else { break };
        if !seen_tokens.insert(current.clone()) {
            break;
        }
        let response = shared
            .call(
                provider,
                profile(music),
                "browse",
                json!({ "continuation": current }),
                None,
                true,
            )
            .await?;
        let (more, following) = parse::track_page(provider, &response);
        if more.is_empty() {
            break;
        }
        tracks.extend(more);
        token = following;
        pages += 1;
    }
    assemble(provider, link, header, tracks, limit, token.is_some())
}

/// Appends unseen tracks and reports whether any were new.
fn extend_unique(
    out: &mut Vec<TrackInfo>,
    seen: &mut HashSet<String>,
    tracks: Vec<TrackInfo>,
) -> bool {
    let before = out.len();
    out.extend(tracks.into_iter().filter(|t| seen.insert(t.id.clone())));
    out.len() > before
}

pub(super) async fn related(
    shared: &Shared,
    provider: ProviderId,
    seed: &TrackInfo,
    limit: usize,
) -> Result<Vec<TrackInfo>> {
    if !matches!(
        seed.provider,
        ProviderId::YouTube | ProviderId::YouTubeMusic
    ) || !urls::is_video_id(&seed.id)
    {
        return Err(Error::Unsupported(format!(
            "{provider} related needs a YouTube seed"
        )));
    }
    if limit == 0 {
        return Ok(Vec::new());
    }
    let ask = |endpoint: &'static str, body: Value| {
        shared
            .call(provider, &MUSIC, endpoint, body, None, false)
            .boxed()
    };
    let any = is_music(provider);
    let songs = match song_radio(&ask, seed, shared.songs.get(&seed.id), any).await {
        Ok(songs) => songs,
        Err(error) if any => return Err(error),
        Err(error) => {
            tracing::debug!(%error, "cannot read the radio of a video");
            None
        }
    };
    let mut seen = HashSet::from([seed.id.clone()]);
    let music = songs.is_some();
    let mix_id = format!("RD{}", seed.id);
    let first = match songs {
        Some((response, song)) => {
            if song != seed.id {
                shared.songs.insert(seed.id.clone(), song.clone());
                seen.insert(song);
            }
            response
        }
        None => {
            let body = json!({ "videoId": seed.id, "playlistId": mix_id, "isAudioOnly": false });
            next(shared, provider, false, body).await?
        }
    };
    let mut out = Vec::new();
    extend_unique(&mut out, &mut seen, queue(provider, &first));

    let mut token = radio_token(&first);
    for _ in 1..MAX_RADIO_PAGES {
        if out.len() >= limit {
            break;
        }
        let body = if music {
            match token.take() {
                Some(token) => json!({ "continuation": token }),
                None => break,
            }
        } else {
            // The web mix continues from its latest entry.
            match out.last() {
                Some(last) => json!({ "videoId": last.id, "playlistId": mix_id }),
                None => break,
            }
        };
        // What has been collected is still useful if a later page fails.
        let response = match next(shared, provider, music, body).await {
            Ok(response) => response,
            Err(error) if !out.is_empty() => {
                tracing::debug!(%error, "radio continuation failed");
                break;
            }
            Err(error) => return Err(error),
        };
        if !extend_unique(&mut out, &mut seen, queue(provider, &response)) {
            break;
        }
        token = radio_token(&response);
    }

    // Some items have no mix; use the watch page suggestions.
    if out.is_empty() {
        let response = next(shared, provider, false, json!({ "videoId": seed.id })).await?;
        if let Some(suggested) =
            response.pointer("/contents/twoColumnWatchNextResults/secondaryResults")
        {
            let tracks = suggested
                .get("secondaryResults")
                .map(|inner| parse::tracks(provider, inner))
                .unwrap_or_else(|| parse::tracks(provider, suggested));
            extend_unique(&mut out, &mut seen, tracks);
        }
    }
    if out.is_empty() {
        return Err(Error::NotFound(format!("{provider}: no related items")));
    }
    out.truncate(limit);
    Ok(out)
}

#[cfg(test)]
mod tests;
