use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    YouTube,
    YouTubeMusic,
    Spotify,
    SoundCloud,
    AppleMusic,
    Deezer,
    NetEase,
    QqMusic,
    Bilibili,
    NicoNico,
    Audius,
    Jamendo,
    Audiomack,
    Bandcamp,
    HearThis,
    InternetArchive,
    GoogleDrive,
    Twitch,
    /// Broadcasts found in a station directory.
    Radio,
    /// Direct audio URLs and chat attachments.
    Direct,
}

impl ProviderId {
    pub const ALL: [ProviderId; 20] = [
        Self::YouTube,
        Self::YouTubeMusic,
        Self::Spotify,
        Self::SoundCloud,
        Self::AppleMusic,
        Self::Deezer,
        Self::NetEase,
        Self::QqMusic,
        Self::Bilibili,
        Self::NicoNico,
        Self::Audius,
        Self::Jamendo,
        Self::Audiomack,
        Self::Bandcamp,
        Self::HearThis,
        Self::InternetArchive,
        Self::GoogleDrive,
        Self::Twitch,
        Self::Radio,
        Self::Direct,
    ];

    /// Stable identifier used in configuration, storage and command arguments.
    pub const fn key(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::YouTubeMusic => "youtubemusic",
            Self::Spotify => "spotify",
            Self::SoundCloud => "soundcloud",
            Self::AppleMusic => "applemusic",
            Self::Deezer => "deezer",
            Self::NetEase => "netease",
            Self::QqMusic => "qqmusic",
            Self::Bilibili => "bilibili",
            Self::NicoNico => "niconico",
            Self::Audius => "audius",
            Self::Jamendo => "jamendo",
            Self::Audiomack => "audiomack",
            Self::Bandcamp => "bandcamp",
            Self::HearThis => "hearthis",
            Self::InternetArchive => "archive",
            Self::GoogleDrive => "gdrive",
            Self::Twitch => "twitch",
            Self::Radio => "radio",
            Self::Direct => "direct",
        }
    }

    /// Whether the Cargo feature of this provider is enabled.
    pub const fn is_built(self) -> bool {
        match self {
            Self::YouTube | Self::YouTubeMusic => cfg!(feature = "youtube"),
            Self::Spotify => cfg!(feature = "spotify"),
            Self::SoundCloud => cfg!(feature = "soundcloud"),
            Self::AppleMusic => cfg!(feature = "apple"),
            Self::Deezer => cfg!(feature = "deezer"),
            Self::NetEase => cfg!(feature = "netease"),
            Self::QqMusic => cfg!(feature = "qqmusic"),
            Self::Bilibili => cfg!(feature = "bilibili"),
            Self::NicoNico => cfg!(feature = "niconico"),
            Self::Audius => cfg!(feature = "audius"),
            Self::Jamendo => cfg!(feature = "jamendo"),
            Self::Audiomack => cfg!(feature = "audiomack"),
            Self::Bandcamp => cfg!(feature = "bandcamp"),
            Self::HearThis => cfg!(feature = "hearthis"),
            Self::InternetArchive => cfg!(feature = "archive"),
            Self::GoogleDrive => cfg!(feature = "gdrive"),
            Self::Twitch => cfg!(feature = "twitch"),
            Self::Radio => cfg!(feature = "radio"),
            Self::Direct => cfg!(feature = "direct"),
        }
    }

    /// Whether one service answers for all of it. Direct links and stations
    /// lead to any server, and one that fails or is busy says nothing about the next.
    pub(crate) const fn is_one_service(self) -> bool {
        !matches!(self, Self::Direct | Self::Radio)
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::YouTubeMusic => "YouTube Music",
            Self::Spotify => "Spotify",
            Self::SoundCloud => "SoundCloud",
            Self::AppleMusic => "Apple Music",
            Self::Deezer => "Deezer",
            Self::NetEase => "NetEase Cloud Music",
            Self::QqMusic => "QQ Music",
            Self::Bilibili => "Bilibili",
            Self::NicoNico => "NicoNico",
            Self::Audius => "Audius",
            Self::Jamendo => "Jamendo",
            Self::Audiomack => "Audiomack",
            Self::Bandcamp => "Bandcamp",
            Self::HearThis => "hearthis.at",
            Self::InternetArchive => "Internet Archive",
            Self::GoogleDrive => "Google Drive",
            Self::Twitch => "Twitch",
            Self::Radio => "Internet Radio",
            Self::Direct => "Direct link",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

impl FromStr for ProviderId {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
        Ok(match s.as_str() {
            "youtube" | "yt" => Self::YouTube,
            "youtubemusic" | "ytm" | "ytmusic" => Self::YouTubeMusic,
            "spotify" | "sp" => Self::Spotify,
            "soundcloud" | "sc" => Self::SoundCloud,
            "applemusic" | "apple" | "am" => Self::AppleMusic,
            "deezer" | "dz" => Self::Deezer,
            "netease" | "163" | "neteasecloudmusic" => Self::NetEase,
            "qqmusic" | "qq" => Self::QqMusic,
            "bilibili" | "bili" => Self::Bilibili,
            "niconico" | "nico" => Self::NicoNico,
            "audius" => Self::Audius,
            "jamendo" => Self::Jamendo,
            "audiomack" => Self::Audiomack,
            "bandcamp" | "bc" => Self::Bandcamp,
            "hearthis" | "hearthis.at" => Self::HearThis,
            "archive" | "internetarchive" | "ia" => Self::InternetArchive,
            "gdrive" | "googledrive" => Self::GoogleDrive,
            "twitch" => Self::Twitch,
            "radio" | "internetradio" => Self::Radio,
            "direct" | "url" => Self::Direct,
            _ => return Err(()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntityKind {
    #[default]
    Track,
    Album,
    Artist,
    Playlist,
    Video,
}

/// Metadata for one playable (or matchable) item on one provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    pub provider: ProviderId,
    /// Provider-native identifier, sufficient to re-resolve the item.
    pub id: String,
    /// Canonical public page URL (never a signed stream URL).
    pub url: String,
    pub title: String,
    /// Alternative or translated titles supplied by the provider.
    pub aliases: Vec<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration: Option<Duration>,
    pub isrc: Option<String>,
    pub artwork: Option<String>,
    /// BCP-47-like vocal language only when the provider states it.
    pub language: Option<String>,
    pub explicit: Option<bool>,
    /// Provider marks this as an official catalog or artist upload.
    pub official: bool,
    pub popularity: Option<u64>,
    pub live: bool,
}

impl TrackInfo {
    pub fn new(
        provider: ProviderId,
        id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            id: id.into(),
            url: url.into(),
            title: title.into(),
            aliases: Vec::new(),
            artists: Vec::new(),
            album: None,
            duration: None,
            isrc: None,
            artwork: None,
            language: None,
            explicit: None,
            official: false,
            popularity: None,
            live: false,
        }
    }

    pub fn artist_line(&self) -> String {
        self.artists.join(", ")
    }

    /// Approximate heap footprint used by cache memory budgets.
    pub(crate) fn weight(&self) -> usize {
        let listed = |list: &[String]| {
            list.iter()
                .map(|s| size_of::<String>() + s.capacity())
                .sum::<usize>()
        };
        let optional = |s: &Option<String>| s.as_ref().map_or(0, String::capacity);
        size_of::<Self>()
            + self.id.capacity()
            + self.url.capacity()
            + self.title.capacity()
            + listed(&self.aliases)
            + listed(&self.artists)
            + optional(&self.album)
            + optional(&self.isrc)
            + optional(&self.artwork)
            + optional(&self.language)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    pub provider: ProviderId,
    pub kind: EntityKind,
    pub id: String,
    pub url: String,
    pub title: String,
    pub author: Option<String>,
    pub artwork: Option<String>,
    pub tracks: Vec<TrackInfo>,
    /// Total reported by the provider, which may exceed `tracks.len()`.
    pub total: Option<usize>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Delivery {
    /// Single HTTP resource, range requests where `seekable`.
    Progressive,
    /// HLS playlist (media or master).
    Hls,
    /// An HTTP body without an end, always at the present. It may carry song
    /// titles when asked with `Icy-MetaData: 1`, and is simply asked for again
    /// when it breaks.
    Broadcast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Container {
    WebM,
    Ogg,
    Mp4,
    Mp3,
    Aac,
    Flac,
    Wav,
    Aiff,
    Caf,
    MpegTs,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Opus,
    Aac,
    Mp3,
    Vorbis,
    Flac,
    Alac,
    Pcm,
    #[default]
    Unknown,
}

/// The same audio as a [`MediaSource`], encoded smaller.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rendition {
    /// As short lived and as secret as [`MediaSource::url`].
    pub url: String,
    pub bitrate_bps: u32,
    pub content_length: Option<u64>,
}

impl fmt::Debug for Rendition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rendition")
            .field("bitrate_bps", &self.bitrate_bps)
            .finish_non_exhaustive()
    }
}

/// Everything required to fetch one audio stream.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaSource {
    pub provider: ProviderId,
    /// Often signed and short lived; never log or persist it.
    pub url: String,
    /// Request headers the delivery host requires (user agent, referer, ...).
    pub headers: Vec<(String, String)>,
    pub expires_at: Option<SystemTime>,
    pub delivery: Delivery,
    pub container: Container,
    pub codec: Codec,
    pub bitrate_bps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub content_length: Option<u64>,
    pub seekable: bool,
    /// Set when the provider only offers a short preview of the recording.
    pub preview: bool,
    /// Smaller renditions in the same codec and container, from the same host
    /// and with the same headers. Unlike `url` they have not been tried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lighter: Vec<Rendition>,
}

impl MediaSource {
    pub fn progressive(provider: ProviderId, url: impl Into<String>) -> Self {
        Self {
            provider,
            url: url.into(),
            headers: Vec::new(),
            expires_at: None,
            delivery: Delivery::Progressive,
            container: Container::Unknown,
            codec: Codec::Unknown,
            bitrate_bps: None,
            sample_rate: None,
            content_length: None,
            seekable: true,
            preview: false,
            lighter: Vec::new(),
        }
    }

    /// The best of the lighter renditions within `max_bps`, as a source of its
    /// own; `None` when this one fits already or none of them does.
    pub fn within(&self, max_bps: u32) -> Option<Self> {
        if self.bitrate_bps? <= max_bps {
            return None;
        }
        let fitting = self.lighter.iter().filter(|r| r.bitrate_bps <= max_bps);
        let best = fitting.max_by_key(|r| r.bitrate_bps)?;
        Some(Self {
            url: best.url.clone(),
            bitrate_bps: Some(best.bitrate_bps),
            content_length: best.content_length,
            lighter: Vec::new(),
            ..self.clone()
        })
    }

    /// True when the source expires within `margin` from now.
    pub fn expires_within(&self, margin: Duration) -> bool {
        self.expires_at
            .is_some_and(|at| at <= SystemTime::now() + margin)
    }

    /// Host only, safe for logs.
    pub fn host(&self) -> String {
        url::Url::parse(&self.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_else(|| "invalid".into())
    }
}

impl fmt::Debug for MediaSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaSource")
            .field("provider", &self.provider)
            .field("host", &self.host())
            .field("delivery", &self.delivery)
            .field("container", &self.container)
            .field("codec", &self.codec)
            .field("bitrate_bps", &self.bitrate_bps)
            .field("seekable", &self.seekable)
            .field("preview", &self.preview)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_keys_round_trip() {
        for provider in ProviderId::ALL {
            assert_eq!(provider.key().parse::<ProviderId>(), Ok(provider));
        }
    }

    #[test]
    fn media_source_debug_hides_signed_url() {
        let source =
            MediaSource::progressive(ProviderId::YouTube, "https://cdn.example.com/a?sig=SECRET");
        assert!(!format!("{source:?}").contains("SECRET"));
    }

    #[test]
    fn the_best_rendition_within_a_limit_is_found() {
        let mut source = MediaSource::progressive(ProviderId::YouTube, "https://example.com/130");
        source.bitrate_bps = Some(130_000);
        source.content_length = Some(130);
        source.lighter = [70_000, 50_000]
            .map(|bitrate_bps| Rendition {
                url: format!("https://example.com/{bitrate_bps}?sig=SECRET"),
                bitrate_bps,
                content_length: Some(bitrate_bps.into()),
            })
            .into();
        assert!(!format!("{:?}", source.lighter).contains("SECRET"));

        assert_eq!(source.within(130_000), None);
        assert_eq!(source.within(40_000), None);
        for (limit, expected) in [(129_999, 70_000), (70_000, 70_000), (69_999, 50_000)] {
            let found = source.within(limit).unwrap();
            assert_eq!(found.bitrate_bps, Some(expected));
            assert_eq!(found.content_length, Some(expected.into()));
            assert!(found.url.contains(&expected.to_string()));
            assert!(found.lighter.is_empty());
        }
        // Nothing can be said about a source of unknown bitrate.
        source.bitrate_bps = None;
        assert_eq!(source.within(1), None);
    }
}
