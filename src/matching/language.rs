//! Language tags as catalogs write them: BCP 47, ISO 639-2 or an English name.

/// The two-letter code of a name or a three-letter code in lower case.
pub(crate) fn code(name: &str) -> Option<&'static str> {
    Some(match name {
        "eng" | "english" | "en" => "en",
        "fre" | "fra" | "french" | "fr" => "fr",
        "ger" | "deu" | "german" | "de" => "de",
        "spa" | "spanish" | "es" => "es",
        "ita" | "italian" | "it" => "it",
        "por" | "portuguese" | "pt" => "pt",
        "rus" | "russian" | "ru" => "ru",
        "jpn" | "japanese" | "ja" => "ja",
        "kor" | "korean" | "ko" => "ko",
        "chi" | "zho" | "chinese" | "cmn" | "mandarin" | "zh" => "zh",
        "vie" | "vietnamese" | "vi" => "vi",
        "ara" | "arabic" | "ar" => "ar",
        "hin" | "hindi" | "hi" => "hi",
        "lat" | "latin" | "la" => "la",
        "tha" | "thai" | "th" => "th",
        "cantonese" | "yue" => "yue",
        _ => return None,
    })
}

/// The language that `tag` says is sung. Script and region do not change it,
/// except that `zh` from Hong Kong or Macau may be Cantonese or Mandarin.
fn spoken(tag: &str) -> Option<String> {
    let tag = tag.trim().to_ascii_lowercase();
    let mut parts = tag.split(['-', '_']);
    let first = parts.next().unwrap_or_default();
    let first = code(first).unwrap_or(first);
    if matches!(first, "" | "und" | "mul" | "zxx" | "mis") {
        return None;
    }
    if first == "zh" {
        for part in parts {
            match part {
                "yue" => return Some("yue".into()),
                "nan" => return Some("nan".into()),
                "hk" | "mo" => return None,
                _ => {}
            }
        }
    }
    Some(first.to_owned())
}

/// Whether two tags name different vocal languages. One that names none
/// contradicts nothing.
pub(crate) fn differ(a: &str, b: &str) -> bool {
    !a.eq_ignore_ascii_case(b) && matches!((spoken(a), spoken(b)), (Some(a), Some(b)) if a != b)
}
