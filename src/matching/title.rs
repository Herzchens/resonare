//! Splits a raw title into the composition name, aliases and version markers.

use serde::{Deserialize, Serialize};

use super::text::{contains_phrase, normalize};

/// A performance or rendition that makes a recording distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Version {
    Cover,
    Remix,
    Live,
    Instrumental,
    Karaoke,
    Acoustic,
    SpedUp,
    Slowed,
    Nightcore,
    BassBoosted,
    EightD,
    Extended,
    Edit,
    Demo,
    Mashup,
    Piano,
    Orchestral,
    /// Teasers, reactions, tutorials: never the recording itself.
    NotARecording,
}

impl Version {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "cover" => Self::Cover,
            "remix" => Self::Remix,
            "live" => Self::Live,
            "instrumental" => Self::Instrumental,
            "karaoke" => Self::Karaoke,
            "acoustic" => Self::Acoustic,
            "sped-up" | "spedup" => Self::SpedUp,
            "slowed" => Self::Slowed,
            "nightcore" => Self::Nightcore,
            _ => return None,
        })
    }
}

/// Keywords that identify a version only when set apart from the title
/// (bracketed or in a suffix), because they are also ordinary words.
const SCOPED: &[(&str, Version)] = &[
    ("cover", Version::Cover),
    ("covered", Version::Cover),
    ("live", Version::Live),
    ("concert", Version::Live),
    ("liveshow", Version::Live),
    ("remix", Version::Remix),
    ("mix", Version::Remix),
    ("rework", Version::Remix),
    ("bootleg", Version::Remix),
    ("flip", Version::Remix),
    ("vip", Version::Remix),
    ("instrumental", Version::Instrumental),
    ("inst", Version::Instrumental),
    ("beat", Version::Instrumental),
    ("acoustic", Version::Acoustic),
    ("mộc", Version::Acoustic),
    ("slowed", Version::Slowed),
    ("reverb", Version::Slowed),
    ("extended", Version::Extended),
    ("edit", Version::Edit),
    ("demo", Version::Demo),
    ("piano", Version::Piano),
    ("orchestral", Version::Orchestral),
    ("orchestra", Version::Orchestral),
    ("preview", Version::NotARecording),
    ("trailer", Version::NotARecording),
];

/// Keywords unambiguous enough to apply anywhere in a title.
const GLOBAL: &[(&str, Version)] = &[
    ("remix", Version::Remix),
    ("nightcore", Version::Nightcore),
    ("sped up", Version::SpedUp),
    ("speed up", Version::SpedUp),
    ("spedup", Version::SpedUp),
    ("slowed", Version::Slowed),
    ("karaoke", Version::Karaoke),
    ("instrumental", Version::Instrumental),
    ("off vocal", Version::Instrumental),
    ("nhạc không lời", Version::Instrumental),
    ("bass boosted", Version::BassBoosted),
    ("8d audio", Version::EightD),
    ("mashup", Version::Mashup),
    ("liên khúc", Version::Mashup),
    ("medley", Version::Mashup),
    ("1 hour", Version::Extended),
    ("10 hours", Version::Extended),
    ("live at", Version::Live),
    ("live in", Version::Live),
    ("live from", Version::Live),
    ("cover by", Version::Cover),
    ("piano cover", Version::Cover),
    ("teaser", Version::NotARecording),
    ("reaction", Version::NotARecording),
    ("tutorial", Version::NotARecording),
    ("翻唱", Version::Cover),
    ("翻自", Version::Cover),
    ("歌ってみた", Version::Cover),
    ("커버", Version::Cover),
    ("hát lại", Version::Cover),
    ("现场", Version::Live),
    ("現場", Version::Live),
    ("演唱会", Version::Live),
    ("演唱會", Version::Live),
    ("ライブ", Version::Live),
    ("라이브", Version::Live),
    ("混音", Version::Remix),
    ("リミックス", Version::Remix),
    ("伴奏", Version::Instrumental),
    ("纯音乐", Version::Instrumental),
    ("純音樂", Version::Instrumental),
    ("インスト", Version::Instrumental),
    ("カラオケ", Version::Karaoke),
    ("加速版", Version::SpedUp),
    ("降速版", Version::Slowed),
    ("不插电", Version::Acoustic),
    ("アコースティック", Version::Acoustic),
    ("串烧", Version::Mashup),
];

/// Language renditions: a different vocal language is a different recording.
const LANGUAGES: &[(&str, &str)] = &[
    ("粤语", "yue"),
    ("粵語", "yue"),
    ("广东话", "yue"),
    ("cantonese", "yue"),
    ("国语", "zh"),
    ("國語", "zh"),
    ("mandarin", "zh"),
    ("chinese ver", "zh"),
    ("chinese version", "zh"),
    ("japanese ver", "ja"),
    ("japanese version", "ja"),
    ("日本語", "ja"),
    ("korean ver", "ko"),
    ("korean version", "ko"),
    ("english ver", "en"),
    ("english version", "en"),
    ("lời việt", "vi"),
    ("vietnamese ver", "vi"),
    ("vietnamese version", "vi"),
    ("thai ver", "th"),
    ("thai version", "th"),
];

/// Presentation noise that does not change the recording.
const NOISE: &[&str] = &[
    "official music video",
    "official video",
    "official audio",
    "official mv",
    "official lyric video",
    "official visualizer",
    "official",
    "music video",
    "lyric video",
    "lyrics video",
    "lyrics",
    "lyric",
    "visualizer",
    "audio",
    "video",
    "mv",
    "m v",
    "hd",
    "4k",
    "1080p",
    "hq",
    "full",
    "vietsub",
    "engsub",
    "pinyin",
    "color coded",
    "remastered",
    "remaster",
    "官方",
    "公式",
    "官方版",
    "完整版",
    "高音质",
    "动态歌词",
    "歌詞",
    "歌词",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedTitle {
    /// Normalised composition name without markers.
    pub core: String,
    /// Normalised alternative names (translations, bracketed names, segments).
    pub aliases: Vec<String>,
    /// Sorted and deduplicated.
    pub versions: Vec<Version>,
    pub language: Option<&'static str>,
    pub featured: Vec<String>,
}

impl ParsedTitle {
    pub fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.core.as_str())
            .chain(self.aliases.iter().map(String::as_str))
            .filter(|s| !s.is_empty())
    }
}

fn closing(c: char) -> Option<char> {
    Some(match c {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        '（' => '）',
        '【' => '】',
        '「' => '」',
        '『' => '』',
        '《' => '》',
        '〈' => '〉',
        _ => return None,
    })
}

/// Separates text outside brackets from each bracketed group.
fn split_brackets(title: &str) -> (String, Vec<String>) {
    let mut outside = String::new();
    let mut groups = Vec::new();
    let mut open: Vec<char> = Vec::new();
    let mut current = String::new();
    for c in title.chars() {
        if let Some(end) = closing(c) {
            if open.is_empty() {
                outside.push(' ');
            } else {
                current.push(' ');
            }
            open.push(end);
        } else if open.last() == Some(&c) {
            open.pop();
            if open.is_empty() {
                groups.push(std::mem::take(&mut current));
            }
        } else if open.is_empty() {
            outside.push(c);
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        groups.push(current);
    }
    (outside, groups)
}

fn scan(table: &[(&str, Version)], text: &str, into: &mut Vec<Version>) -> bool {
    let before = into.len();
    into.extend(
        table
            .iter()
            .filter(|(word, _)| contains_phrase(text, word))
            .map(|(_, v)| *v),
    );
    into.len() > before
}

fn strip_noise(text: &str) -> String {
    let mut text = format!(" {text} ");
    for word in NOISE {
        if word.chars().any(super::text::is_cjk) {
            text = text.replace(word, " ");
        } else {
            let spaced = format!(" {word} ");
            while text.contains(&spaced) {
                text = text.replace(&spaced, " ");
            }
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn featured_artists(text: &str) -> Option<&str> {
    ["featuring ", "feat ", "ft "]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
}

pub fn parse(title: &str) -> ParsedTitle {
    let mut parsed = ParsedTitle::default();
    let (outside, groups) = split_brackets(title);

    let whole = normalize(title);
    scan(GLOBAL, &whole, &mut parsed.versions);
    parsed.language = LANGUAGES
        .iter()
        .find(|(word, _)| contains_phrase(&whole, word))
        .map(|(_, tag)| *tag);

    let mut aliases = Vec::new();
    for group in groups {
        let norm = normalize(&group);
        if norm.is_empty() {
            continue;
        }
        if let Some(names) = featured_artists(&norm) {
            parsed.featured.push(names.to_owned());
            continue;
        }
        let versioned = scan(SCOPED, &norm, &mut parsed.versions)
            || GLOBAL.iter().any(|(w, _)| contains_phrase(&norm, w))
            || LANGUAGES.iter().any(|(w, _)| contains_phrase(&norm, w));
        // "Original Mix" is the original recording.
        if norm == "original mix" || norm == "original" {
            parsed.versions.retain(|v| *v != Version::Remix);
            continue;
        }
        if !versioned {
            let name = strip_noise(&norm);
            if !name.is_empty() {
                aliases.push(name);
            }
        }
    }

    // Suffix segments: "Title - Live at X", "Artist | Title | Official MV".
    let segments: Vec<&str> = outside
        .split([('|'), '｜', '/', '–', '\u{2014}'])
        .flat_map(|s| s.split(" - "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let mut names = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        let mut norm = normalize(segment);
        if let Some(at) = [" feat ", " ft ", " featuring "]
            .iter()
            .find_map(|m| norm.find(m).map(|i| (i, m.len())))
        {
            parsed.featured.push(norm[at.0 + at.1..].to_owned());
            norm.truncate(at.0);
        }
        if index > 0 && scan(SCOPED, &norm, &mut parsed.versions) {
            continue;
        }
        let name = strip_noise(&norm);
        if !name.is_empty() {
            names.push(name);
        }
    }

    // Prefer the plain outside text; CJK uploads often hold the name inside
    // brackets, which stays available as an alias.
    parsed.core = if names.is_empty() {
        aliases.first().cloned().unwrap_or_default()
    } else {
        names.join(" ")
    };
    if names.len() > 1 {
        aliases.extend(names);
    }
    aliases.retain(|a| *a != parsed.core);
    aliases.dedup();
    parsed.aliases = aliases;
    parsed.versions.sort_unstable();
    parsed.versions.dedup();
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_is_not_a_version() {
        let t = parse("Artist - Song Name (Official Music Video) [4K]");
        assert_eq!(t.versions, []);
        assert!(t.names().any(|n| n == "song name"), "{t:?}");
    }

    #[test]
    fn versions_in_brackets_and_suffixes() {
        assert_eq!(parse("Song (Live)").versions, [Version::Live]);
        assert_eq!(
            parse("Song - Acoustic Version").versions,
            [Version::Acoustic]
        );
        assert_eq!(parse("Song (KAIZ Remix)").versions, [Version::Remix]);
        assert_eq!(parse("晴天 现场版").versions, [Version::Live]);
        assert_eq!(parse("Song (Original Mix)").versions, []);
    }

    #[test]
    fn ordinary_words_are_not_versions() {
        assert_eq!(parse("Live and Let Die").versions, []);
        assert_eq!(parse("Cover Me").versions, []);
        assert_eq!(parse("Beat It").versions, []);
    }

    #[test]
    fn cjk_bracket_title_and_language() {
        let t = parse("周杰倫 Jay Chou【晴天 Sunny Day】Official MV");
        assert!(t.names().any(|n| n == "晴天 sunny day"), "{t:?}");
        assert_eq!(parse("海阔天空 (粤语)").language, Some("yue"));
    }

    #[test]
    fn featured_artists_are_extracted() {
        let t = parse("Song (feat. Someone)");
        assert_eq!(t.core, "song");
        assert_eq!(t.featured, ["someone"]);
    }
}
