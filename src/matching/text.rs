//! Multilingual text normalisation and tokenisation.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// Han, kana and Hangul characters are matched per character.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x11FF | 0x3040..=0x30FF | 0x3130..=0x318F | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F)
}

/// NFKC, lower case, punctuation replaced by single spaces.
pub fn normalize(input: &str) -> String {
    // Composing characters is slow, and these have none to compose.
    if input.is_ascii() {
        return spaced(input, input.chars().map(|c| c.to_ascii_lowercase()));
    }
    let chars = input.nfkc().flat_map(char::to_lowercase);
    spaced(input, chars).nfc().collect()
}

fn spaced(input: &str, chars: impl Iterator<Item = char>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut gap = false;
    for c in chars {
        // Apostrophes join words ("don't" == "dont").
        if matches!(c, '\'' | '’' | '‘' | '`') {
            continue;
        }
        if c.is_alphanumeric() || is_combining_mark(c) {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

/// Removes diacritics from Latin letters only, so Vietnamese or Spanish typed
/// without accents still compares, while kana voicing marks are preserved.
pub fn fold(input: &str) -> String {
    if input.is_ascii() {
        return input.to_owned();
    }
    let mut latin_base = false;
    let letters = input.chars().flat_map(|c| {
        let (first, second) = match c {
            'œ' => ('o', Some('e')),
            'æ' => ('a', Some('e')),
            'ß' => ('s', Some('s')),
            other => (other, None),
        };
        std::iter::once(first).chain(second)
    });
    letters
        .nfd()
        .filter_map(|c| {
            if is_combining_mark(c) {
                (!latin_base).then_some(c)
            } else {
                latin_base = c.is_ascii_alphabetic() || matches!(c, 'đ' | 'ø' | 'ł');
                Some(match c {
                    'đ' => 'd',
                    'ø' => 'o',
                    'ł' => 'l',
                    other => other,
                })
            }
        })
        .nfc()
        .collect()
}

/// Words, with every CJK character as its own token.
pub fn tokens(normalized: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (at, c) in normalized.char_indices() {
        if c == ' ' || is_cjk(c) {
            if start < at {
                out.push(&normalized[start..at]);
            }
            start = at + c.len_utf8();
            if c != ' ' {
                out.push(&normalized[at..start]);
            }
        }
    }
    if start < normalized.len() {
        out.push(&normalized[start..]);
    }
    out
}

pub fn compact(normalized: &str) -> String {
    normalized.chars().filter(|c| *c != ' ').collect()
}

/// Contains `needle` on word boundaries (CJK needles match anywhere).
pub fn contains_phrase(haystack: &str, needle: &str) -> bool {
    find_phrase(haystack, needle).is_some()
}

/// Where [`contains_phrase`] first finds `needle`.
pub fn find_phrase(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    if needle.chars().any(is_cjk) {
        return haystack.find(needle);
    }
    let boundary = |c: Option<char>| c.is_none_or(|c| c == ' ' || is_cjk(c));
    haystack.match_indices(needle).map(|(at, _)| at).find(|at| {
        boundary(haystack[..*at].chars().next_back())
            && boundary(haystack[at + needle.len()..].chars().next())
    })
}

/// A normalised text in which many phrases are looked for. Knowing how its words
/// begin rules out nearly all of them without a search.
pub struct Phrases<'a> {
    text: &'a str,
    /// Bits for the first two bytes of every word.
    starts: [u64; 4],
}

impl<'a> Phrases<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut starts = [0; 4];
        if text.is_ascii() {
            let words = text.match_indices(' ').map(|(at, _)| at + 1);
            // With the space after a word of one letter: "a cappella".
            for at in std::iter::once(0).chain(words) {
                if let Some((slot, bit)) = Self::start(&text[at..]) {
                    starts[slot] |= bit;
                }
            }
        }
        Self { text, starts }
    }

    fn start(text: &str) -> Option<(usize, u64)> {
        let [first, second, ..] = text.as_bytes() else {
            return None;
        };
        let at = first.wrapping_mul(31).wrapping_add(*second);
        Some((usize::from(at >> 6), 1 << (at & 63)))
    }

    /// See [`contains_phrase`].
    pub fn contain(&self, phrase: &str) -> bool {
        self.may_contain(phrase) && contains_phrase(self.text, phrase)
    }

    /// See [`find_phrase`].
    pub fn find(&self, phrase: &str) -> Option<usize> {
        self.may_contain(phrase)
            .then(|| find_phrase(self.text, phrase))?
    }

    /// Whether a search is worth it, also after parts of the text are blanked.
    pub fn may_contain(&self, phrase: &str) -> bool {
        if !self.text.is_ascii() {
            return true;
        }
        phrase.is_ascii()
            && phrase.len() <= self.text.len()
            && Self::start(phrase).is_none_or(|(slot, bit)| self.starts[slot] & bit != 0)
    }
}

/// Similarity of two normalised strings in `0.0..=1.0`, whichever is first.
pub fn similarity(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b || compact(a) == compact(b) {
        return 1.0;
    }
    let (fa, fb) = (fold(a), fold(b));
    if compact(&fa) == compact(&fb) {
        // Accent differences only count against identity when both sides
        // actually carry accents ("má" and "ma" are different words).
        return if fa == a || fb == b { 0.96 } else { 0.80 };
    }
    // "Seek & Destroy" has lost its sign by now.
    let spoken = |text: &str| {
        let words = tokens(text).into_iter();
        words.filter(|word| *word != "and").collect::<String>()
    };
    if fa.contains(" and ") != fb.contains(" and ") && spoken(&fa) == spoken(&fb) {
        return 0.97;
    }
    let ta = tokens(&fa);
    let mut tb = tokens(&fb);
    let total = ta.len() + tb.len();
    // A word that is repeated has to be repeated on the other side too.
    let mut shared = 0;
    for word in ta {
        if let Some(at) = tb.iter().position(|other| *other == word) {
            tb.swap_remove(at);
            shared += 1;
        }
    }
    let dice = 2.0 * f64::from(shared) / total as f64;
    // Jaro-Winkler alone over-rates different titles with a common prefix.
    (0.5 * dice + 0.5 * strsim::jaro_winkler(&fa, &fb)).min(0.95)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_width_case_and_punctuation() {
        assert_eq!(normalize("Ｈｅｌｌｏ,  World!"), "hello world");
        assert_eq!(normalize("Don't Stop"), "dont stop");
        assert_eq!(normalize("Ngu\u{323}c Tu\u{300}"), "ngục tù");
    }

    #[test]
    fn folding_is_latin_only() {
        assert_eq!(fold("ngục tù đêm"), "nguc tu dem");
        assert_eq!(fold("がぎぐ"), "がぎぐ");
    }

    #[test]
    fn similarity_respects_vietnamese_accents() {
        assert!(similarity("ngục tù", "nguc tu") > 0.95);
        assert!(similarity("má", "mà") < 0.85);
        assert!(similarity("hello", "hello again") < 0.9);
    }

    #[test]
    fn phrases_match_on_boundaries() {
        assert!(contains_phrase("song live at wembley", "live"));
        assert!(!contains_phrase("oliver", "live"));
        assert!(contains_phrase("晴天现场版", "现场"));
    }

    #[test]
    fn many_phrases_are_found_as_one_is() {
        let texts = [
            "song live at wembley",
            "oliver",
            "a b",
            "晴天现场版 live",
            "x",
            "",
        ];
        let phrases = [
            "live", "live at", "at", "a", "b", "a b", "b a", "x", "现场", "ember", "wembley", "li",
        ];
        for text in texts {
            let many = Phrases::new(text);
            for phrase in phrases {
                assert_eq!(
                    many.find(phrase),
                    find_phrase(text, phrase),
                    "{text} / {phrase}"
                );
                assert_eq!(many.contain(phrase), contains_phrase(text, phrase));
            }
        }
    }

    #[test]
    fn cjk_tokenises_per_character() {
        assert_eq!(tokens("周杰倫 jay"), ["周", "杰", "倫", "jay"]);
    }
}
