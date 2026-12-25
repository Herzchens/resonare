use serde_json::{Value, json};

use super::*;

const WEB: ProviderId = ProviderId::YouTube;
const MUSIC: ProviderId = ProviderId::YouTubeMusic;

fn secs(value: u64) -> Option<Duration> {
    Some(Duration::from_secs(value))
}

fn video(id: &str, title: &str, channel: &str, length: &str) -> Value {
    json!({"videoRenderer": {
        "videoId": id,
        "title": {"runs": [{"text": title}]},
        "ownerText": {"runs": [{"text": channel}]},
        "lengthText": {"simpleText": length},
        "viewCountText": {"simpleText": "289,341,894 views"},
        "thumbnail": {"thumbnails": [
            {"url": "https://i.ytimg.com/small.jpg", "width": 120},
            {"url": "https://i.ytimg.com/big.jpg", "width": 720}
        ]}
    }})
}

#[test]
fn reads_videos_from_unusual_shelves_and_skips_ads() {
    let mut official = video("Llw9Q6akRo4", "", "Sơn Tùng M-TP Official", "4:33");
    official["videoRenderer"]["title"] =
        json!({"runs": [{"text": "LẠC TRÔI | "}, {"text": "SƠN TÙNG M-TP"}]});
    official["videoRenderer"]["ownerBadges"] = json!([
        {"metadataBadgeRenderer": {"style": "BADGE_STYLE_TYPE_VERIFIED_ARTIST"}}
    ]);
    let live = json!({"videoRenderer": {
        "videoId": "jfKfPfyJRdk",
        "title": {"simpleText": "ライブ配信"},
        "longBylineText": {"runs": [{"text": "Lofi Girl"}]},
        "viewCountText": {"runs": [{"text": "9,819"}, {"text": " watching"}]},
        "badges": [{"metadataBadgeRenderer": {"style": "BADGE_STYLE_TYPE_LIVE_NOW"}}]
    }});
    let response = json!({"contents": {"twoColumnSearchResultsRenderer": {"primaryContents": {
        "sectionListRenderer": {"contents": [
            {"itemSectionRenderer": {"contents": [
                {"adSlotRenderer": {"x": video("AAAAAAAAAAA", "ad", "ad", "0:30")}},
                official,
                {"shelfRenderer": {"content": {"verticalListRenderer": {"items": [
                    video("kPa7bsKwL-c", "晴天", "周杰倫 - Topic", "4:30")
                ]}}}},
                {"reelShelfRenderer": {"items": [video("BBBBBBBBBBB", "short", "x", "0:15")]}},
                {"videoRenderer": {"title": {"simpleText": "no id"}}}
            ]}},
            {"richItemRenderer": {"content": live}}
        ]}
    }}}});
    let found = tracks(WEB, &response);
    assert_eq!(
        found.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
        ["Llw9Q6akRo4", "kPa7bsKwL-c", "jfKfPfyJRdk"]
    );
    let first = &found[0];
    assert_eq!(first.title, "LẠC TRÔI | SƠN TÙNG M-TP");
    assert_eq!(first.artists, ["Sơn Tùng M-TP Official"]);
    assert!(first.official);
    assert_eq!(first.duration, secs(273));
    assert_eq!(first.popularity, Some(289_341_894));
    assert_eq!(
        first.artwork.as_deref(),
        Some("https://i.ytimg.com/big.jpg")
    );
    assert_eq!(first.url, "https://www.youtube.com/watch?v=Llw9Q6akRo4");
    assert_eq!(found[1].artists, ["周杰倫"]);
    assert!(found[1].official);
    assert!(found[2].live && !found[2].official);
    assert_eq!(found[2].duration, None);
    assert_eq!(found[2].title, "ライブ配信");
}

#[test]
fn reads_lockup_videos_and_playlists() {
    let response = json!({"contents": [
        {"lockupViewModel": {
            "contentId": "fOT0BUpITw8",
            "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
            "contentImage": {"thumbnailViewModel": {
                "image": {"sources": [{"url": "//i.ytimg.com/a.jpg", "width": 336}]},
                "overlays": [{"thumbnailBottomOverlayViewModel": {"badges": [
                    {"thumbnailBadgeViewModel": {"text": "3:55"}}
                ]}}]
            }},
            "metadata": {"lockupMetadataViewModel": {
                "title": {"content": "Bài hát"},
                "metadata": {"contentMetadataViewModel": {"metadataRows": [
                    {"metadataParts": [{"text": {"content": "Ca sĩ - Topic"}}]},
                    {"metadataParts": [{"text": {"content": "1.2M views"}}]}
                ]}}
            }}
        }},
        {"lockupViewModel": {
            "contentId": "PL8nW8qrgv7Ym3yGbdfO7FQNpA9jCaurIt",
            "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
            "contentImage": {"collectionThumbnailViewModel": {"primaryThumbnail": {
                "thumbnailViewModel": {"overlays": [{"thumbnailOverlayBadgeViewModel": {
                    "thumbnailBadges": [{"thumbnailBadgeViewModel": {"text": "92 videos"}}]
                }}]}
            }}},
            "metadata": {"lockupMetadataViewModel": {
                "title": {"content": "晴天-周杰倫"},
                "metadata": {"contentMetadataViewModel": {"metadataRows": [
                    {"metadataParts": [{"text": {"content": "尤春惠"}},
                                       {"text": {"content": "Playlist"}}]}
                ]}}
            }}
        }}
    ]});
    let found = items(WEB, &response);
    let Item::Track(track) = &found[0] else {
        panic!("expected a track");
    };
    assert_eq!(track.artists, ["Ca sĩ"]);
    assert_eq!(track.duration, secs(235));
    assert_eq!(track.popularity, Some(1_200_000));
    assert!(track.official);
    assert_eq!(track.artwork.as_deref(), Some("https://i.ytimg.com/a.jpg"));
    let Item::Collection(list) = &found[1] else {
        panic!("expected a playlist");
    };
    assert_eq!(list.title, "晴天-周杰倫");
    assert_eq!(list.author.as_deref(), Some("尤春惠"));
    assert_eq!(list.track_count, Some(92));
    assert_eq!(list.kind, EntityKind::Playlist);
}

fn column(runs: Value) -> Value {
    json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}})
}

fn linked(text: &str, id: &str, page: &str) -> Value {
    json!({"text": text, "navigationEndpoint": {"browseEndpoint": {
        "browseId": id,
        "browseEndpointContextSupportedConfigs": {
            "browseEndpointContextMusicConfig": {"pageType": page}
        }
    }}})
}

#[test]
fn reads_music_songs_with_typed_artists_and_album() {
    let song = json!({"musicResponsiveListItemRenderer": {
        "flexColumns": [
            column(json!([{"text": "夜に駆ける", "navigationEndpoint": {"watchEndpoint": {
                "videoId": "by4SYYWlhEs",
                "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {
                    "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"}}
            }}}])),
            column(json!([
                linked("YOASOBI", "UC1", "MUSIC_PAGE_TYPE_ARTIST"),
                {"text": " & "},
                linked("Ayase", "UC2", "MUSIC_PAGE_TYPE_ARTIST"),
                {"text": " • "},
                linked("THE BOOK", "MPREb_x", "MUSIC_PAGE_TYPE_ALBUM"),
                {"text": " • "},
                {"text": "4:22"}
            ])),
            column(json!([{"text": "1.1B plays"}]))
        ],
        "playlistItemData": {"videoId": "by4SYYWlhEs"},
        "badges": [{"musicInlineBadgeRenderer": {"icon": {"iconType": "MUSIC_EXPLICIT_BADGE"}}}]
    }});
    // Unlinked artists and a type label, as user uploads often appear.
    let upload = json!({"musicResponsiveListItemRenderer": {
        "flexColumns": [
            column(json!([{"text": "Cover"}])),
            column(json!([
                {"text": "Video"}, {"text": " • "},
                {"text": "Người Hát"}, {"text": " & "}, {"text": "Bạn"}, {"text": " • "},
                {"text": "24K views"}, {"text": " • "}, {"text": "1:02:03"}
            ]))
        ],
        "overlay": {"musicItemThumbnailOverlayRenderer": {"content": {"musicPlayButtonRenderer": {
            "playNavigationEndpoint": {"watchEndpoint": {"videoId": "RvCq6xJlYtw"}}
        }}}}
    }});
    let greyed = json!({"musicResponsiveListItemRenderer": {
        "musicItemRendererDisplayPolicy": "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT",
        "flexColumns": [column(json!([{"text": "gone"}]))],
        "playlistItemData": {"videoId": "CCCCCCCCCCC"}
    }});
    let response =
        json!({"contents": {"musicShelfRenderer": {"contents": [song, upload, greyed]}}});
    let found = tracks(MUSIC, &response);
    assert_eq!(found.len(), 2);
    let song = &found[0];
    assert_eq!(song.artists, ["YOASOBI", "Ayase"]);
    assert_eq!(song.album.as_deref(), Some("THE BOOK"));
    assert_eq!(song.duration, secs(262));
    assert_eq!(song.popularity, Some(1_100_000_000));
    assert_eq!(song.explicit, Some(true));
    assert!(song.official);
    assert_eq!(song.url, "https://music.youtube.com/watch?v=by4SYYWlhEs");
    let upload = &found[1];
    assert_eq!(upload.artists, ["Người Hát", "Bạn"]);
    assert_eq!(upload.duration, secs(3723));
    assert_eq!(upload.popularity, Some(24_000));
    assert!(!upload.official);
    // Only what the owners of a song delivered is of the catalogue.
    let catalogue = songs(&response);
    assert_eq!(catalogue.len(), 1);
    assert_eq!(catalogue[0].id, "by4SYYWlhEs");
}

#[test]
fn reads_music_album_and_playlist_links() {
    let row = |browse: &str, page: &str, runs: Value| {
        json!({"musicResponsiveListItemRenderer": {
            "flexColumns": [column(json!([{"text": "Title"}])), column(runs)],
            "navigationEndpoint": {"browseEndpoint": {
                "browseId": browse,
                "browseEndpointContextSupportedConfigs": {
                    "browseEndpointContextMusicConfig": {"pageType": page}
                }
            }}
        }})
    };
    let response = json!([
        row(
            "MPREb_DRlWmPszb5N",
            "MUSIC_PAGE_TYPE_ALBUM",
            json!([
                {"text": "Single"}, {"text": " • "},
                linked("KayThePianist", "UC1", "MUSIC_PAGE_TYPE_ARTIST")
            ])
        ),
        row(
            "VLPLI3Y93qPiZnX53Lu2PJ",
            "MUSIC_PAGE_TYPE_PLAYLIST",
            json!([
                {"text": "Saya"}, {"text": " • "}, {"text": "34 songs"}
            ])
        ),
        row(
            "UCartist",
            "MUSIC_PAGE_TYPE_ARTIST",
            json!([{"text": "Artist"}])
        ),
    ]);
    let found = items(MUSIC, &response);
    assert_eq!(found.len(), 2);
    let Item::Collection(album) = &found[0] else {
        panic!("expected an album");
    };
    assert_eq!(album.kind, EntityKind::Album);
    assert_eq!(album.author.as_deref(), Some("KayThePianist"));
    assert_eq!(
        album.url,
        "https://music.youtube.com/browse/MPREb_DRlWmPszb5N"
    );
    let Item::Collection(playlist) = &found[1] else {
        panic!("expected a playlist");
    };
    assert_eq!(playlist.id, "PLI3Y93qPiZnX53Lu2PJ");
    assert_eq!(playlist.author.as_deref(), Some("Saya"));
    assert_eq!(playlist.track_count, Some(34));
}

fn row(id: &str) -> Value {
    json!({"playlistVideoRenderer": {
        "videoId": id, "title": {"runs": [{"text": id}]},
        "shortBylineText": {"runs": [{"text": "channel"}]},
        "lengthSeconds": "61"
    }})
}

fn command(token: &str) -> Value {
    json!({"continuationCommand": {"token": token, "request": "CONTINUATION_REQUEST_TYPE_BROWSE"}})
}

/// The section list around a Music playlist has its own continuation, for
/// suggestions, which must not replace the one of the tracks.
#[test]
fn an_outer_list_continuation_does_not_replace_the_tracks_one() {
    let page = json!({"contents": {"sectionListRenderer": {
        "contents": [{"musicPlaylistShelfRenderer": {"contents": [
            row("DDDDDDDDDDD"),
            {"continuationItemRenderer": {"continuationEndpoint": command("more-tracks")}}
        ]}}],
        "continuations": [{"nextContinuationData": {"continuation": "suggestions"}}]
    }}});
    assert_eq!(track_page(MUSIC, &page).1.as_deref(), Some("more-tracks"));
}

#[test]
fn takes_the_continuation_that_belongs_to_the_track_list() {
    let first = json!({"contents": {"sectionListRenderer": {"contents": [
        {"itemSectionRenderer": {"contents": [
            row("AAAAAAAAAAA"),
            row("AAAAAAAAAAA"),
            {"continuationItemViewModel": {"continuationCommand": {
                "innertubeCommand": command("next-page")}}}
        ]}},
        {"continuationItemViewModel": {"continuationCommand": {
            "innertubeCommand": command("unrelated")}}}
    ]}}});
    let (page, token) = track_page(WEB, &first);
    // A playlist may list the same video twice.
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].duration, secs(61));
    assert_eq!(token.as_deref(), Some("next-page"));

    let reply = json!({
        "contents": {"playlistVideoListRenderer": {"contents": [row("ZZZZZZZZZZZ")]}},
        "onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": [
            row("BBBBBBBBBBB"),
            {"continuationItemRenderer": {"continuationEndpoint": command("third")}}
        ]}}]
    });
    let (page, token) = track_page(WEB, &reply);
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].id, "BBBBBBBBBBB");
    assert_eq!(token.as_deref(), Some("third"));

    let old = json!({"contents": {"musicPlaylistShelfRenderer": {
        "contents": [row("CCCCCCCCCCC")],
        "continuations": [{"nextContinuationData": {"continuation": "legacy"}}]
    }}});
    assert_eq!(track_page(MUSIC, &old).1.as_deref(), Some("legacy"));
}

#[test]
fn reads_collection_headers() {
    let web = json!({
        "metadata": {"playlistMetadataRenderer": {"title": "Popular"}},
        "header": {"pageHeaderRenderer": {"content": {"pageHeaderViewModel": {
            "metadata": {"contentMetadataViewModel": {"metadataRows": [
                {"metadataParts": [{"avatarStack": {"avatarStackViewModel": {
                    "text": {"content": "by Music"}}}}]},
                {"metadataParts": [{"text": {"content": "Playlist"}},
                                   {"text": {"content": "1,182 videos"}}]}
            ]}}
        }}}}
    });
    let header = header(&web);
    assert_eq!(header.title.as_deref(), Some("Popular"));
    assert_eq!(header.author.as_deref(), Some("Music"));
    assert_eq!(header.total, Some(1182));

    let album = json!({"contents": {"musicResponsiveHeaderRenderer": {
        "title": {"runs": [{"text": "夜に駆ける"}]},
        "straplineTextOne": {"runs": [linked("YOASOBI", "UC", "MUSIC_PAGE_TYPE_ARTIST")]},
        "subtitle": {"runs": [{"text": "Single"}, {"text": " • "}, {"text": "2019"}]},
        "secondSubtitle": {"runs": [{"text": "1 song"}, {"text": " • "}, {"text": "4 minutes"}]}
    }}});
    let header = super::header(&album);
    assert_eq!(header.title.as_deref(), Some("夜に駆ける"));
    assert_eq!(header.author.as_deref(), Some("YOASOBI"));
    assert_eq!(header.total, Some(1));
}

#[test]
fn reports_error_alerts() {
    let value = json!({"alerts": [
        {"alertRenderer": {"type": "INFO", "text": {"simpleText": "note"}}},
        {"alertRenderer": {"type": "ERROR", "text": {"runs": [{"text": "Does not exist."}]}}}
    ]});
    assert_eq!(alert(&value).as_deref(), Some("Does not exist."));
    assert_eq!(alert(&json!({})), None);
}

/// What YouTube Music answers for a playlist that is private or not there.
#[test]
fn a_page_without_contents_shows_nothing() {
    let value = json!({"responseContext": {}, "trackingParams": "x",
        "microformat": {"microformatDataRenderer": {"noindex": true}}});
    assert!(is_empty(&value));
    assert!(!is_empty(&json!({"contents": {"unknownRenderer": {}}})));
}

#[test]
fn parses_clocks_and_counts_without_overflow() {
    assert_eq!(parse_clock("0:07"), secs(7));
    assert_eq!(parse_clock("10:00:00"), secs(36_000));
    for bad in [
        "",
        "7",
        "1:75",
        "a:10",
        "-1:00",
        "1:2:3:4",
        "99999999999999999999:00",
    ] {
        assert_eq!(parse_clock(bad), None, "{bad}");
    }
    assert_eq!(parse_clock("18446744073709551615:59"), None);
    assert_eq!(parse_count("9,819 watching"), Some(9_819));
    assert_eq!(parse_count("1.25K views"), Some(1_250));
    assert_eq!(parse_count("No views"), None);
    assert_eq!(parse_count("99999999999999999999B plays"), None);
    assert_eq!(parse_count(""), None);
    assert_eq!(parse_track_count("5 minutes"), None);
}
