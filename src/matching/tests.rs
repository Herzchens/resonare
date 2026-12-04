use std::time::Duration;

use super::*;
use crate::types::ProviderId;

fn track(title: &str, artist: &str, seconds: u64) -> TrackInfo {
    let provider = ProviderId::YouTube;
    let id = format!("{title}/{artist}/{seconds}");
    let mut t = TrackInfo::new(provider, id, "https://example.invalid/", title);
    if !artist.is_empty() {
        t.artists = vec![artist.to_owned()];
    }
    t.duration = (seconds > 0).then(|| Duration::from_secs(seconds));
    t
}

fn reference(title: &str, artist: &str, seconds: u64) -> TrackInfo {
    let mut t = track(title, artist, seconds);
    t.provider = ProviderId::Spotify;
    t
}

/// Labelled evaluation set: (reference, candidate, is the same recording).
fn labelled() -> Vec<(TrackInfo, TrackInfo, bool)> {
    let r = reference;
    let c = track;
    let base = |title, artist, secs| r(title, artist, secs);
    vec![
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of You", "Ed Sheeran - Topic", 234),
            true,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c(
                "Ed Sheeran - Shape of You (Official Audio)",
                "Ed Sheeran",
                233,
            ),
            true,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of You (Cover)", "Some Singer", 233),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of You", "Some Singer", 233),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of You (Stormzy Remix)", "Ed Sheeran", 233),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c(
                "Ed Sheeran - Shape of You (Live at Glastonbury)",
                "Ed Sheeran",
                262,
            ),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of You - Acoustic", "Ed Sheeran", 233),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of You (Karaoke Version)", "Ed Sheeran", 233),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Ed Sheeran - Shape of You (Nightcore)", "Ed Sheeran", 190),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Shape of My Heart", "Ed Sheeran", 233),
            false,
        ),
        (
            base("Shape of You", "Ed Sheeran", 233),
            c("Perfect", "Ed Sheeran", 233),
            false,
        ),
        (
            base("晴天", "周杰伦", 269),
            c("周杰伦 - 晴天 (官方版)", "周杰伦", 270),
            true,
        ),
        (
            base("晴天", "周杰伦", 269),
            c("晴天 (翻唱)", "小明", 269),
            false,
        ),
        (
            base("晴天", "周杰伦", 269),
            c("晴天 现场版", "周杰伦", 300),
            false,
        ),
        (base("晴天", "周杰伦", 269), c("雨天", "周杰伦", 269), false),
        (
            base("夜に駆ける", "YOASOBI", 261),
            c("夜に駆ける", "YOASOBI", 261),
            true,
        ),
        (
            base("夜に駆ける", "YOASOBI", 261),
            c("夜に駆ける 歌ってみた", "なにか", 261),
            false,
        ),
        (
            base("夜に駆ける", "YOASOBI", 261),
            c("夜に駆ける (English Ver.)", "YOASOBI", 261),
            false,
        ),
        (
            base("Ngục Tù", "Wxrdie", 200),
            c("Ngục Tù", "Wxrdie", 201),
            true,
        ),
        (
            base("Ngục Tù", "Wxrdie", 200),
            c("Nguc Tu", "Wxrdie", 200),
            true,
        ),
        (
            base("Ngục Tù", "Wxrdie", 200),
            c("Ngục Tù (Beat)", "Wxrdie", 200),
            false,
        ),
        (
            base("Ngục Tù", "Wxrdie", 200),
            c("Ngục Tù", "Wxrdie", 262),
            false,
        ),
        (
            base("海阔天空", "Beyond", 326),
            c("海阔天空 (国语版)", "Beyond", 326),
            false,
        ),
        (
            base("Hello", "Adele", 295),
            c("Hello", "Lionel Richie", 249),
            false,
        ),
        (
            base("Hello", "Adele", 295),
            c("Adele - Hello (Official Music Video)", "AdeleVEVO", 367),
            false,
        ),
        (
            base("Hello", "Adele", 295),
            c("Adele - Hello (Lyrics)", "7clouds", 296),
            true,
        ),
        (
            base("Hello", "Adele", 295),
            c("Hello (sped up)", "Adele", 295),
            false,
        ),
        (
            base("Hello", "Adele", 295),
            c("Adele - Hello reaction", "Someone", 295),
            false,
        ),
        (
            base("One More Time", "Daft Punk", 320),
            c("One More Time", "Daft Punk", 235),
            false,
        ),
        (
            base("Blinding Lights", "The Weeknd", 200),
            c("Blinding Lights (Remastered)", "The Weeknd", 200),
            true,
        ),
    ]
}

#[test]
fn exact_mode_has_no_false_positive_on_the_labelled_set() {
    let mut accepted = 0;
    let mut missed = Vec::new();
    for (reference, candidate, same) in labelled() {
        let result = verify(&reference, &candidate);
        let auto = result.verdict == Verdict::Same;
        assert!(
            same || !auto,
            "false positive: {} / {} ({})",
            candidate.title,
            candidate.artist_line(),
            result.reason
        );
        if same {
            if auto {
                accepted += 1;
            } else {
                missed.push((candidate.title, result.reason));
            }
        }
    }
    assert!(
        missed.is_empty(),
        "recall regressed: {missed:?} after {accepted}"
    );
}

#[test]
fn isrc_equality_verifies() {
    let mut a = reference("A", "x", 100);
    let mut b = track("A (completely different upload name)", "y", 100);
    a.isrc = Some("USRC17607839".into());
    b.isrc = Some("usrc17607839".into());
    assert_eq!(verify(&a, &b).verdict, Verdict::Same);
}

#[test]
fn missing_duration_never_auto_verifies() {
    let a = reference("Song", "Artist", 200);
    let b = track("Song", "Artist", 0);
    assert_eq!(verify(&a, &b).verdict, Verdict::Uncertain);
}

#[test]
fn query_rejects_unrequested_versions() {
    let q = Query::new("ed sheeran shape of you", None, None);
    assert!(score_query(&q, &track("Shape of You", "Ed Sheeran", 233), 0).is_some());
    assert!(score_query(&q, &track("Shape of You (Remix)", "Ed Sheeran", 233), 0).is_none());
    assert!(score_query(&q, &track("Perfect", "Someone", 233), 0).is_none());
}

#[test]
fn query_honours_requested_version() {
    let q = Query::new("shape of you", Some("live"), None);
    assert!(score_query(&q, &track("Shape of You", "Ed Sheeran", 233), 0).is_none());
    assert!(score_query(&q, &track("Shape of You (Live)", "Ed Sheeran", 233), 0).is_some());
    let typed = Query::new("shape of you remix", None, None);
    assert!(score_query(&typed, &track("Shape of You (Remix)", "X", 200), 0).is_some());
}

#[test]
fn query_prefers_official_and_title_match() {
    let q = Query::new("adele hello", None, None);
    let mut official = track("Hello", "Adele", 295);
    official.official = true;
    let other = track("Hello from the other side", "Adele fan", 295);
    let a = score_query(&q, &official, 1).unwrap();
    let b = score_query(&q, &other, 0).unwrap_or(0.0);
    assert!(a > b, "{a} <= {b}");
}
