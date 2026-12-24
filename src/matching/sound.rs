//! How a name sounds, to compare one in kana, Hangul, Cyrillic or Greek with
//! its spelling in Latin letters. Vowels are left out and consonants that
//! scripts do not tell apart are one, as in "Frederic" and "フレデリック".

use super::text::is_cjk;

/// The Latin spelling of a letter of Cyrillic or Greek.
fn spelled(c: char) -> Option<&'static str> {
    Some(match c {
        'а' | 'я' | 'α' | 'ά' => "a",
        'е' | 'ё' | 'э' | 'ε' | 'έ' => "e",
        'и' | 'й' | 'ы' | 'η' | 'ή' | 'ι' | 'ί' | 'υ' | 'ύ' | 'і' | 'ї' => "i",
        'о' | 'ο' | 'ό' | 'ω' | 'ώ' => "o",
        'у' | 'ю' => "u",
        'ь' | 'ъ' => "",
        'б' | 'β' => "b",
        'в' => "v",
        'г' | 'ґ' | 'γ' => "g",
        'д' | 'δ' => "d",
        'ж' => "zh",
        'з' | 'ζ' => "z",
        'к' | 'κ' => "k",
        'л' | 'λ' => "l",
        'м' | 'μ' => "m",
        'н' | 'ν' => "n",
        'п' | 'π' => "p",
        'р' | 'ρ' => "r",
        'с' | 'σ' | 'ς' => "s",
        'т' | 'τ' => "t",
        'ф' | 'φ' => "f",
        'х' | 'χ' => "kh",
        'ц' => "ts",
        'ч' => "ch",
        'ш' | 'щ' => "sh",
        'θ' => "th",
        'ξ' => "x",
        'ψ' => "ps",
        _ => return None,
    })
}

/// The consonants of a kana; nothing for a vowel.
fn of_kana(c: char) -> Option<&'static str> {
    // Katakana follow the same order as Hiragana.
    let c = match c as u32 {
        code @ 0x30A1..=0x30F6 => char::from_u32(code - 0x60)?,
        _ => c,
    };
    Some(match c {
        'ぁ'..='お' | 'ゃ'..='よ' | 'っ' | 'ゎ' | 'わ' | 'ゐ' | 'ゑ' | 'を' | 'ー' => "",
        'か'..='ご' => "k",
        'じ' | 'ち' | 'ぢ' => "j",
        'つ' | 'づ' => "ts",
        'さ'..='ぞ' => "s",
        'た' | 'だ' | 'て'..='ど' => "t",
        'な'..='の' | 'ん' => "n",
        'ふ' | 'ば' | 'ぱ' | 'び' | 'ぴ' | 'ぶ' | 'ぷ' | 'べ' | 'ぺ' | 'ぼ' | 'ぽ' | 'ゔ' => {
            "b"
        }
        'は' | 'ひ' | 'へ' | 'ほ' => "h",
        'ま'..='も' => "m",
        'ら'..='ろ' => "r",
        _ => return None,
    })
}

/// The consonants before and after the vowel of a Hangul syllable.
fn of_hangul(c: char) -> Option<[&'static str; 2]> {
    const FIRST: [&str; 19] = [
        "k", "k", "n", "t", "t", "r", "m", "b", "b", "s", "s", "", "j", "j", "j", "k", "t", "b",
        "h",
    ];
    const LAST: [&str; 28] = [
        "", "k", "k", "k", "n", "n", "n", "t", "r", "k", "m", "r", "r", "r", "r", "r", "m", "b",
        "b", "t", "t", "n", "t", "t", "k", "t", "b", "t",
    ];
    let at = (c as u32)
        .checked_sub(0xAC00)
        .filter(|at| *at < 11_172)
        .and_then(|at| usize::try_from(at).ok())?;
    Some([FIRST[at / 588], LAST[at % 28]])
}

/// Adds consonants, one that is doubled once.
struct Sounds {
    heard: String,
    /// Whether a vowel stands between the last consonant and the next.
    apart: bool,
}

impl Sounds {
    fn add(&mut self, consonants: &str) {
        for c in consonants.chars() {
            if self.apart || !self.heard.ends_with(c) {
                self.heard.push(c);
            }
            self.apart = false;
        }
    }

    /// `soft` hears the g of "orange" where it may be that of "get".
    fn add_latin(&mut self, word: &[char], soft: bool) {
        let mut at = 0;
        while at < word.len() {
            let next = word.get(at + 1).copied().unwrap_or(' ');
            let before_e = matches!(next, 'e' | 'i' | 'y');
            let mut taken = 1;
            let heard = match (word[at], next) {
                ('c' | 'z', 'h') => {
                    taken = 2;
                    "j"
                }
                ('s' | 't', 'h') => {
                    taken = 2;
                    "s"
                }
                ('p', 'h') => {
                    taken = 2;
                    "b"
                }
                ('k', 'h') => {
                    taken = 2;
                    "h"
                }
                ('n', 'g') if !word.get(at + 2).is_some_and(|c| "aeiouy".contains(*c)) => {
                    taken = 2;
                    "n"
                }
                ('m', 'b' | 'p') => "n",
                ('c', _) if before_e => "s",
                ('g', _) if before_e && soft => "j",
                ('k' | 'g' | 'c' | 'q', _) => "k",
                ('x', _) => "ks",
                ('s' | 'z', _) => "s",
                ('j', _) => "j",
                ('t' | 'd', _) => "t",
                ('b' | 'p' | 'v' | 'f', _) => "b",
                ('l' | 'r', _) => "r",
                ('n', _) => "n",
                ('m', _) => "m",
                ('h', _) => "h",
                _ => "",
            };
            if heard.is_empty() {
                self.apart = true;
            }
            self.add(heard);
            at += taken;
        }
    }
}

/// The consonants of a normalised name; `None` if it has characters that do not
/// tell how they are read.
fn consonants(name: &str, soft: bool) -> Option<String> {
    let mut sounds = Sounds {
        heard: String::new(),
        apart: false,
    };
    let mut word: Vec<char> = Vec::new();
    for c in name.chars() {
        if c.is_ascii_alphabetic() {
            word.push(c);
            continue;
        }
        if let Some(spelling) = spelled(c) {
            word.extend(spelling.chars());
            continue;
        }
        sounds.add_latin(&word, soft);
        word.clear();
        if let Some(heard) = of_kana(c) {
            sounds.add(heard);
            // Every kana but these ends in a vowel.
            sounds.apart = !matches!(c, 'ん' | 'ン' | 'っ' | 'ッ');
        } else if let Some([first, last]) = of_hangul(c) {
            sounds.add(first);
            sounds.apart = true;
            sounds.add(last);
        } else if c != ' ' {
            return None;
        }
    }
    sounds.add_latin(&word, soft);
    Some(sounds.heard)
}

/// Whether a name is in letters other than Latin ones.
pub fn is_foreign(name: &str) -> bool {
    let foreign = |c: char| is_cjk(c) || (c.is_alphabetic() && !is_latin(c));
    name.chars().any(foreign)
}

fn is_latin(c: char) -> bool {
    matches!(c as u32, 0x41..=0x24F | 0x1E00..=0x1EFF)
}

/// Whether two folded names, one in Latin letters and one that is not, are
/// spellings of one: at least `least` consonants, and all of them the same.
pub fn alike(a: &str, b: &str, least: usize) -> bool {
    if is_foreign(a) == is_foreign(b) {
        return false;
    }
    let (Some(first), Some(second)) = (consonants(a, false), consonants(b, false)) else {
        return false;
    };
    let same = |x: &str, y: &str| x.len() >= least && x == y;
    same(&first, &second)
        || consonants(a, true).is_some_and(|first| same(&first, &second))
        || consonants(b, true).is_some_and(|second| same(&first, &second))
}

#[cfg(test)]
mod tests {
    use super::super::text::{fold, normalize};
    use super::*;

    fn sounds_alike(a: &str, b: &str) -> bool {
        let read = |name: &str| fold(&normalize(name));
        alike(&read(a), &read(b), 2)
    }

    #[test]
    fn a_name_sounds_the_same_in_another_script() {
        for (a, b) in [
            ("フレデリック", "frederic"),
            ("オドループ", "Oddloop"),
            ("オレンジ", "Orange"),
            ("アカシア", "Acacia"),
            ("ボーイフレンド", "Boyfriend"),
            ("テレパシ", "Telepathy"),
            ("レミオロメン", "Remioromen"),
            ("なとり", "natori"),
            ("おんな ともだち", "Onna Tomodachi"),
            ("다비치", "DAVICHI"),
            ("Ласковый май", "Laskovyi Mai"),
            ("Κάνε με να τρελαθώ", "Kane Me Na Trelatho"),
        ] {
            assert!(sounds_alike(a, b), "{a} / {b}");
            assert!(sounds_alike(b, a), "{b} / {a}");
        }
    }

    #[test]
    fn other_names_and_unreadable_ones_do_not() {
        for (a, b) in [
            ("オレンジ", "Lemon"),
            ("フレデリック", "Fred"),
            ("晴天", "Qing Tian"),
            ("frederic", "Frederik"),
            ("あい", "Ai"),
        ] {
            assert!(!sounds_alike(a, b), "{a} / {b}");
        }
    }
}
