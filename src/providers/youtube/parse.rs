//! Defensive extraction from InnerTube renderer trees.
//!
//! YouTube moves renderers between shelves and swaps renderer generations
//! without notice, so lists are collected by walking the whole tree for known
//! renderer keys instead of following one fixed path. Every field is optional.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::Value;

use super::urls;
use crate::provider::CollectionSummary;
use crate::types::{EntityKind, ProviderId, TrackInfo};

/// Subtrees that hold advertisements or alternate versions of a listed item.
const SKIPPED: [&str; 5] = [
    "adSlotRenderer",
    "promotedVideoRenderer",
    "promotedSparklesWebRenderer",
    "reelShelfRenderer",
    "counterpart",
];

/// The kind of the audio that the owners of a song delivered.
pub(super) const SONG: &str = "MUSIC_VIDEO_TYPE_ATV";

/// Visits every object member in document order. Returning `true` from the
/// visitor stops the walk from descending into that member.
pub(super) fn walk<'a>(value: &'a Value, visit: &mut impl FnMut(&str, &'a Value) -> bool) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if !SKIPPED.contains(&key.as_str()) && !visit(key, child) {
                    walk(child, visit);
                }
            }
        }
        Value::Array(array) => {
            for child in array {
                walk(child, visit);
            }
        }
        _ => {}
    }
}

/// First member named `key`, searched depth first.
pub(super) fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(object) => object
            .get(key)
            .or_else(|| object.values().find_map(|child| find(child, key))),
        Value::Array(array) => array.iter().find_map(|child| find(child, key)),
        _ => None,
    }
}

pub(super) fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Reads any of the text shapes: plain string, `simpleText`, `content` or
/// concatenated `runs`.
pub(super) fn text(value: &Value) -> Option<String> {
    let out = match value {
        Value::String(s) => s.clone(),
        Value::Object(object) => {
            if let Some(s) = object
                .get("simpleText")
                .or_else(|| object.get("content"))
                // A single run: `{"text": "..", "navigationEndpoint": ..}`.
                .or_else(|| object.get("text").filter(|t| t.is_string()))
                .and_then(Value::as_str)
            {
                s.to_owned()
            } else {
                runs(value)
                    .iter()
                    .filter_map(|run| run.get("text").and_then(Value::as_str))
                    .collect()
            }
        }
        _ => return None,
    };
    let out = out.trim();
    (!out.is_empty()).then(|| out.to_owned())
}

fn text_of(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(text)
}

fn runs(value: &Value) -> &[Value] {
    value
        .get("runs")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Largest image of the first `thumbnails` or `sources` list found.
pub(super) fn artwork(value: &Value) -> Option<String> {
    let mut found = None;
    walk(value, &mut |key, child| {
        if found.is_none() && matches!(key, "thumbnails" | "sources") {
            found = child.as_array().and_then(|images| {
                images
                    .iter()
                    .filter_map(|image| {
                        let url = image.get("url")?.as_str()?;
                        let width = image.get("width").and_then(Value::as_u64).unwrap_or(0);
                        Some((width, url))
                    })
                    .max_by_key(|(width, _)| *width)
                    .map(|(_, url)| match url.strip_prefix("//") {
                        Some(rest) => format!("https://{rest}"),
                        None => url.to_owned(),
                    })
            });
        }
        found.is_some()
    });
    found
}

/// `m:ss` or `h:mm:ss`.
pub(super) fn parse_clock(value: &str) -> Option<Duration> {
    let parts: Vec<&str> = value.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut total = 0u64;
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let number: u64 = part.parse().ok()?;
        if index > 0 && number >= 60 {
            return None;
        }
        total = total.checked_mul(60)?.checked_add(number)?;
    }
    Some(Duration::from_secs(total))
}

/// `289,341,894 views`, `1.1B plays`, `24K views`, `9,819 watching`.
pub(super) fn parse_count(value: &str) -> Option<u64> {
    let first = value.split_whitespace().next()?;
    let (number, scale) = match first.chars().last()? {
        'K' | 'k' => (&first[..first.len() - 1], 1_000u64),
        'M' => (&first[..first.len() - 1], 1_000_000),
        'B' => (&first[..first.len() - 1], 1_000_000_000),
        _ => (first, 1),
    };
    let number = number.replace(',', "");
    let (whole, fraction) = number.split_once('.').unwrap_or((&number, ""));
    if whole.is_empty()
        || !whole
            .chars()
            .chain(fraction.chars())
            .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let mut total = whole.parse::<u64>().ok()?.checked_mul(scale)?;
    let mut place = scale;
    for digit in fraction.chars() {
        place /= 10;
        total = total.checked_add(u64::from(digit.to_digit(10)?) * place)?;
    }
    Some(total)
}

fn is_count_label(value: &str) -> bool {
    [
        " views",
        " view",
        " plays",
        " play",
        " watching",
        " subscribers",
    ]
    .iter()
    .any(|suffix| value.ends_with(suffix))
}

pub(super) fn strip_topic(name: &str) -> String {
    name.trim()
        .strip_suffix(" - Topic")
        .unwrap_or(name.trim())
        .trim()
        .to_owned()
}

/// Channels YouTube or a label generates for catalogue releases.
pub(super) fn is_catalog_channel(name: &str) -> bool {
    let name = name.trim();
    name.ends_with(" - Topic") || (name.len() > 4 && name.ends_with("VEVO"))
}

fn has_badge(value: &Value, wanted: &str) -> bool {
    let mut found = false;
    walk(value, &mut |key, child| {
        found |=
            matches!(key, "style" | "iconType" | "imageName") && child.as_str() == Some(wanted);
        found
    });
    found
}

fn new_track(provider: ProviderId, id: &str, title: String) -> TrackInfo {
    let url = if provider == ProviderId::YouTubeMusic {
        urls::music_watch_url(id)
    } else {
        urls::watch_url(id)
    };
    TrackInfo::new(provider, id, url, title)
}

fn video_id(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|id| urls::is_video_id(id))
        .map(str::to_owned)
}

fn set_channel(track: &mut TrackInfo, channel: Option<String>) {
    if let Some(channel) = channel {
        track.official |= is_catalog_channel(&channel);
        let name = strip_topic(&channel);
        if !name.is_empty() {
            track.artists = vec![name];
        }
    }
}

/// `videoRenderer`, `compactVideoRenderer`, `gridVideoRenderer`,
/// `playlistVideoRenderer` and `playlistPanelVideoRenderer`.
pub(super) fn video_renderer(provider: ProviderId, value: &Value) -> Option<TrackInfo> {
    if value.get("isPlayable").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let id = video_id(value, "videoId")?;
    let title = text_of(value, "title").or_else(|| text_of(value, "headline"))?;
    let mut track = new_track(provider, &id, title);
    let channel = ["ownerText", "longBylineText", "shortBylineText"]
        .iter()
        .find_map(|key| value.get(*key));
    // Queue panels put "Artist • Album • Year" in one byline.
    let names = channel.map(byline).unwrap_or_default();
    if names.artists.len() > 1 {
        track.official |= names.artists.iter().any(|a| is_catalog_channel(a));
        track.artists = names.artists.iter().map(|a| strip_topic(a)).collect();
    } else {
        set_channel(&mut track, names.artists.into_iter().next());
    }
    track.album = names.album;
    track.duration = text_of(value, "lengthText")
        .and_then(|t| parse_clock(&t))
        .or_else(|| {
            let seconds = value.get("lengthSeconds")?.as_str()?.parse().ok()?;
            Some(Duration::from_secs(seconds))
        })
        .filter(|d| !d.is_zero());
    track.popularity = ["viewCountText", "shortViewCountText"]
        .iter()
        .find_map(|key| text_of(value, key))
        .and_then(|t| parse_count(&t));
    track.live = value
        .get("badges")
        .is_some_and(|b| has_badge(b, "BADGE_STYLE_TYPE_LIVE_NOW"))
        || value
            .get("thumbnailOverlays")
            .is_some_and(|o| has_badge(o, "LIVE"));
    track.official |= value
        .get("ownerBadges")
        .is_some_and(|b| has_badge(b, "BADGE_STYLE_TYPE_VERIFIED_ARTIST"));
    if let Some(kind) = find(value, "musicVideoType").and_then(Value::as_str) {
        track.official |= is_official_type(kind);
    }
    track.artwork = value.get("thumbnail").and_then(artwork);
    Some(track)
}

pub(super) fn is_official_type(kind: &str) -> bool {
    matches!(
        kind,
        SONG | "MUSIC_VIDEO_TYPE_OMV" | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC"
    )
}

#[derive(Debug, Default, PartialEq)]
struct Byline {
    artists: Vec<String>,
    album: Option<String>,
}

fn page_type(run: &Value) -> Option<&str> {
    find(run.get("navigationEndpoint")?, "pageType").and_then(Value::as_str)
}

fn is_separator(value: &str) -> bool {
    matches!(value.trim(), "•" | "·" | "&" | "," | "、" | "and" | "")
}

const TYPE_LABELS: [&str; 8] = [
    "Song", "Video", "Single", "Album", "EP", "Playlist", "Episode", "Artist",
];

/// Splits a "•" separated byline into artists and album, preferring the typed
/// links over position.
fn byline(value: &Value) -> Byline {
    let runs = runs(value);
    if runs.is_empty() {
        return Byline {
            artists: text(value).into_iter().collect(),
            album: None,
        };
    }
    let linked = |wanted: &[&str]| -> Vec<String> {
        runs.iter()
            .filter(|run| page_type(run).is_some_and(|t| wanted.contains(&t)))
            .filter_map(text)
            .collect()
    };
    let album = linked(&["MUSIC_PAGE_TYPE_ALBUM"]).into_iter().next();
    let mut artists = linked(&["MUSIC_PAGE_TYPE_ARTIST", "MUSIC_PAGE_TYPE_USER_CHANNEL"]);
    if artists.is_empty() {
        let mut segments: Vec<Vec<String>> = vec![Vec::new()];
        for run in runs {
            let raw = run.get("text").and_then(Value::as_str).unwrap_or_default();
            if raw.trim() == "•" {
                segments.push(Vec::new());
            } else if !is_separator(raw)
                && page_type(run) != Some("MUSIC_PAGE_TYPE_ALBUM")
                && let Some(segment) = segments.last_mut()
            {
                segment.push(raw.trim().to_owned());
            }
        }
        artists = segments
            .into_iter()
            .find(|segment| {
                segment.first().is_some_and(|s| {
                    !TYPE_LABELS.contains(&s.as_str())
                        && !is_count_label(s)
                        && parse_clock(s).is_none()
                })
            })
            .unwrap_or_default();
    }
    Byline { artists, album }
}

/// The new generic card used for videos, playlists and albums.
fn lockup(provider: ProviderId, value: &Value) -> Option<Item> {
    let id = value.get("contentId").and_then(Value::as_str)?;
    let kind = value.get("contentType").and_then(Value::as_str)?;
    let metadata = value.pointer("/metadata/lockupMetadataViewModel")?;
    let title = text_of(metadata, "title")?;
    let rows: Vec<Vec<String>> = metadata
        .pointer("/metadata/contentMetadataViewModel/metadataRows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            row.get("metadataParts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| text_of(part, "text"))
                .collect()
        })
        .collect();
    let mut badges = Vec::new();
    if let Some(image) = value.get("contentImage") {
        walk(image, &mut |key, child| {
            if key == "thumbnailBadgeViewModel" {
                badges.extend(text_of(child, "text"));
            }
            false
        });
    }
    let first_part = || {
        rows.first()
            .and_then(|row| row.first())
            .filter(|p| !is_count_label(p) && !TYPE_LABELS.contains(&p.as_str()))
            .cloned()
    };
    match kind {
        "LOCKUP_CONTENT_TYPE_VIDEO" if urls::is_video_id(id) => {
            let mut track = new_track(provider, id, title);
            set_channel(&mut track, first_part());
            track.duration = badges.iter().find_map(|b| parse_clock(b));
            track.live = badges.iter().any(|b| b.eq_ignore_ascii_case("live"));
            track.popularity = rows
                .iter()
                .flatten()
                .find(|p| is_count_label(p))
                .and_then(|p| parse_count(p));
            track.official |= has_badge(metadata, "AUDIO_BADGE");
            track.artwork = value.get("contentImage").and_then(artwork);
            Some(Item::Track(Box::new(track)))
        }
        "LOCKUP_CONTENT_TYPE_PLAYLIST" | "LOCKUP_CONTENT_TYPE_ALBUM" if urls::is_list_id(id) => {
            let kind = if kind.ends_with("ALBUM") {
                EntityKind::Album
            } else {
                EntityKind::Playlist
            };
            Some(Item::Collection(CollectionSummary {
                provider,
                kind,
                id: id.to_owned(),
                url: urls::playlist_url(provider == ProviderId::YouTubeMusic, id),
                title,
                author: first_part(),
                track_count: badges.iter().find_map(|b| parse_track_count(b)),
            }))
        }
        _ => None,
    }
}

/// `92 videos`, `12 songs`, `1 track`.
pub(super) fn parse_track_count(value: &str) -> Option<usize> {
    let (number, unit) = value.trim().split_once(' ')?;
    if !matches!(
        unit,
        "video" | "videos" | "song" | "songs" | "track" | "tracks" | "episode" | "episodes"
    ) {
        return None;
    }
    number.replace(',', "").parse().ok()
}

fn playlist_renderer(provider: ProviderId, value: &Value) -> Option<Item> {
    let id = value
        .get("playlistId")
        .and_then(Value::as_str)
        .filter(|id| urls::is_list_id(id))?;
    Some(Item::Collection(CollectionSummary {
        provider,
        kind: EntityKind::Playlist,
        id: id.to_owned(),
        url: urls::playlist_url(false, id),
        title: text_of(value, "title")?,
        author: ["longBylineText", "shortBylineText"]
            .iter()
            .find_map(|key| text_of(value, key)),
        track_count: value
            .get("videoCount")
            .and_then(Value::as_str)
            .and_then(|c| c.parse().ok()),
    }))
}

fn flex_columns<'a>(value: &'a Value, list: &str, renderer: &str) -> Vec<&'a Value> {
    value
        .get(list)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|column| column.get(renderer)?.get("text"))
        .collect()
}

/// A YouTube Music row: a playable track or an album / playlist link.
fn music_item(value: &Value) -> Option<Item> {
    let provider = ProviderId::YouTubeMusic;
    if value
        .get("musicItemRendererDisplayPolicy")
        .and_then(Value::as_str)
        == Some("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT")
    {
        return None;
    }
    let columns = flex_columns(
        value,
        "flexColumns",
        "musicResponsiveListItemFlexColumnRenderer",
    );
    let title_column = *columns.first()?;
    let title = text(title_column)?;
    let mut meta_runs = Vec::new();
    for column in columns.iter().skip(1) {
        let column_runs = runs(column);
        if column_runs.is_empty() {
            continue;
        }
        if !meta_runs.is_empty() {
            meta_runs.push(serde_json::json!({ "text": " • " }));
        }
        meta_runs.extend_from_slice(column_runs);
    }
    let meta_texts: Vec<String> = meta_runs.iter().filter_map(text).collect();
    let meta = byline(&serde_json::json!({ "runs": meta_runs }));

    let browse = str_at(value, "/navigationEndpoint/browseEndpoint/browseId");
    if let Some(browse) = browse {
        let page = find(value.get("navigationEndpoint")?, "pageType").and_then(Value::as_str)?;
        let (kind, id) = match page {
            "MUSIC_PAGE_TYPE_ALBUM" => (EntityKind::Album, browse),
            "MUSIC_PAGE_TYPE_PLAYLIST" => (
                EntityKind::Playlist,
                browse.strip_prefix("VL").unwrap_or(browse),
            ),
            _ => return None,
        };
        if !urls::is_list_id(id) {
            return None;
        }
        return Some(Item::Collection(CollectionSummary {
            provider,
            kind,
            id: id.to_owned(),
            url: urls::playlist_url(true, id),
            title,
            author: (!meta.artists.is_empty()).then(|| meta.artists.join(", ")),
            track_count: meta_texts.iter().find_map(|t| parse_track_count(t)),
        }));
    }

    let id = video_id(
        value.get("playlistItemData").unwrap_or(&Value::Null),
        "videoId",
    )
    .or_else(|| {
        runs(title_column)
            .first()
            .and_then(|run| run.pointer("/navigationEndpoint/watchEndpoint"))
            .and_then(|endpoint| video_id(endpoint, "videoId"))
    })
    .or_else(|| {
        find(value.get("overlay")?, "watchEndpoint").and_then(|e| video_id(e, "videoId"))
    })?;
    let mut track = new_track(provider, &id, title);
    track.official = find(value, "musicVideoType")
        .and_then(Value::as_str)
        .is_some_and(is_official_type)
        || meta.artists.iter().any(|a| is_catalog_channel(a));
    track.artists = meta
        .artists
        .iter()
        .map(|a| strip_topic(a))
        .filter(|a| !a.is_empty())
        .collect();
    track.album = meta.album;
    let fixed = flex_columns(
        value,
        "fixedColumns",
        "musicResponsiveListItemFixedColumnRenderer",
    );
    track.duration = fixed
        .iter()
        .filter_map(|column| text(column))
        .chain(meta_texts.iter().cloned())
        .find_map(|t| parse_clock(&t));
    track.popularity = meta_texts
        .iter()
        .find(|t| is_count_label(t))
        .and_then(|t| parse_count(t));
    track.explicit = value
        .get("badges")
        .is_some_and(|b| has_badge(b, "MUSIC_EXPLICIT_BADGE"))
        .then_some(true);
    track.artwork = value.get("thumbnail").and_then(artwork);
    Some(Item::Track(Box::new(track)))
}

#[derive(Debug)]
pub(super) enum Item {
    Track(Box<TrackInfo>),
    Collection(CollectionSummary),
}

/// `None` when `key` is not a listed item; `Some(None)` when it is one but
/// cannot be used.
fn item(provider: ProviderId, key: &str, value: &Value) -> Option<Option<Item>> {
    Some(match key {
        "videoRenderer"
        | "compactVideoRenderer"
        | "gridVideoRenderer"
        | "playlistVideoRenderer"
        | "playlistPanelVideoRenderer" => {
            video_renderer(provider, value).map(|t| Item::Track(Box::new(t)))
        }
        "lockupViewModel" => lockup(provider, value),
        "playlistRenderer" | "compactPlaylistRenderer" | "gridPlaylistRenderer" => {
            playlist_renderer(provider, value)
        }
        "musicResponsiveListItemRenderer" => music_item(value),
        _ => return None,
    })
}

/// Every listed item below `root`, in document order.
pub(super) fn items(provider: ProviderId, root: &Value) -> Vec<Item> {
    let mut out = Vec::new();
    walk(root, &mut |key, value| match item(provider, key, value) {
        Some(parsed) => {
            out.extend(parsed);
            true
        }
        None => false,
    });
    out
}

/// Tracks below `root`, first occurrence of each id.
pub(super) fn tracks(provider: ProviderId, root: &Value) -> Vec<TrackInfo> {
    let mut seen = HashSet::new();
    items(provider, root)
        .into_iter()
        .filter_map(|item| match item {
            Item::Track(track) => Some(*track),
            Item::Collection(_) => None,
        })
        .filter(|track| seen.insert(track.id.clone()))
        .collect()
}

/// The songs of the YouTube Music catalogue below `root`: the audio its owners
/// delivered, and neither videos nor uploads of others.
pub(super) fn songs(root: &Value) -> Vec<TrackInfo> {
    let mut out = Vec::new();
    walk(root, &mut |key, value| {
        if key != "musicResponsiveListItemRenderer" {
            return false;
        }
        let kind = find(value, "musicVideoType").and_then(Value::as_str);
        if kind == Some(SONG)
            && let Some(Item::Track(track)) = music_item(value)
        {
            out.push(*track);
        }
        true
    });
    out
}

fn token_of(value: &Value) -> Option<String> {
    find(value, "continuationCommand")
        .and_then(|command| find(command, "token"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn is_list_item_key(key: &str) -> bool {
    matches!(
        key,
        "playlistVideoRenderer" | "lockupViewModel" | "musicResponsiveListItemRenderer"
    )
}

/// One page of a playlist or album: its tracks and the token for the next page.
/// The token is taken only from the array that holds the tracks, because pages
/// carry unrelated continuations (suggestions, recommendations).
pub(super) fn track_page(provider: ProviderId, root: &Value) -> (Vec<TrackInfo>, Option<String>) {
    fn visit(
        provider: ProviderId,
        value: &Value,
        tracks: &mut Vec<TrackInfo>,
        token: &mut Option<String>,
    ) {
        let holds_items = |array: &[Value]| {
            array.iter().any(|element| {
                element
                    .as_object()
                    .is_some_and(|o| o.keys().any(|k| is_list_item_key(k)))
            })
        };
        match value {
            Value::Array(array) => {
                let holds_items = holds_items(array);
                for element in array {
                    let continuation = element
                        .get("continuationItemRenderer")
                        .or_else(|| element.get("continuationItemViewModel"));
                    match continuation {
                        Some(continuation) => {
                            if holds_items {
                                *token = token_of(continuation).or(token.take());
                            }
                        }
                        None => visit(provider, element, tracks, token),
                    }
                }
            }
            Value::Object(object) => {
                for (key, child) in object {
                    if SKIPPED.contains(&key.as_str())
                        || matches!(
                            key.as_str(),
                            "musicCarouselShelfRenderer" | "secondaryResults"
                        )
                    {
                        continue;
                    }
                    match item(provider, key, child) {
                        Some(Some(Item::Track(track))) => tracks.push(*track),
                        Some(_) => {}
                        None => visit(provider, child, tracks, token),
                    }
                }
                // Older shape: the token is attached to the list renderer.
                if object
                    .get("contents")
                    .and_then(Value::as_array)
                    .is_some_and(|list| holds_items(list))
                    && let Some(next) = object
                        .get("continuations")
                        .and_then(|c| find(c, "continuation"))
                        .and_then(Value::as_str)
                {
                    *token = Some(next.to_owned());
                }
            }
            _ => {}
        }
    }
    let mut tracks = Vec::new();
    let mut token = None;
    // A continuation reply also echoes page chrome under `contents`.
    let appended = root
        .get("onResponseReceivedActions")
        .or_else(|| root.get("continuationContents"));
    visit(provider, appended.unwrap_or(root), &mut tracks, &mut token);
    (tracks, token)
}

/// Header data of a playlist or album page.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Header {
    pub title: Option<String>,
    pub author: Option<String>,
    pub artwork: Option<String>,
    pub total: Option<usize>,
}

pub(super) fn header(root: &Value) -> Header {
    let mut out = Header::default();
    if let Some(music) = find(root, "musicResponsiveHeaderRenderer") {
        out.title = text_of(music, "title");
        out.author = music
            .get("straplineTextOne")
            .map(|line| byline(line).artists)
            .filter(|a| !a.is_empty())
            .map(|a| {
                a.iter()
                    .map(|a| strip_topic(a))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .or_else(|| find(music.get("facepile")?, "text").and_then(text));
        out.artwork = music.get("thumbnail").and_then(artwork);
        out.total = ["secondSubtitle", "subtitle"].iter().find_map(|key| {
            runs(music.get(*key)?)
                .iter()
                .filter_map(text)
                .find_map(|t| parse_track_count(&t))
        });
    }
    out.title = out.title.or_else(|| {
        [
            ("playlistMetadataRenderer", "title"),
            ("microformatDataRenderer", "title"),
            ("playlistHeaderRenderer", "title"),
        ]
        .iter()
        .find_map(|(renderer, key)| find(root, renderer).and_then(|r| text_of(r, key)))
    });
    if let Some(page) = find(root, "pageHeaderViewModel") {
        walk(page, &mut |key, value| {
            if key == "text"
                && let Some(label) = text(value)
            {
                out.total = out.total.or_else(|| parse_track_count(&label));
                if out.author.is_none()
                    && let Some(name) = label.strip_prefix("by ")
                {
                    out.author = Some(name.to_owned());
                }
            }
            false
        });
    }
    if let Some(sidebar) = find(root, "playlistSidebarPrimaryInfoRenderer") {
        out.total = out.total.or_else(|| {
            let stat = sidebar.get("stats")?.get(0)?;
            parse_track_count(&text(stat)?)
        });
    }
    out.artwork = out.artwork.or_else(|| {
        find(root, "microformatDataRenderer")
            .and_then(|m| m.get("thumbnail"))
            .and_then(artwork)
    });
    out
}

/// Whether a page has nothing to show, not even something unknown.
pub(super) fn is_empty(root: &Value) -> bool {
    root.get("contents").is_none()
}

/// The text of an error alert such as "The playlist does not exist."
pub(super) fn alert(root: &Value) -> Option<String> {
    root.get("alerts")?.as_array()?.iter().find_map(|entry| {
        let alert = entry.get("alertRenderer")?;
        (alert.get("type")?.as_str()? == "ERROR")
            .then(|| alert.get("text").and_then(text))
            .flatten()
    })
}

#[cfg(test)]
mod tests;
