use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use super::*;

struct Fake {
    id: ProviderId,
    audio: bool,
    results: Vec<TrackInfo>,
    /// What follows on a track of its own; without any it knows no such thing.
    radio: Vec<TrackInfo>,
    /// What it guesses before its search answers; `None` fails.
    guesses: Option<Vec<TrackInfo>>,
    fail_search: bool,
    /// The only query with an answer.
    asked_as: Option<&'static str>,
    fail_audio: bool,
    audio_calls: AtomicUsize,
    video_calls: AtomicUsize,
    searches: AtomicUsize,
    /// Searches announced before they came.
    expected: AtomicUsize,
    warmed: AtomicUsize,
    fail_warm_up: bool,
    search_delay: Duration,
    audio_delay: Duration,
    /// Audio resolutions started and not yet finished or dropped.
    audio_live: Arc<AtomicUsize>,
}

/// Counts a running call until it finishes or is dropped.
struct Live(Arc<AtomicUsize>);

impl Live {
    fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(count))
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Fake {
    fn new(id: ProviderId, audio: bool, results: Vec<TrackInfo>) -> Self {
        Self {
            id,
            audio,
            results,
            radio: Vec::new(),
            guesses: Some(Vec::new()),
            fail_search: false,
            fail_audio: false,
            asked_as: None,
            audio_calls: AtomicUsize::new(0),
            video_calls: AtomicUsize::new(0),
            searches: AtomicUsize::new(0),
            expected: AtomicUsize::new(0),
            warmed: AtomicUsize::new(0),
            fail_warm_up: false,
            search_delay: Duration::ZERO,
            audio_delay: Duration::ZERO,
            audio_live: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn slow(mut self, search: u64, audio: u64) -> Self {
        self.search_delay = Duration::from_millis(search);
        self.audio_delay = Duration::from_millis(audio);
        self
    }
}

#[async_trait]
impl Provider for Fake {
    fn id(&self) -> ProviderId {
        self.id
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            search: true,
            audio: self.audio,
            video: self.audio,
            related: !self.radio.is_empty(),
            ..Capabilities::default()
        }
    }
    fn parse_url(&self, url: &Url) -> Option<Link> {
        (url.host_str() == Some(&format!("{}.test", self.id.key())))
            .then(|| Link::new(EntityKind::Track, url.path().trim_start_matches('/')))
    }
    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.search_delay).await;
        if self.fail_search {
            return Err(Error::Timeout);
        }
        let found = self.asked_as.is_none_or(|words| words == request.query);
        let results = self.results.iter().filter(|_| found);
        let results = results.take(request.limit).cloned();
        Ok(results.map(SearchHit::track).collect())
    }
    async fn guess(&self, _wanted: &TrackInfo) -> Result<Vec<TrackInfo>> {
        self.guesses.clone().ok_or(Error::Timeout)
    }
    async fn warm_up(&self) -> Result<()> {
        self.warmed.fetch_add(1, Ordering::SeqCst);
        if self.fail_warm_up {
            return Err(Error::Timeout);
        }
        Ok(())
    }
    async fn expect_search(&self) -> Result<()> {
        self.expected.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.results
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| Error::NotFound(id.into()))
    }
    async fn resolve_video(&self, track: &TrackInfo, _: Option<u32>) -> Result<VideoSource> {
        self.video_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_audio {
            return Err(Error::Timeout);
        }
        let url = format!("https://cdn.example.com/{}.mp4", track.id);
        Ok(MediaSource::progressive(self.id, url).into())
    }
    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        self.audio_calls.fetch_add(1, Ordering::SeqCst);
        let _live = Live::new(&self.audio_live);
        tokio::time::sleep(self.audio_delay).await;
        if self.fail_audio {
            return Err(Error::Timeout);
        }
        Ok(MediaSource::progressive(
            self.id,
            format!("https://cdn.example.com/{}", track.id),
        ))
    }
    async fn related(&self, seed: &TrackInfo, limit: usize) -> Result<Vec<TrackInfo>> {
        // Like the real ones, it can only start from what it has.
        self.track(&seed.id).await?;
        Ok(self.radio.iter().take(limit).cloned().collect())
    }
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

fn track(provider: ProviderId, id: &str, title: &str, artist: &str) -> TrackInfo {
    let mut t = TrackInfo::new(provider, id, "https://example.com/", title);
    t.artists = vec![artist.into()];
    t.duration = Some(Duration::from_secs(200));
    t
}

fn resolver(providers: Vec<Arc<dyn Provider>>) -> Resonare {
    let config = ResonareConfig {
        search_order: providers.iter().map(|p| p.id()).collect(),
        audio_order: vec![ProviderId::YouTube],
        ..ResonareConfig::default()
    };
    Resonare::with_providers(config, providers).unwrap()
}

use ProviderId::{Spotify, YouTube};

#[tokio::test]
async fn metadata_only_track_falls_back_to_verified_recording_only() {
    let youtube = Arc::new(Fake::new(
        YouTube,
        true,
        vec![
            track(YouTube, "cover", "Song (Cover)", "Someone"),
            track(YouTube, "real", "Song", "Artist"),
        ],
    ));
    let r = resolver(vec![youtube.clone()]);
    let r = {
        let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
        Resonare::with_providers(r.config().clone(), vec![spotify, youtube.clone()]).unwrap()
    };
    let wanted = track(Spotify, "s1", "Song", "Artist");

    let audio = r
        .resolve_audio(&wanted, MatchMode::Exact, &[])
        .await
        .unwrap();
    assert!(audio.substituted);
    assert_eq!(audio.track.id, "real");

    let strict = r.resolve_audio(&wanted, MatchMode::Strict, &[]).await;
    assert!(matches!(strict, Err(Error::Unsupported(_))));

    let unknown = track(Spotify, "s2", "Another Title", "Artist");
    let missing = r.resolve_audio(&unknown, MatchMode::Exact, &[]).await;
    assert!(
        matches!(missing, Err(Error::NoVerifiedMatch)),
        "{missing:?}"
    );

    // A host that gave up on this item may exclude its metadata-only source;
    // the reason shown must still be the real one.
    let again = r
        .resolve_audio(&unknown, MatchMode::Exact, &[Spotify])
        .await;
    assert!(matches!(again, Err(Error::NoVerifiedMatch)), "{again:?}");

    // Excluding the only audio provider never substitutes something else.
    let excluded = r.resolve_audio(&wanted, MatchMode::Exact, &[YouTube]).await;
    assert!(excluded.is_err());
}

/// Covers and concerts are often put before the recording they are of.
/// Who wants the sound pays for nothing else.
#[tokio::test]
async fn a_picture_is_looked_for_only_when_asked_for() {
    let youtube = Arc::new(Fake::new(YouTube, true, vec![]));
    let soundcloud = Arc::new(Fake::new(ProviderId::SoundCloud, false, vec![]));
    let r = resolver(vec![youtube.clone(), soundcloud.clone()]);
    let calls = || [&youtube.audio_calls, &youtube.video_calls].map(|c| c.load(Ordering::SeqCst));
    let song = track(YouTube, "a", "Song", "Artist");

    r.resolve_audio(&song, MatchMode::Exact, &[]).await.unwrap();
    assert_eq!(calls(), [1, 0]);
    let video = r.resolve_video(&song, Some(720)).await.unwrap();
    assert!(video.url.ends_with("/a.mp4") && video.sound);
    assert_eq!(calls(), [1, 1]);

    let other = track(ProviderId::SoundCloud, "b", "Song", "Artist");
    let refused = r.resolve_video(&other, None).await;
    assert!(matches!(refused, Err(Error::Unsupported(_))));
    assert_eq!(soundcloud.video_calls.load(Ordering::SeqCst), 0);
    assert_eq!(soundcloud.searches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_recording_is_found_far_down_the_answer() {
    let covers = (0..19).map(|n| track(YouTube, &format!("c{n}"), "Song (Cover)", "Somebody"));
    let results = covers.chain([track(YouTube, "real", "Song", "Artist")]);
    let r = resolver(vec![
        Arc::new(Fake::new(Spotify, false, vec![])),
        Arc::new(Fake::new(YouTube, true, results.collect())),
    ]);
    let wanted = track(Spotify, "s1", "Song", "Artist");
    let audio = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
    assert_eq!(audio.unwrap().track.id, "real");
}

/// Several uploads may pass for the recording. The length is what is left to
/// tell a cover that does not say so by.
#[tokio::test]
async fn of_equal_matches_the_closest_in_length_plays() {
    let lasting = |id, provider, millis| {
        let mut track = track(provider, id, "Song", "Artist");
        track.duration = Some(Duration::from_millis(millis));
        track
    };
    let results = [
        ("longer", 126_000),
        ("shorter", 123_000),
        ("closest", 124_000),
    ]
    .map(|(id, millis)| lasting(id, YouTube, millis));
    let r = resolver(vec![
        Arc::new(Fake::new(Spotify, false, vec![])),
        Arc::new(Fake::new(YouTube, true, results.to_vec())),
    ]);
    let wanted = lasting("s1", Spotify, 123_860);
    let audio = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
    assert_eq!(audio.unwrap().track.id, "closest");
}

/// The first performer named may be the one nobody else names.
#[tokio::test]
async fn a_recording_nothing_was_found_for_is_asked_for_in_other_words() {
    for (artists, words) in [
        (vec!["Singer", "Band", "Guest"], "Band Guest Song"),
        (vec!["Singer"], "Song"),
    ] {
        let mut wanted = track(Spotify, "s1", "Song", "Singer");
        wanted.artists = artists.into_iter().map(str::to_owned).collect();
        let mut youtube = Fake::new(YouTube, true, vec![track(YouTube, "y", "Song", "Singer")]);
        youtube.asked_as = Some(words);
        let youtube = Arc::new(youtube);
        let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
        let r = resolver(vec![spotify, youtube.clone()]);
        let audio = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
        assert_eq!(audio.unwrap().track.id, "y", "{words}");
        assert_eq!(youtube.searches.load(Ordering::SeqCst), 2);
    }

    let mut troubled = Fake::new(YouTube, true, vec![]);
    troubled.fail_search = true;
    let troubled = Arc::new(troubled);
    let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
    let r = resolver(vec![spotify, troubled.clone()]);
    let wanted = track(Spotify, "s1", "Song", "Singer");
    let audio = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
    assert!(matches!(audio, Err(Error::Timeout)), "{audio:?}");
    assert_eq!(troubled.searches.load(Ordering::SeqCst), 1);
}

/// A length that differs is no proof of another recording, nor of the same.
#[tokio::test]
async fn recordings_that_may_be_the_same_are_offered_and_not_played() {
    let lasting = |mut track: TrackInfo, seconds| {
        track.duration = Some(Duration::from_secs(seconds));
        track
    };
    let near = [("a", 212), ("b", 209), ("c", 214), ("d", 211)]
        .map(|(id, seconds)| lasting(track(YouTube, id, "Song", "Artist"), seconds));
    let youtube = Arc::new(Fake::new(YouTube, true, near.to_vec()));
    let mut same = near[1].clone();
    same.provider = ProviderId::YouTubeMusic;
    let music = Arc::new(Fake::new(ProviderId::YouTubeMusic, true, vec![same]));
    let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
    let r = resolver(vec![spotify, youtube.clone(), music]);
    let wanted = lasting(track(Spotify, "s1", "Song", "Artist"), 200);

    let exact = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
    let Err(Error::OnlySimilar { candidates, .. }) = exact else {
        panic!("{exact:?}");
    };
    let ids: Vec<&str> = candidates.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["b", "d", "a"]);
    assert_eq!(youtube.audio_calls.load(Ordering::SeqCst), 0);

    let best = r.resolve_audio(&wanted, MatchMode::Best, &[]).await;
    assert!(best.unwrap().substituted);
}

/// "There is none" is final for a host; "one could not say" is worth asking
/// again.
#[tokio::test]
async fn a_match_is_missing_only_when_every_provider_answered() {
    let asked = async |youtube: Fake, music: Fake| {
        let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
        let mut config = resolver(vec![spotify.clone()]).config().clone();
        config.audio_order = vec![YouTube, ProviderId::YouTubeMusic];
        let providers: Vec<Arc<dyn Provider>> = vec![spotify, Arc::new(youtube), Arc::new(music)];
        let r = Resonare::with_providers(config, providers).unwrap();
        let wanted = track(Spotify, "s1", "Song", "Artist");
        let result = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
        result.map(|audio| audio.track.id)
    };
    let has = |id, results| Fake::new(id, true, results);
    let music = || has(ProviderId::YouTubeMusic, vec![]);
    let mut longer = track(YouTube, "near", "Song", "Artist");
    longer.duration = Some(Duration::from_secs(211));

    let none = asked(has(YouTube, vec![]), music()).await;
    assert!(matches!(none, Err(Error::NoVerifiedMatch)), "{none:?}");
    let near = asked(has(YouTube, vec![longer.clone()]), music()).await;
    assert!(
        matches!(near, Err(Error::OnlySimilar { complete: true, .. })),
        "{near:?}"
    );

    let mut silent = music();
    silent.fail_search = true;
    let unsaid = asked(has(YouTube, vec![]), silent).await;
    assert!(matches!(unsaid, Err(Error::Timeout)), "{unsaid:?}");
    let mut silent = music();
    silent.fail_search = true;
    let near = asked(has(YouTube, vec![longer]), silent).await;
    assert!(
        matches!(
            near,
            Err(Error::OnlySimilar {
                complete: false,
                ..
            })
        ),
        "{near:?}"
    );
    // The recording is there, and its audio is not for the moment.
    let mut broken = has(YouTube, vec![track(YouTube, "real", "Song", "Artist")]);
    broken.fail_audio = true;
    let unplayed = asked(broken, music()).await;
    assert!(matches!(unplayed, Err(Error::Timeout)), "{unplayed:?}");
}

/// Phones write the first letter of a message in upper case.
#[tokio::test]
async fn a_link_is_one_however_its_scheme_is_written() {
    let youtube = Arc::new(Fake::new(
        YouTube,
        true,
        vec![track(YouTube, "abc", "Song", "Artist")],
    ));
    let r = resolver(vec![youtube.clone()]);
    for link in ["Https://youtube.test/abc", "<HTTP://youtube.test/abc>"] {
        let found = r.resolve(link, &ResolveOptions::default()).await.unwrap();
        assert!(
            matches!(&found, Resolution::Track(t) if t.id == "abc"),
            "{found:?}"
        );
    }
    assert_eq!(youtube.searches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stream_is_cached_until_invalidated() {
    let youtube = Arc::new(Fake::new(YouTube, true, vec![]));
    let r = resolver(vec![youtube.clone()]);
    let t = track(YouTube, "a", "Song", "Artist");
    for _ in 0..3 {
        r.resolve_audio(&t, MatchMode::Exact, &[]).await.unwrap();
    }
    assert_eq!(youtube.audio_calls.load(Ordering::SeqCst), 1);
    r.invalidate_audio(&t);
    r.resolve_audio(&t, MatchMode::Exact, &[]).await.unwrap();
    assert_eq!(youtube.audio_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failing_provider_opens_the_breaker_and_others_still_answer() {
    let mut broken = Fake::new(Spotify, false, vec![]);
    broken.fail_search = true;
    let youtube = Fake::new(YouTube, true, vec![track(YouTube, "a", "Song", "Artist")]);
    let r = resolver(vec![Arc::new(broken), Arc::new(youtube)]);
    for i in 0..3 {
        let found = r
            .resolve(
                &format!("artist song{}", " ".repeat(i)),
                &ResolveOptions::default(),
            )
            .await;
        assert!(found.is_ok(), "{found:?}");
        // Distinct cache keys so every round reaches the providers.
        r.clear_caches();
    }
    let spotify = r.status().into_iter().find(|s| s.id == Spotify).unwrap();
    assert!(!spotify.health.is_available());
}

#[tokio::test]
async fn one_bad_server_does_not_close_direct_links_to_the_others() {
    let mut direct = Fake::new(ProviderId::Direct, true, vec![]);
    direct.fail_audio = true;
    let r = resolver(vec![Arc::new(direct)]);
    for i in 0..5 {
        let link = track(ProviderId::Direct, &i.to_string(), "Song", "Artist");
        let played = r.resolve_audio(&link, MatchMode::Strict, &[]).await;
        assert!(played.is_err());
    }
    let direct = r.status().into_iter().next().unwrap();
    assert!(direct.health.is_available());
}

#[tokio::test]
async fn manual_selection_returns_choices_and_links_are_routed() {
    let youtube = Fake::new(YouTube, true, vec![track(YouTube, "a", "Song", "Artist")]);
    let r = resolver(vec![Arc::new(youtube)]);
    let manual = ResolveOptions {
        auto_select: false,
        ..ResolveOptions::default()
    };
    assert!(matches!(
        r.resolve("artist song", &manual).await.unwrap(),
        Resolution::Choices(c) if c.len() == 1
    ));
    assert!(matches!(
        r.resolve("https://youtube.test/a", &manual).await.unwrap(),
        Resolution::Track(t) if t.id == "a"
    ));
    assert!(matches!(
        r.resolve("http://127.0.0.1/a", &manual).await,
        Err(Error::Blocked(_))
    ));
}

/// A provider may rank a little known song of the same name above the famous
/// one. The text cannot tell them apart, so the caller has to.
#[tokio::test]
async fn a_much_more_popular_namesake_further_down_makes_the_query_ambiguous() {
    let song = |id: &str, artist: &str, seconds, popularity| {
        let mut t = track(YouTube, id, "Shape of You", artist);
        t.duration = Some(std::time::Duration::from_secs(seconds));
        t.popularity = Some(popularity);
        t
    };
    let asked = |results: Vec<TrackInfo>, query: &'static str| async move {
        let r = resolver(vec![Arc::new(Fake::new(YouTube, true, results))]);
        r.resolve(query, &ResolveOptions::default()).await.unwrap()
    };
    let obscure = song("obscure", "Moonboy", 132, 414_015);
    let famous = song("famous", "Ed Sheeran", 233, 968_208);

    let found = asked(vec![obscure.clone(), famous.clone()], "shape of you").await;
    assert!(matches!(found, Resolution::Choices(_)), "{found:?}");

    // Another provider's copy of the famous one does not hide the figures,
    // although it replaces the first provider's in the list of choices.
    let mut elsewhere = famous.clone();
    elsewhere.provider = Spotify;
    elsewhere.popularity = None;
    let r = resolver(vec![
        Arc::new(Fake::new(
            YouTube,
            true,
            vec![obscure.clone(), famous.clone()],
        )),
        Arc::new(Fake::new(Spotify, false, vec![elsewhere])),
    ]);
    let found = r.resolve("shape of you", &ResolveOptions::default()).await;
    assert!(matches!(found, Ok(Resolution::Choices(_))), "{found:?}");

    // Naming the performer settles it.
    let found = asked(
        vec![obscure.clone(), famous.clone()],
        "shape of you ed sheeran",
    )
    .await;
    assert!(
        matches!(&found, Resolution::Track(t) if t.id == "famous"),
        "{found:?}"
    );
    // So does the provider agreeing with popularity.
    let found = asked(vec![famous, obscure], "shape of you").await;
    assert!(
        matches!(&found, Resolution::Track(t) if t.id == "famous"),
        "{found:?}"
    );
}

/// Anyone can upload a copy of a song to a platform without a catalog. Unless
/// the query names the uploader, the copy cannot be told from the original, so
/// the caller is asked.
#[tokio::test]
async fn an_upload_by_someone_the_query_does_not_name_is_not_picked_silently() {
    use ProviderId::{Deezer, SoundCloud};
    let upload = track(SoundCloud, "u", "Radwimps - Zen Zen Zense", "Animusic");
    let asked = |provider, upload: TrackInfo, query: &'static str| async move {
        let r = resolver(vec![Arc::new(Fake::new(provider, true, vec![upload]))]);
        r.resolve(query, &ResolveOptions::default()).await.unwrap()
    };
    let found = asked(SoundCloud, upload.clone(), "zen zen zense radwimps").await;
    assert!(matches!(found, Resolution::Choices(_)), "{found:?}");

    // Naming the uploader settles it.
    let found = asked(
        SoundCloud,
        upload.clone(),
        "zen zen zense radwimps animusic",
    )
    .await;
    assert!(matches!(found, Resolution::Track(_)), "{found:?}");

    // Plays of a fan's upload do not make it the original.
    let mut played = upload.clone();
    played.popularity = Some(5_000_000);
    let found = asked(SoundCloud, played, "zen zen zense radwimps").await;
    assert!(matches!(found, Resolution::Choices(_)), "{found:?}");

    // An ISRC on SoundCloud only shows that an aggregator delivered the file.
    let mut isrc = upload.clone();
    isrc.official = true;
    let found = asked(SoundCloud, isrc, "zen zen zense radwimps").await;
    assert!(matches!(found, Resolution::Choices(_)), "{found:?}");

    // A catalog publishes recordings under their artists' names.
    let mut catalog = upload;
    catalog.provider = Deezer;
    let found = asked(Deezer, catalog, "zen zen zense radwimps").await;
    assert!(matches!(found, Resolution::Track(_)), "{found:?}");
}

#[tokio::test]
async fn empty_searches_do_not_open_a_breaker_and_audio_faults_do_not_stop_search() {
    let empty = Fake::new(Spotify, false, Vec::new());
    let mut mute = Fake::new(YouTube, true, vec![track(YouTube, "a", "Song", "Artist")]);
    mute.fail_audio = true;
    let r = resolver(vec![Arc::new(empty), Arc::new(mute)]);
    for id in ["a", "b", "c", "d"] {
        let song = track(YouTube, id, "Song", "Artist");
        r.search("artist song", EntityKind::Track, &ResolveOptions::default())
            .await
            .unwrap();
        assert!(
            r.resolve_audio(&song, MatchMode::Strict, &[])
                .await
                .is_err()
        );
    }
    let state = |id| r.status().into_iter().find(|s| s.id == id).unwrap().health;
    assert_eq!(state(Spotify).failures, 0);
    assert!(state(Spotify).is_available());
    assert!(!r.is_available(YouTube, Operation::Audio));
    assert!(r.is_available(YouTube, Operation::Search));
}

use ProviderId::{SoundCloud, YouTubeMusic};

fn fallback(providers: Vec<Arc<Fake>>, order: Vec<ProviderId>) -> Resonare {
    let mut all: Vec<Arc<dyn Provider>> = vec![Arc::new(Fake::new(Spotify, false, vec![]))];
    all.extend(providers.into_iter().map(|p| p as Arc<dyn Provider>));
    let config = ResonareConfig {
        search_order: all.iter().map(|p| p.id()).collect(),
        audio_order: order,
        ..ResonareConfig::default()
    };
    Resonare::with_providers(config, all).unwrap()
}

fn untimed(provider: ProviderId, id: &str) -> TrackInfo {
    let mut t = track(provider, id, "Song", "Artist");
    t.duration = None;
    t
}

#[tokio::test(start_paused = true)]
async fn the_first_verified_playable_lane_wins_and_the_others_are_dropped() {
    let first = Arc::new(
        Fake::new(
            YouTubeMusic,
            true,
            vec![track(YouTubeMusic, "m", "Song", "Artist")],
        )
        .slow(100, 5_000),
    );
    let second = Arc::new(
        Fake::new(YouTube, true, vec![track(YouTube, "y", "Song", "Artist")]).slow(300, 200),
    );
    let r = fallback(
        vec![first.clone(), second.clone()],
        vec![YouTubeMusic, YouTube],
    );
    let wanted = track(Spotify, "s", "Song", "Artist");

    let start = tokio::time::Instant::now();
    let audio = r
        .resolve_audio(&wanted, MatchMode::Exact, &[])
        .await
        .unwrap();

    assert_eq!(audio.track.provider, YouTube);
    assert_eq!(start.elapsed(), Duration::from_millis(500));
    // The slower lane was cancelled, not left running, and not held against it.
    assert_eq!(first.audio_live.load(Ordering::SeqCst), 0);
    assert!(r.is_available(YouTubeMusic, Operation::Audio));
    assert!(r.is_available(YouTubeMusic, Operation::Search));
}

#[tokio::test(start_paused = true)]
async fn a_verified_match_beats_an_earlier_uncertain_one() {
    let unsure = Arc::new(Fake::new(
        YouTubeMusic,
        true,
        vec![untimed(YouTubeMusic, "m")],
    ));
    let sure = Arc::new(
        Fake::new(YouTube, true, vec![track(YouTube, "y", "Song", "Artist")]).slow(400, 400),
    );
    let r = fallback(vec![unsure, sure], vec![YouTubeMusic, YouTube]);
    let wanted = track(Spotify, "s", "Song", "Artist");

    let audio = r
        .resolve_audio(&wanted, MatchMode::Best, &[])
        .await
        .unwrap();
    assert_eq!(audio.track.id, "y");

    // With nothing verified, the uncertain one is still taken in best mode.
    let unsure = Arc::new(Fake::new(
        YouTubeMusic,
        true,
        vec![untimed(YouTubeMusic, "m")],
    ));
    let none = Arc::new(Fake::new(YouTube, true, vec![]).slow(400, 0));
    let r = fallback(vec![unsure, none], vec![YouTubeMusic, YouTube]);
    let audio = r
        .resolve_audio(&wanted, MatchMode::Best, &[])
        .await
        .unwrap();
    assert_eq!(audio.track.id, "m");
}

#[tokio::test(start_paused = true)]
async fn searches_run_together() {
    let lanes: Vec<Arc<Fake>> = [YouTubeMusic, YouTube, SoundCloud]
        .into_iter()
        .map(|id| Arc::new(Fake::new(id, true, vec![]).slow(1_000, 0)))
        .collect();
    let mut last = Fake::new(
        SoundCloud,
        true,
        vec![track(SoundCloud, "c", "Song", "Artist")],
    );
    last.search_delay = Duration::from_millis(1_000);
    let lanes = vec![lanes[0].clone(), lanes[1].clone(), Arc::new(last)];
    let r = fallback(lanes, vec![YouTubeMusic, YouTube, SoundCloud]);
    let wanted = track(Spotify, "s", "Song", "Artist");

    let start = tokio::time::Instant::now();
    let audio = r
        .resolve_audio(&wanted, MatchMode::Exact, &[])
        .await
        .unwrap();
    assert_eq!(audio.track.provider, SoundCloud);
    assert_eq!(start.elapsed(), Duration::from_millis(1_000));
}

#[tokio::test(start_paused = true)]
async fn a_hung_fallback_ends_at_its_deadline_and_cancels_everything() {
    let hung = Arc::new(
        Fake::new(YouTube, true, vec![track(YouTube, "y", "Song", "Artist")]).slow(0, 10_000_000),
    );
    let r = fallback(vec![hung.clone()], vec![YouTube]);
    let wanted = track(Spotify, "s", "Song", "Artist");

    let start = tokio::time::Instant::now();
    let result = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
    assert!(result.is_err());
    assert_eq!(start.elapsed(), FALLBACK_DEADLINE);
    assert_eq!(hung.audio_live.load(Ordering::SeqCst), 0);
    assert!(r.is_available(YouTube, Operation::Audio));
}

#[cfg(feature = "http-client")]
#[tokio::test]
async fn the_host_tuning_shapes_the_client_requests_use() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let seen = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let read = socket.read(&mut request).unwrap();
        let _ = socket.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
        String::from_utf8_lossy(&request[..read]).to_lowercase()
    });
    let config = ResonareConfig {
        allow_private_networks: true,
        client_tuning: Some(ClientTuning::new(|builder| {
            builder.user_agent("tuned-by-host")
        })),
        ..ResonareConfig::default()
    };
    let resolver = Resonare::with_providers(config, Vec::new()).unwrap();
    resolver
        .http()
        .client()
        .get(format!("http://{address}/"))
        .send()
        .await
        .unwrap();
    assert!(seen.join().unwrap().contains("user-agent: tuned-by-host"));
}

#[tokio::test]
async fn an_offline_provider_is_left_out_until_it_is_brought_back() {
    let song = |id| vec![track(id, "a", "Song", "Artist")];
    let youtube = Arc::new(Fake::new(YouTube, true, song(YouTube)));
    let spotify = Arc::new(Fake::new(Spotify, false, song(Spotify)));
    let r = resolver(vec![youtube.clone(), spotify]);
    let status = |r: &Resonare| r.status().into_iter().find(|s| s.id == YouTube).unwrap();
    r.take_offline(YouTube, "startup check failed");
    let since = status(&r).offline.unwrap().since;
    r.take_offline(YouTube, "still failing");

    let options = ResolveOptions::default();
    let hits = r.search("Song Artist", EntityKind::Track, &options).await;
    assert_eq!(hits.unwrap().len(), 1);
    assert_eq!(youtube.searches.load(Ordering::SeqCst), 0);
    let missing = track(Spotify, "b", "Song", "Artist");
    assert!(
        r.resolve_audio(&missing, MatchMode::Exact, &[])
            .await
            .is_err()
    );

    // Traffic that names it still works, and does not bring it back.
    let own = track(YouTube, "a", "Song", "Artist");
    assert!(r.resolve_audio(&own, MatchMode::Strict, &[]).await.is_ok());
    r.health_check(YouTube).await.unwrap();
    let offline = status(&r).offline.unwrap();
    assert_eq!(
        (offline.reason.as_str(), offline.since),
        ("still failing", since)
    );
    assert!(!status(&r).is_available());

    assert!(r.bring_back(YouTube));
    assert!(!r.bring_back(YouTube));
    assert!(status(&r).is_available());
    assert!(
        r.resolve_audio(&missing, MatchMode::Exact, &[])
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn a_health_check_ends_a_pause_after_failed_pictures() {
    let mut youtube = Fake::new(YouTube, true, vec![]);
    youtube.fail_audio = true;
    let r = resolver(vec![Arc::new(youtube)]);
    for id in ["a", "b", "c"] {
        let song = track(YouTube, id, "Song", "Artist");
        assert!(r.resolve_video(&song, None).await.is_err());
    }
    let available = || r.status().iter().all(ProviderStatus::is_available);
    assert!(!available());
    r.health_check(YouTube).await.unwrap();
    assert!(available());
}

#[tokio::test]
async fn an_offline_provider_is_asked_when_there_is_no_other() {
    let found = vec![track(YouTube, "a", "Song", "Artist")];
    let r = resolver(vec![Arc::new(Fake::new(YouTube, true, found))]);
    r.take_offline(YouTube, "startup check failed");
    let options = ResolveOptions::default();
    let hits = r.search("Song", EntityKind::Track, &options);
    assert_eq!(hits.await.unwrap().len(), 1);
}

/// Whoever picks by hand sees what the provider found, also when none of it is
/// what the words literally ask for.
#[tokio::test]
async fn a_manual_search_shows_versions_nobody_asked_for() {
    let found = vec![
        track(YouTube, "a", "Relaxing Piano (Cover)", "Someone"),
        track(YouTube, "b", "Piano (Live)", "Someone Else"),
    ];
    let r = resolver(vec![Arc::new(Fake::new(YouTube, true, found))]);
    let options = ResolveOptions::default();
    let hits = r.search("piano", EntityKind::Track, &options).await;
    let ids: Vec<_> = hits
        .unwrap()
        .into_iter()
        .filter_map(SearchHit::into_track)
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, ["a", "b"]);
    // Nothing of it is played without being picked.
    let picked = r.resolve("piano", &options).await;
    assert!(!matches!(picked, Ok(Resolution::Track(_))), "{picked:?}");
}

/// A track that cannot play itself is looked for once, not at every replay.
#[tokio::test]
async fn a_verified_stand_in_is_remembered() {
    let mut song = track(YouTube, "a", "Song", "Artist");
    song.isrc = Some("USRC17607839".into());
    let mut wanted = track(Spotify, "b", "Song", "Artist");
    wanted.isrc = song.isrc.clone();
    let youtube = Arc::new(Fake::new(YouTube, true, vec![song]));
    let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
    let r = resolver(vec![youtube.clone(), spotify]);
    for _ in 0..3 {
        let played = r.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
        let played = played.unwrap();
        assert!(played.substituted);
        assert_eq!(played.track.id, "a");
    }
    assert_eq!(youtube.searches.load(Ordering::SeqCst), 1);
    // One whose delivery failed is not offered again.
    let again = r.resolve_audio(&wanted, MatchMode::Exact, &[YouTube]).await;
    assert!(again.is_err());
}

/// A host may look a track up while it still connects, and once more to play it.
#[tokio::test(start_paused = true)]
async fn a_stand_in_is_looked_for_once_by_all_who_ask() {
    let song = track(YouTube, "a", "Song", "Artist");
    let wanted = track(Spotify, "b", "Song", "Artist");
    let youtube = Arc::new(Fake::new(YouTube, true, vec![song]).slow(500, 100));
    let spotify = Arc::new(Fake::new(Spotify, false, vec![]));
    let r = resolver(vec![youtube.clone(), spotify]);
    let searches = || youtube.searches.load(Ordering::SeqCst);

    let early = r.resolve_audio(&wanted, MatchMode::Exact, &[]);
    let start = tokio::time::Instant::now();
    let later = async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        r.resolve_audio(&wanted, MatchMode::Exact, &[]).await
    };
    let (early, later) = tokio::join!(early, later);
    assert_eq!(
        (early.unwrap().track.id, later.unwrap().track.id),
        ("a".into(), "a".into())
    );
    assert_eq!(searches(), 1);
    assert!(
        start.elapsed() < Duration::from_millis(700),
        "{:?}",
        start.elapsed()
    );

    // Which recordings are the same is known for longer than how to stream one.
    tokio::time::advance(Duration::from_secs(6 * 3600)).await;
    r.resolve_audio(&wanted, MatchMode::Exact, &[])
        .await
        .unwrap();
    assert_eq!(searches(), 1);

    // The one who began does not take the others down.
    r.clear_caches();
    let first = r.resolve_audio(&wanted, MatchMode::Exact, &[]);
    let hurried = tokio::time::timeout(Duration::from_millis(200), first);
    let (gone, stays) = tokio::join!(hurried, r.resolve_audio(&wanted, MatchMode::Exact, &[]));
    assert!(gone.is_err());
    assert_eq!(stays.unwrap().track.id, "a");
}

/// A broadcast that is off the air has no other recording of itself.
#[tokio::test]
async fn a_live_stream_is_not_replaced_by_a_song_of_its_name() {
    let mut radio = Fake::new(ProviderId::Radio, true, vec![]);
    radio.fail_audio = true;
    let youtube = Fake::new(YouTube, true, vec![track(YouTube, "a", "Song", "Artist")]);
    let r = resolver(vec![Arc::new(radio), Arc::new(youtube)]);
    let mut station = track(ProviderId::Radio, "s", "Song", "Artist");
    station.live = true;
    let played = r.resolve_audio(&station, MatchMode::Best, &[]).await;
    assert!(matches!(played, Err(Error::Timeout)));
}

/// Stations are found by genre and country, which their names need not have.
#[tokio::test]
async fn stations_keep_the_order_of_their_directory() {
    let station = |id: &str, title: &str| {
        let mut station = track(ProviderId::Radio, id, title, "");
        station.artists.clear();
        station.duration = None;
        station.live = true;
        station
    };
    let found = vec![
        station("1", "FIP"),
        station("2", "Remix Live FM"),
        station("3", "Jazz Radio"),
    ];
    let r = resolver(vec![Arc::new(Fake::new(ProviderId::Radio, true, found))]);
    for query in ["genre:jazz country:FR", "jazz"] {
        let options = ResolveOptions {
            auto_select: false,
            ..ResolveOptions::default()
        };
        let Ok(Resolution::Choices(choices)) = r.resolve(query, &options).await else {
            panic!("no choices for {query}");
        };
        let ids: Vec<_> = choices.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        let picked = r.resolve(query, &ResolveOptions::default()).await;
        assert!(matches!(picked, Ok(Resolution::Track(t)) if t.id == "1"));
    }
}

/// One recording that cannot play, asked for again and again, says nothing
/// about the others.
#[tokio::test]
async fn one_item_that_keeps_failing_does_not_close_its_provider() {
    let mut mute = Fake::new(YouTube, true, vec![]);
    mute.fail_audio = true;
    let r = resolver(vec![Arc::new(mute)]);
    let ask = async |id: &str| {
        let song = track(YouTube, id, "Song", "Artist");
        let answer = r.resolve_audio(&song, MatchMode::Strict, &[]).await;
        assert!(answer.is_err());
    };
    for _ in 0..5 {
        ask("broken").await;
    }
    assert!(r.is_available(YouTube, Operation::Audio));
    for id in ["b", "c"] {
        ask(id).await;
    }
    assert!(!r.is_available(YouTube, Operation::Audio));
}

/// The text of a query is kept with its answer and counts like it.
#[tokio::test]
async fn long_queries_do_not_outgrow_the_cache_of_failures() {
    let r = resolver(vec![Arc::new(Fake::new(YouTube, true, vec![]))]);
    for i in 0..200 {
        let query = format!("{i} {}", "x".repeat(1900));
        let answer = r.resolve(&query, &ResolveOptions::default()).await;
        assert!(answer.is_err());
    }
    let kept = r.cache_stats().negative;
    let budget = r.config().cache.negative.memory_budget_bytes;
    assert!(kept > 0 && kept * 1900 <= budget, "{kept} kept");
}

#[test]
fn the_address_of_a_direct_link_is_not_printed_whole() {
    let url = "https://cdn.discordapp.com/a/b.mp3?ex=1&hm=hidden";
    let printed = format!("{:?}", TrackInfo::new(ProviderId::Direct, url, url, "b"));
    assert!(!printed.contains("hidden"), "{printed}");
}

/// Views only show that an upload is the original next to those of others.
#[tokio::test]
async fn an_upload_without_known_rivals_is_not_dominant() {
    let upload = |id: &str, by: &str, views: Option<u64>| {
        let mut t = track(YouTube, id, "Zen Zen Zense", by);
        t.duration = Some(std::time::Duration::from_secs(
            200 + 40 * u64::from(id.as_bytes()[0] - b'a'),
        ));
        t.popularity = views;
        t
    };
    let picked = async |results: Vec<TrackInfo>| {
        let r = resolver(vec![Arc::new(Fake::new(YouTube, true, results))]);
        let found = r.resolve("zen zen zense", &ResolveOptions::default()).await;
        matches!(found.unwrap(), Resolution::Track(_))
    };
    let first = |views| upload("a", "Someone", Some(views));
    assert!(!picked(vec![first(12)]).await);
    assert!(!picked(vec![first(12), upload("b", "Other", None)]).await);
    assert!(!picked(vec![first(900), upload("b", "Other", Some(800))]).await);
    assert!(picked(vec![first(90_000_000), upload("b", "Other", Some(800))]).await);
}

/// Regression: a search took as long as its slowest provider, up to the whole
/// timeout, even when another had the song at once.
#[tokio::test(start_paused = true)]
async fn a_slow_provider_does_not_hold_back_a_good_answer() {
    let found = |id| vec![track(id, "real", "Song", "Artist")];
    let took = async |fast: Vec<TrackInfo>, slow_ms| {
        let slow = Fake::new(Spotify, false, found(Spotify)).slow(slow_ms, 0);
        let plays = fast[0].provider == YouTube;
        let fast = Fake::new(fast[0].provider, plays, fast);
        let r = resolver(vec![Arc::new(fast), Arc::new(slow)]);
        let start = tokio::time::Instant::now();
        let answer = r.resolve("Artist - Song", &ResolveOptions::default()).await;
        answer.unwrap();
        start.elapsed()
    };
    assert_eq!(took(found(YouTube), 3000).await, PLAYABLE_GRACE);
    // One that is only a little later still has its say.
    assert_eq!(took(found(YouTube), 200).await, Duration::from_millis(200));
    // What cannot be played has to be found elsewhere, so more time is given.
    let told = found(ProviderId::Deezer);
    assert_eq!(took(told, 3000).await, SEARCH_GRACE);
    // Without a good answer there is nothing better to do than wait.
    let other = vec![track(YouTube, "x", "Something else", "Nobody")];
    assert_eq!(took(other, 3000).await, Duration::from_secs(3));
}

/// Asked one round after the other, a song the first three do not know took
/// twice as long as any other.
#[tokio::test(start_paused = true)]
async fn the_next_providers_are_asked_once_an_answer_does_not_fit() {
    let other = |id| vec![track(id, "x", "Something else", "Nobody")];
    let song = |id| vec![track(id, "real", "Song", "Artist")];
    let took = async |first, second| {
        let lane = |id, results, ms| Arc::new(Fake::new(id, true, results).slow(ms, 0));
        let last = lane(SoundCloud, song(SoundCloud), 400);
        let r = resolver(vec![
            lane(YouTube, first, 50),
            lane(YouTubeMusic, second, 300),
            lane(ProviderId::Deezer, vec![], 200),
            last.clone(),
        ]);
        let start = tokio::time::Instant::now();
        let options = ResolveOptions::default();
        let found = r.resolve("Artist - Song", &options).await.unwrap();
        let Resolution::Track(found) = found else {
            panic!("{found:?}");
        };
        let asked = last.searches.load(Ordering::SeqCst);
        (found.provider, start.elapsed().as_millis(), asked)
    };
    let (none, all) = (other(YouTube), other(YouTubeMusic));
    assert_eq!(took(none, all).await, (SoundCloud, 450, 1));
    // The first three still decide when one of them has it after all.
    let late = took(other(YouTube), song(YouTubeMusic)).await;
    assert_eq!(late, (YouTubeMusic, 300, 1));
    // A first answer that fits leaves the others alone.
    let first = took(song(YouTube), other(YouTubeMusic)).await;
    assert_eq!(first, (YouTube, 300, 0));
}

/// A provider that is always late would otherwise be asked every time.
#[tokio::test(start_paused = true)]
async fn a_search_nobody_waits_for_still_counts_for_the_breaker() {
    let mut slow = Fake::new(Spotify, false, vec![]).slow(3000, 0);
    slow.fail_search = true;
    let found = vec![track(YouTube, "real", "Song", "Artist")];
    let r = resolver(vec![
        Arc::new(Fake::new(YouTube, true, found)),
        Arc::new(slow),
    ]);
    for n in 0..10 {
        let query = format!("Artist - Song {}", " ".repeat(n) + "official");
        let _ = r.resolve(&query, &ResolveOptions::default()).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    assert!(!r.is_available(Spotify, Operation::Search));
}

/// Regression: a song of a catalog that knows no related ones, like Spotify,
/// had nothing to follow it, although another provider was playing it.
#[tokio::test]
async fn what_follows_a_song_can_come_from_another_provider() {
    let radio = |results| {
        let mut radio = Fake::new(YouTube, true, results);
        radio.radio = vec![track(YouTube, "next", "Next", "Artist")];
        Arc::new(radio)
    };
    let seed = track(Spotify, "s", "Song", "Artist");
    let spotify = || Arc::new(Fake::new(Spotify, false, vec![seed.clone()]));
    let ids = |tracks: Vec<TrackInfo>| tracks.into_iter().map(|t| t.id).collect::<Vec<_>>();

    let youtube = radio(vec![
        track(YouTube, "other", "Another", "Somebody"),
        track(YouTube, "real", "Song", "Artist"),
    ]);
    let r = resolver(vec![spotify(), youtube.clone()]);
    assert_eq!(ids(r.related(&seed, 5).await.unwrap()), ["next"]);

    // What played in its place is known, and needs no other search.
    let played = r.resolve_audio(&seed, MatchMode::Exact, &[]).await;
    played.unwrap();
    let searches = youtube.searches.load(Ordering::SeqCst);
    assert_eq!(ids(r.related(&seed, 5).await.unwrap()), ["next"]);
    assert_eq!(youtube.searches.load(Ordering::SeqCst), searches);

    // One that is likely it leads to the same kind of songs; another song not.
    let mut likely = track(YouTube, "likely", "Song", "Artist");
    likely.duration = None;
    likely.artists.clear();
    let r = resolver(vec![spotify(), radio(vec![likely])]);
    assert_eq!(ids(r.related(&seed, 5).await.unwrap()), ["next"]);
    let wrong = radio(vec![track(YouTube, "other", "Another", "Somebody")]);
    let r = resolver(vec![spotify(), wrong]);
    assert!(r.related(&seed, 5).await.is_err());
}

/// A song of a catalog without audio is searched elsewhere as soon as its link
/// has been read, which leaves time to open the connection.
#[tokio::test]
async fn those_who_may_stand_in_hear_of_it_while_the_link_is_read() {
    let song = |id, name| vec![track(id, name, "Song", "Artist")];
    let spotify = Arc::new(Fake::new(Spotify, false, song(Spotify, "s")));
    let youtube = Arc::new(Fake::new(YouTube, true, song(YouTube, "y")));
    let r = resolver(vec![spotify.clone(), youtube.clone()]);
    let options = ResolveOptions::default();
    let expected = |fake: &Fake| fake.expected.load(Ordering::SeqCst);

    r.resolve("https://youtube.test/y", &options).await.unwrap();
    tokio::task::yield_now().await;
    assert_eq!(expected(&youtube), 0, "it plays its own songs");

    r.resolve("https://spotify.test/s", &options).await.unwrap();
    tokio::task::yield_now().await;
    assert_eq!((expected(&youtube), expected(&spotify)), (1, 0));
}

/// A resolver that knows a Spotify track, and one provider that has `found`
/// after a second and guesses `guesses` at once.
fn guessing(found: Vec<TrackInfo>, guesses: Option<Vec<TrackInfo>>) -> (Resonare, Arc<Fake>) {
    let mut fake = Fake::new(ProviderId::YouTubeMusic, true, found).slow(1000, 0);
    fake.guesses = guesses;
    let fake = Arc::new(fake);
    let resolver = fallback(vec![fake.clone()], vec![ProviderId::YouTubeMusic]);
    (resolver, fake)
}

#[tokio::test(start_paused = true)]
async fn a_verified_guess_plays_before_the_search_answers() {
    let wanted = track(ProviderId::Spotify, "w", "Song", "Singer");
    let right = track(ProviderId::YouTubeMusic, "right", "Song", "Singer");
    let slow = track(ProviderId::YouTubeMusic, "slow", "Song", "Singer");
    let (resolver, fake) = guessing(vec![slow], Some(vec![right]));
    let start = tokio::time::Instant::now();
    let played = resolver
        .resolve_audio(&wanted, MatchMode::Exact, &[])
        .await
        .unwrap();
    assert_eq!(played.track.id, "right");
    assert!(played.substituted);
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(fake.audio_live.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_guess_that_is_another_recording_or_fails_leaves_the_search() {
    let wanted = track(ProviderId::Spotify, "w", "Song", "Singer");
    let mut longer = track(ProviderId::YouTubeMusic, "longer", "Song", "Singer");
    longer.duration = Some(Duration::from_secs(260));
    let mut untimed = track(ProviderId::YouTubeMusic, "untimed", "Song", "Singer");
    untimed.duration = None;
    let remix = track(ProviderId::YouTubeMusic, "remix", "Song (Remix)", "Singer");
    let cover = track(ProviderId::YouTubeMusic, "cover", "Song", "Somebody Else");
    for guesses in [
        Some(vec![longer, untimed, remix, cover]),
        Some(Vec::new()),
        None,
    ] {
        let found = track(ProviderId::YouTubeMusic, "found", "Song", "Singer");
        let (resolver, _) = guessing(vec![found], guesses.clone());
        let played = resolver
            .resolve_audio(&wanted, MatchMode::Exact, &[])
            .await
            .unwrap();
        assert_eq!(played.track.id, "found", "{guesses:?}");

        let (resolver, _) = guessing(Vec::new(), guesses);
        let missing = resolver.resolve_audio(&wanted, MatchMode::Exact, &[]).await;
        assert!(
            matches!(missing, Err(Error::NoVerifiedMatch)),
            "{missing:?}"
        );
    }
}

#[tokio::test]
async fn a_provider_that_cannot_be_warmed_up_is_left_alone_for_a_while() {
    let works = Arc::new(Fake::new(YouTube, true, Vec::new()));
    let mut fails = Fake::new(Spotify, false, Vec::new());
    fails.fail_warm_up = true;
    let fails = Arc::new(fails);
    let resolver = resolver(vec![works.clone(), fails.clone()]);
    let warmed = |fake: &Fake| fake.warmed.load(Ordering::SeqCst);
    resolver.warm_up().await;
    resolver.warm_up().await;
    assert_eq!((warmed(&works), warmed(&fails)), (2, 1));
    // Its pause is over.
    resolver.cold_map().insert(Spotify, Instant::now());
    resolver.warm_up().await;
    assert_eq!((warmed(&works), warmed(&fails)), (3, 2));
    resolver.take_offline(YouTube, "startup check failed");
    resolver.warm_up().await;
    assert_eq!(warmed(&works), 3);
}

/// A video that lasts 20 s and names the song in it.
fn excerpt(title: &str, artist: &str) -> TrackInfo {
    let mut part = track(ProviderId::Facebook, "clip", title, artist);
    part.duration = Some(Duration::from_secs(20));
    part.excerpt = true;
    part
}

/// What `part` plays when YouTube finds `results`.
async fn played(part: &TrackInfo, mode: MatchMode, results: Vec<TrackInfo>) -> AudioResolution {
    let r = resolver(vec![
        Arc::new(Fake::new(ProviderId::Facebook, true, vec![part.clone()])),
        Arc::new(Fake::new(YouTube, true, results)),
    ]);
    r.resolve_audio(part, mode, &[]).await.unwrap()
}

fn released(id: &str, title: &str, artist: &str) -> TrackInfo {
    let mut song = track(YouTube, id, title, artist);
    song.official = true;
    song
}

#[tokio::test]
async fn a_part_of_a_song_plays_the_whole_song() {
    let part = excerpt("Quiet Harbour", "Mira Vale");
    let results = vec![
        released("live", "Quiet Harbour (Live)", "Mira Vale"),
        track(YouTube, "copy", "Quiet Harbour", "Mira Vale"),
        released("song", "Quiet Harbour", "Mira Vale"),
    ];
    for mode in [MatchMode::Exact, MatchMode::Best] {
        let found = played(&part, mode, results.clone()).await;
        assert_eq!(found.track.id, "song");
        assert!(found.substituted);
    }
    let found = played(&part, MatchMode::Strict, results).await;
    assert_eq!(
        (found.track.id.as_str(), found.substituted),
        ("clip", false)
    );
}

#[tokio::test]
async fn a_part_plays_itself_when_the_song_is_not_certain() {
    let part = excerpt("Quiet Harbour", "Mira Vale");
    let mut short = released("piece", "Quiet Harbour", "Mira Vale");
    short.duration = Some(Duration::from_secs(20));
    let results = vec![
        released("cover", "Quiet Harbour", "Somebody Else"),
        released("other", "Loud Harbour Nights", "Mira Vale"),
        released("remix", "Quiet Harbour (Remix)", "Mira Vale"),
        track(YouTube, "copy", "Quiet Harbour", "Mira Vale"),
        short,
    ];
    for mode in [MatchMode::Exact, MatchMode::Best] {
        let found = played(&part, mode, results.clone()).await;
        assert_eq!(
            (found.track.id.as_str(), found.substituted),
            ("clip", false)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_part_plays_itself_when_the_song_takes_too_long() {
    let part = excerpt("Quiet Harbour", "Mira Vale");
    let mut slow = Fake::new(
        YouTube,
        true,
        vec![released("song", "Quiet Harbour", "Mira Vale")],
    );
    slow.audio_delay = Duration::from_secs(30);
    let r = resolver(vec![
        Arc::new(Fake::new(ProviderId::Facebook, true, vec![part.clone()])),
        Arc::new(slow),
    ]);
    let start = tokio::time::Instant::now();
    let found = r.resolve_audio(&part, MatchMode::Exact, &[]).await.unwrap();
    assert_eq!(found.track.id, "clip");
    assert!(start.elapsed() < Duration::from_secs(10));
}

/// Takes every link and finds a web page, as the provider of direct links does.
struct Page;

#[async_trait]
impl Provider for Page {
    fn id(&self) -> ProviderId {
        ProviderId::Direct
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    fn parse_url(&self, url: &Url) -> Option<Link> {
        Some(Link::new(EntityKind::Track, url.as_str()))
    }
    async fn search(&self, _: &SearchRequest) -> Result<Vec<SearchHit>> {
        Ok(Vec::new())
    }
    async fn track(&self, _: &str) -> Result<TrackInfo> {
        Err(Error::NotPlayable {
            provider: ProviderId::Direct,
            found: "the link is a web page, not audio".into(),
        })
    }
    async fn resolve_audio(&self, _: &TrackInfo) -> Result<MediaSource> {
        Err(Error::Timeout)
    }
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(feature = "spotify")]
#[tokio::test]
async fn a_link_of_a_provider_that_is_off_says_so() {
    let link = "https://open.spotify.com/track/0DiWol3AO6WpXZgp0goxAV";
    let options = ResolveOptions::default();
    for others in [vec![Arc::new(Page) as Arc<dyn Provider>], Vec::new()] {
        let error = resolver(others).resolve(link, &options).await.unwrap_err();
        assert!(matches!(error, Error::Disabled(Spotify)), "{error}");
    }
}

#[cfg(feature = "direct")]
#[tokio::test]
async fn a_file_says_that_direct_links_are_off() {
    let r = resolver(Vec::new());
    let options = ResolveOptions::default();
    let error = r.resolve("https://example.com/song.mp3", &options).await;
    let off = matches!(error, Err(Error::Disabled(ProviderId::Direct)));
    assert!(off, "{error:?}");
}

#[tokio::test]
async fn a_web_page_nobody_knows_is_still_called_one() {
    let r = resolver(vec![Arc::new(Page)]);
    let options = ResolveOptions::default();
    let error = r.resolve("https://example.com/", &options).await;
    assert!(matches!(error, Err(Error::NotPlayable { .. })), "{error:?}");
}

#[cfg(all(feature = "live-tests", feature = "all-providers"))]
#[tokio::test]
async fn live_pictures() {
    let r = Resonare::new(ResonareConfig::default()).unwrap();
    for (provider, id, sound) in [
        (YouTube, "dQw4w9WgXcQ", false),
        (ProviderId::Bilibili, "BV1Yt411u7UD", false),
        (ProviderId::NicoNico, "sm9", true),
        (ProviderId::TikTok, "6718335390845095173", true),
        (ProviderId::Facebook, "10153231379946729", true),
    ] {
        let video = r
            .resolve_video(&track(provider, id, "", ""), Some(720))
            .await;
        let video = video.unwrap_or_else(|e| panic!("{provider}: {e}"));
        assert_eq!(video.sound, sound, "{video:?}");
    }
}
