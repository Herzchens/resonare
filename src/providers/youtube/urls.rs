//! Public link recognition and canonical link construction. No I/O.

use url::Url;

use crate::provider::Link;
use crate::types::EntityKind;

const WEB_HOSTS: [&str; 6] = [
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "gaming.youtube.com",
    "youtube-nocookie.com",
    "www.youtube-nocookie.com",
];
const SHORT_HOSTS: [&str; 2] = ["youtu.be", "www.youtu.be"];
pub(super) const MUSIC_HOST: &str = "music.youtube.com";
/// Browse identifiers of YouTube Music albums.
pub(super) const ALBUM_PREFIX: &str = "MPREb_";
/// Playlist form of an album.
const ALBUM_PLAYLIST_PREFIX: &str = "OLAK5uy_";

fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

pub(super) fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.chars().all(is_id_char)
}

pub(super) fn is_list_id(id: &str) -> bool {
    (2..=128).contains(&id.len()) && id.chars().all(is_id_char)
}

/// Auto-generated radio queues. They only exist relative to a video.
pub(super) fn is_mix_id(id: &str) -> bool {
    id.starts_with("RD") && !id.starts_with("RDCLAK")
}

pub(super) fn watch_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

pub(super) fn music_watch_url(id: &str) -> String {
    format!("https://music.youtube.com/watch?v={id}")
}

pub(super) fn playlist_url(music: bool, id: &str) -> String {
    if id.starts_with(ALBUM_PREFIX) {
        return format!("https://music.youtube.com/browse/{id}");
    }
    let host = if music { MUSIC_HOST } else { "www.youtube.com" };
    format!("https://{host}/playlist?list={id}")
}

pub(super) fn is_music_url(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case(MUSIC_HOST))
}

fn video(id: &str) -> Option<Link> {
    is_video_id(id).then(|| Link::new(EntityKind::Track, id))
}

fn list(id: &str) -> Option<Link> {
    if !is_list_id(id) {
        return None;
    }
    let kind = if id.starts_with(ALBUM_PLAYLIST_PREFIX) {
        EntityKind::Album
    } else {
        EntityKind::Playlist
    };
    Some(Link::new(kind, id))
}

/// A video link that also names a list imports the list, except for radio
/// mixes and the viewer's private queues, which resolve to the video itself.
fn video_or_list(video_id: Option<&str>, list_id: Option<&str>) -> Option<Link> {
    let from_video = video_id.and_then(video);
    let from_list = list_id
        .filter(|id| {
            !(from_video.is_some() && (is_mix_id(id) || matches!(*id, "WL" | "LL" | "LM")))
        })
        .and_then(list);
    from_list.or(from_video)
}

/// Recognises every public YouTube and YouTube Music link shape.
pub(super) fn parse(url: &Url) -> Option<Link> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    let query = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let list_id = query("list");
    let mut segments = url.path_segments()?.filter(|s| !s.is_empty());
    let first = segments.next();
    let second = segments.next();

    if SHORT_HOSTS.contains(&host) {
        return video_or_list(first, list_id.as_deref());
    }
    let music = host == MUSIC_HOST;
    if !music && !WEB_HOSTS.contains(&host) {
        return None;
    }
    match first? {
        "watch" => video_or_list(query("v").as_deref(), list_id.as_deref()),
        "shorts" | "live" | "v" | "e" => video_or_list(second, list_id.as_deref()),
        "embed" => match second {
            Some("videoseries") | None => list(list_id.as_deref()?),
            Some(id) => video_or_list(Some(id), list_id.as_deref()),
        },
        "playlist" => list(list_id.as_deref()?),
        "browse" if music => {
            let id = second?;
            if let Some(playlist) = id.strip_prefix("VL") {
                list(playlist)
            } else {
                (id.starts_with(ALBUM_PREFIX) && is_list_id(id))
                    .then(|| Link::new(EntityKind::Album, id))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(input: &str) -> Option<(EntityKind, String)> {
        parse(&Url::parse(input).unwrap()).map(|l| (l.kind, l.id))
    }

    #[test]
    fn recognises_video_shapes() {
        for input in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=43s",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/live/dQw4w9WgXcQ?feature=share",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "https://www.youtube.com/v/dQw4w9WgXcQ",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&si=x",
            // Radio and private queues keep the single video.
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ&start_radio=1",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=WL&index=2",
        ] {
            assert_eq!(
                link(input),
                Some((EntityKind::Track, "dQw4w9WgXcQ".into())),
                "{input}"
            );
        }
    }

    #[test]
    fn recognises_collections() {
        let playlist = "PLFgquLnL59alCl_2TQvOiD5Vgm1hCaGSI";
        for input in [
            format!("https://www.youtube.com/playlist?list={playlist}"),
            format!("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list={playlist}"),
            format!("https://youtu.be/dQw4w9WgXcQ?list={playlist}"),
            format!("https://music.youtube.com/playlist?list={playlist}"),
            format!("https://music.youtube.com/browse/VL{playlist}"),
            format!("https://www.youtube.com/embed/videoseries?list={playlist}"),
        ] {
            assert_eq!(
                link(&input),
                Some((EntityKind::Playlist, playlist.into())),
                "{input}"
            );
        }
        assert_eq!(
            link("https://music.youtube.com/browse/MPREb_LfJd6hctedK"),
            Some((EntityKind::Album, "MPREb_LfJd6hctedK".into()))
        );
        assert_eq!(
            link("https://music.youtube.com/playlist?list=OLAK5uy_lOyeC3Yr9eJSNtezA0O7ox"),
            Some((EntityKind::Album, "OLAK5uy_lOyeC3Yr9eJSNtezA0O7ox".into()))
        );
        assert_eq!(
            link("https://www.youtube.com/playlist?list=RDCLAK5uy_kmPRjHDECIcuVwnKsx")
                .unwrap()
                .0,
            EntityKind::Playlist
        );
    }

    #[test]
    fn rejects_foreign_and_malformed_links() {
        for input in [
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.attacker.example/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXc%2F",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/results?search_query=x",
            "https://www.youtube.com/browse/MPREb_LfJd6hctedK",
            "https://youtu.be/",
            "https://www.youtube.com/",
            "ftp://youtu.be/dQw4w9WgXcQ",
        ] {
            assert_eq!(link(input), None, "{input}");
        }
    }
}
