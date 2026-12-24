//! Size-bounded parsers for LRC (plain and word-enhanced), NetEase YRC and
//! LRCLIB Lyricsfile documents. Malformed lines are skipped, oversized input is
//! refused, and nothing here panics on untrusted data.

use std::time::Duration;

use granit_parser::{Event, Parser, ScalarStyle, StrInput};

use super::{Line, Word};

pub(crate) const MAX_INPUT: usize = 512 * 1024;
const MAX_LINES: usize = 4000;
const MAX_WORDS: usize = 40_000;
/// Repeated timestamps copy text, so the output is bounded separately.
const MAX_OUTPUT_TEXT: usize = 1024 * 1024;
const MAX_TIME_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_OFFSET_MS: i64 = 10 * 60 * 1000;
const MAX_YAML_DEPTH: usize = 8;
const MAX_YAML_NODES: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseError {
    TooLarge,
    Malformed,
}

impl ParseError {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::TooLarge => "lyrics exceed size limits",
            Self::Malformed => "malformed lyrics document",
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Parsed {
    /// Timed lines in ascending order. Empty when nothing was timed.
    pub lines: Vec<Line>,
    pub plain: Vec<String>,
    pub instrumental: bool,
    pub language: Option<String>,
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// The text of a document, without a byte order mark.
fn check_input(input: &str) -> Result<&str, ParseError> {
    if input.len() > MAX_INPUT {
        Err(ParseError::TooLarge)
    } else {
        Ok(input.strip_prefix('\u{feff}').unwrap_or(input))
    }
}

/// Lines that end in LF, CRLF or CR.
fn text_lines(input: &str) -> impl Iterator<Item = &str> {
    input
        .lines()
        .flat_map(|line| line.trim_end_matches('\r').split('\r'))
}

fn digits(s: &str, max_len: usize) -> Option<u64> {
    if s.is_empty() || s.len() > max_len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `mm:ss`, `mm:ss.f`, `mm:ss.ff`, `mm:ss.fff` or `mm:ss:ff`, in milliseconds.
fn timestamp(tag: &str) -> Option<u64> {
    let (minutes, rest) = tag.trim().split_once(':')?;
    let (seconds, fraction) = match rest.split_once(['.', ':']) {
        Some((s, f)) => (s, Some(f)),
        None => (rest, None),
    };
    let minutes = digits(minutes, 4)?;
    let seconds = digits(seconds, 2)?;
    if seconds >= 60 {
        return None;
    }
    let millis = match fraction {
        None => 0,
        Some(f) => digits(f, 3)? * 10u64.pow(3 - f.len() as u32),
    };
    let total = minutes * 60_000 + seconds * 1000 + millis;
    (total <= MAX_TIME_MS).then_some(total)
}

struct RawLine {
    start: u64,
    text: String,
    /// Word starts with their text; an empty text marks the end of the line.
    words: Vec<(u64, String)>,
}

/// Splits `<mm:ss.xx>word` markup. Returns the visible text and the segments.
fn word_tags(body: &str, line_start: u64) -> (String, Vec<(u64, String)>) {
    let mut text = String::new();
    let mut words = Vec::new();
    let mut pending: Option<u64> = None;
    let mut segment = String::new();
    let mut rest = body;
    while let Some(c) = rest.chars().next() {
        if c == '<'
            && let Some(close) = rest.find('>')
            && close <= 16
            && let Some(at) = timestamp(&rest[1..close])
        {
            let start = pending.unwrap_or(line_start);
            if pending.is_some() || !segment.trim().is_empty() {
                words.push((start, std::mem::take(&mut segment)));
            }
            segment.clear();
            pending = Some(at);
            rest = &rest[close + 1..];
            if words.len() > MAX_WORDS {
                break;
            }
            continue;
        }
        text.push(c);
        segment.push(c);
        rest = &rest[c.len_utf8()..];
    }
    if let Some(at) = pending {
        words.push((at, segment));
    }
    (text.trim().to_owned(), words)
}

fn id_tag(inner: &str) -> Option<(String, &str)> {
    let (key, value) = inner.split_once(':')?;
    let key = key.trim();
    (!key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '_' || c == '#'))
    .then(|| (key.to_ascii_lowercase(), value.trim()))
}

fn shift(time: u64, offset: i64) -> u64 {
    // A positive LRC offset makes lyrics appear sooner.
    time.saturating_add_signed(-offset).min(MAX_TIME_MS)
}

/// Placeholder bodies Chinese catalogs publish for instrumental tracks.
fn is_instrumental_placeholder<'a>(lines: impl Iterator<Item = &'a str>) -> bool {
    let mut count = 0usize;
    let mut marker = false;
    for line in lines.filter(|l| !l.trim().is_empty()) {
        count += 1;
        if count > 5 {
            return false;
        }
        marker |= (line.contains("纯音乐") || line.contains("純音樂"))
            && (line.contains("欣赏") || line.contains("欣賞"));
    }
    marker
}

pub(crate) fn lrc(input: &str) -> Result<Parsed, ParseError> {
    let input = check_input(input)?;
    let mut raw: Vec<RawLine> = Vec::new();
    let mut offset = 0i64;
    let mut instrumental = false;
    let mut output = 0usize;
    for line in text_lines(input) {
        let mut rest = line.trim();
        let mut stamps = Vec::new();
        while let Some(tail) = rest.strip_prefix('[') {
            let Some(close) = tail.find(']') else { break };
            let inner = &tail[..close];
            if let Some(at) = timestamp(inner) {
                stamps.push(at);
                if stamps.len() > MAX_LINES {
                    return Err(ParseError::TooLarge);
                }
                rest = tail[close + 1..].trim_start();
                continue;
            }
            if stamps.is_empty()
                && let Some((key, value)) = id_tag(inner)
            {
                match key.as_str() {
                    "offset" => {
                        offset = value
                            .parse::<i64>()
                            .unwrap_or(0)
                            .clamp(-MAX_OFFSET_MS, MAX_OFFSET_MS);
                    }
                    "au" => instrumental |= value.eq_ignore_ascii_case("instrumental"),
                    _ => {}
                }
                rest = "";
            }
            break;
        }
        let Some(&first) = stamps.iter().min() else {
            continue;
        };
        let (text, words) = word_tags(rest, first);
        // Word tags are absolute, so they belong to one occurrence only.
        let word_owner = words.first().map(|(at, _)| {
            stamps
                .iter()
                .copied()
                .min_by_key(|stamp| stamp.abs_diff(*at))
                .unwrap_or(first)
        });
        let mut words = Some(words);
        for start in stamps {
            output = output.saturating_add(text.len() + 1);
            if raw.len() >= MAX_LINES || output > MAX_OUTPUT_TEXT {
                return Err(ParseError::TooLarge);
            }
            let words = if word_owner == Some(start) {
                words.take().unwrap_or_default()
            } else {
                Vec::new()
            };
            raw.push(RawLine {
                start,
                text: text.clone(),
                words,
            });
        }
    }
    raw.sort_by_key(|line| line.start);

    let mut lines = Vec::new();
    let mut word_total = 0usize;
    for (index, line) in raw.iter().enumerate() {
        if line.text.is_empty() {
            continue;
        }
        let next = raw[index + 1..]
            .iter()
            .map(|l| l.start)
            .find(|start| *start > line.start);
        let words = timed_words(&line.words, line.start, next, offset);
        word_total += words.len();
        if word_total > MAX_WORDS {
            return Err(ParseError::TooLarge);
        }
        let end = next
            .map(|t| ms(shift(t, offset)))
            .or_else(|| words.last().and_then(|w| w.end));
        lines.push(Line {
            start: Some(ms(shift(line.start, offset))),
            end,
            text: line.text.clone(),
            words,
        });
    }

    instrumental |= is_instrumental_placeholder(lines.iter().map(|l| l.text.as_str()));
    if instrumental {
        lines.clear();
    }
    Ok(Parsed {
        lines,
        instrumental,
        ..Parsed::default()
    })
}

/// Word timings of one enhanced-LRC line; empty when they are inconsistent.
fn timed_words(
    segments: &[(u64, String)],
    line_start: u64,
    next_line: Option<u64>,
    offset: i64,
) -> Vec<Word> {
    let mut previous = line_start;
    for (at, _) in segments {
        if *at < previous {
            return Vec::new();
        }
        previous = *at;
    }
    let mut words: Vec<Word> = Vec::new();
    for (index, (at, text)) in segments.iter().enumerate() {
        if text.trim().is_empty() {
            // The space between two words is part of the text.
            if let Some(word) = words.last_mut() {
                word.text.push_str(text);
            }
            continue;
        }
        let end = segments.get(index + 1).map(|(t, _)| *t).or(next_line);
        words.push(Word {
            start: ms(shift(*at, offset)),
            end: end.filter(|e| e >= at).map(|e| ms(shift(e, offset))),
            text: text.clone(),
        });
    }
    words
}

/// `(start,duration,0)` at the beginning of `s`: values and consumed length.
fn yrc_marker(s: &str) -> Option<(u64, u64, usize)> {
    let tail = s.strip_prefix('(')?;
    let close = tail.bytes().take(48).position(|b| b == b')')?;
    let mut parts = tail[..close].split(',');
    let start = digits(parts.next()?, 9)?;
    let length = digits(parts.next()?, 9)?;
    digits(parts.next()?, 9)?;
    parts.next().is_none().then_some((start, length, close + 2))
}

/// NetEase word format: `[start,duration](start,duration,0)word...`. Credit
/// lines are JSON objects and are ignored.
pub(crate) fn yrc(input: &str) -> Result<Parsed, ParseError> {
    let input = check_input(input)?;
    let mut lines: Vec<Line> = Vec::new();
    let mut word_total = 0usize;
    for line in text_lines(input) {
        let Some((header, body)) = line
            .trim()
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
        else {
            continue;
        };
        let Some((start, length)) = header
            .split_once(',')
            .and_then(|(a, b)| Some((digits(a, 9)?, digits(b, 9)?)))
        else {
            continue;
        };
        let end = start + length;
        if end > MAX_TIME_MS {
            continue;
        }

        let mut words: Vec<Word> = Vec::new();
        let mut text = String::new();
        let mut current: Option<(u64, u64)> = None;
        let mut segment = String::new();
        let mut valid = true;
        let mut rest = body;
        loop {
            let marker = yrc_marker(rest);
            if current.is_none()
                && let Some((at, ..)) = marker
                && !segment.trim().is_empty()
            {
                // Sung from the start of the line, as in LRC.
                current = Some((start, at.saturating_sub(start)));
            }
            if marker.is_some() || rest.is_empty() {
                if let Some((at, len)) = current
                    && !segment.is_empty()
                {
                    let previous = words.last().map_or(ms(start), |w| w.start);
                    valid &= ms(at) >= previous && at + len <= MAX_TIME_MS;
                    words.push(Word {
                        start: ms(at),
                        end: Some(ms(at + len)),
                        text: std::mem::take(&mut segment),
                    });
                }
                segment.clear();
            }
            if let Some((at, len, used)) = marker {
                current = Some((at, len));
                rest = &rest[used..];
                continue;
            }
            let Some(c) = rest.chars().next() else { break };
            text.push(c);
            segment.push(c);
            rest = &rest[c.len_utf8()..];
        }

        if text.trim().is_empty() {
            continue;
        }
        word_total += words.len();
        if lines.len() >= MAX_LINES || word_total > MAX_WORDS {
            return Err(ParseError::TooLarge);
        }
        if !valid {
            words.clear();
        }
        lines.push(Line {
            start: Some(ms(start)),
            end: Some(ms(end)),
            text: text.trim().to_owned(),
            words,
        });
    }
    lines.sort_by_key(|l| l.start);
    let instrumental = is_instrumental_placeholder(lines.iter().map(|l| l.text.as_str()));
    if instrumental {
        lines.clear();
    }
    Ok(Parsed {
        lines,
        instrumental,
        ..Parsed::default()
    })
}

/// Splits unsynced text into lines, trimming blank edges.
pub(crate) fn plain(input: &str) -> Result<Vec<String>, ParseError> {
    let input = check_input(input)?;
    let mut lines: Vec<String> = text_lines(input).map(|l| l.trim().to_owned()).collect();
    if lines.len() > MAX_LINES {
        return Err(ParseError::TooLarge);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let blank = lines.iter().take_while(|l| l.is_empty()).count();
    lines.drain(..blank);
    Ok(lines)
}

enum Node {
    Null,
    Scalar(String),
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl Node {
    fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn str(&self) -> Option<&str> {
        match self {
            Node::Scalar(s) => Some(s),
            _ => None,
        }
    }

    fn time(&self) -> Option<u64> {
        digits(self.str()?, 9).filter(|t| *t <= MAX_TIME_MS)
    }

    fn items(&self) -> &[Node] {
        match self {
            Node::Seq(items) => items,
            _ => &[],
        }
    }
}

/// Builds a bounded tree from YAML events. Aliases are refused so a document
/// cannot expand beyond its own size.
struct YamlReader<'a> {
    parser: Parser<'a, StrInput<'a>>,
    nodes: usize,
}

impl<'a> YamlReader<'a> {
    fn next(&mut self) -> Result<Event<'a>, ParseError> {
        match self.parser.next_event() {
            Some(Ok((event, _))) => Ok(event),
            Some(Err(_)) | None => Err(ParseError::Malformed),
        }
    }

    fn node(&mut self, event: Event<'a>, depth: usize) -> Result<Node, ParseError> {
        self.nodes += 1;
        if self.nodes > MAX_YAML_NODES || depth > MAX_YAML_DEPTH {
            return Err(ParseError::TooLarge);
        }
        match event {
            Event::Scalar { value, style, .. } => Ok(
                if matches!(style, ScalarStyle::Plain { .. })
                    && matches!(&*value, "" | "~" | "null" | "Null" | "NULL")
                {
                    Node::Null
                } else {
                    Node::Scalar(value.into_owned())
                },
            ),
            Event::SequenceStart { .. } => {
                let mut items = Vec::new();
                loop {
                    match self.next()? {
                        Event::SequenceEnd { .. } => return Ok(Node::Seq(items)),
                        event => items.push(self.node(event, depth + 1)?),
                    }
                }
            }
            Event::MappingStart { .. } => {
                let mut entries = Vec::new();
                loop {
                    let key = match self.next()? {
                        Event::MappingEnd { .. } => return Ok(Node::Map(entries)),
                        Event::Scalar { value, .. } => value.into_owned(),
                        _ => return Err(ParseError::Malformed),
                    };
                    let event = self.next()?;
                    entries.push((key, self.node(event, depth + 1)?));
                }
            }
            _ => Err(ParseError::Malformed),
        }
    }

    fn document(&mut self) -> Result<Node, ParseError> {
        loop {
            match self.next()? {
                Event::StreamStart { .. } | Event::DocumentStart { .. } => {}
                event => return self.node(event, 0),
            }
        }
    }
}

/// A BCP-47-like tag with an alphabetic language subtag, lower-cased.
fn language_tag(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let mut parts = value.split(['-', '_']);
    let primary = parts.next()?;
    let valid = matches!(primary.len(), 2 | 3)
        && primary.bytes().all(|b| b.is_ascii_alphabetic())
        && value.len() <= 16
        && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric()));
    valid.then_some(value)
}

/// LRCLIB Lyricsfile. `offset_ms` is not applied, matching how the LRCLIB
/// server derives its own LRC output from these documents.
pub(crate) fn lyricsfile(input: &str) -> Result<Parsed, ParseError> {
    let input = check_input(input)?;
    let root = YamlReader {
        parser: Parser::new_from_str_with_options(
            input,
            granit_parser::options! { emit_comments: false },
        ),
        nodes: 0,
    }
    .document()?;
    if !matches!(root, Node::Map(_)) {
        return Err(ParseError::Malformed);
    }
    let metadata = root.get("metadata");
    let field = |name: &str| metadata.and_then(|m| m.get(name)).and_then(Node::str);
    let language = field("language").and_then(language_tag);
    if matches!(field("instrumental"), Some("true" | "True" | "TRUE")) {
        return Ok(Parsed {
            instrumental: true,
            language,
            ..Parsed::default()
        });
    }

    let source = root.get("lines").map_or(&[][..], Node::items);
    if source.len() > MAX_LINES {
        return Err(ParseError::TooLarge);
    }
    let mut lines = Vec::new();
    let mut word_total = 0usize;
    for item in source {
        let Some(start) = item.get("start_ms").and_then(Node::time) else {
            continue;
        };
        let end = item
            .get("end_ms")
            .and_then(Node::time)
            .filter(|e| *e >= start);
        let entries = item.get("words").map_or(&[][..], Node::items);
        word_total += entries.len();
        if word_total > MAX_WORDS {
            return Err(ParseError::TooLarge);
        }
        let timed: Vec<(Option<u64>, Option<u64>, &str)> = entries
            .iter()
            .filter_map(|w| {
                Some((
                    w.get("start_ms").and_then(Node::time),
                    w.get("end_ms").and_then(Node::time),
                    w.get("text")?.str()?,
                ))
            })
            .collect();
        let mut words = Vec::new();
        let mut previous = start;
        let mut valid = !timed.is_empty();
        for (index, (at, until, text)) in timed.iter().enumerate() {
            let Some(at) = *at else {
                valid = false;
                break;
            };
            if at < previous {
                valid = false;
                break;
            }
            previous = at;
            let until = until
                .or_else(|| timed.get(index + 1).and_then(|w| w.0))
                .or(end)
                .filter(|u| *u >= at);
            words.push(Word {
                start: ms(at),
                end: until.map(ms),
                text: (*text).to_owned(),
            });
        }
        let joined: String = timed.iter().map(|w| w.2).collect();
        let text = item
            .get("text")
            .and_then(Node::str)
            .unwrap_or(&joined)
            .trim()
            .to_owned();
        if text.is_empty() {
            continue;
        }
        // Words that leave out a part of the line would hide it.
        let letters = |text: &str| text.split_whitespace().collect::<String>();
        if !valid || letters(&joined) != letters(&text) {
            words.clear();
        }
        lines.push(Line {
            start: Some(ms(start)),
            end: end.map(ms),
            text,
            words,
        });
    }
    lines.sort_by_key(|l| l.start);
    let plain = match root.get("plain").and_then(Node::str) {
        Some(text) => plain(text)?,
        None => Vec::new(),
    };
    Ok(Parsed {
        lines,
        plain,
        instrumental: false,
        language,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: &Line) -> u128 {
        line.start.unwrap().as_millis()
    }

    #[test]
    fn lrc_offsets_multiple_timestamps_and_gaps() {
        let parsed = lrc(
            "\u{feff}[ti:Song]\r\n[offset:+500]\r\n[00:10.00][01:00.5]chorus\r\n[00:20.000]verse\r\n[00:25:50]\r\nno tag\r\n[00:99.00]bad seconds",
        )
        .unwrap();
        let texts: Vec<&str> = parsed.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["chorus", "verse", "chorus"]);
        assert_eq!(at(&parsed.lines[0]), 9500);
        assert_eq!(parsed.lines[0].end, Some(ms(19_500)));
        // The empty timed line ends the previous one and is not emitted.
        assert_eq!(parsed.lines[1].end, Some(ms(25_000)));
        assert_eq!(at(&parsed.lines[2]), 60_000);
        assert_eq!(parsed.lines[2].end, None);
    }

    #[test]
    fn lrc_negative_offset_delays_and_early_times_saturate() {
        let late = lrc("[offset:-250]\n[00:01.00]a").unwrap();
        assert_eq!(at(&late.lines[0]), 1250);
        let early = lrc("[offset:5000]\n[00:01.00]a").unwrap();
        assert_eq!(at(&early.lines[0]), 0);
    }

    #[test]
    fn enhanced_word_lrc() {
        let parsed = lrc(
            "[00:01.00]<00:01.00>Xin <00:01.40>chào <00:02.00>bạn<00:02.60>\n[00:05.00]plain line",
        )
        .unwrap();
        let line = &parsed.lines[0];
        assert_eq!(line.text, "Xin chào bạn");
        assert_eq!(line.words.len(), 3);
        assert_eq!(line.words[1].text, "chào ");
        assert_eq!(line.words[1].start, ms(1400));
        assert_eq!(line.words[1].end, Some(ms(2000)));
        assert_eq!(line.words[2].end, Some(ms(2600)));
        assert!(parsed.lines[1].words.is_empty());
    }

    #[test]
    fn word_tags_going_backwards_are_dropped_but_text_kept() {
        let parsed = lrc("[00:05.00]<00:07.00>a <00:06.00>b").unwrap();
        assert_eq!(parsed.lines[0].text, "a b");
        assert!(parsed.lines[0].words.is_empty());
    }

    #[test]
    fn instrumental_markers() {
        assert!(lrc("[au: instrumental]").unwrap().instrumental);
        assert!(lrc("[00:00.00]纯音乐，请欣赏").unwrap().instrumental);
        assert!(
            lrc("[00:00:00]此歌曲为没有填词的纯音乐，请您欣赏")
                .unwrap()
                .instrumental
        );
        assert!(!lrc("[00:01.00]纯音乐").unwrap().instrumental);
    }

    #[test]
    fn yrc_words_and_credit_lines() {
        let input = concat!(
            "{\"t\":0,\"c\":[{\"tx\":\"作词: \"},{\"tx\":\"x\"}]}\n",
            "[1000,2000](1000,500,0)都(1500,500,0)是 (2000,1000,0)(Oh)\n",
            "[4000,500](4000,500,0)ok\n",
        );
        let parsed = yrc(input).unwrap();
        assert_eq!(parsed.lines.len(), 2);
        let line = &parsed.lines[0];
        assert_eq!(line.text, "都是 (Oh)");
        assert_eq!(line.end, Some(ms(3000)));
        assert_eq!(line.words.len(), 3);
        assert_eq!(line.words[1].text, "是 ");
        assert_eq!(line.words[2].text, "(Oh)");
        assert_eq!(line.words[2].end, Some(ms(3000)));
    }

    #[test]
    fn lyricsfile_words_language_and_instrumental() {
        let doc = "version: '1.0'\nmetadata:\n  language: vi\n  instrumental: false\nlines:\n- text: Nếu hai\n  start_ms: 100\n  end_ms: 900\n  words:\n  - text: 'Nếu '\n    start_ms: 100\n  - text: hai\n    start_ms: 500\nplain: |\n  Nếu hai\n";
        let parsed = lyricsfile(doc).unwrap();
        assert_eq!(parsed.language.as_deref(), Some("vi"));
        assert_eq!(parsed.plain, ["Nếu hai"]);
        let words = &parsed.lines[0].words;
        assert_eq!((words[0].end, words[1].end), (Some(ms(500)), Some(ms(900))));
        let instrumental = lyricsfile("metadata:\n  instrumental: true\nlines: []\n").unwrap();
        assert!(instrumental.instrumental && instrumental.lines.is_empty());
    }

    #[test]
    fn invalid_language_tags_are_ignored() {
        // "z1" was served live by LRCLIB.
        let tag = |value: &str| {
            lyricsfile(&format!(
                "metadata:
  language: '{value}'
"
            ))
            .unwrap()
            .language
        };
        assert_eq!(tag("z1"), None);
        assert_eq!(tag("english"), None);
        assert_eq!(tag("zh-Hant").as_deref(), Some("zh-hant"));
        assert_eq!(tag("yue").as_deref(), Some("yue"));
    }

    #[test]
    fn lyricsfile_refuses_aliases_and_deep_nesting() {
        let bomb = "a: &a [x, x]\nb: [*a, *a]\n";
        assert_eq!(lyricsfile(bomb), Err(ParseError::Malformed));
        let deep = format!("a: {}{}", "[".repeat(5000), "]".repeat(5000));
        assert!(lyricsfile(&deep).is_err());
    }

    #[test]
    fn oversized_input_is_refused() {
        let big = "a".repeat(MAX_INPUT + 1);
        assert_eq!(lrc(&big), Err(ParseError::TooLarge));
        assert_eq!(yrc(&big), Err(ParseError::TooLarge));
        assert_eq!(plain(&big), Err(ParseError::TooLarge));
        assert_eq!(lyricsfile(&big), Err(ParseError::TooLarge));
        // Many timestamps on one long line must not multiply memory.
        let expansion = format!("{}{}", "[00:01.00]".repeat(3000), "x".repeat(100_000));
        assert_eq!(lrc(&expansion), Err(ParseError::TooLarge));
    }

    #[test]
    fn malformed_input_never_panics() {
        let samples = [
            "[",
            "]",
            "[]",
            "[:]",
            "[00:",
            "[00:00.0000]x",
            "[99999999999999999999:00]x",
            "[00:01]<",
            "[00:01]<00:",
            "[00:01]<é>é",
            "[1,",
            "[1,2](",
            "[1,2](1,2",
            "[1,2](1,2,0)",
            "[999999999,999999999](999999999,999999999,0)x",
            "(é,é,é)",
            "{",
            "- - -",
            "lines: 3",
            "lines:\n- words: 4\n  start_ms: -1",
            "\u{0}\u{feff}é[é:é]é",
            "'",
            "? [a]: b",
        ];
        for sample in samples {
            let _ = lrc(sample);
            let _ = yrc(sample);
            let _ = lyricsfile(sample);
            let _ = plain(sample);
        }
        // Truncations of a valid document at every character boundary.
        let doc = "[00:01.00]<00:01.00>ngục <00:02.00>tù\n[1,2](1,2,0)é";
        for (index, _) in doc.char_indices() {
            let _ = lrc(&doc[..index]);
            let _ = yrc(&doc[index..]);
        }
    }

    const LRC: &str = "[offset:+500]\n[00:10.00]Xin chào\n\n[00:20.00]夜に駆ける";
    const YRC: &str = "[1000,900](1000,500,0)都(1500,400,0)是\n[4000,500](4000,500,0)ok";
    const PLAIN: &str = "Xin chào\n\n夜に駆ける";
    const LYRICSFILE: &str = "metadata:\n  language: vi\nlines:\n- text: Xin\n  start_ms: 100\nplain: |\n  Xin\n  chào\n";

    fn unsynced(input: &str) -> Result<Parsed, ParseError> {
        let plain = plain(input)?;
        Ok(Parsed {
            plain,
            ..Parsed::default()
        })
    }

    type Reader = fn(&str) -> Result<Parsed, ParseError>;
    const FORMATS: [(&str, Reader); 5] = [
        (LRC, lrc),
        (YRC, yrc),
        (PLAIN, unsynced),
        (LYRICSFILE, lyricsfile),
        ("metadata:\n  instrumental: true\n", lyricsfile),
    ];

    #[test]
    fn a_byte_order_mark_and_the_line_ending_change_nothing() {
        for (text, read) in FORMATS {
            let expected = read(text).unwrap();
            assert_ne!(expected, Parsed::default());
            for ending in ["\n", "\r\n", "\r"] {
                let text = text.replace('\n', ending);
                assert_eq!(read(&text).unwrap(), expected, "{text:?}");
                assert_eq!(
                    read(&format!("\u{feff}{text}")).unwrap(),
                    expected,
                    "{text:?}"
                );
            }
        }
        // Only the first one marks the byte order.
        assert_eq!(plain("a\u{feff}b").unwrap(), ["a\u{feff}b"]);
        assert_eq!(plain("a\r\r\nb").unwrap(), ["a", "b"]);
    }

    #[test]
    fn timed_words_leave_no_text_out() {
        let read = |parsed: Result<Parsed, ParseError>| parsed.unwrap().lines.remove(0);
        for line in [
            read(yrc("[1000,2000]Oh (1500,500,0)hello (2000,1000,0)world")),
            read(yrc(
                "[1000,2000] (1500,500,0)hello(1700,100,0) (2000,1000,0)world",
            )),
            read(lrc("[00:01.00]Oh <00:01.50>hello <00:02.00>world")),
            read(lrc("[00:01.00]<00:01.50>hello<00:01.70> <00:02.00>world")),
        ] {
            let words: String = line.words.iter().map(|w| w.text.as_str()).collect();
            assert_eq!(words.trim(), line.text);
        }
        // What stands before the first mark is sung from the start of the line.
        let line = read(yrc("[1000,2000]Oh (1500,500,0)hello"));
        assert_eq!(
            (line.words[0].start, line.words[0].end),
            (ms(1000), Some(ms(1500)))
        );
        // A mark before its line leaves only the timing of the line.
        assert!(read(yrc("[1000,2000]Oh (500,500,0)hello")).words.is_empty());

        let file = |words: &str| {
            read(lyricsfile(&format!(
                "lines:\n- text: Oh hello\n  start_ms: 1\n  words:\n{words}  - text: hello\n    start_ms: 5\n"
            )))
        };
        assert_eq!(file("  - text: 'Oh '\n    start_ms: 1\n").words.len(), 2);
        for partial in ["", "  - text: 'Oh '\n", "  - start_ms: 1\n"] {
            let line = file(partial);
            assert_eq!((line.text.as_str(), line.words.len()), ("Oh hello", 0));
        }
    }

    #[test]
    fn comments_are_not_part_of_the_lyrics() {
        let parsed = lyricsfile(
            "# made by hand\nmetadata: # about\n  language: en\nlines: # timed\n  # first\n  - text: Oh # hm\n    start_ms: 1\n  # last\n",
        )
        .unwrap();
        assert_eq!(parsed.language.as_deref(), Some("en"));
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].text, "Oh");
    }

    #[test]
    fn a_boolean_is_spelled_as_in_yaml() {
        let instrumental = |value: &str| {
            lyricsfile(&format!("metadata:\n  instrumental: {value}\n"))
                .unwrap()
                .instrumental
        };
        for value in ["true", "True", "TRUE"] {
            assert!(instrumental(value), "{value}");
        }
        // Strings since YAML 1.2, and to the library that writes these files.
        for value in ["false", "False", "yes", "on", "tRUE", "1", "~"] {
            assert!(!instrumental(value), "{value}");
        }
    }
}
