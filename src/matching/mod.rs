//! Recording identity: is a candidate the same recording as a reference, and
//! how well does it answer a free-text query.

pub(crate) mod language;
mod sound;
pub(crate) mod text;
pub(crate) mod title;

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::types::{ProviderId, TrackInfo};
use text::{compact, contains_phrase, find_phrase, fold, normalize, similarity, tokens};
pub(crate) use title::{ParsedTitle, Version, parse, parse_by};

/// How far playback may stray from the item asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    /// Only the requested source.
    Strict,
    /// The same recording, verified.
    #[default]
    Exact,
    /// Closest available recording; explicit opt-in.
    Best,
}

/// The outcome of comparing two recordings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Verified same recording.
    Same,
    /// Plausible but not verifiable; never auto-selected in exact mode.
    Uncertain,
    /// Another composition, version or performer.
    Different,
}

/// A [`Verdict`] and what led to it.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Assessment {
    /// The outcome.
    pub verdict: Verdict,
    /// Likeness from 0 to 1.
    pub score: f64,
    /// The deciding observation, for logs.
    pub reason: &'static str,
}

impl Assessment {
    const fn new(verdict: Verdict, score: f64, reason: &'static str) -> Self {
        Self {
            verdict,
            score,
            reason,
        }
    }
}

pub(crate) fn parsed(track: &TrackInfo) -> ParsedTitle {
    let mut p = parse_by(&track.title, &artist_names(track));
    for alias in &track.aliases {
        let alias = parse(alias);
        if !alias.core.is_empty() && !p.names().any(|n| n == alias.core) {
            p.aliases.push(alias.core);
        }
    }
    p
}

/// What is known of a recording from who made it, from `album` and from how it
/// is sold, when the versions its title names do not say it. Karaoke labels
/// keep the name of the song and may only say who they are.
fn implied_versions(track: &TrackInfo, named: &[Version], album: Option<&str>) -> Vec<Version> {
    let mut makers = track.artists.iter().map(String::as_str).chain(album);
    let mut implied = Vec::new();
    if makers.any(title::names_karaoke) {
        implied.push(Version::Karaoke);
    }
    if album.is_some_and(title::is_instrumental_album) {
        implied.push(Version::Instrumental);
    }
    if named.is_empty() && implied.is_empty() {
        implied.extend(title::sold_as(&track.title));
    }
    implied.retain(|version| !named.contains(version));
    implied
}

/// Normalised artist names including bracketed aliases and channel suffixes.
fn artist_names(track: &TrackInfo) -> Vec<String> {
    let mut out = Vec::new();
    for raw in &track.artists {
        for part in raw.split([',', '&', '、', ';', '(', ')', '（', '）']) {
            let mut name = normalize(part);
            for suffix in [" topic", " official", " vevo", "vevo", " official channel"] {
                if let Some(stripped) = name.strip_suffix(suffix) {
                    name = stripped.trim().to_owned();
                }
            }
            if !name.is_empty() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// A name without its accents, and that without spaces.
#[derive(Debug, Clone)]
struct Folded {
    name: String,
    compact: String,
}

impl Folded {
    fn new(name: &str) -> Self {
        let name = fold(name);
        let compact = compact(&name);
        Self { name, compact }
    }
}

fn without_article(name: &str) -> &str {
    name.strip_prefix("the ").unwrap_or(name)
}

/// `title` is the folded title of the candidate that `names` perform, and
/// `asides` are what its brackets say. A name alone in one of them is whom
/// somebody else covers: "Snowman (Sia)". Who publishes `official` ones is known,
/// so there only a title that starts with the name says more.
fn artist_matches(
    wanted: &[Folded],
    names: &[Folded],
    title: &str,
    asides: &[String],
    official: bool,
) -> bool {
    wanted.iter().any(|wanted| {
        names.iter().any(|name| {
            name.compact == wanted.compact
                || without_article(&name.name) == without_article(&wanted.name)
                || contains_phrase(&name.name, &wanted.name)
                || sound::alike(&name.name, &wanted.name, 2)
        }) || (wanted.compact.len() >= 3
            && !asides.contains(&wanted.name)
            && find_phrase(title, &wanted.name).is_some_and(|at| at == 0 || !official))
    })
}

/// Whether the versions that the titles of a reference and of a candidate name
/// are the same. How much of a recording was cut is told by its length:
/// `as_long` ones are the same cut, whether both say so or not.
fn versions_agree(want: &ParsedTitle, have: &ParsedTitle, as_long: bool) -> bool {
    let same_cut = as_long && want.remixer == have.remixer;
    let cut = |v: &Version| same_cut && matches!(v, Version::Edit | Version::Extended);
    let unsaid = |v: &Version| as_long && want.sold_live && *v == Version::Live;
    let mut wanted = want.versions.iter();
    let mut found = have.versions.iter();
    wanted.all(|v| have.versions.contains(v) || cut(v) || unsaid(v))
        && found.all(|v| want.versions.contains(v) || cut(v))
}

/// Whether both say who has a part in them and nobody is in both.
fn others_named(a: &[Folded], b: &[Folded]) -> bool {
    let shares = |a: &Folded, b: &Folded| {
        let words = tokens(&b.name);
        tokens(&a.name).iter().any(|word| words.contains(word))
            || sound::is_foreign(&a.name) != sound::is_foreign(&b.name)
    };
    !a.is_empty() && !b.is_empty() && !a.iter().any(|a| b.iter().any(|b| shares(a, b)))
}

/// Removes performer names from a video title so "Artist - Song" compares to
/// "Song".
fn without_artists(name: &str, artists: &[String]) -> String {
    let mut out = format!(" {} ", fold(name));
    for artist in artists {
        out = out.replace(&format!(" {} ", fold(artist)), " ");
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `name` is what a bracket of `title` says after a name that has
/// nothing of `other`: a song sung in another language is often sold with the
/// name of the original behind its own, "Suerte (Whenever, Wherever)".
fn is_beside(title: &ParsedTitle, name: &str, other: &str) -> bool {
    title.aside.as_deref() == Some(name) && !title.core.is_empty() && {
        let (core, other) = (fold(&title.core), fold(other));
        let words = tokens(&other);
        sound::is_foreign(&core) == sound::is_foreign(&other)
            && !tokens(&core).iter().any(|word| words.contains(word))
    }
}

fn title_similarity(reference: &ParsedTitle, candidate: &ParsedTitle, artists: &[String]) -> f64 {
    // Two that only share what stands beside their names, such as a series or a
    // performer, may be two songs of it: not enough for the same recording.
    const BESIDE: f64 = 0.85;
    // Enough only with a length that agrees closely.
    const SOUNDS: f64 = 0.92;
    let mut best: f64 = 0.0;
    for a in reference.names() {
        for b in candidate.names() {
            let mut alike = similarity(a, b);
            if alike < SOUNDS && sound::alike(&fold(a), &fold(b), 3) {
                alike = SOUNDS;
            }
            let stripped = without_artists(b, artists);
            if !stripped.is_empty() && stripped != fold(b) {
                alike = alike.max(similarity(&fold(a), &stripped).min(0.97));
            }
            if (a != reference.core && b != candidate.core)
                || is_beside(reference, a, b)
                || is_beside(candidate, b, a)
            {
                alike = alike.min(BESIDE);
            }
            best = best.max(alike);
        }
    }
    for (whole, other) in [(reference, candidate), (candidate, reference)] {
        if let Some(whole) = &whole.whole {
            best = best.max(similarity(whole, &other.core));
        }
    }
    best
}

fn seconds_between(a: Duration, b: Duration) -> f64 {
    (a.as_secs_f64() - b.as_secs_f64()).abs()
}

/// The longest difference at which durations can still confirm a recording.
fn near_seconds(expected: f64) -> f64 {
    (expected * 0.03).max(6.0)
}

/// The longest difference at which two may be the same cut.
fn tight_seconds(expected: f64) -> f64 {
    (expected * 0.02).max(3.0)
}

/// A track with everything [`verify`] derives from its texts, for comparing
/// many tracks with each other.
#[derive(Debug, Clone)]
pub struct Identity {
    track: TrackInfo,
    title: ParsedTitle,
    /// The performers, including those featured in the title.
    performers: Vec<String>,
    folded_performers: Vec<Folded>,
    folded_artists: Vec<Folded>,
    folded_title: String,
    /// What the brackets of the title say, folded.
    asides: Vec<String>,
    guests: Vec<Folded>,
    remixer: Vec<Folded>,
    place: Vec<Folded>,
    /// The performers as they are credited, without spaces: "Lipps, Inc." is
    /// one name.
    credits: Vec<String>,
    /// The folded names of the title: their tokens, and without spaces.
    names: Vec<(Vec<String>, String)>,
    /// See [`implied_versions`].
    implied: Vec<Version>,
}

impl Identity {
    /// Reads the texts of `track` once.
    pub fn new(track: &TrackInfo) -> Self {
        Self::of(track.clone())
    }

    pub(crate) fn of(track: TrackInfo) -> Self {
        let title = parsed(&track);
        let mut performers = artist_names(&track);
        let folded_artists = performers.iter().map(|a| Folded::new(a)).collect();
        performers.extend(title.featured.iter().cloned());
        Self {
            folded_performers: performers.iter().map(|a| Folded::new(a)).collect(),
            folded_artists,
            folded_title: fold(&normalize(&track.title)),
            asides: title::split_brackets(&track.title)
                .1
                .iter()
                .map(|(_, aside)| fold(&normalize(aside)))
                .collect(),
            guests: title.featured.iter().map(|a| Folded::new(a)).collect(),
            remixer: title.remixer.iter().map(|a| Folded::new(a)).collect(),
            place: title.place.iter().map(|a| Folded::new(a)).collect(),
            credits: track
                .artists
                .iter()
                .map(|name| compact(&fold(&normalize(name))))
                .collect(),
            names: title
                .names()
                .map(|name| {
                    let name = fold(name);
                    let words = tokens(&name).into_iter().map(str::to_owned);
                    (words.collect(), compact(&name))
                })
                .collect(),
            implied: implied_versions(&track, &title.versions, track.album.as_deref()),
            track,
            title,
            performers,
        }
    }

    pub(crate) fn into_track(self) -> TrackInfo {
        self.track
    }

    /// Whether [`verify`] finds `candidate` to be the [`Same`](Verdict::Same)
    /// recording. What rules that out is looked at first, cheapest first.
    pub fn is_same(&self, candidate: &Self) -> bool {
        let durations = self.track.duration.zip(candidate.track.duration);
        let possible = same_item(&self.track, &candidate.track)
            || (durations
                .is_some_and(|(a, b)| seconds_between(a, b) <= near_seconds(a.as_secs_f64()))
                && durations.is_some_and(|(a, b)| {
                    let as_long = seconds_between(a, b) <= tight_seconds(a.as_secs_f64());
                    versions_agree(&self.title, &candidate.title, as_long)
                })
                && (self.is_performed_in(candidate) || candidate.is_short_for(self))
                && self.may_be_named_like(candidate));
        possible && self.assess(candidate).verdict == Verdict::Same
    }

    fn is_performed_in(&self, candidate: &Self) -> bool {
        let credited = |name: &String| !name.is_empty() && candidate.credits.contains(name);
        self.credits.iter().any(credited)
            || artist_matches(
                &self.folded_performers,
                &candidate.folded_artists,
                &candidate.folded_title,
                &candidate.asides,
                candidate.track.official,
            )
    }

    /// Whether a performer goes by a part of the name here: "Ronettes" for "The
    /// Ronettes", "Hall & Oates" for "Daryl Hall & John Oates".
    fn is_short_for(&self, wanted: &Self) -> bool {
        let short = |name: &Folded| {
            let words = tokens(&name.name);
            let known = |wanted: &Folded| {
                let whole = tokens(&wanted.name);
                words.iter().all(|word| whole.contains(word))
            };
            name.compact.chars().count() >= 4 && wanted.folded_artists.iter().any(known)
        };
        !self.folded_artists.is_empty() && self.folded_artists.iter().all(short)
    }

    /// Whether somebody else performs this with those of `other`, as its title
    /// says.
    fn has_as_guest(&self, other: &Self) -> bool {
        let own = &other.folded_artists;
        let guest = |artist: &Folded| {
            let mut guests = self.title.featured.iter();
            guests.any(|name| contains_phrase(&fold(name), &artist.name))
        };
        let host = |artist: &Folded| !own.iter().any(|a| a.compact == artist.compact);
        !own.is_empty()
            && own.iter().all(guest)
            && !self.title.featured.is_empty()
            && other.title.featured.is_empty()
            && self.folded_artists.iter().any(host)
    }

    /// Whether the two name different performers. Names in different scripts may
    /// be those of one.
    fn is_by_others_than(&self, other: &Self) -> bool {
        let latin = |names: &[Folded]| {
            let mut letters = names.iter().flat_map(|name| name.compact.chars());
            letters.any(|c| c.is_ascii_alphabetic())
        };
        let (own, others) = (&self.folded_artists, &other.folded_artists);
        !own.is_empty()
            && !others.is_empty()
            && latin(own) == latin(others)
            && !self.is_performed_in(other)
            && !other.is_performed_in(self)
    }

    /// False only if no two names can reach the [`similarity`] of 0.9 that the
    /// same recording needs: as names that differ stay below 1 in spelling, their
    /// words have to agree by more than 0.8, unless the letters are the same.
    /// `verify` may leave performers out of the candidate's name, so any of its
    /// words that are not shared are taken for such.
    fn may_be_named_like(&self, candidate: &Self) -> bool {
        self.names.iter().any(|(words, letters)| {
            candidate.names.iter().any(|(others, within)| {
                let (mut shared, mut distinct) = (0, 0);
                for (n, word) in words.iter().enumerate() {
                    if others.contains(word) {
                        shared += 1;
                        distinct += usize::from(!words[..n].contains(word));
                    }
                }
                let mut readings = within.chars();
                shared * 10 > (words.len() + distinct) * 4
                    || letters.chars().all(|c| readings.any(|w| w == c))
                    || sound::is_foreign(letters) != sound::is_foreign(within)
            })
        })
    }
}

/// Whether the two share an identifier, which needs no further comparison.
fn same_item(a: &TrackInfo, b: &TrackInfo) -> bool {
    a.provider == b.provider && a.id == b.id
        || matches!((&a.isrc, &b.isrc), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
}

/// Verifies that `candidate` is the recording described by `reference`.
pub fn verify(reference: &TrackInfo, candidate: &TrackInfo) -> Assessment {
    Identity::new(reference).assess(&Identity::new(candidate))
}

impl Identity {
    pub(crate) fn assess(&self, other: &Self) -> Assessment {
        use Verdict::{Different, Same, Uncertain};

        let (reference, candidate) = (&self.track, &other.track);
        if reference.provider == candidate.provider && reference.id == candidate.id {
            return Assessment::new(Same, 1.0, "same provider item");
        }
        if let (Some(a), Some(b)) = (&reference.isrc, &candidate.isrc)
            && a.eq_ignore_ascii_case(b)
        {
            return Assessment::new(Same, 1.0, "same ISRC");
        }

        // How long a part is says nothing about the song.
        let length = reference.duration.filter(|_| !reference.excerpt);
        let duration = match (length, candidate.duration) {
            (Some(a), Some(b)) => Some((seconds_between(a, b), a.as_secs_f64())),
            _ => None,
        };
        let tight = duration.is_some_and(|(diff, expected)| diff <= tight_seconds(expected));
        let (want, have) = (&self.title, &other.title);
        if !versions_agree(want, have, tight) {
            return Assessment::new(Different, 0.0, "version differs");
        }
        // Not the other way round: that the album asked for has the word in its
        // name says nothing about a candidate that names no album.
        let known = |v: &Version| want.versions.contains(v) || self.implied.contains(v);
        if !other.implied.iter().all(known) {
            return Assessment::new(Different, 0.0, "version differs");
        }
        if want.versions.contains(&Version::Live)
            && title::differ_in_year(&reference.title, &candidate.title)
        {
            return Assessment::new(Different, 0.0, "year of the concert differs");
        }
        if want.language != have.language && (want.language.is_some() || have.language.is_some()) {
            return Assessment::new(Different, 0.0, "language rendition differs");
        }
        if let (Some(a), Some(b)) = (&reference.language, &candidate.language)
            && language::differ(a, b)
        {
            return Assessment::new(Different, 0.0, "vocal language differs");
        }

        if let (Some(a), Some(b)) = (&want.edition, &have.edition)
            && fold(a) != fold(b)
        {
            return Assessment::new(Different, 0.0, "version differs");
        }

        if others_named(&self.remixer, &other.remixer) {
            return Assessment::new(Different, 0.0, "somebody else made the remix");
        }
        if others_named(&self.place, &other.place) {
            return Assessment::new(Different, 0.0, "another concert");
        }
        if others_named(&self.guests, &other.guests) {
            return Assessment::new(Different, 0.0, "somebody else is the guest");
        }

        let artists = &self.performers;
        let title = title_similarity(want, have, artists);
        let artist_ok = self.is_performed_in(other);
        if title < 0.70 {
            // Nobody can tell a translation from another song of the performer.
            let translated = sound::is_foreign(&want.core) != sound::is_foreign(&have.core);
            if translated && artist_ok && tight {
                return Assessment::new(Uncertain, 0.6, "named in another script");
            }
            return Assessment::new(Different, title * 0.5, "title differs");
        }

        if let Some((diff, expected)) = duration
            && diff > (expected * 0.08).max(15.0)
        {
            return Assessment::new(Different, title * 0.4, "duration differs");
        }

        let near = duration.is_some_and(|(diff, expected)| diff <= near_seconds(expected));
        let score = (0.55 * title
            + 0.30 * f64::from(u8::from(artist_ok))
            + 0.15
                * if tight {
                    1.0
                } else if near {
                    0.7
                } else {
                    0.0
                })
        .min(0.99);

        if !artist_ok && title >= 0.95 && tight && other.is_short_for(self) {
            return Assessment::new(Same, score, "title and duration agree, performer in part");
        }
        if !artist_ok {
            // Same name and length by another performer is typically a cover.
            let unnamed = artists.is_empty() || candidate.artists.is_empty();
            let verdict = if unnamed || (title >= 0.95 && tight) {
                Uncertain
            } else {
                Different
            };
            return Assessment::new(verdict, score, "performer not confirmed");
        }
        if want.edition.is_some() != have.edition.is_some() {
            return Assessment::new(Uncertain, score, "only one names its version");
        }
        if other.has_as_guest(self) {
            return Assessment::new(Uncertain, score, "the performer is only a guest");
        }
        if (title >= 0.95 && near) || (title >= 0.90 && tight) {
            Assessment::new(Same, score, "title, performer and duration agree")
        } else if title >= 0.95 && reference.excerpt && candidate.official && is_whole(candidate) {
            Assessment::new(Same, score, "the song that an excerpt names")
        } else {
            Assessment::new(Uncertain, score, "identity not fully verified")
        }
    }
}

/// What the user asked for in a free-text query.
#[derive(Debug, Clone)]
pub(crate) struct Query {
    parsed: ParsedTitle,
    tokens: Vec<String>,
    pub version: Option<Version>,
    pub language: Option<String>,
}

impl Query {
    pub fn new(text: &str, version: Option<&str>, language: Option<&str>) -> Self {
        let parsed = parse(text);
        let text = fold(&normalize(text));
        Self {
            tokens: tokens(&text).into_iter().map(str::to_owned).collect(),
            // "original" asks for the unmodified recording.
            version: version.and_then(Version::parse),
            language: language.map(str::to_ascii_lowercase),
            parsed,
        }
    }

    /// The versions asked for, if the answer is called `name`.
    fn wanted_versions(&self, name: &str) -> Vec<Version> {
        let mut wanted = self.parsed.versions.clone();
        // A bare trailing word such as "song live" also requests a version,
        // unless it is one of the name: "long live".
        if let Some(last) = self.tokens.last().filter(|_| self.tokens.len() > 1) {
            let name = fold(name);
            let named = tokens(&name).iter().filter(|word| *word == last).count();
            let ordinary = title::ordinary_version(last)
                .filter(|_| self.tokens.iter().filter(|word| *word == last).count() <= named);
            if let Some(ordinary) = ordinary {
                wanted.retain(|version| *version != ordinary);
            } else {
                wanted.extend(Version::parse(last));
            }
        }
        wanted.extend(self.version);
        wanted.sort_unstable();
        wanted.dedup();
        wanted
    }
}

/// Relevance of `candidate` for `query`; `None` rejects it. `rank` is the
/// zero-based position the provider returned.
pub(crate) fn score_query(query: &Query, candidate: &TrackInfo, rank: usize) -> Option<f64> {
    // A station is not a recording, and its name need not have the genre or
    // country that was asked for: the directory knows best.
    if candidate.provider == ProviderId::Radio {
        return Some(0.95 - 0.02 * rank as f64);
    }
    let mut have = parsed(candidate);
    let implied = implied_versions(candidate, &have.versions, None);
    have.versions.extend(implied);
    let wanted = query.wanted_versions(&have.core);
    if have.versions.contains(&Version::NotARecording) {
        return None;
    }
    // Every requested version must be present and nothing unrequested added.
    if wanted.iter().any(|v| !have.versions.contains(v))
        || have.versions.iter().any(|v| !wanted.contains(v))
    {
        return None;
    }
    if let Some(language) = &query.language {
        let stated = candidate.language.as_deref().or(have.language);
        if stated.is_some_and(|l| language::differ(l, language)) {
            return None;
        }
    }

    let mut haystack = fold(&normalize(&candidate.title));
    for part in candidate
        .artists
        .iter()
        .chain(&candidate.aliases)
        .chain(&candidate.album)
    {
        haystack.push(' ');
        haystack.push_str(&fold(&normalize(part)));
    }
    let have_tokens = tokens(&haystack);
    if query.tokens.is_empty() {
        return None;
    }
    let covered = query
        .tokens
        .iter()
        .filter(|t| have_tokens.contains(&t.as_str()) || Version::parse(t).is_some())
        .count() as f64
        / query.tokens.len() as f64;
    if covered < 0.5 {
        return None;
    }

    let query_title = without_artists(&query.parsed.core, &artist_names(candidate));
    let title = have
        .names()
        .map(|n| similarity(&query_title, &fold(n)).max(similarity(&query.parsed.core, n)))
        .fold(0.0, f64::max);

    let popularity = candidate
        .popularity
        .map_or(0.0, |p| ((p as f64 + 1.0).log10() / 10.0).min(1.0));
    // What it is besides what was asked for: a medley, an occasion.
    let own = fold(&have.core);
    let own = tokens(&own);
    let asked = |word: &&str| query.tokens.iter().any(|t| t == word);
    let more = own.iter().filter(|word| !asked(word)).count() as f64 / own.len().max(1) as f64;
    let edition = have.edition.as_deref().map(fold);
    let edition = edition.is_some_and(|name| !contains_phrase(&query.tokens.join(" "), &name));
    Some(
        0.50 * covered - 0.15 * more - 0.06 * f64::from(u8::from(edition))
            + 0.30 * title
            + 0.08 / (1.0 + rank as f64)
            + 0.07 * f64::from(u8::from(candidate.official))
            + 0.05 * popularity,
    )
}

/// True when the two best answers are distinct recordings that the query
/// cannot tell apart.
pub(crate) fn is_ambiguous(first: (&TrackInfo, f64), second: (&TrackInfo, f64)) -> bool {
    if first.1 - second.1 >= 0.015 || first.0.official != second.0.official {
        return false;
    }
    let (first, second) = (Identity::new(first.0), Identity::new(second.0));
    match first.assess(&second).verdict {
        Verdict::Same => false,
        Verdict::Different => true,
        Verdict::Uncertain => first.is_by_others_than(&second),
    }
}

/// True when a recording of the same name by someone else, scored about as
/// high as the leader, is far more popular than it. The provider's order alone
/// should not settle that.
pub(crate) fn has_popular_namesake(leader: (&TrackInfo, f64), others: &[(TrackInfo, f64)]) -> bool {
    // Wider than any difference of rank, narrower than a word of the query
    // that only one of them covers.
    const REACH: f64 = 0.08;
    let Some(own) = leader.0.popularity else {
        return false;
    };
    let title = fold(&normalize(&leader.0.title));
    others.iter().any(|(other, score)| {
        leader.1 - score < REACH
            && other.provider == leader.0.provider
            && other.popularity.is_some_and(|theirs| theirs / 2 >= own)
            && fold(&normalize(&other.title)) == title
            && verify(leader.0, other).verdict == Verdict::Different
    })
}

/// Long enough to be a song and not another piece of it.
fn is_whole(track: &TrackInfo) -> bool {
    track.duration.is_some_and(|d| d >= Duration::from_secs(75))
}

/// True when the first of these is an upload to YouTube that is watched at
/// least twice as much as any other: views there follow the original. It has to
/// be compared with something, and with every other upload to YouTube, as those
/// are what it could be a copy of.
pub(crate) fn is_dominant_upload(ranked: &[(TrackInfo, f64)]) -> bool {
    use ProviderId::{YouTube, YouTubeMusic};
    let Some(((first, _), others)) = ranked.split_first() else {
        return false;
    };
    let Some(own) = first.popularity.filter(|_| first.provider == YouTube) else {
        return false;
    };
    let rival = |t: &TrackInfo| matches!(t.provider, YouTube | YouTubeMusic);
    others.iter().any(|(t, _)| rival(t))
        && others.iter().all(|(other, _)| match other.popularity {
            Some(theirs) => own / 2 >= theirs,
            None => !rival(other),
        })
}

/// True when the credit of this recording only says who uploaded it: anyone may
/// publish a copy there, and a cover or a lyric video looks like the song. A
/// channel the platform marks as official is trusted.
pub(crate) fn is_unattested_upload(query: &str, track: &TrackInfo) -> bool {
    use crate::types::ProviderId::{
        Bilibili, Facebook, GoogleDrive, InternetArchive, NicoNico, SoundCloud, TikTok, YouTube,
    };
    // SoundCloud sets the flag for any track with an ISRC, which covers
    // distributed through an aggregator also have.
    if (track.official && track.provider != SoundCloud)
        || !matches!(
            track.provider,
            YouTube
                | SoundCloud
                | Bilibili
                | NicoNico
                | InternetArchive
                | GoogleDrive
                | Facebook
                | TikTok
        )
    {
        return false;
    }
    let query = fold(&normalize(query));
    !track.artists.iter().any(|artist| {
        let artist = fold(&normalize(artist));
        artist.chars().count() >= 2 && contains_phrase(&query, &artist)
    })
}

#[cfg(test)]
mod tests;
