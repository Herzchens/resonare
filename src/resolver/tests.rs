use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;

use super::*;

struct Fake {
    id: ProviderId,
    audio: bool,
    results: Vec<TrackInfo>,
    fail_search: bool,
    fail_audio: bool,
    audio_calls: AtomicUsize,
}

impl Fake {
    fn new(id: ProviderId, audio: bool, results: Vec<TrackInfo>) -> Self {
        Self {
            id,
            audio,
            results,
            fail_search: false,
            fail_audio: false,
            audio_calls: AtomicUsize::new(0),
        }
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
            ..Capabilities::default()
        }
    }
    fn parse_url(&self, url: &Url) -> Option<Link> {
        (url.host_str() == Some(&format!("{}.test", self.id.key())))
            .then(|| Link::new(EntityKind::Track, url.path().trim_start_matches('/')))
    }
    async fn search(&self, _: &SearchRequest) -> Result<Vec<SearchHit>> {
        if self.fail_search {
            return Err(Error::Timeout);
        }
        Ok(self.results.iter().cloned().map(SearchHit::track).collect())
    }
    async fn track(&self, id: &str) -> Result<TrackInfo> {
        self.results
            .iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| Error::NotFound(id.into()))
    }
    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        self.audio_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_audio {
            return Err(Error::Timeout);
        }
        Ok(MediaSource::progressive(
            self.id,
            format!("https://cdn.example.com/{}", track.id),
        ))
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

#[tokio::test]
async fn stream_is_cached_until_invalidated() {
    let youtube = Arc::new(Fake::new(YouTube, true, vec![]));
    let r = resolver(vec![youtube.clone()]);
    let t = track(YouTube, "a", "Song", "Artist");
    for _ in 0..3 {
        r.resolve_audio(&t, MatchMode::Exact, &[]).await.unwrap();
    }
    assert_eq!(youtube.audio_calls.load(Ordering::SeqCst), 1);
    r.invalidate_audio(&t).await;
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
    let song = track(YouTube, "a", "Song", "Artist");
    for _ in 0..4 {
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
