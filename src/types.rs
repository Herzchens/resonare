use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// A music service, or another place audio comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ProviderId {
    /// YouTube.
    YouTube,
    /// YouTube Music.
    YouTubeMusic,
    /// Spotify, metadata only.
    Spotify,
    /// SoundCloud.
    SoundCloud,
    /// Apple Music, metadata only.
    AppleMusic,
    /// Deezer, metadata only.
    Deezer,
    /// NetEase Cloud Music.
    NetEase,
    /// QQ Music.
    QqMusic,
    /// Bilibili.
    Bilibili,
    /// NicoNico.
    NicoNico,
    /// Audius.
    Audius,
    /// Jamendo.
    Jamendo,
    /// Audiomack.
    Audiomack,
    /// Bandcamp.
    Bandcamp,
    /// hearthis.at.
    HearThis,
    /// Internet Archive.
    InternetArchive,
    /// Public files on Google Drive.
    GoogleDrive,
    /// Public videos on Facebook.
    Facebook,
    /// Public videos on TikTok.
    TikTok,
    /// Twitch channels, recordings and clips.
    Twitch,
    /// Broadcasts found in a station directory.
    Radio,
    /// Direct audio URLs and chat attachments.
    Direct,
}

impl ProviderId {
    /// Every provider, also those this build leaves out.
    pub const ALL: &'static [Self] = &Self::EVERY;

    pub(crate) const EVERY: [Self; 22] = [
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
        Self::Facebook,
        Self::TikTok,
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
            Self::Facebook => "facebook",
            Self::TikTok => "tiktok",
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
            Self::Facebook => cfg!(feature = "facebook"),
            Self::TikTok => cfg!(feature = "tiktok"),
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

    /// Name to show to people.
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
            Self::Facebook => "Facebook",
            Self::TikTok => "TikTok",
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
            "facebook" | "fb" => Self::Facebook,
            "tiktok" => Self::TikTok,
            "twitch" => Self::Twitch,
            "radio" | "internetradio" => Self::Radio,
            "direct" | "url" => Self::Direct,
            _ => return Err(()),
        })
    }
}

/// The kind of an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum EntityKind {
    /// A recording.
    #[default]
    Track,
    /// An album, single or EP.
    Album,
    /// An artist or channel.
    Artist,
    /// A playlist.
    Playlist,
    /// A video.
    Video,
}

/// Metadata for one playable (or matchable) item on one provider.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct TrackInfo {
    /// Where the item was found.
    pub provider: ProviderId,
    /// Provider-native identifier, sufficient to re-resolve the item.
    pub id: String,
    /// Canonical public page URL (never a signed stream URL).
    pub url: String,
    /// Title as the provider gives it.
    pub title: String,
    /// Alternative or translated titles supplied by the provider.
    pub aliases: Vec<String>,
    /// Performers, main ones first.
    pub artists: Vec<String>,
    /// Album, when stated.
    pub album: Option<String>,
    /// Length; `None` when unknown or live.
    pub duration: Option<Duration>,
    /// International recording code, when stated.
    pub isrc: Option<String>,
    /// Address of the cover.
    pub artwork: Option<String>,
    /// BCP-47-like vocal language only when the provider states it.
    pub language: Option<String>,
    /// Marked explicit, when stated.
    pub explicit: Option<bool>,
    /// Provider marks this as an official catalog or artist upload.
    pub official: bool,
    /// Plays or a similar count. Comparable within one provider only.
    pub popularity: Option<u64>,
    /// A broadcast that is on now.
    pub live: bool,
    /// Only a part of the song it names, as in a short video.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub excerpt: bool,
}

impl TrackInfo {
    /// A track of which only this is known.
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
            excerpt: false,
        }
    }

    /// The artists, separated by commas.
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

impl fmt::Debug for TrackInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The query of a direct link may hold a signature, as that of a chat
        // attachment does.
        let shown = |address: &'_ str| match self.provider {
            ProviderId::Direct => address.split(['?', '#']).next().map(str::to_owned),
            _ => Some(address.to_owned()),
        };
        f.debug_struct("TrackInfo")
            .field("provider", &self.provider)
            .field("id", &shown(&self.id).unwrap_or_default())
            .field("url", &shown(&self.url).unwrap_or_default())
            .field("title", &self.title)
            .field("artists", &self.artists)
            .field("album", &self.album)
            .field("duration", &self.duration)
            .field("live", &self.live)
            .finish_non_exhaustive()
    }
}

/// An album, artist page or playlist with its tracks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Collection {
    /// Where it was found.
    pub provider: ProviderId,
    /// Album, artist or playlist.
    pub kind: EntityKind,
    /// Identifier at the provider.
    pub id: String,
    /// Public page.
    pub url: String,
    /// Name of it.
    pub title: String,
    /// Artist or curator, when stated.
    pub author: Option<String>,
    /// Address of the cover.
    pub artwork: Option<String>,
    /// The tracks, in order.
    pub tracks: Vec<TrackInfo>,
    /// Total reported by the provider, which may exceed `tracks.len()`.
    pub total: Option<usize>,
    /// `tracks` was cut at the configured length.
    pub truncated: bool,
}

impl Collection {
    /// An empty collection; the optional fields start unset.
    pub fn new(
        provider: ProviderId,
        kind: EntityKind,
        id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            provider,
            kind,
            id: id.into(),
            url: url.into(),
            title: title.into(),
            author: None,
            artwork: None,
            tracks: Vec::new(),
            total: None,
            truncated: false,
        }
    }
}

/// How a stream is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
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

/// The file format around the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Container {
    /// WebM or Matroska.
    WebM,
    /// Ogg.
    Ogg,
    /// MP4 or M4A.
    Mp4,
    /// Bare MP3 frames.
    Mp3,
    /// Bare AAC frames (ADTS).
    Aac,
    /// FLAC.
    Flac,
    /// WAV.
    Wav,
    /// AIFF.
    Aiff,
    /// Core Audio Format.
    Caf,
    /// MPEG transport stream.
    MpegTs,
    /// Not stated by the provider.
    #[default]
    Unknown,
}

/// The compression of the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum Codec {
    /// Opus.
    Opus,
    /// AAC.
    Aac,
    /// MP3.
    Mp3,
    /// Vorbis.
    Vorbis,
    /// FLAC.
    Flac,
    /// Apple Lossless.
    Alac,
    /// Uncompressed.
    Pcm,
    /// Not stated by the provider.
    #[default]
    Unknown,
}

/// The same audio as a [`MediaSource`], encoded smaller.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Rendition {
    /// As short lived and as secret as [`MediaSource::url`].
    pub url: String,
    /// Bits a second.
    pub bitrate_bps: u32,
    /// Size in bytes, when stated.
    pub content_length: Option<u64>,
}

impl Rendition {
    /// A rendition of unknown length.
    pub fn new(url: impl Into<String>, bitrate_bps: u32) -> Self {
        Self {
            url: url.into(),
            bitrate_bps,
            content_length: None,
        }
    }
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
#[non_exhaustive]
pub struct MediaSource {
    /// Who serves it.
    pub provider: ProviderId,
    /// Often signed and short lived; never log or persist it.
    pub url: String,
    /// Request headers the delivery host requires (user agent, referer, ...).
    pub headers: Vec<(String, String)>,
    /// When `url` stops working, when stated.
    pub expires_at: Option<SystemTime>,
    /// How it is sent.
    pub delivery: Delivery,
    /// The file format.
    pub container: Container,
    /// The compression.
    pub codec: Codec,
    /// Bits a second, when stated.
    pub bitrate_bps: Option<u32>,
    /// Samples a second, when stated.
    pub sample_rate: Option<u32>,
    /// Size in bytes, when stated.
    pub content_length: Option<u64>,
    /// Range requests work.
    pub seekable: bool,
    /// Set when the provider only offers a short preview of the recording.
    pub preview: bool,
    /// Smaller renditions in the same codec and container, from the same host
    /// and with the same headers. Unlike `url` they have not been tried.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lighter: Vec<Rendition>,
}

impl MediaSource {
    /// A plain HTTP resource of unknown format.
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

    /// Approximate heap footprint used by cache memory budgets.
    pub(crate) fn weight(&self) -> usize {
        let pair = |(name, value): &(String, String)| {
            size_of::<(String, String)>() + name.len() + value.len()
        };
        size_of::<Self>()
            + self.url.len()
            + self.headers.iter().map(pair).sum::<usize>()
            + self
                .lighter
                .iter()
                .map(|r| size_of::<Rendition>() + r.url.len())
                .sum::<usize>()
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

/// The compression of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum VideoCodec {
    /// H.264 (AVC), which plays nearly everywhere.
    H264,
    /// H.265 (HEVC).
    H265,
    /// VP9.
    Vp9,
    /// AV1.
    Av1,
    /// Not stated by the provider.
    #[default]
    Unknown,
}

/// Everything required to fetch the picture of a video.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct VideoSource {
    /// Who serves it.
    pub provider: ProviderId,
    /// Often signed and short lived; never log or persist it.
    pub url: String,
    /// Request headers the delivery host requires (user agent, referer, ...).
    pub headers: Vec<(String, String)>,
    /// When `url` stops working, when stated.
    pub expires_at: Option<SystemTime>,
    /// How it is sent.
    pub delivery: Delivery,
    /// The file format.
    pub container: Container,
    /// The compression.
    pub codec: VideoCodec,
    /// Pixels from left to right, when stated.
    pub width: Option<u32>,
    /// Pixels from top to bottom, when stated.
    pub height: Option<u32>,
    /// Bits a second, when stated.
    pub bitrate_bps: Option<u32>,
    /// Size in bytes, when stated.
    pub content_length: Option<u64>,
    /// Whether the sound comes with it. If not, `resolve_audio` finds it as a
    /// stream of its own.
    pub sound: bool,
}

/// A file or stream that holds the sound as well, of a picture of which nothing
/// is known.
impl From<MediaSource> for VideoSource {
    fn from(media: MediaSource) -> Self {
        Self {
            provider: media.provider,
            url: media.url,
            headers: media.headers,
            expires_at: media.expires_at,
            delivery: media.delivery,
            container: media.container,
            codec: VideoCodec::Unknown,
            width: None,
            height: None,
            bitrate_bps: None,
            content_length: media.content_length,
            sound: true,
        }
    }
}

impl fmt::Debug for VideoSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoSource")
            .field("provider", &self.provider)
            .field("delivery", &self.delivery)
            .field("container", &self.container)
            .field("codec", &self.codec)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bitrate_bps", &self.bitrate_bps)
            .field("sound", &self.sound)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_keys_round_trip() {
        for &provider in ProviderId::ALL {
            assert_eq!(provider.key().parse::<ProviderId>(), Ok(provider));
        }
    }

    #[test]
    fn media_source_debug_hides_signed_url() {
        let source =
            MediaSource::progressive(ProviderId::YouTube, "https://cdn.example.com/a?sig=SECRET");
        assert!(!format!("{source:?}").contains("SECRET"));
        assert!(!format!("{:?}", VideoSource::from(source)).contains("SECRET"));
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

        let bare = MediaSource::progressive(ProviderId::YouTube, "https://example.com/130");
        let addresses: usize = source.lighter.iter().map(|r| r.url.len()).sum();
        assert!(source.weight() >= bare.weight() + addresses);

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
