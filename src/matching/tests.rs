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

/// The quick answer for many comparisons is that of `verify`, whatever is
/// compared with what.
#[test]
fn an_identity_agrees_with_verify() {
    let mut tracks: Vec<TrackInfo> = Vec::new();
    for (a, b, _) in labelled() {
        tracks.extend([a, b]);
    }
    for title in [
        "HelloWorld",
        "Hello World",
        "Đừng Làm Trái Tim Anh Đau",
        "Dung Lam Trai Tim Anh Dau (feat. Someone)",
        "Adele - Hello",
        "Hello",
        "la la la la",
        "la",
        "晴天",
        "周杰倫 - 晴天 (Live)",
        "!!!",
    ] {
        for artist in ["Adele", "周杰倫", ""] {
            for seconds in [0, 100, 107] {
                tracks.push(track(title, artist, seconds));
            }
        }
    }
    let mut coded = track("Entirely Another Name", "Nobody", 900);
    coded.isrc = Some("usrc17607839".into());
    tracks.push(coded.clone());
    coded.id = "other".into();
    coded.title = "Hello".into();
    coded.duration = None;
    coded.isrc = Some("USRC17607839".into());
    tracks.push(coded);

    let identities: Vec<Identity> = tracks.iter().map(Identity::new).collect();
    let mut same = 0;
    for (a, ia) in tracks.iter().zip(&identities) {
        for (b, ib) in tracks.iter().zip(&identities) {
            let expected = verify(a, b).verdict == Verdict::Same;
            assert_eq!(ia.is_same(ib), expected, "{a:?}\n{b:?}");
            same += usize::from(expected && a.id != b.id);
        }
    }
    assert!(same > 50, "too few pairs match to tell: {same}");
}

/// Which of two names comes first does not change how alike they are, also
/// when one repeats its words.
#[test]
fn similarity_has_no_direction() {
    let mut names: Vec<String> = Vec::new();
    for (a, b, _) in labelled() {
        names.extend(
            [a, b]
                .iter()
                .flat_map(|t| [&t.title, &t.artists[0]])
                .map(|n| normalize(n)),
        );
    }
    for name in [
        "la la la",
        "la",
        "la la land",
        "bang bang",
        "bang",
        "bang bang bang",
        "晴天晴",
        "晴天天",
        "no no no",
        "no",
        "yes no",
        "boom boom pow",
        "boom pow pow",
        "martha",
        "marhta",
        "dixon",
        "dicksonx",
    ] {
        names.push(name.to_owned());
    }
    for a in &names {
        for b in &names {
            assert_eq!(
                similarity(a, b).to_bits(),
                similarity(b, a).to_bits(),
                "{a} / {b}"
            );
        }
    }
    // A repeated word is one the shorter name lacks.
    assert!(similarity("la la la", "la") < 0.8);
}

#[test]
fn a_repeated_word_does_not_make_another_song_the_same() {
    let long = track("Money Money Money Mo", "ABBA", 186);
    let short = track("Money Mo", "ABBA", 186);
    for (a, b) in [(&long, &short), (&short, &long)] {
        assert_ne!(verify(a, b).verdict, Verdict::Same);
    }
}

#[test]
fn one_language_has_many_tags() {
    let spoken = |tag: &str| {
        let mut song = track("Song", "Singer", 200);
        song.id = tag.into();
        song.language = Some(tag.into());
        song
    };
    let differ = |a: &str, b: &str| verify(&spoken(a), &spoken(b)).verdict == Verdict::Different;
    for (a, b) in [
        ("en", "EN"),
        ("en", "en-US"),
        ("en", "eng"),
        ("English", "en"),
        ("ja", "jpn"),
        ("zh", "cmn"),
        ("zh-Hans", "zh_TW"),
        ("yue", "zh-yue"),
        ("pt-BR", "pt"),
        // Says nothing of what is sung.
        ("zh-HK", "yue"),
        ("und", "ko"),
        ("zxx", "vi"),
    ] {
        assert!(!differ(a, b) && !differ(b, a), "{a} {b}");
    }
    for (a, b) in [
        ("zh", "yue"),
        ("cmn", "zh-yue"),
        ("nan", "zh"),
        ("en", "ja"),
        ("no", "nl"),
    ] {
        assert!(differ(a, b) && differ(b, a), "{a} {b}");
    }
}

/// How a title is laid out says nothing about what it names.
const LABELLED: &[fn(&str, &str) -> String] = &[
    |song, label| format!("{song} ({label})"),
    |song, label| format!("{song} [{label}]"),
    |song, label| format!("{song}【{label}】"),
    |song, label| format!("{song} - {label}"),
    |song, label| format!("{song} | {label}"),
    |song, label| format!("{song} – {label}"),
    |song, label| format!("Artist - {song} ({label})"),
    |song, label| format!("Artist - {song} - {label}"),
];

/// Songs whose names have words that label others.
const SONGS: &[&str] = &[
    "Video Games",
    "Full Moon",
    "Video Killed the Radio Star",
    "HD Dreams",
    "Official Girl",
    "Live and Let Die",
    "Live Forever",
    "Live While We're Young",
    "Cover Me",
    "Cover Me Up",
    "Beat It",
    "Piano Man",
    "Mix It Up",
    "Edit My Heart",
    "Flip the Switch",
    "Run for Cover",
    "In the Mix",
    "We Got the Beat",
    "The Way I Live",
    "Kill the Lights",
    "M.V.P.",
    "晴天",
    "夜に駆ける",
    "봄날",
    "Ngục Tù",
    "Canción del Mariachi",
    "Кукушка",
];

#[test]
fn the_words_of_a_name_stay_in_it() {
    for song in SONGS.iter().copied().chain(["Audio", "Lyrics", "Full"]) {
        let t = parse(song);
        assert_eq!(
            (t.core.as_str(), &t.versions[..]),
            (&*normalize(song), &[][..])
        );
    }
}

#[test]
fn a_performer_in_front_changes_nothing() {
    for song in SONGS {
        for title in [format!("Artist - {song}"), format!("Artist | {song}")] {
            let t = parse(&title);
            assert_eq!(t.versions, [], "{title}");
            assert!(t.names().any(|n| n == normalize(song)), "{title}: {t:?}");
        }
    }
}

#[test]
fn a_label_means_the_same_wherever_it_stands() {
    use Version::*;
    let labels: &[(&str, &[Version])] = &[
        ("Original Mix", &[]),
        ("Original Version", &[]),
        ("Official Video", &[]),
        ("Audio", &[]),
        ("Lyrics", &[]),
        ("Full HD", &[]),
        ("Remastered 2011", &[]),
        ("2011 Remaster", &[]),
        ("Full Version", &[]),
        ("官方完整版", &[]),
        ("Live", &[Live]),
        ("Live at Wembley", &[Live]),
        ("Live 2019", &[Live]),
        ("Live Wembley 1986", &[Live]),
        ("KAIZ Remix", &[Remix]),
        ("Club Mix", &[Remix]),
        ("The Weeknd Remix", &[Remix]),
        ("Acoustic Version", &[Acoustic]),
        ("Piano Version", &[Piano]),
        ("Someone Cover", &[Cover]),
        ("Cover by Someone", &[Cover]),
        ("Instrumental", &[Instrumental]),
        ("Beat", &[Instrumental]),
        ("Nightcore", &[Nightcore]),
        ("Slowed & Reverb", &[Slowed]),
        ("Demo", &[Demo]),
        ("现场版", &[Live]),
        ("翻唱", &[Cover]),
        ("ライブ", &[Live]),
        ("라이브", &[Live]),
        ("伴奏", &[Instrumental]),
    ];
    for song in SONGS {
        for (label, versions) in labels {
            for (n, layout) in LABELLED.iter().enumerate() {
                let title = layout(song, label);
                let t = parse(&title);
                assert_eq!(t.versions, *versions, "{title}");
                let name = normalize(song);
                assert!(t.names().any(|have| have == name), "{title}: {t:?}");
                // The label is no name of the song.
                let names = if n < 6 { 1 } else { 3 };
                assert!(t.names().count() <= names, "{title}: {t:?}");
            }
        }
    }
}

/// What says that a recording is another one stands, whatever is said besides
/// and in whichever order.
#[test]
fn labels_have_no_order() {
    let labels = [
        "Remix",
        "Original Mix",
        "Live",
        "Official Video",
        "Acoustic",
        "翻唱",
    ];
    for a in labels {
        for b in labels {
            let (one, other) = (format!("Song ({a}) ({b})"), format!("Song ({b}) ({a})"));
            let mut both = parse(&format!("Song ({a})")).versions;
            both.extend(parse(&format!("Song ({b})")).versions);
            both.sort_unstable();
            both.dedup();
            assert_eq!(parse(&one).versions, both, "{one}");
            assert_eq!(parse(&other).versions, both, "{other}");
        }
    }
}

#[test]
fn a_shared_label_does_not_make_two_songs_one() {
    let pairs = [
        (
            "Killer Queen - Remastered 2011",
            "Now I'm Here - Remastered 2011",
            "Queen",
        ),
        (
            "Let It Go (From Frozen)",
            "Do You Want to Build a Snowman (From Frozen)",
            "Cast",
        ),
        (
            "Ed Sheeran - Perfect",
            "Ed Sheeran - Shape of You",
            "Ed Sheeran",
        ),
        (
            "Perfect - Ed Sheeran",
            "Shape of You - Ed Sheeran",
            "Ed Sheeran",
        ),
        (
            "Adele - Hello (Lyrics)",
            "Adele - Skyfall (Lyrics)",
            "7clouds",
        ),
        (
            "Song One (Original Version)",
            "Another (Original Version)",
            "X",
        ),
    ];
    for (a, b, artist) in pairs {
        let result = verify(&track(a, artist, 233), &track(b, artist, 233));
        assert_ne!(result.verdict, Verdict::Same, "{a} / {b}");
    }
}

#[test]
fn a_credited_performer_leaves_the_name() {
    for (title, artist, name) in [
        ("Taylor Swift - Long Live", "Taylor Swift", "long live"),
        ("Nicki Minaj - Grand Piano", "Nicki Minaj", "grand piano"),
        ("LSD - Audio (Official Video)", "LSD", "audio"),
        ("周杰伦 - 晴天", "周杰伦", "晴天"),
        ("Hotel California - Eagles", "Eagles", "hotel california"),
        (
            "Black Sabbath - Black Sabbath",
            "Black Sabbath",
            "black sabbath",
        ),
    ] {
        let t = parsed(&track(title, artist, 200));
        assert_eq!(
            (t.core.as_str(), &t.versions[..]),
            (name, &[][..]),
            "{title}"
        );
    }
    let live = parsed(&track("Iron Maiden - Live", "Iron Maiden", 200));
    assert_eq!(live.versions, [Version::Live]);
    let live = parsed(&track("Oasis - Wonderwall - Live Paris", "Oasis", 200));
    assert_eq!(
        (live.core.as_str(), &live.versions[..]),
        ("wonderwall", &[Version::Live][..])
    );
}

#[test]
fn the_last_word_of_a_name_asks_for_no_version() {
    let accepts = |query: &str, title: &str, artist: &str| {
        score_query(
            &Query::new(query, None, None),
            &track(title, artist, 250),
            0,
        )
        .is_some()
    };
    for (query, title, artist) in [
        ("taylor swift long live", "Long Live", "Taylor Swift"),
        ("Taylor Swift - Long Live", "Long Live", "Taylor Swift"),
        ("run for cover", "Run for Cover", "Gary Moore"),
        (
            "queen let me live",
            "Queen - Let Me Live (Official Audio)",
            "Queen Official",
        ),
    ] {
        assert!(accepts(query, title, artist), "{query}");
        assert!(
            !accepts(query, &format!("{title} (Remix)"), artist),
            "{query}"
        );
    }
    assert!(!accepts(
        "taylor swift long live",
        "Long Live (Live)",
        "Taylor Swift"
    ));
    assert!(accepts(
        "taylor swift long live live",
        "Long Live (Live)",
        "Taylor Swift"
    ));
    assert!(!accepts(
        "taylor swift long live live",
        "Long Live",
        "Taylor Swift"
    ));
    assert!(accepts("adele hello live", "Hello (Live)", "Adele"));
    assert!(!accepts("adele hello live", "Hello", "Adele"));
    assert!(accepts("shape of you remix", "Shape of You Remix", "X"));
}

/// A copy by someone else is no less another recording for lasting as long.
#[test]
fn performers_that_only_the_length_connects_cannot_be_told_apart() {
    let asks = |a: &TrackInfo, b: &TrackInfo| is_ambiguous((a, 0.9), (b, 0.895));
    let own = track("Hello", "Adele", 295);
    assert!(asks(&own, &track("Hello", "Someone", 250)));
    assert!(asks(&own, &track("Hello", "Someone", 295)));
    assert!(asks(
        &track("晴天", "周杰伦", 269),
        &track("晴天", "小明", 269)
    ));
    // Clearly the better answer, or nothing says that it is someone else.
    assert!(!is_ambiguous(
        (&own, 0.9),
        (&track("Hello", "Someone", 295), 0.8)
    ));
    assert!(!asks(&own, &track("Hello", "Adele", 0)));
    assert!(!asks(&own, &track("Hello", "", 295)));
    assert!(!asks(
        &track("晴天", "周杰伦", 269),
        &track("晴天", "Jay Chou", 269)
    ));
}

/// Karaoke labels sell the song without its vocals, or sung by someone else,
/// under its own name and with the performer in the title.
#[test]
fn a_karaoke_label_does_not_have_the_recording_of_the_performer() {
    let mut wanted = reference("Danza Kuduro", "Lucenzo", 196);
    wanted.artists.push("Don Omar".into());
    let by = |title, artist: &str, album: Option<&str>| {
        let mut made = track(title, artist, 197);
        made.album = album.map(str::to_owned);
        made.official = true;
        made
    };
    for copy in [
        by(
            "Danza Kuduro (By Don Omar) (feat. Lucenzo)",
            "ZZang KARAOKE",
            None,
        ),
        by(
            "Danza Kuduro (Made Popular By Don Omar & Lucenzo) [Vocal Version]",
            "Party Tyme",
            None,
        ),
        by(
            "Danza Kuduro (In the Style of Don Omar)",
            "Some Singers",
            None,
        ),
        by(
            "Danza Kuduro (Originally Performed by Don Omar)",
            "Some Singers",
            None,
        ),
        by(
            "Danza Kuduro (As Made Famous by Don Omar)",
            "Some Singers",
            None,
        ),
        by(
            "Danza Kuduro (feat. Don Omar)",
            "Latin Stars",
            Some("Karaoke Latino, Vol. 3"),
        ),
        by(
            "Danza Kuduro (feat. Don Omar)",
            "Lucenzo",
            Some("Danza Kuduro (Instrumental)"),
        ),
        by(
            "Danza Kuduro (feat. Don Omar)",
            "Lucenzo",
            Some("Danza Kuduro - Instrumentals"),
        ),
    ] {
        let found = verify(&wanted, &copy);
        assert_eq!(found.verdict, Verdict::Different, "{copy:?}: {found:?}");
        assert!(!Identity::new(&wanted).is_same(&Identity::new(&copy)));
    }

    // A release that comes with instrumentals still has the song itself, and an
    // album may be called anything.
    for (own, theirs) in [
        (None, "Danza Kuduro (Deluxe Edition with Instrumentals)"),
        (Some("Karaoke"), "Karaoke"),
        (Some("Karaoke"), "Danza Kuduro"),
    ] {
        wanted.album = own.map(str::to_owned);
        let release = by("Danza Kuduro (feat. Don Omar)", "Lucenzo", Some(theirs));
        assert_eq!(verify(&wanted, &release).verdict, Verdict::Same, "{theirs}");
    }

    // Who asked for the one of the label gets it.
    let label = by("Danza Kuduro (By Don Omar)", "ZZang KARAOKE", None);
    let mut asked = label.clone();
    asked.provider = ProviderId::Spotify;
    assert_eq!(verify(&asked, &label).verdict, Verdict::Same);
}

#[test]
fn a_search_finds_a_karaoke_label_only_when_asked_for_it() {
    let label = track(
        "Danza Kuduro (By Don Omar) (feat. Lucenzo)",
        "ZZang KARAOKE",
        199,
    );
    let score = |text| score_query(&Query::new(text, None, None), &label, 0);
    assert_eq!(score("Don Omar Danza Kuduro"), None);
    assert!(score("Danza Kuduro karaoke").is_some());
    assert!(score("ZZang Karaoke Danza Kuduro").is_some());

    let titled = "Danza Kuduro (Karaoke Version) [Originally Performed By Don Omar]";
    for artist in ["Party Tyme Karaoke", "Party Tyme"] {
        let named = track(titled, artist, 197);
        let score = |text| score_query(&Query::new(text, None, None), &named, 0);
        assert!(score("Danza Kuduro karaoke").is_some());
        assert_eq!(score("Don Omar Danza Kuduro"), None);
    }
}

/// Two concerts of a tour last about as long and are called about the same.
#[test]
fn concerts_of_different_years_are_different_recordings() {
    let verdict = |a: &str, b: &str| {
        let there = verify(&reference(a, "Artist", 250), &track(b, "Artist", 251)).verdict;
        let back = verify(&reference(b, "Artist", 251), &track(a, "Artist", 250)).verdict;
        assert_eq!(there, back, "{a} / {b}");
        there
    };
    for (a, b) in [
        (
            "L'envie (Live \u{e0} Bercy / 1987)",
            "L'envie (Live Officiel Bercy 90)",
        ),
        ("Song (Live 2012)", "Song (Live 2014)"),
        ("Song (Live at Wembley, 1986)", "Song - Live '92"),
        ("1979 (Live 2012)", "1979 (Live 2014)"),
    ] {
        assert_eq!(verdict(a, b), Verdict::Different, "{a} / {b}");
    }
    for (a, b) in [
        ("Song (Live 1986)", "Song (Live '86)"),
        ("Song (Live 1986)", "Song (Live)"),
        (
            "Song (Live at Wembley, 1986)",
            "Song (Live at Wembley, 1986 / Remastered 2011)",
        ),
        ("Song (Live 1986)", "Song (Live) [Remastered 2011]"),
        ("Song (Live 1986)", "Song (Live) [2011 Remaster]"),
        ("99 Balloons (Live 2012)", "99 Balloons (Live)"),
        // Only a concert has its year as part of what it is.
        ("Song (1986)", "Song (2011)"),
    ] {
        assert_ne!(verdict(a, b), Verdict::Different, "{a} / {b}");
    }
}

fn between(a: (&str, &str), b: (&str, &str)) -> Verdict {
    verify(&reference(a.0, a.1, 250), &track(b.0, b.1, 251)).verdict
}

#[test]
fn a_version_with_a_name_is_not_the_song_itself() {
    for (a, b) in [
        ("Love Story", "Love Story (Taylor's Version)"),
        (
            "Love Story",
            "Artist - Love Story (Taylor\u{2019}s Version) [Official Lyric Video]",
        ),
        (
            "Livin' la Vida Loca",
            "Livin' La Vida Loca (Spanish Version)",
        ),
        ("No Scrubs", "No Scrubs - TLC Version"),
        ("Mưa", "Mưa (storm version)"),
        ("Mưa (acoustic version)", "Mưa (storm version)"),
        ("Song (Storm Version)", "Song (Sunny Version)"),
    ] {
        assert_ne!(
            between((a, "Artist"), (b, "Artist")),
            Verdict::Same,
            "{a} / {b}"
        );
        assert_ne!(
            between((b, "Artist"), (a, "Artist")),
            Verdict::Same,
            "{b} / {a}"
        );
    }
    for (a, b) in [
        (
            "Love Story (Taylor's Version)",
            "Love Story - Taylor's Version",
        ),
        (
            "Love Story (Taylor\u{2019}s Version)",
            "Love Story (Taylors Ver.) [Lyrics]",
        ),
        ("Song", "Song (Album Version)"),
        ("Song", "Song (Original Version)"),
        ("Song (Explicit Version)", "Song"),
        ("Song - 2011 Version", "Song"),
        ("Song (Movie Version)", "Song"),
        ("Song (Lyrics Version)", "Song"),
        ("Version of Me", "Version of Me (Official Audio)"),
    ] {
        assert_eq!(
            between((a, "Artist"), (b, "Artist")),
            Verdict::Same,
            "{a} / {b}"
        );
    }
}

/// A bracket or a suffix that says which film a song is from says the version
/// behind a slash, and each shop in its own language.
#[test]
fn the_film_a_song_is_from_does_not_hide_its_version() {
    let wanted = reference(
        "Magic - From \"Hexed\"/Korean Single Version",
        "RESCENE",
        227,
    );
    let judge = |title: &str, by: &str| verify(&wanted, &track(title, by, 229));
    let same = judge(
        "RESCENE - Magic (From \"\u{d5e5}\u{c2a4}: \u{b9c8}\u{b140}\u{c655}\u{ad6d}\"/Korean Single Version/Audio Only)",
        "DisneyMusicKoreaVEVO",
    );
    assert_eq!(same.verdict, Verdict::Same, "{same:?}");
    for title in [
        "RESCENE - Magic (From \"Hexed\")",
        "RESCENE - Magic (From \"Hexed\"/Japanese Single Version)",
        "RESCENE - Magic (From \"Hexed\"/Instrumental)",
        "RESCENE - Glow Up (From \"Hexed\"/Korean Single Version)",
    ] {
        let other = judge(title, "DisneyMusicKoreaVEVO");
        assert_ne!(other.verdict, Verdict::Same, "{title}: {other:?}");
    }
    // The name of the song may have a slash in its bracket too.
    assert_eq!(
        between(
            ("Song (Whenever/Wherever)", "Artist"),
            ("Song (Whenever, Wherever)", "Artist")
        ),
        Verdict::Same
    );
}

#[test]
fn a_song_somebody_else_sings_with_the_performer_is_another() {
    let own = ("Christmas (Baby Please Come Home)", "Darlene Love");
    let mut later = track(
        "Christmas (Baby, Please Come Home) [with Darlene Love]",
        "Cher",
        251,
    );
    later.artists.push("Darlene Love".to_owned());
    let own = reference(own.0, own.1, 250);
    assert_ne!(verify(&own, &later).verdict, Verdict::Same);
    // Both name the guest, wherever.
    let mut duet = reference("Christmas (Baby Please Come Home)", "Cher", 250);
    duet.artists.push("Darlene Love".to_owned());
    assert_eq!(verify(&duet, &later).verdict, Verdict::Same);
}

#[test]
fn small_words_and_brackets_do_not_part_a_song() {
    for (a, b) in [
        (
            ("We Got the Beat", "The Go-Go's"),
            ("We Got the Beat", "Go\u{2010}Go\u{2019}s"),
        ),
        (
            ("We Got the Beat", "Go-Go's"),
            ("We Got the Beat", "The Go-Go's"),
        ),
        (
            ("Seek & Destroy (Remastered)", "Metallica"),
            ("Seek and Destroy", "Metallica"),
        ),
        (
            (
                "Saturday Night\u{2019}s Alright (For Fighting) (Remastered 2014)",
                "Elton John",
            ),
            ("Saturday Night\u{2019}s Alright for Fighting", "Elton John"),
        ),
    ] {
        assert_eq!(between(a, b), Verdict::Same, "{a:?} / {b:?}");
        assert_eq!(between(b, a), Verdict::Same, "{b:?} / {a:?}");
    }
    for (a, b) in [
        (("Song", "The Band"), ("Song", "Dave Band")),
        (("Song (Goodbye)", "Artist"), ("Song Goodnight", "Artist")),
        (("Love and Hate", "Artist"), ("Love Hates", "Artist")),
    ] {
        assert_ne!(between(a, b), Verdict::Same, "{a:?} / {b:?}");
    }
}

/// Two names of one song in two scripts mostly stand side by side.
#[test]
fn a_name_and_its_translation_are_each_the_name() {
    let upload = track(
        "人鱼之歌 Lullaby of the Sea  | 王者荣耀 Honor of Kings Original Game Soundtrack",
        "Unisonar",
        124,
    );
    for (title, artist) in [
        ("人鱼之歌", "王者荣耀"),
        ("人鱼之歌", "Honor of Kings"),
        ("Lullaby of the Sea", "HONOR OF KINGS"),
    ] {
        let found = verify(&reference(title, artist, 124), &upload);
        assert_eq!(found.verdict, Verdict::Same, "{title}: {found:?}");
    }
    let other = verify(&reference("天籁之歌", "王者荣耀", 124), &upload);
    assert_eq!(other.verdict, Verdict::Different, "{other:?}");

    // What follows is a label and no name.
    for title in [
        "晴天 Piano Solo",
        "晴天 Demo Take",
        "晴天 Part Two",
        "晴天 Live Tour",
    ] {
        let found = verify(
            &reference("晴天", "周杰伦", 269),
            &track(title, "周杰伦", 269),
        );
        assert_ne!(found.verdict, Verdict::Same, "{title}: {found:?}");
    }
}

/// Uploads that name the song and its singer, and are of the same length.
#[test]
fn chinese_words_for_tours_and_singing_along_name_versions() {
    let wanted = reference("人鱼之歌", "朵莉亚", 124);
    for title in [
        "【黄霄雲】真•朵莉亚 王者荣耀角色主题曲《人鱼之歌》 20250322 宇宙无敌号巡演第一站广州",
        "朵莉亚《人鱼之歌》世界巡迴",
        "朵莉亚《人鱼之歌》草莓音乐节",
        "朵莉亚、王者荣耀~人鱼之歌『啦啦啦啦啦』【动态歌词纯享练唱版带拼音】",
        "朵莉亚《人鱼之歌》KTV",
    ] {
        let found = verify(&wanted, &track(title, "Somebody", 124));
        assert_eq!(found.verdict, Verdict::Different, "{title}: {found:?}");
    }
}

fn judged(want: (&str, &str, u64), have: (&str, &str, u64)) -> Verdict {
    let found = verify(
        &reference(want.0, want.1, want.2),
        &track(have.0, have.1, have.2),
    );
    found.verdict
}

#[test]
fn the_length_says_whether_a_cut_is_the_same() {
    let whole = ("Mylo Song", "Mylo", 200);
    for title in ["Mylo Song (Radio Edit)", "Mylo Song (Extended Version)"] {
        assert_eq!(judged(whole, (title, "Mylo", 201)), Verdict::Same);
        assert_ne!(judged(whole, (title, "Mylo", 212)), Verdict::Same);
    }
    // Somebody made this one.
    let edited = ("Mylo Song (Martin Roth Edit)", "Mylo", 200);
    assert_ne!(judged(whole, edited), Verdict::Same);
}

#[test]
fn remixes_and_guests_and_concerts_of_others_are_others() {
    for (a, b) in [
        ("Song (KAIZ Remix)", "Song (Diplo Remix)"),
        ("Song (feat. Ada)", "Song (feat. Bea)"),
        ("Song (Live at Wembley)", "Song (Live in Buenos Aires)"),
        ("Song", "Song (Alternate Take)"),
        ("Song", "Song (ZDF Starparade 1977)"),
        ("Song", "Song (The Village Sessions)"),
        ("Song", "Song (Big Band)"),
        ("Song", "Song (Originally by Queen)"),
        ("宿命剑", "宿命剑 (Dj慢摇版)"),
    ] {
        let found = judged((a, "Performer", 200), (b, "Performer", 200));
        assert_ne!(found, Verdict::Same, "{a} / {b}");
    }
    for (a, b) in [
        ("Song (KAIZ Remix)", "Song (Kaiz Remix)"),
        ("Song (feat. Ada)", "Song (ft. Ada Lee)"),
        ("Song (Live at Wembley)", "Song (Live from Wembley Stadium)"),
        ("Song (Remastered 2011)", "Song"),
    ] {
        let found = judged((a, "Performer", 200), (b, "Performer", 200));
        assert_eq!(found, Verdict::Same, "{a} / {b}");
    }
}

#[test]
fn a_performer_named_only_in_brackets_is_covered() {
    let wanted = ("Snowman", "Sia", 165);
    assert_ne!(
        judged(wanted, ("Snowman (Sia)", "Somebody", 165)),
        Verdict::Same
    );
    let uploaded = ("Sia - Snowman (Lyrics)", "7clouds", 165);
    assert_eq!(judged(wanted, uploaded), Verdict::Same);
}

#[test]
fn the_original_named_behind_a_translation_is_not_it() {
    let wanted = ("Whenever, Wherever", "Shakira", 196);
    let sung_in_spanish = ("Suerte (Whenever, Wherever)", "Shakira", 194);
    assert_ne!(judged(wanted, sung_in_spanish), Verdict::Same);
}

#[test]
fn a_name_is_known_in_another_script() {
    for (want, have) in [
        (("Orange", "Spyair", 250), ("オレンジ", "SPYAIR", 250)),
        (
            ("Oddloop", "Frederic", 250),
            ("オドループ", "フレデリック", 250),
        ),
        (("This Love", "DAVICHI", 230), ("This Love", "다비치", 230)),
    ] {
        assert_eq!(judged(want, have), Verdict::Same, "{want:?} / {have:?}");
    }
    // Nothing tells a translation from another song of the performer.
    let translated = judged(
        ("Kiss the Villain", "40mP", 200),
        ("悪役にキスシーンを", "40mP", 200),
    );
    assert_eq!(translated, Verdict::Uncertain);
    let longer = judged(("Orange", "Spyair", 250), ("オレンジ", "SPYAIR", 262));
    assert_ne!(longer, Verdict::Same);
}

#[test]
fn a_performer_may_go_by_a_part_of_the_name() {
    for (name, short) in [
        ("Daryl Hall & John Oates", "Hall & Oates"),
        ("Lipps Inc.", "Lipps, Inc."),
        ("Coeur de pirate", "Cœur de pirate"),
    ] {
        let found = judged(("Out of Touch", name, 250), ("Out of Touch", short, 251));
        assert_eq!(found, Verdict::Same, "{name} / {short}");
    }
}

/// Songs of Brazil that are only sold live are called so in some catalogs.
#[test]
fn a_song_that_is_only_sold_live_is_found_without_the_word() {
    let sold = ("Erro Gostoso (Ao Vivo)", "Simone Mendes", 170);
    let plain = ("Erro Gostoso", "Simone Mendes", 170);
    assert_eq!(judged(sold, plain), Verdict::Same);
    assert_eq!(judged(plain, sold), Verdict::Different);
    let longer = ("Erro Gostoso", "Simone Mendes", 185);
    assert_eq!(judged(sold, longer), Verdict::Different);
}

#[test]
fn a_query_prefers_the_song_to_a_medley_and_an_occasion() {
    let query = Query::new("Boney M Ma Baker", None, None);
    let score = |title: &str, rank| score_query(&query, &track(title, "Boney M.", 274), rank);
    let plain = score("Ma Baker", 1).unwrap();
    for title in ["Ma Baker / Rasputin", "Ma Baker (ZDF Starparade 1977)"] {
        let other = score(title, 0).unwrap();
        assert!(plain > other, "{title}: {plain} / {other}");
    }
}
