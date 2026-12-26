//! Splits a raw title into the composition name, aliases and version markers.

use serde::{Deserialize, Serialize};

use super::text::{Phrases, find_phrase, is_cjk, normalize, tokens};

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
    /// Voices without the music.
    Acapella,
    /// Recorded anew by the same performer.
    Rerecorded,
    Reprise,
    /// Teasers, reactions, tutorials: never the recording itself.
    NotARecording,
}

impl Version {
    /// Whether somebody made it of the recording, who may be named.
    fn is_made(&self) -> bool {
        matches!(self, Self::Remix | Self::Edit | Self::Extended)
    }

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
    ("instrumentals", Version::Instrumental),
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
    ("big band", Version::Orchestral),
    ("symphonic", Version::Orchestral),
    ("string quartet", Version::Orchestral),
    ("instrumentale", Version::Instrumental),
    ("strumentale", Version::Instrumental),
    ("performance track", Version::Karaoke),
    ("8d", Version::EightD),
    ("mixed", Version::Remix),
    ("tour", Version::Live),
    ("dub", Version::Remix),
    ("unplugged", Version::Live),
    ("playback", Version::Karaoke),
    ("reprise", Version::Reprise),
    ("rehearsal", Version::Demo),
    ("outtake", Version::Demo),
    ("tribute", Version::Cover),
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
    ("karaoké", Version::Karaoke),
    ("sing along", Version::Karaoke),
    ("sing a long", Version::Karaoke),
    ("singalong", Version::Karaoke),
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
    ("ao vivo", Version::Live),
    ("en vivo", Version::Live),
    ("dal vivo", Version::Live),
    ("en directo", Version::Live),
    ("en concert", Version::Live),
    ("acústico", Version::Acoustic),
    ("acústica", Version::Acoustic),
    ("acustico", Version::Acoustic),
    ("acustica", Version::Acoustic),
    ("acoustique", Version::Acoustic),
    ("a cappella", Version::Acapella),
    ("a capella", Version::Acapella),
    ("acappella", Version::Acapella),
    ("acapella", Version::Acapella),
    ("re recorded", Version::Rerecorded),
    ("rerecorded", Version::Rerecorded),
    ("re recording", Version::Rerecorded),
    ("8 bit", Version::Cover),
    ("16 bit", Version::Cover),
    ("chiptune", Version::Cover),
    ("music box", Version::Cover),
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
    ("巡演", Version::Live),
    ("巡回", Version::Live),
    ("巡迴", Version::Live),
    ("音乐节", Version::Live),
    ("音樂節", Version::Live),
    ("ライブ", Version::Live),
    ("라이브", Version::Live),
    ("混音", Version::Remix),
    ("dj版", Version::Remix),
    ("dj 版", Version::Remix),
    ("钢琴版", Version::Piano),
    ("鋼琴版", Version::Piano),
    ("リミックス", Version::Remix),
    ("伴奏", Version::Instrumental),
    ("纯音乐", Version::Instrumental),
    ("純音樂", Version::Instrumental),
    ("インスト", Version::Instrumental),
    ("カラオケ", Version::Karaoke),
    ("ktv", Version::Karaoke),
    ("练唱", Version::Karaoke),
    ("練唱", Version::Karaoke),
    ("加速版", Version::SpedUp),
    ("降速版", Version::Slowed),
    ("不插电", Version::Acoustic),
    ("アコースティック", Version::Acoustic),
    ("串烧", Version::Mashup),
];

const MONTHS: &[&str] = &[
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

const SOLD_LIVE: &[&str] = &["ao vivo", "en vivo"];

/// How those who sell copies of a song put it, mostly besides a word above.
const COPIES: &[(&str, Version)] = &[
    ("made popular by", Version::Cover),
    ("made famous by", Version::Cover),
    ("in the style of", Version::Cover),
    ("originally performed by", Version::Cover),
    ("originally by", Version::Cover),
    ("as performed by", Version::Cover),
    ("performed by", Version::Cover),
    ("tribute to", Version::Cover),
    ("rendu célèbre par", Version::Cover),
    ("原曲歌手", Version::Cover),
    ("popularizado por", Version::Cover),
    ("al estilo de", Version::Cover),
    ("without vocals", Version::Instrumental),
    ("no vocals", Version::Instrumental),
    ("backing track", Version::Instrumental),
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

/// Presentation that does not change the recording, in words that name no song.
const NOISE: &[&str] = &[
    "official music video",
    "official video",
    "official audio",
    "audio only",
    "official mv",
    "official m v",
    "official lyric video",
    "official visualizer",
    "music video",
    "lyric video",
    "lyrics video",
    "mv",
    "4k",
    "1080p",
    "vietsub",
    "engsub",
    "pinyin",
    "color coded",
    "remastered",
    "remaster",
    "original mix",
    "original version",
    "bản gốc",
    "官方版",
    "官方",
    "公式",
    "完整版",
    "高音质",
    "动态歌词",
    "歌詞",
    "歌词",
    "原版",
    "オリジナルミックス",
];

/// Presentation in words that also occur in names: "Video Games", "Full Moon".
const ORDINARY_NOISE: &[&str] = &[
    "official",
    "lyrics",
    "lyric",
    "visualizer",
    "audio",
    "video",
    "hd",
    "hq",
    "full",
];

/// What else the words of a label may be.
const FILLER: &[&str] = &[
    "version",
    "ver",
    "版",
    "original",
    "album",
    "single",
    "radio",
    "studio",
    "session",
    "sessions",
    "performance",
    "stereo",
    "mono",
    "explicit",
    "clean",
    "deluxe",
    "standard",
    "movie",
    "film",
    "soundtrack",
    "ost",
    "inch",
];

/// After one of these, a word that could be a label belongs to a phrase: "Run
/// for Cover", "We Got the Beat".
const LEADS_ON: &[&str] = &[
    "the", "a", "an", "my", "your", "our", "his", "her", "their", "to", "for", "of", "under", "i",
    "we", "you", "they", "me", "us", "it",
];

/// What tells pieces of one work apart, besides numbers.
const PIECES: &[&str] = &[
    "part", "pt", "vol", "volume", "act", "chapter", "episode", "ep", "take", "solo",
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
    /// What a version that is none of [`Version`] is called: "taylors" of
    /// "Taylor's Version".
    pub edition: Option<String>,
    /// Who made the remix, where the label says it.
    pub remixer: Option<String>,
    /// Where a concert was, where the label says it.
    pub place: Option<String>,
    /// Live, in the words with which songs of Brazil and of Latin America are
    /// sold that have no other recording. Other catalogs leave them out.
    pub sold_live: bool,
    /// What only a bracket after another name says.
    pub aside: Option<String>,
    /// The name with what a bracket after it says, where that may belong to it.
    pub whole: Option<String>,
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
/// The flag tells that these brackets may as well quote the title.
pub(super) fn split_brackets(title: &str) -> (String, Vec<(bool, String)>) {
    let mut outside = String::new();
    let mut groups = Vec::new();
    let mut open: Vec<char> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in title.chars() {
        if let Some(end) = closing(c) {
            if open.is_empty() {
                outside.push(' ');
                quoted = matches!(c, '【' | '「' | '『' | '《' | '〈');
            } else {
                current.push(' ');
            }
            open.push(end);
        } else if open.last() == Some(&c) {
            open.pop();
            if open.is_empty() {
                groups.push((quoted, std::mem::take(&mut current)));
            }
        } else if open.is_empty() {
            outside.push(c);
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        groups.push((quoted, current));
    }
    (outside, groups)
}

fn scan(table: &[(&str, Version)], text: &str, into: &mut Vec<Version>) -> bool {
    let before = into.len();
    let text = Phrases::new(text);
    into.extend(
        table
            .iter()
            .filter(|(word, _)| text.contain(word))
            .map(|(_, v)| *v),
    );
    into.len() > before
}

/// The years a title names, except those of a remaster. Two digits are one of
/// the last century, as in "Live '92".
fn years(title: &str) -> Vec<u16> {
    let title = normalize(title);
    let words = tokens(&title);
    let remaster = |word: &&str| word.starts_with("remaster");
    let mut years = Vec::new();
    for (n, word) in words.iter().enumerate() {
        let beside = &words[n.saturating_sub(2)..(n + 3).min(words.len())];
        let year = match word.parse::<u16>() {
            Ok(year @ 50..=99) if word.len() == 2 => 1900 + year,
            Ok(year @ 1950..=2099) => year,
            _ => continue,
        };
        if !beside.iter().any(remaster) {
            years.push(year);
        }
    }
    years
}

/// Whether each title names a year that the other does not.
pub fn differ_in_year(a: &str, b: &str) -> bool {
    let (a, b) = (years(a), years(b));
    a.iter().any(|year| !b.contains(year)) && b.iter().any(|year| !a.contains(year))
}

/// The kind of copy a title sells the song as.
pub fn sold_as(title: &str) -> Option<Version> {
    let title = normalize(title);
    let title = Phrases::new(&title);
    let mut known = COPIES.iter();
    known.find_map(|(words, version)| title.contain(words).then_some(*version))
}

/// Whether `name`, that of a performer or an album, is one of karaoke.
pub fn names_karaoke(name: &str) -> bool {
    let name = normalize(name);
    let name = Phrases::new(&name);
    let mut words = GLOBAL.iter().filter(|(_, v)| *v == Version::Karaoke);
    words.any(|(word, _)| name.contain(word))
}

/// Whether a label of the album, set apart from its name, says that it has no
/// vocals. One that says more, such as "with instrumentals", has the song too.
pub fn is_instrumental_album(name: &str) -> bool {
    let (outside, groups) = split_brackets(name);
    let suffixes = outside.split(" - ").skip(1).map(str::to_owned);
    let mut labels = groups.into_iter().map(|(_, label)| label).chain(suffixes);
    labels.any(|label| {
        matches!(
            without_noise(&normalize(&label)).as_str(),
            "instrumental" | "instrumentals"
        )
    })
}

fn without_noise(text: &str) -> String {
    let phrases = Phrases::new(text);
    let mut text = text.to_owned();
    for word in NOISE.iter().filter(|word| phrases.may_contain(word)) {
        while let Some(at) = find_phrase(&text, word) {
            text.replace_range(at..at + word.len(), " ");
        }
    }
    let mut left = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if left == "m v" || left.ends_with(" m v") {
        left.truncate(left.len() - 3);
        left.truncate(left.trim_end().len());
    }
    left
}

fn is_number(word: &str) -> bool {
    word.bytes().all(|b| b.is_ascii_digit())
}

/// Whether nothing in `text` could be a name: it only says which version this
/// is or how it is presented.
fn is_label(text: &str) -> bool {
    let mut left = without_noise(text);
    let mut says = left != text;
    let phrases = Phrases::new(text);
    let markers = GLOBAL.iter().map(|(word, _)| *word);
    let markers = markers.chain(LANGUAGES.iter().map(|(word, _)| *word));
    for word in markers.filter(|word| phrases.may_contain(word)) {
        while let Some(at) = find_phrase(&left, word) {
            left.replace_range(at..at + word.len(), " ");
            says = true;
        }
    }
    let known = tokens(&left).into_iter().all(|word| {
        let label = ORDINARY_NOISE.contains(&word)
            || matches!(word, "version" | "ver" | "版")
            || SCOPED.iter().any(|(scoped, _)| *scoped == word);
        says |= label;
        label || is_number(word) || FILLER.contains(&word)
    });
    known && says
}

/// `text` without the presentation around the name, unless that is the name.
fn name_in(text: &str) -> String {
    let left = without_noise(text);
    let words: Vec<&str> = left.split_whitespace().collect();
    let noise = |word: &str| ORDINARY_NOISE.contains(&word);
    let mut end = words
        .iter()
        .rposition(|word| !noise(word) && !is_number(word))
        .map_or(0, |last| last + 1);
    if end == 0 {
        // "Audio", "Full", "1999".
        return if left.is_empty() {
            text.to_owned()
        } else {
            left
        };
    }
    if LEADS_ON.contains(&words[end - 1]) && end < words.len() {
        end += 1;
    }
    let (name, tail) = words.split_at(end);
    let tail = tail.iter().filter(|word| !noise(word));
    name.iter()
        .chain(tail)
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Finds the version words of [`SCOPED`] in a text that may be a label or a
/// name with such a word in it: "Live at Wembley", but "Live and Let Die".
fn scan_label(text: &str, into: &mut Vec<Version>) -> bool {
    let before = into.len();
    let ends_in_year = text
        .rsplit(' ')
        .next()
        .is_some_and(|w| is_number(w) && w.len() == 4);
    let phrases = Phrases::new(text);
    for (word, version) in SCOPED {
        let Some(at) = phrases.find(word) else {
            continue;
        };
        let leads_on = text[..at]
            .split_whitespace()
            .next_back()
            .is_some_and(|word| LEADS_ON.contains(&word));
        let mut after = text[at + word.len()..].split_whitespace();
        let ends = after.next().is_none_or(|next| match next {
            "at" | "in" | "from" | "on" | "by" => after.next().is_some(),
            _ => {
                next.starts_with(is_cjk)
                    || is_number(next)
                    || is_label(next)
                    || FILLER.contains(&next)
            }
        });
        if !leads_on && (ends || ends_in_year) {
            into.push(*version);
        }
    }
    into.len() > before
}

/// The version that `word` asks for at the end of a text, if it may as well be
/// an ordinary word there.
pub(super) fn ordinary_version(word: &str) -> Option<Version> {
    let known = |table: &[(&str, Version)]| table.iter().find(|(w, _)| *w == word).map(|(_, v)| *v);
    known(SCOPED).filter(|_| known(GLOBAL).is_none())
}

/// What a label calls a version that nothing else here knows.
fn edition(label: &str) -> Option<String> {
    let label = without_noise(label);
    if let Some(take) = label.strip_prefix("take ")
        && is_number(take)
    {
        return Some(label);
    }
    if label.starts_with("alternate ") || label.starts_with("alternative ") {
        return Some(label);
    }
    // An occasion: "ZDF Starparade 1977". The year of a film is none.
    let dated = !years(&label).is_empty() && !label.starts_with("from ");
    if dated && label.contains(|c: char| c.is_alphabetic()) {
        return Some(label);
    }
    if let Some(year) = label.strip_suffix(" version")
        && is_number(year)
        && year.len() == 4
    {
        return Some(year.to_owned());
    }
    let label = label.trim_end_matches(|c: char| c == ' ' || c.is_ascii_digit());
    // "男声版", unlike those that say nothing, which are gone by now.
    if let Some(name) = label.strip_suffix('版').map(str::trim)
        && !name.is_empty()
    {
        return Some(name.to_owned());
    }
    let name = [" version", " ver", " session", " sessions", " jam"]
        .iter()
        .find_map(|word| label.strip_suffix(word))?;
    let words = name.split(' ').filter(|w| !ORDINARY_NOISE.contains(w));
    let name = words.collect::<Vec<_>>().join(" ");
    let last = name.rsplit(' ').next()?;
    (!name.is_empty() && !LEADS_ON.contains(&last)).then_some(name)
}

/// Where a label says a concert was: "stagecoach" of "Live at Stagecoach".
fn place(label: &str) -> Option<String> {
    let label = without_noise(label);
    let is_word = |word: &&str| {
        !is_number(word)
            && !FILLER.contains(word)
            && !LEADS_ON.contains(word)
            && !matches!(
                *word,
                "at" | "in" | "from" | "on" | "by" | "and" | "recorded"
            )
            && !MONTHS.iter().any(|month| word.starts_with(month))
            && !SCOPED.iter().any(|(scoped, _)| scoped == word)
    };
    let words = label.split(' ').filter(is_word).collect::<Vec<_>>();
    (!words.is_empty()).then(|| words.join(" "))
}

/// Whom a label of a remix or an edit names: "kaiz" of "KAIZ Remix".
fn remixer(label: &str) -> Option<String> {
    let label = without_noise(label);
    // How long it is, and for whom it was cut.
    const CUTS: &[&str] = &[
        "short", "long", "full", "length", "intro", "outro", "with", "club", "tv", "main", "dance",
        "edited", "cut",
    ];
    let is_word = |word: &&str| {
        !is_number(word)
            && !CUTS.contains(word)
            && !FILLER.contains(word)
            && !ORDINARY_NOISE.contains(word)
            && !LEADS_ON.contains(word)
            && !SCOPED.iter().any(|(scoped, _)| scoped == word)
    };
    let name = label.split(' ').filter(is_word).collect::<Vec<_>>();
    (!name.is_empty()).then(|| name.join(" "))
}

fn featured_artists(text: &str) -> Option<&str> {
    ["featuring ", "feat ", "ft "]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
}

/// The two names in one that is followed by its translation, such as "晴天
/// sunny day". Words that may as well tell versions apart are no name.
fn translated(name: &str) -> Option<[&str; 2]> {
    let is_wide = |word: &str| word.chars().all(is_cjk);
    let wide_first = is_wide(name.split(' ').next()?);
    let (at, _) = name.match_indices(' ').find(|(at, _)| {
        let next = name[at + 1..].split(' ').next();
        next.is_some_and(|word| is_wide(word) != wide_first)
    })?;
    let (first, second) = (&name[..at], &name[at + 1..]);
    let (wide, narrow) = if wide_first {
        (first, second)
    } else {
        (second, first)
    };
    let names = wide.chars().filter(|c| is_cjk(*c)).count() > 1
        && wide.split(' ').all(is_wide)
        && !narrow.contains(is_cjk)
        && narrow.contains(' ')
        && !narrow.split(' ').any(|word| {
            is_number(word)
                || PIECES.contains(&word)
                || FILLER.contains(&word)
                || SCOPED.iter().any(|(scoped, _)| *scoped == word)
        });
    names.then_some([first, second])
}

pub fn parse(title: &str) -> ParsedTitle {
    parse_by(title, &[])
}

/// [`parse`] for a title known to be by `performers`, whose names in it are not
/// taken for that of the song.
pub fn parse_by(title: &str, performers: &[String]) -> ParsedTitle {
    let mut parsed = ParsedTitle::default();
    let (outside, groups) = split_brackets(title);

    let whole = normalize(title);
    scan(GLOBAL, &whole, &mut parsed.versions);
    let whole = Phrases::new(&whole);
    parsed.sold_live = SOLD_LIVE.iter().any(|words| whole.contain(words));
    parsed.language = LANGUAGES
        .iter()
        .find(|(word, _)| whole.contain(word))
        .map(|(_, tag)| *tag);

    let mut aliases = Vec::new();
    let mut quotes_name = false;
    // "From "Film"/Single Version" says two things, unlike a name with a slash.
    let groups = groups.into_iter().flat_map(|(quoted, group)| {
        let says_more = normalize(&group).starts_with("from ");
        let parts: Vec<_> = match says_more {
            true => group.split('/').map(str::to_owned).collect(),
            false => vec![group],
        };
        parts.into_iter().map(move |part| (quoted, part))
    });
    for (quoted, group) in groups {
        let norm = normalize(&group);
        if norm.is_empty() || norm == "original" {
            continue;
        }
        if let Some(names) = featured_artists(&norm) {
            parsed.featured.push(names.to_owned());
            continue;
        }
        let guest = norm.strip_prefix("with ");
        if let Some(guest) = guest.filter(|g| performers.iter().any(|p| p == g)) {
            parsed.featured.push(guest.to_owned());
            continue;
        }
        let phrases = Phrases::new(&norm);
        let text = without_noise(&norm).replace("radio mix", "radio edit");
        let versioned = if quoted {
            scan_label(&text, &mut parsed.versions)
        } else {
            scan(SCOPED, &text, &mut parsed.versions)
        };
        if versioned && parsed.remixer.is_none() && parsed.versions.iter().any(Version::is_made) {
            parsed.remixer = remixer(&text);
        }
        if versioned && parsed.place.is_none() && parsed.versions.contains(&Version::Live) {
            parsed.place = place(&text);
        }
        if !versioned
            && !is_label(&norm)
            && !GLOBAL.iter().any(|(w, _)| phrases.contain(w))
            && !LANGUAGES.iter().any(|(w, _)| phrases.contain(w))
        {
            if let Some(name) = edition(&norm) {
                parsed.edition = Some(name);
                continue;
            }
            aliases.push(name_in(&norm));
            quotes_name |= quoted;
        }
    }

    // Suffix segments: "Title - Live at X", "Artist | Title | Official MV".
    let mut segments: Vec<String> = Vec::new();
    for segment in outside
        .split(['|', '｜', '/', '–', '\u{2014}'])
        .flat_map(|s| s.split(" - "))
    {
        let mut norm = normalize(segment);
        if let Some(at) = [" feat ", " ft ", " featuring "]
            .iter()
            .find_map(|m| norm.find(m).map(|i| (i, m.len())))
        {
            parsed.featured.push(norm[at.0 + at.1..].to_owned());
            norm.truncate(at.0);
        }
        if !norm.is_empty() {
            segments.push(norm);
        }
    }
    let credits = |segment: &String| {
        !performers.is_empty() && super::without_artists(segment, performers).is_empty()
    };
    // Where the name of the song is known to be, what follows labels it.
    let mut titled = false;
    if segments.first().is_some_and(credits) {
        let named = segments.get(1).map_or(quotes_name, |next| {
            !is_label(next) || ORDINARY_NOISE.contains(&next.as_str())
        });
        if named {
            segments.remove(0);
            titled = true;
        }
    }
    let mut names = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            let text = without_noise(segment).replace("radio mix", "radio edit");
            let versioned = if titled || index > 1 {
                scan(SCOPED, &text, &mut parsed.versions)
            } else {
                scan_label(&text, &mut parsed.versions)
            };
            if versioned && parsed.remixer.is_none() && parsed.versions.iter().any(Version::is_made)
            {
                parsed.remixer = remixer(&text);
            }
            if versioned || is_label(segment) || credits(segment) {
                continue;
            }
            if let Some(name) = edition(segment) {
                parsed.edition = Some(name);
                continue;
            }
        } else if segments.len() > 1 && without_noise(segment).is_empty() {
            continue;
        }
        names.push(name_in(segment));
    }

    // Prefer the plain outside text; CJK uploads often hold the name inside
    // brackets, which stays available as an alias.
    parsed.core = if names.is_empty() {
        aliases.first().cloned().unwrap_or_default()
    } else {
        names.join(" ")
    };
    if let ([name], [rest]) = (names.as_slice(), aliases.as_slice()) {
        parsed.whole = (!quotes_name).then(|| format!("{name} {rest}"));
        parsed.aside = (!quotes_name).then(|| rest.clone());
    }
    let both = names.iter().filter_map(|name| translated(name));
    aliases.extend(both.flatten().map(str::to_owned));
    if names.len() > 1 {
        aliases.extend(names);
    }
    for alias in aliases {
        if alias != parsed.core && !parsed.aliases.contains(&alias) {
            parsed.aliases.push(alias);
        }
    }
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
    fn aliases_are_listed_once_in_their_order() {
        let t = parse("Song (Beta) [Alpha] (Beta) [Gamma] (Alpha)");
        assert_eq!(t.aliases, ["beta", "alpha", "gamma"]);
    }

    #[test]
    fn featured_artists_are_extracted() {
        let t = parse("Song (feat. Someone)");
        assert_eq!(t.core, "song");
        assert_eq!(t.featured, ["someone"]);
    }
}
