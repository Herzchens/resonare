use serde_json::json;

use super::*;

const WEB_ID: ProviderId = ProviderId::YouTube;

#[test]
fn keeps_multilingual_queries_intact() {
    for query in [
        "Sơn Tùng M-TP lạc trôi",
        "周杰倫 晴天",
        "米津玄師 Lemon",
        "아이유 밤편지",
        "Кино Группа крови",
        "AC/DC \"T.N.T\" & more #1?",
    ] {
        assert_eq!(clean_query(query), query);
    }
    // Decomposed Vietnamese and Japanese input is composed.
    assert_eq!(clean_query("la\u{0323}c tro\u{0302}i"), "lạc trôi");
    assert_eq!(clean_query("か\u{3099}"), "が");
    assert_eq!(clean_query("  a\u{0000}\n b\u{3000}c "), "a b c");
    assert_eq!(
        clean_query(&"ạ".repeat(1000)).chars().count(),
        MAX_QUERY_CHARS
    );
    assert_eq!(clean_query(" \t "), "");
}

#[test]
fn selects_hits_of_the_requested_kind() {
    let response = json!({"contents": {"itemSectionRenderer": {"contents": [
        {"videoRenderer": {"videoId": "AAAAAAAAAAA", "title": {"simpleText": "a"}}},
        {"playlistRenderer": {"playlistId": "PL123456789", "title": {"simpleText": "list"},
                              "videoCount": "12"}},
        {"videoRenderer": {"videoId": "AAAAAAAAAAA", "title": {"simpleText": "again"}}},
        {"videoRenderer": {"videoId": "BBBBBBBBBBB", "title": {"simpleText": "b"}}}
    ]}}});
    assert_eq!(select(WEB_ID, &response, EntityKind::Track, 10).len(), 2);
    assert_eq!(select(WEB_ID, &response, EntityKind::Track, 1).len(), 1);
    let lists = select(WEB_ID, &response, EntityKind::Playlist, 10);
    assert!(matches!(
        lists.as_slice(),
        [SearchHit::Collection(c)] if c.track_count == Some(12)
    ));
    assert!(select(WEB_ID, &response, EntityKind::Album, 10).is_empty());
}

#[test]
fn distinguishes_no_results_from_an_unknown_layout() {
    let empty = json!({"contents": {"sectionListRenderer": {"contents": []}}});
    assert!(check_layout(WEB_ID, &empty).is_ok());
    let changed = json!({"contents": {"brandNewRenderer": {}}});
    assert!(matches!(
        check_layout(WEB_ID, &changed),
        Err(Error::Parse { .. })
    ));
}

#[test]
fn reads_only_the_queue_of_a_next_reply() {
    let panel = |id: &str| {
        json!({"playlistPanelVideoRenderer": {
            "videoId": id,
            "title": {"runs": [{"text": id}]},
            "longBylineText": {"runs": [{"text": "YOASOBI"}, {"text": " • "}, {"text": "1B views"}]},
            "lengthText": {"runs": [{"text": "4:22"}]}
        }})
    };
    let music = json!({"contents": {"playlistPanelRenderer": {"contents": [
        panel("AAAAAAAAAAA"),
        {"playlistPanelVideoWrapperRenderer": {
            "primaryRenderer": panel("BBBBBBBBBBB"),
            "counterpart": [{"counterpartRenderer": panel("CCCCCCCCCCC")}]
        }}
    ], "continuations": [{"nextRadioContinuationData": {"continuation": "more"}}]}}});
    let tracks = queue(ProviderId::YouTubeMusic, &music);
    assert_eq!(
        tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["AAAAAAAAAAA", "BBBBBBBBBBB"]
    );
    assert_eq!(tracks[0].artists, ["YOASOBI"]);
    assert_eq!(radio_token(&music).as_deref(), Some("more"));

    let web = json!({"contents": {"twoColumnWatchNextResults": {
        "playlist": {"playlist": {"contents": [panel("AAAAAAAAAAA")]}},
        "secondaryResults": {"secondaryResults": {"results": [panel("DDDDDDDDDDD")]}}
    }}});
    assert_eq!(queue(WEB_ID, &web).len(), 1);
    assert!(queue(WEB_ID, &json!({})).is_empty());
}

#[test]
fn assembles_albums_from_header_data() {
    let header = parse::Header {
        title: Some("Album".into()),
        author: Some("Artist".into()),
        artwork: Some("https://x.example/a.jpg".into()),
        total: Some(3),
    };
    let tracks = ["AAAAAAAAAAA", "BBBBBBBBBBB", "CCCCCCCCCCC"]
        .map(|id| TrackInfo::new(ProviderId::YouTubeMusic, id, "u", id))
        .to_vec();
    let link = Link::new(EntityKind::Album, "MPREb_x");
    let album = assemble(ProviderId::YouTubeMusic, &link, header, tracks, 2, false).unwrap();
    assert!(album.truncated);
    assert_eq!(album.tracks.len(), 2);
    assert_eq!(album.tracks[0].artists, ["Artist"]);
    assert_eq!(album.tracks[0].album.as_deref(), Some("Album"));
    assert!(album.tracks[0].artwork.is_some());
    assert_eq!(album.url, "https://music.youtube.com/browse/MPREb_x");
    assert!(
        assemble(
            ProviderId::YouTube,
            &link,
            parse::Header::default(),
            Vec::new(),
            2,
            false
        )
        .is_err()
    );
}

#[test]
fn maps_bad_identifiers_to_not_found() {
    let error = missing_collection(WEB_ID, Error::unavailable(WEB_ID, "HTTP 400"));
    assert!(matches!(error, Error::NotFound(_)));
    let error = missing_collection(WEB_ID, Error::unavailable(WEB_ID, "HTTP 500"));
    assert!(matches!(error, Error::Unavailable { .. }));
}

fn song(id: &str, title: &str, artist: &str) -> TrackInfo {
    let mut song = TrackInfo::new(ProviderId::YouTubeMusic, id, "https://example.com", title);
    song.artists = vec![artist.into()];
    song
}

#[test]
fn a_song_is_asked_for_as_somebody_would_type_it() {
    let wanted = song("x", "Numb (Remastered 2020)", "Linkin Park");
    assert_eq!(inputs(&wanted, "Linkin Park"), ["numb", "Linkin Park numb"]);
    // Nothing is left of the title to ask for.
    assert!(!inputs(&song("x", "()", "A"), "A").contains(&String::new()));
}

#[test]
fn an_offer_is_taken_only_if_it_is_the_same_recording() {
    let length = Duration::from_secs(187);
    let mut wanted = song("x", "Numb", "Linkin Park");
    wanted.duration = Some(length);
    let identity = Identity::new(&wanted);
    let others = vec![
        song("AAAAAAAAAAA", "Numb (Live)", "Linkin Park"),
        song("BBBBBBBBBBB", "Numb (Karaoke Version)", "Linkin Park"),
        song("CCCCCCCCCCC", "Numb", "Somebody Else"),
        song("DDDDDDDDDDD", "Faint", "Linkin Park"),
    ];
    assert_eq!(likely(&identity, length, others.clone()), None);
    let mut offers = others;
    offers.push(song("EEEEEEEEEEE", "Numb", "Linkin Park"));
    let found = likely(&identity, length, offers).unwrap();
    assert_eq!(found.id, "EEEEEEEEEEE");
    // Its own length is still to be learned.
    assert_eq!(found.duration, None);
}
