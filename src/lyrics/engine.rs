//! Provider fallback: bounded concurrency, identity verification and format
//! preference. Providers only search and download; every decision about which
//! recording is acceptable is taken here.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream;
use tokio::time::Instant;

use super::parse::Parsed;
use super::{
    FailureKind, Line, Lyrics, LyricsError, LyricsFormat, LyricsProvider, MatchedRecording,
    ProviderFailure, RequestedFormat,
};
use crate::matching::{self, Identity, Verdict, language, text};
use crate::types::TrackInfo;

/// Largest duration difference at which another catalog's timestamps are still
/// trusted against the source timeline. Beyond it only plain text is returned.
const SYNC_TOLERANCE: Duration = Duration::from_millis(3500);

pub(crate) struct SearchQuery {
    pub reference: TrackInfo,
    pub title: String,
    pub artist: String,
}

/// Drops the channel decorations video sites add to artist names.
fn artist_name(raw: &str) -> &str {
    let mut name = raw.trim();
    for suffix in [" - Topic", " Official", "VEVO"] {
        name = name.strip_suffix(suffix).unwrap_or(name).trim();
    }
    name
}

impl SearchQuery {
    pub(crate) fn new(reference: &TrackInfo) -> Self {
        let artist = reference
            .artists
            .first()
            .map_or("", |raw| artist_name(raw))
            .to_owned();
        let decorated = reference
            .title
            .contains(['(', '[', '|', '【', '（', '「', '『', '《', '｜'])
            || reference.title.contains(" - ");
        let parsed = matching::parsed(reference);
        // Version words stay in the query so providers can surface that version.
        let title = if decorated && parsed.versions.is_empty() && !parsed.core.is_empty() {
            let mut core = format!(" {} ", parsed.core);
            for name in &reference.artists {
                let name = text::normalize(artist_name(name));
                if !name.is_empty() {
                    core = core.replace(&format!(" {name} "), " ");
                }
            }
            let core = core.split_whitespace().collect::<Vec<_>>().join(" ");
            if core.is_empty() { parsed.core } else { core }
        } else {
            reference.title.trim().to_owned()
        };
        Self {
            reference: reference.clone(),
            title,
            artist,
        }
    }

    /// "title artist", the form most search boxes expect.
    pub(crate) fn keywords(&self) -> String {
        format!("{} {}", self.title, self.artist).trim().to_owned()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub track: TrackInfo,
    /// Provider-private data needed to obtain the lyrics.
    pub payload: Payload,
}

#[derive(Debug, Clone)]
pub(crate) enum Payload {
    /// The provider track id is enough.
    Id,
    AccessKey {
        id: String,
        key: String,
    },
    /// The search response already carried the lyrics.
    Inline {
        lyricsfile: Option<String>,
        synced: Option<String>,
        plain: Option<String>,
        instrumental: bool,
    },
}

#[async_trait]
pub(crate) trait Source: Send + Sync {
    fn id(&self) -> LyricsProvider;

    /// Best format this provider can ever return.
    fn max_format(&self) -> LyricsFormat;

    /// How many verified candidates may be downloaded.
    fn fetch_limit(&self) -> usize {
        3
    }

    /// A candidate addressing the reference itself, when it is from this
    /// provider's own catalog.
    fn native(&self, _reference: &TrackInfo) -> Option<Candidate> {
        None
    }

    async fn search(&self, query: &SearchQuery) -> Result<Vec<Candidate>, FailureKind>;

    /// `Ok(None)` when the recording has no lyrics on this provider.
    async fn lyrics(&self, candidate: &Candidate) -> Result<Option<Parsed>, FailureKind>;
}

/// Result of asking one provider.
#[derive(Debug)]
pub(crate) enum Outcome {
    Found(Box<Lyrics>),
    /// The recording was verified but lacks the requested format.
    WrongFormat,
    /// Candidates existed but none was verifiably the same recording.
    Unverified,
    NotFound,
    Failed(FailureKind),
}

fn rank(lyrics: &Lyrics) -> u8 {
    if lyrics.instrumental {
        0
    } else {
        format_rank(lyrics.format)
    }
}

fn format_rank(format: LyricsFormat) -> u8 {
    match format {
        LyricsFormat::Plain => 1,
        LyricsFormat::Line => 2,
        LyricsFormat::Word => 3,
    }
}

fn synced_format(lines: &[Line]) -> LyricsFormat {
    let worded = lines.iter().filter(|l| !l.words.is_empty()).count();
    // One unit spanning a whole line is line timing under another name.
    let splits = lines.iter().any(|l| l.words.len() > 1);
    if splits && worded * 2 >= lines.len() {
        LyricsFormat::Word
    } else {
        LyricsFormat::Line
    }
}

/// Applies the requested format to parsed content.
fn render(
    parsed: Parsed,
    request: RequestedFormat,
    timing_trusted: bool,
) -> Option<(LyricsFormat, Vec<Line>)> {
    if parsed.instrumental {
        return Some((LyricsFormat::Plain, Vec::new()));
    }
    let usable_sync = !parsed.lines.is_empty() && timing_trusted;
    if usable_sync && request != RequestedFormat::Plain {
        let format = synced_format(&parsed.lines);
        let mut lines = parsed.lines;
        if format == LyricsFormat::Line {
            lines.iter_mut().for_each(|l| l.words.clear());
        }
        return Some((format, lines));
    }
    if request == RequestedFormat::Synced {
        return None;
    }
    let texts = if parsed.plain.is_empty() {
        parsed.lines.into_iter().map(|l| l.text).collect()
    } else {
        parsed.plain
    };
    if texts.iter().all(|t: &String| t.trim().is_empty()) {
        return None;
    }
    let lines = texts
        .into_iter()
        .map(|text| Line {
            start: None,
            end: None,
            text,
            words: Vec::new(),
        })
        .collect();
    Some((LyricsFormat::Plain, lines))
}

/// The same catalog item or the same registered recording.
fn identical(reference: &TrackInfo, candidate: &TrackInfo) -> bool {
    (reference.provider == candidate.provider && reference.id == candidate.id)
        || matches!((&reference.isrc, &candidate.isrc), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
}

fn timing_trusted(reference: &TrackInfo, candidate: &TrackInfo) -> bool {
    identical(reference, candidate)
        || matches!(
            (reference.duration, candidate.duration),
            (Some(a), Some(b)) if a.abs_diff(b) <= SYNC_TOLERANCE
        )
}

/// Comparable keys for credited performers, splitting joined, bracketed and
/// bilingual credits.
fn performer_keys(artists: &[String]) -> Vec<String> {
    let mut keys = Vec::new();
    for part in artists.iter().flat_map(|raw| {
        artist_name(raw).split([',', '&', '、', ';', '/', '|', '(', ')', '（', '）'])
    }) {
        let normalized = text::normalize(part)
            .replace(" featuring ", " feat ")
            .replace(" ft ", " feat ");
        for mut name in normalized.split(" feat ") {
            for suffix in [" topic", " official channel", " official", " vevo", "vevo"] {
                name = name.strip_suffix(suffix).unwrap_or(name).trim();
            }
            let key = text::compact(&text::fold(name));
            let (cjk, other): (String, String) = key.chars().partition(|c| text::is_cjk(*c));
            for key in [key.clone(), cjk, other] {
                if !key.is_empty() && !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
    }
    keys
}

/// [`matching::verify`] also accepts a performer who is only mentioned in the
/// title, which suits video uploads. Lyric catalogs have artist fields, and
/// "晴天 (原唱 周杰伦)" credited to someone else is a cover.
fn performer_listed(reference: &TrackInfo, candidate: &TrackInfo) -> bool {
    let wanted = performer_keys(&reference.artists);
    performer_keys(&candidate.artists)
        .iter()
        .any(|have| wanted.contains(have))
}

/// Translations interleaved with the original share its timestamps. Such a body
/// is refused rather than guessing which half is the lyric.
fn interleaved(lines: &[Line]) -> bool {
    let groups = lines.chunk_by(|a, b| a.start == b.start);
    let (total, shared) = groups.fold((0usize, 0usize), |(total, shared), group| {
        (total + 1, shared + usize::from(group.len() > 1))
    });
    shared >= 5 && shared * 10 >= total * 3
}

/// Verified candidates, best first: usable timestamps, score, duration gap.
fn verified(reference: &TrackInfo, candidates: Vec<Candidate>) -> Vec<(f64, Candidate)> {
    let wanted = Identity::new(reference);
    let mut out: Vec<(f64, Candidate)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let assessment = wanted.assess(&Identity::new(&candidate.track));
            let accepted = assessment.verdict == Verdict::Same
                && (identical(reference, &candidate.track)
                    || performer_listed(reference, &candidate.track));
            accepted.then_some((assessment.score, candidate))
        })
        .collect();
    let gap = |c: &Candidate| match (reference.duration, c.track.duration) {
        (Some(a), Some(b)) => a.abs_diff(b),
        _ => Duration::MAX,
    };
    out.sort_by(|a, b| {
        timing_trusted(reference, &b.1.track)
            .cmp(&timing_trusted(reference, &a.1.track))
            .then_with(|| b.0.total_cmp(&a.0))
            .then_with(|| gap(&a.1).cmp(&gap(&b.1)))
    });
    out
}

/// The rank that no answer of `source` to `request` exceeds.
fn ceiling(source: &dyn Source, request: RequestedFormat) -> u8 {
    match request {
        RequestedFormat::Plain => 1,
        _ => format_rank(source.max_format()),
    }
}

/// Downloads from verified candidates and keeps the richest result.
async fn collect(
    source: &dyn Source,
    reference: &TrackInfo,
    candidates: Vec<(f64, Candidate)>,
    request: RequestedFormat,
) -> Outcome {
    let ceiling = ceiling(source, request);
    let mut best: Option<Lyrics> = None;
    let mut wrong_format = false;
    let mut failure = None;
    for (score, candidate) in candidates.into_iter().take(source.fetch_limit()) {
        let parsed = match source.lyrics(&candidate).await {
            Ok(Some(parsed)) => parsed,
            Ok(None) => continue,
            Err(kind) => {
                tracing::debug!(provider = source.id().key(), %kind, "lyrics download failed");
                let stop = matches!(kind, FailureKind::RateLimited { .. });
                failure = Some(kind);
                if stop {
                    break;
                }
                continue;
            }
        };
        let track = candidate.track;
        if let (Some(wanted), Some(have)) = (&reference.language, &parsed.language)
            && language::differ(wanted, have)
        {
            continue;
        }
        if interleaved(&parsed.lines) {
            tracing::debug!(provider = source.id().key(), "translated lyrics refused");
            continue;
        }
        let instrumental = parsed.instrumental;
        let language = parsed.language.clone().or_else(|| track.language.clone());
        let trusted = timing_trusted(reference, &track);
        let Some((format, lines)) = render(parsed, request, trusted) else {
            wrong_format = true;
            continue;
        };
        let lyrics = Lyrics {
            format,
            lines,
            language,
            provider: source.id(),
            matched: MatchedRecording {
                id: track.id,
                title: track.title,
                artists: track.artists,
                album: track.album,
                duration: track.duration,
                score,
            },
            instrumental,
        };
        if best.as_ref().is_none_or(|b| rank(&lyrics) > rank(b)) {
            best = Some(lyrics);
        }
        if best.as_ref().is_some_and(|b| rank(b) >= ceiling) {
            break;
        }
    }
    match (best, failure) {
        (Some(lyrics), _) => Outcome::Found(Box::new(lyrics)),
        (None, Some(kind)) => Outcome::Failed(kind),
        (None, None) if wrong_format => Outcome::WrongFormat,
        (None, None) => Outcome::NotFound,
    }
}

/// Asks one provider, for `limit` at most. Its entry of the reference itself is
/// certain to be the recording; the catalog may still have it a second time in
/// a richer format, so that entry is only the answer if nothing beats it.
pub(crate) async fn query_source(
    source: &dyn Source,
    query: &SearchQuery,
    request: RequestedFormat,
    limit: Duration,
) -> Outcome {
    let deadline = Instant::now() + limit;
    let mut own = None;
    if let Some(candidate) = source.native(&query.reference) {
        let work = collect(source, &query.reference, vec![(1.0, candidate)], request);
        match tokio::time::timeout_at(deadline, work).await {
            Ok(Outcome::Found(lyrics)) if rank(&lyrics) >= ceiling(source, request) => {
                return Outcome::Found(lyrics);
            }
            Ok(Outcome::Found(lyrics)) => own = Some(lyrics),
            Ok(_) => {}
            Err(_) => return Outcome::Failed(FailureKind::Timeout),
        }
    }
    let found = tokio::time::timeout_at(deadline, search_source(source, query, request))
        .await
        .unwrap_or(Outcome::Failed(FailureKind::Timeout));
    match (own, found) {
        (Some(own), Outcome::Found(other)) if rank(&other) > rank(&own) => Outcome::Found(other),
        (Some(own), _) => Outcome::Found(own),
        (None, found) => found,
    }
}

async fn search_source(
    source: &dyn Source,
    query: &SearchQuery,
    request: RequestedFormat,
) -> Outcome {
    let candidates = match source.search(query).await {
        Ok(candidates) => candidates,
        Err(kind) => return Outcome::Failed(kind),
    };
    if candidates.is_empty() {
        return Outcome::NotFound;
    }
    let accepted = verified(&query.reference, candidates);
    if accepted.is_empty() {
        return Outcome::Unverified;
    }
    collect(source, &query.reference, accepted, request).await
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub provider_timeout: Duration,
    pub total_timeout: Duration,
    pub concurrency: usize,
}

#[derive(Debug)]
pub(crate) struct Resolved {
    pub result: Result<Lyrics, LyricsError>,
    /// A provider failed or time ran out, so the answer may improve later.
    pub degraded: bool,
}

/// Queries `sources` (in priority order) until no pending provider could beat
/// the best answer: word-synced over line-synced over plain, then priority.
pub(crate) async fn resolve(
    sources: &[Arc<dyn Source>],
    query: Arc<SearchQuery>,
    request: RequestedFormat,
    limits: Limits,
) -> Resolved {
    let potential: Vec<u8> = sources
        .iter()
        .map(|s| ceiling(s.as_ref(), request))
        .collect();
    let jobs: Vec<_> = sources
        .iter()
        .cloned()
        .enumerate()
        .map(|(index, source)| {
            let query = Arc::clone(&query);
            async move {
                let limit = limits.provider_timeout;
                let outcome = query_source(source.as_ref(), &query, request, limit).await;
                (index, source.id(), outcome)
            }
        })
        .collect();
    let mut running = stream::iter(jobs).buffer_unordered(limits.concurrency.max(1));

    let deadline = Instant::now() + limits.total_timeout;
    let mut done = vec![false; sources.len()];
    let mut best: Option<(usize, Box<Lyrics>)> = None;
    let mut failures: Vec<(usize, ProviderFailure)> = Vec::new();
    let (mut unverified, mut wrong_format, mut timed_out) = (false, false, false);
    loop {
        let next = match tokio::time::timeout_at(deadline, running.next()).await {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(_) => {
                timed_out = true;
                break;
            }
        };
        let (index, provider, outcome) = next;
        done[index] = true;
        match outcome {
            Outcome::Found(lyrics) => {
                let better = best.as_ref().is_none_or(|(at, held)| {
                    rank(&lyrics) > rank(held) || (rank(&lyrics) == rank(held) && index < *at)
                });
                if better {
                    best = Some((index, lyrics));
                }
            }
            Outcome::WrongFormat => wrong_format = true,
            Outcome::Unverified => unverified = true,
            Outcome::NotFound => {}
            Outcome::Failed(kind) => {
                failures.push((index, ProviderFailure { provider, kind }));
            }
        }
        if let Some((at, held)) = &best {
            let held = rank(held);
            let beatable = (0..sources.len())
                .any(|i| !done[i] && (potential[i] > held || (potential[i] == held && i < *at)));
            if !beatable {
                break;
            }
        }
    }

    failures.sort_by_key(|(index, _)| *index);
    let mut failures: Vec<ProviderFailure> = failures.into_iter().map(|(_, f)| f).collect();
    let degraded = timed_out || !failures.is_empty();
    let result = match best {
        Some((_, lyrics)) => Ok(*lyrics),
        None if timed_out => Err(LyricsError::Timeout),
        None if wrong_format => Err(LyricsError::FormatUnavailable { failures }),
        None if unverified => Err(LyricsError::NoVerifiedMatch { failures }),
        None if !failures.is_empty() && failures.len() == sources.len() => {
            Err(LyricsError::Provider(failures.remove(0)))
        }
        None => Err(LyricsError::NotFound { failures }),
    };
    Resolved { result, degraded }
}
