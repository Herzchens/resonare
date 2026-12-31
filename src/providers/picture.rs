//! Which picture of a video to take.

#[cfg(any(feature = "twitch", feature = "youtube"))]
use crate::types::MediaSource;
use crate::types::{VideoCodec, VideoSource};

/// From the `codecs` of a media type or a playlist.
pub fn codec(codecs: &str) -> VideoCodec {
    let has = |names: &[&str]| names.iter().any(|name| codecs.contains(name));
    if has(&["avc1", "avc3", "h264"]) {
        VideoCodec::H264
    } else if has(&["hvc1", "hev1", "h265"]) {
        VideoCodec::H265
    } else if has(&["vp9", "vp09"]) {
        VideoCodec::Vp9
    } else if has(&["av01"]) {
        VideoCodec::Av1
    } else {
        VideoCodec::Unknown
    }
}

/// The `p` in "1080p", which is the width of an upright video.
fn lines(video: &VideoSource) -> u32 {
    match (video.width, video.height) {
        (Some(width), Some(height)) => width.min(height),
        (None, Some(height)) => height,
        _ => 0,
    }
}

/// The best of at most `max_height` lines, or else the smallest.
pub fn best<T>(
    all: Vec<T>,
    max_height: Option<u32>,
    picture: impl Fn(&T) -> &VideoSource,
) -> Option<T> {
    let limit = max_height.unwrap_or(u32::MAX);
    let rank = |item: &T| {
        let video = picture(item);
        let codec = match video.codec {
            VideoCodec::H264 => 4,
            VideoCodec::Vp9 => 3,
            VideoCodec::Av1 => 2,
            VideoCodec::H265 => 1,
            VideoCodec::Unknown => 0,
        };
        let lines = lines(video);
        // Of those that are too large, the smallest.
        let (fits, size) = match lines <= limit {
            true => (true, lines),
            false => (false, u32::MAX - lines),
        };
        (fits, size, video.sound, codec, video.bitrate_bps)
    };
    all.into_iter().max_by_key(rank)
}

/// An attribute of a line of an HLS playlist.
#[cfg(any(feature = "twitch", feature = "youtube"))]
pub fn attribute(line: &str, name: &str) -> Option<String> {
    let mut rest = line.split_once(':')?.1;
    while !rest.is_empty() {
        let (key, after) = rest.split_once('=')?;
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let (value, next) = quoted.split_once('"')?;
                (value, next.strip_prefix(',').unwrap_or(next))
            }
            None => after.split_once(',').unwrap_or((after, "")),
        };
        if key == name {
            return Some(value.to_owned());
        }
        rest = next;
    }
    None
}

/// Whether sound of `group` comes with the picture. An entry with an address is
/// another playlist.
#[cfg(any(feature = "twitch", feature = "youtube"))]
fn has_sound_within(master: &str, group: &str) -> bool {
    let mut media = master
        .lines()
        .filter(|line| line.starts_with("#EXT-X-MEDIA:"));
    media.any(|line| {
        attribute(line, "TYPE").as_deref() == Some("AUDIO")
            && attribute(line, "GROUP-ID").as_deref() == Some(group)
            && attribute(line, "URI").is_none()
    })
}

/// The pictures in the HLS playlist `master`, each at the address its entry
/// gives and otherwise like `media`.
#[cfg(any(feature = "twitch", feature = "youtube"))]
pub fn variants(master: &str, media: &MediaSource) -> Vec<VideoSource> {
    let base = url::Url::parse(&media.url).ok();
    let mut found = Vec::new();
    let mut lines = master.lines();
    while let Some(line) = lines.next() {
        if !line.starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let size = attribute(line, "RESOLUTION");
        let size = size.as_deref().and_then(|size| size.split_once('x'));
        let (Some((width, height)), Some(uri), Some(base)) = (size, lines.next(), &base) else {
            continue;
        };
        let Ok(url) = base.join(uri.trim()) else {
            continue;
        };
        let codecs = attribute(line, "CODECS").unwrap_or_default();
        let mut video = VideoSource::from(media.clone());
        video.url = url.into();
        video.codec = codec(&codecs);
        video.width = width.parse().ok();
        video.height = height.parse().ok();
        video.bitrate_bps = attribute(line, "BANDWIDTH").and_then(|b| b.parse().ok());
        let within = attribute(line, "AUDIO").is_none_or(|group| has_sound_within(master, &group));
        video.sound = codecs.contains("mp4a") && within;
        found.push(video);
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MediaSource, ProviderId};

    fn video(size: (u32, u32), codec: VideoCodec, sound: bool) -> VideoSource {
        let media = MediaSource::progressive(ProviderId::YouTube, "https://example.com/v");
        let (width, height) = (Some(size.0), Some(size.1));
        VideoSource {
            codec,
            width,
            height,
            sound,
            ..VideoSource::from(media)
        }
    }

    #[test]
    fn takes_the_best_within_the_limit() {
        let all = || {
            vec![
                video((640, 360), VideoCodec::H264, false),
                video((640, 360), VideoCodec::H264, true),
                video((1920, 1080), VideoCodec::Av1, false),
                video((1920, 1080), VideoCodec::H264, false),
                video((3840, 2160), VideoCodec::Vp9, false),
            ]
        };
        let taken = |max| {
            let best = best(all(), max, |v| v).unwrap();
            (best.height.unwrap(), best.codec, best.sound)
        };
        assert_eq!(taken(None), (2160, VideoCodec::Vp9, false));
        assert_eq!(taken(Some(1440)), (1080, VideoCodec::H264, false));
        assert_eq!(taken(Some(480)), (360, VideoCodec::H264, true));
        // Nothing is that small.
        assert_eq!(taken(Some(144)), (360, VideoCodec::H264, true));
        assert!(best(Vec::new(), None, |v: &VideoSource| v).is_none());

        let upright = vec![
            video((1080, 1920), VideoCodec::H264, true),
            video((576, 1024), VideoCodec::H264, true),
        ];
        let taken = best(upright, Some(1080), |v| v).unwrap();
        assert_eq!(taken.width, Some(1080));
    }

    #[cfg(any(feature = "twitch", feature = "youtube"))]
    #[test]
    fn reads_the_pictures_of_a_playlist() {
        let master = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=6000000,CODECS=\"avc1.64002A,mp4a.40.2\",RESOLUTION=1920x1080\n\
            https://cdn.example.com/large.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,CODECS=\"vp09.00.21.08,mp4a.40.2\",AUDIO=\"a\"\n\
            small.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=160000,CODECS=\"mp4a.40.2\"\n\
            sound.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4D401E,mp4a.40.2\",AUDIO=\"b\"\n\
            whole.m3u8\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Main\",URI=\"a.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"Main\",DEFAULT=YES\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"Other\",URI=\"b.m3u8\"\n";
        let media = MediaSource::progressive(ProviderId::Twitch, "https://example.com/a/m.m3u8");
        let found = variants(master, &media);
        assert_eq!(found.len(), 3, "one is only sound");
        assert_eq!(found[0].url, "https://cdn.example.com/large.m3u8");
        assert_eq!((found[0].codec, found[0].sound), (VideoCodec::H264, true));
        assert_eq!(found[0].bitrate_bps, Some(6_000_000));
        assert_eq!(found[1].url, "https://example.com/a/small.m3u8");
        assert_eq!((found[1].codec, found[1].sound), (VideoCodec::Vp9, false));
        assert_eq!((found[1].width, found[1].height), (Some(640), Some(360)));
        assert!(found[2].sound, "its group has no address of its own");
    }
}
