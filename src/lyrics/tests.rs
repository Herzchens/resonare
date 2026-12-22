//! Identity rejection and fallback ordering with fake providers.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use super::engine::{Candidate, Payload, SearchQuery, Source};
use super::parse::{self, Parsed};
use super::*;

const WORDS: &str = "[00:01.00]<00:01.00>one <00:01.50>two<00:02.00>";
const LINES: &str = "[00:01.00]one two";
const PLAIN: &str = "one two";

#[derive(Clone)]
struct Fake {
    id: LyricsProvider,
    max: LyricsFormat,
    delay: Duration,
    answer: Answer,
    searches: Arc<AtomicUsize>,
    /// What the reference itself has here.
    own: Option<&'static str>,
}

#[derive(Clone)]
enum Answer {
    /// Candidate records and the lyrics body each one has.
    Records(Vec<(TrackInfo, &'static str)>),
    Fail(FailureKind),
}

impl Fake {
    fn new(id: LyricsProvider, body: &'static str) -> Self {
        Self {
            id,
            max: LyricsFormat::Word,
            delay: Duration::ZERO,
            answer: Answer::Records(vec![(record(id, "Song", "Singer", 200), body)]),
            searches: Arc::default(),
            own: None,
        }
    }

    fn records(id: LyricsProvider, records: Vec<(TrackInfo, &'static str)>) -> Self {
        Self {
            answer: Answer::Records(records),
            ..Self::new(id, "")
        }
    }

    fn failing(id: LyricsProvider, kind: FailureKind) -> Self {
        Self {
            answer: Answer::Fail(kind),
            ..Self::new(id, "")
        }
    }

    fn after(mut self, millis: u64) -> Self {
        self.delay = Duration::from_millis(millis);
        self
    }

    fn own(mut self, body: &'static str) -> Self {
        self.own = Some(body);
        self
    }

    fn max(mut self, max: LyricsFormat) -> Self {
        self.max = max;
        self
    }
}

#[async_trait]
impl Source for Fake {
    fn id(&self) -> LyricsProvider {
        self.id
    }

    fn max_format(&self) -> LyricsFormat {
        self.max
    }

    fn native(&self, reference: &TrackInfo) -> Option<Candidate> {
        self.own.map(|body| candidate(reference, body))
    }

    async fn search(&self, _: &SearchQuery) -> std::result::Result<Vec<Candidate>, FailureKind> {
        self.searches.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        match &self.answer {
            Answer::Fail(kind) => Err(kind.clone()),
            Answer::Records(records) => Ok(records
                .iter()
                .map(|(track, body)| candidate(track, body))
                .collect()),
        }
    }

    async fn lyrics(
        &self,
        candidate: &Candidate,
    ) -> std::result::Result<Option<Parsed>, FailureKind> {
        let Payload::Inline {
            synced: Some(body),
            instrumental,
            ..
        } = &candidate.payload
        else {
            return Ok(None);
        };
        let mut parsed = parse::lrc(body).unwrap();
        if *instrumental {
            parsed.instrumental = true;
        } else if parsed.lines.is_empty() {
            parsed.plain = parse::plain(body).unwrap();
        }
        Ok(Some(parsed))
    }
}

fn candidate(track: &TrackInfo, body: &str) -> Candidate {
    Candidate {
        track: track.clone(),
        payload: Payload::Inline {
            lyricsfile: None,
            synced: Some(body.to_owned()),
            plain: None,
            instrumental: body == "instrumental",
        },
    }
}

fn record(provider: LyricsProvider, title: &str, artist: &str, seconds: u64) -> TrackInfo {
    let mut track = TrackInfo::new(
        ProviderId::Direct,
        format!("lyrics:{}:{title}:{seconds}", provider.key()),
        "",
        title,
    );
    track.artists = vec![artist.into()];
    track.duration = Some(Duration::from_secs(seconds));
    track
}

fn wanted() -> TrackInfo {
    let mut track = TrackInfo::new(ProviderId::YouTubeMusic, "abc", "", "Song");
    track.artists = vec!["Singer".into()];
    track.duration = Some(Duration::from_secs(200));
    track
}

fn service(fakes: Vec<Fake>, config: LyricsConfig) -> LyricsService {
    let sources = fakes
        .into_iter()
        .map(|f| Arc::new(f) as Arc<dyn Source>)
        .collect();
    LyricsService::with_sources(sources, &config)
}

async fn run(fakes: Vec<Fake>, format: RequestedFormat) -> Result<Lyrics> {
    service(fakes, LyricsConfig::default())
        .fetch(
            &wanted(),
            &LyricsRequest {
                provider: None,
                format,
            },
        )
        .await
}

use LyricsProvider::{KuGou, LrcLib, NetEase, QqMusic};

#[tokio::test(start_paused = true)]
async fn richer_format_beats_priority_and_speed() {
    let lyrics = run(
        vec![
            Fake::new(LrcLib, PLAIN),
            Fake::new(NetEase, LINES),
            Fake::new(QqMusic, WORDS).after(500),
        ],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert_eq!(
        (lyrics.provider, lyrics.format),
        (QqMusic, LyricsFormat::Word)
    );
    assert_eq!(lyrics.lines[0].words.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn priority_breaks_ties_even_when_slower() {
    let lyrics = run(
        vec![
            Fake::new(LrcLib, LINES).after(300),
            Fake::new(NetEase, LINES),
        ],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert_eq!(lyrics.provider, LrcLib);
}

#[tokio::test(start_paused = true)]
async fn stops_when_nothing_pending_can_do_better() {
    let slow = Fake::new(KuGou, LINES).max(LyricsFormat::Line).after(5000);
    let started = tokio::time::Instant::now();
    let lyrics = run(
        vec![Fake::new(LrcLib, LINES).max(LyricsFormat::Line), slow],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert_eq!(lyrics.provider, LrcLib);
    assert!(started.elapsed() < Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn concurrency_is_bounded() {
    let fakes = vec![
        Fake::new(LrcLib, PLAIN).after(1000),
        Fake::new(NetEase, PLAIN).after(1000),
    ];
    let config = LyricsConfig {
        max_concurrency: 1,
        ..LyricsConfig::default()
    };
    let started = tokio::time::Instant::now();
    service(fakes, config)
        .fetch(&wanted(), &LyricsRequest::default())
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(2000));
}

#[tokio::test(start_paused = true)]
async fn failing_and_hanging_providers_fall_back() {
    let lyrics = run(
        vec![
            Fake::failing(LrcLib, FailureKind::Denied),
            Fake::new(NetEase, WORDS).after(60_000),
            Fake::new(QqMusic, LINES),
        ],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert_eq!(lyrics.provider, QqMusic);
}

#[tokio::test]
async fn requested_format_is_honored() {
    let fakes = || vec![Fake::new(LrcLib, PLAIN), Fake::new(NetEase, WORDS)];
    let plain = run(fakes(), RequestedFormat::Plain).await.unwrap();
    assert_eq!(
        (plain.provider, plain.format),
        (LrcLib, LyricsFormat::Plain)
    );
    let derived = run(vec![Fake::new(NetEase, WORDS)], RequestedFormat::Plain)
        .await
        .unwrap();
    assert_eq!(derived.format, LyricsFormat::Plain);
    assert_eq!(derived.lines[0].start, None);
    assert!(derived.lines[0].words.is_empty());
    let synced = run(fakes(), RequestedFormat::Synced).await.unwrap();
    assert_eq!(synced.provider, NetEase);
    let error = run(vec![Fake::new(LrcLib, PLAIN)], RequestedFormat::Synced).await;
    assert!(matches!(error, Err(LyricsError::FormatUnavailable { .. })));
}

#[tokio::test]
async fn explicit_provider_is_the_only_one_asked() {
    let other = Fake::new(LrcLib, WORDS);
    let searched = Arc::clone(&other.searches);
    let service = service(
        vec![other, Fake::new(NetEase, PLAIN)],
        LyricsConfig::default(),
    );
    let request = |provider| LyricsRequest {
        provider: Some(provider),
        format: RequestedFormat::Auto,
    };
    let lyrics = service.fetch(&wanted(), &request(NetEase)).await.unwrap();
    assert_eq!(lyrics.provider, NetEase);
    assert_eq!(searched.load(Ordering::SeqCst), 0);
    assert_eq!(
        service.fetch(&wanted(), &request(KuGou)).await,
        Err(LyricsError::Disabled(KuGou))
    );
}

#[tokio::test]
async fn other_recordings_versions_and_performers_are_rejected() {
    let wrong = [
        record(LrcLib, "Song (Live)", "Singer", 200),
        record(LrcLib, "Song (Remix)", "Singer", 200),
        record(LrcLib, "Song (Instrumental)", "Singer", 200),
        record(LrcLib, "Song (Japanese Version)", "Singer", 200),
        record(LrcLib, "Song", "Somebody Else", 200),
        record(LrcLib, "Another Title", "Singer", 200),
        record(LrcLib, "Song", "Singer", 260),
    ];
    for candidate in wrong {
        let title = candidate.title.clone();
        let result = run(
            vec![Fake::records(LrcLib, vec![(candidate, WORDS)])],
            RequestedFormat::Auto,
        )
        .await;
        assert!(
            matches!(result, Err(LyricsError::NoVerifiedMatch { .. })),
            "{title}: {result:?}"
        );
    }
}

#[tokio::test]
async fn a_wrong_recording_never_wins_on_format() {
    let lyrics = run(
        vec![
            Fake::records(
                LrcLib,
                vec![(record(LrcLib, "Song (Live)", "Singer", 200), WORDS)],
            ),
            Fake::new(NetEase, PLAIN),
        ],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert_eq!(
        (lyrics.provider, lyrics.format),
        (NetEase, LyricsFormat::Plain)
    );
}

#[tokio::test]
async fn a_performer_only_mentioned_in_the_title_is_a_cover() {
    // Seen live: "晴天 (原唱 周杰伦)" uploaded by another singer.
    let mut reference = wanted();
    reference.title = "晴天".into();
    reference.artists = vec!["周杰伦".into()];
    let result = service(
        vec![Fake::records(
            NetEase,
            vec![(
                record(NetEase, "晴天 (原唱 周杰伦)", "RyaVocal", 200),
                LINES,
            )],
        )],
        LyricsConfig::default(),
    )
    .fetch(&reference, &LyricsRequest::default())
    .await;
    assert!(
        matches!(result, Err(LyricsError::NoVerifiedMatch { .. })),
        "{result:?}"
    );
}

#[tokio::test]
async fn listed_performers_match_across_catalog_spellings() {
    for (wanted_artist, listed) in [
        ("买辣椒也用券", "冯沁苑(买辣椒也用券)"),
        ("Vũ.", "Vũ.、Dear Jane"),
        ("周杰伦", "周杰伦 Jay Chou"),
        ("Singer - Topic", "SINGER&Other"),
    ] {
        let mut reference = wanted();
        reference.artists = vec![wanted_artist.into()];
        let result = service(
            vec![Fake::records(
                LrcLib,
                vec![(record(LrcLib, "Song", listed, 200), LINES)],
            )],
            LyricsConfig::default(),
        )
        .fetch(&reference, &LyricsRequest::default())
        .await;
        assert!(result.is_ok(), "{wanted_artist} / {listed}: {result:?}");
    }
}

#[tokio::test]
async fn interleaved_translations_are_refused() {
    // Shape seen live on Kuwo: each timestamp carries the previous line's
    // translation and the next original line.
    let bilingual = "[00:01.54]夢ならば\n[00:02.88]如果只是一场梦\n[00:02.88]どれほど\n\
                     [00:06.88]那该有多好\n[00:06.88]未だに\n[00:12.41]你依旧出现\n\
                     [00:12.41]忘れた物を\n[00:17.91]就像取回\n[00:17.91]古びた\n\
                     [00:26.27]把陈旧\n[00:26.27]戻らない\n[00:31.73]有些幸福";
    let result = run(vec![Fake::new(NetEase, bilingual)], RequestedFormat::Auto).await;
    assert!(
        matches!(result, Err(LyricsError::NotFound { .. })),
        "{result:?}"
    );
    // An occasional simultaneous line (a duet) is not a translation.
    let duet = "[00:01.00]a\n[00:02.00]b\n[00:02.00]c\n[00:03.00]d\n[00:04.00]e";
    let result = run(vec![Fake::new(NetEase, duet)], RequestedFormat::Auto).await;
    assert_eq!(result.unwrap().lines.len(), 5);
}

#[tokio::test]
async fn vocal_language_must_agree() {
    let mut reference = wanted();
    reference.language = Some("ja".into());
    let mut candidate = record(LrcLib, "Song", "Singer", 200);
    candidate.language = Some("zh".into());
    let result = service(
        vec![Fake::records(LrcLib, vec![(candidate, LINES)])],
        LyricsConfig::default(),
    )
    .fetch(&reference, &LyricsRequest::default())
    .await;
    assert!(matches!(result, Err(LyricsError::NoVerifiedMatch { .. })));
}

#[tokio::test]
async fn drifting_timestamps_degrade_to_plain() {
    // Verified as the same recording, but 5 s apart.
    let fakes = || {
        vec![Fake::records(
            LrcLib,
            vec![(record(LrcLib, "Song", "Singer", 205), WORDS)],
        )]
    };
    let auto = run(fakes(), RequestedFormat::Auto).await.unwrap();
    assert_eq!(auto.format, LyricsFormat::Plain);
    assert!(matches!(
        run(fakes(), RequestedFormat::Synced).await,
        Err(LyricsError::FormatUnavailable { .. })
    ));
}

#[tokio::test]
async fn instrumental_is_reported_but_lyrics_win_over_it() {
    let only = run(
        vec![Fake::new(LrcLib, "instrumental")],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert!(only.instrumental && only.lines.is_empty());
    let both = run(
        vec![Fake::new(LrcLib, "instrumental"), Fake::new(NetEase, PLAIN)],
        RequestedFormat::Auto,
    )
    .await
    .unwrap();
    assert!(!both.instrumental);
}

#[tokio::test]
async fn failures_are_typed() {
    let limited = FailureKind::RateLimited { retry_after: None };
    let all = run(
        vec![Fake::failing(LrcLib, limited.clone())],
        RequestedFormat::Auto,
    )
    .await;
    assert_eq!(
        all,
        Err(LyricsError::Provider(ProviderFailure {
            provider: LrcLib,
            kind: limited,
        }))
    );
    let partial = run(
        vec![
            Fake::failing(LrcLib, FailureKind::Timeout),
            Fake::records(NetEase, Vec::new()),
        ],
        RequestedFormat::Auto,
    )
    .await;
    assert!(matches!(partial, Err(LyricsError::NotFound { failures }) if failures.len() == 1));
}

#[tokio::test]
async fn answers_are_cached_and_transient_failures_are_not() {
    for (fake, expected) in [
        (Fake::new(LrcLib, LINES), 1),
        (Fake::records(LrcLib, Vec::new()), 1),
        (Fake::failing(LrcLib, FailureKind::Timeout), 2),
    ] {
        let searches = Arc::clone(&fake.searches);
        let service = service(vec![fake], LyricsConfig::default());
        let first = service.fetch(&wanted(), &LyricsRequest::default()).await;
        let second = service.fetch(&wanted(), &LyricsRequest::default()).await;
        assert_eq!(first, second);
        assert_eq!(searches.load(Ordering::SeqCst), expected);
    }
}

#[test]
fn queries_drop_decoration_but_keep_versions() {
    let mut track = wanted();
    track.title = "Singer - Song (Official Music Video)".into();
    track.artists = vec!["Singer - Topic".into()];
    let query = SearchQuery::new(&track);
    assert_eq!(
        (query.title.as_str(), query.artist.as_str()),
        ("song", "Singer")
    );
    track.title = "Song (Live)".into();
    assert_eq!(SearchQuery::new(&track).title, "Song (Live)");
}

#[test]
fn fetch_future_is_send_and_config_has_defaults() {
    fn send<T: Send>(_: &T) {}
    let service = service(Vec::new(), LyricsConfig::default());
    let track = wanted();
    let request = LyricsRequest::default();
    send(&service.fetch(&track, &request));
    send(&service.health(LrcLib));

    let config: LyricsConfig =
        serde_json::from_str(r#"{"providers":["netease","lrclib"]}"#).unwrap();
    assert_eq!(config.providers, [NetEase, LrcLib]);
    assert_eq!(config.max_concurrency, 3);
    assert!(serde_json::from_str::<LyricsConfig>(r#"{"nope":1}"#).is_err());
    assert_eq!("QQ".parse(), Ok(QqMusic));
}

#[cfg(feature = "live-tests")]
mod live {
    use super::*;
    use crate::net::Http;

    fn service(providers: Vec<LyricsProvider>) -> LyricsService {
        let http = Http::new(Duration::from_secs(10), 8, 8 * 1024 * 1024, false).unwrap();
        LyricsService::new(
            http,
            LyricsConfig {
                providers,
                provider_timeout_ms: 20_000,
                total_timeout_ms: 45_000,
                ..LyricsConfig::default()
            },
        )
    }

    fn track(title: &str, artist: &str, seconds: u64) -> TrackInfo {
        let mut track = TrackInfo::new(ProviderId::YouTubeMusic, "live-test", "", title);
        track.artists = vec![artist.into()];
        track.duration = Some(Duration::from_secs(seconds));
        track
    }

    fn songs() -> [(&'static str, TrackInfo); 4] {
        [
            ("vi", track("Những Lời Hứa Bỏ Quên", "Vũ.", 236)),
            ("zh", track("起风了", "买辣椒也用券", 325)),
            ("zh2", track("晴天", "周杰伦", 269)),
            ("ja", track("Lemon", "米津玄師", 256)),
        ]
    }

    fn describe(result: &Result<Lyrics>) -> String {
        match result {
            Ok(l) => format!(
                "{:?} lines={} instrumental={} lang={:?} matched={:?}/{:?}/{:?}",
                l.format,
                l.lines.len(),
                l.instrumental,
                l.language,
                l.matched.title,
                l.matched.artists,
                l.matched.duration,
            ),
            Err(e) => format!("ERR {e:?}"),
        }
    }

    #[tokio::test]
    async fn automatic_fallback_finds_each_song() {
        let service = service(LyricsConfig::default().providers);
        let mut missing = Vec::new();
        for (tag, song) in songs() {
            let result = service.fetch(&song, &LyricsRequest::default()).await;
            let source = result.as_ref().ok().map(|l| l.provider);
            println!("auto {tag}: {source:?} {}", describe(&result));
            match result {
                Ok(lyrics) => assert!(!lyrics.lines.is_empty() && !lyrics.instrumental),
                Err(error) => missing.push((tag, error)),
            }
        }
        assert!(missing.is_empty(), "{missing:?}");
    }

    /// Prints the whole provider/song matrix; coverage differs per catalog.
    #[tokio::test]
    async fn every_provider_reports_health_and_coverage() {
        let service = service(LyricsProvider::ALL.to_vec());
        let enabled = LyricsConfig::default().providers;
        let mut unhealthy = Vec::new();
        for &provider in LyricsProvider::ALL {
            let health = service.health(provider).await;
            println!("health {}: {health:?}", provider.key());
            // Opt-in providers are reported but do not gate the run.
            if health.is_err() && enabled.contains(&provider) {
                unhealthy.push((provider, health));
            }
            for (tag, song) in songs() {
                let request = LyricsRequest {
                    provider: Some(provider),
                    format: RequestedFormat::Auto,
                };
                let result = service.fetch(&song, &request).await;
                println!("  {} {tag}: {}", provider.key(), describe(&result));
            }
        }
        assert!(unhealthy.is_empty(), "{unhealthy:?}");
    }
}

/// The entry of the reference itself is certain to be the recording, but the
/// catalog may have the same one again with better timing.
#[tokio::test]
async fn an_entry_of_its_own_does_not_hide_a_richer_one() {
    for poor in [PLAIN, LINES, "instrumental"] {
        let found = run(
            vec![Fake::new(NetEase, WORDS).own(poor)],
            RequestedFormat::Auto,
        )
        .await;
        assert_eq!(found.unwrap().format, LyricsFormat::Word, "{poor}");
    }

    // Nothing better to find: no search.
    for (own, format) in [
        (WORDS, RequestedFormat::Auto),
        (PLAIN, RequestedFormat::Plain),
    ] {
        let fake = Fake::new(NetEase, WORDS).own(own);
        let searches = fake.searches.clone();
        run(vec![fake], format).await.unwrap();
        assert_eq!(searches.load(Ordering::SeqCst), 0);
    }

    // A search that is no better, fails or hangs does not lose it.
    for fake in [
        Fake::new(NetEase, PLAIN),
        Fake::failing(NetEase, FailureKind::Timeout),
        Fake::new(NetEase, WORDS).after(3_600_000),
    ] {
        tokio::time::pause();
        let found = run(vec![fake.own(LINES)], RequestedFormat::Auto)
            .await
            .unwrap();
        assert_eq!(found.format, LyricsFormat::Line);
        assert_eq!(found.matched.id, wanted().id);
        tokio::time::resume();
    }
}
