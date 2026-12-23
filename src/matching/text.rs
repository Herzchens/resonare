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
    let mut out = String::with_capacity(input.len());
    let mut gap = false;
    for c in input.nfkc().flat_map(char::to_lowercase) {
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
    out.nfc().collect()
}

/// Removes diacritics from Latin letters only, so Vietnamese or Spanish typed
/// without accents still compares, while kana voicing marks are preserved.
pub fn fold(input: &str) -> String {
    let mut latin_base = false;
    input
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
    fn cjk_tokenises_per_character() {
        assert_eq!(tokens("周杰倫 jay"), ["周", "杰", "倫", "jay"]);
    }
}
