//! Measures which recording is picked from recorded answers of a catalog,
//! offline and without a request to anybody.
//!
//! ```text
//! cargo run --release --example picks -- tracks.jsonl
//! ```
//!
//! Each line is a track of Deezer with what the catalog found under its name.
//! `typed` asks for "performer title" as people type it, and `known` for the
//! track itself, as a link of another service gives it without its ISRC. A pick
//! is right if it has the ISRC, or the same name and performer, and for `known`
//! the same length.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use resonare::provider::{Link, SearchHit, SearchRequest};
use resonare::{
    Capabilities, Error, MatchMode, MediaSource, Provider, ProviderId, Resolution, ResolveOptions,
    Resonare, ResonareConfig, Result, TrackInfo, Url, async_trait,
};
use serde_json::Value;

struct Recorded(HashMap<String, Vec<TrackInfo>>);

#[async_trait]
impl Provider for Recorded {
    fn id(&self) -> ProviderId {
        ProviderId::Deezer
    }
    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::default();
        capabilities.search = true;
        capabilities.audio = true;
        capabilities
    }
    fn parse_url(&self, _: &Url) -> Option<Link> {
        None
    }
    async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchHit>> {
        let found = self.0.get(&request.query).into_iter().flatten();
        let found = found.take(request.limit).cloned().map(|mut track| {
            // Not to be recognised by it.
            track.isrc = None;
            SearchHit::track(track)
        });
        Ok(found.collect())
    }
    async fn track(&self, id: &str) -> Result<TrackInfo> {
        Err(Error::NotFound(id.into()))
    }
    async fn resolve_audio(&self, track: &TrackInfo) -> Result<MediaSource> {
        Ok(MediaSource::progressive(self.id(), track.url.clone()))
    }
    async fn health(&self) -> Result<()> {
        Ok(())
    }
}

fn track(value: &Value) -> Option<TrackInfo> {
    let id = value["id"].as_u64()?.to_string();
    let title = value["title"].as_str()?;
    let mut track = TrackInfo::new(
        ProviderId::Deezer,
        &id,
        format!("https://example.com/{id}"),
        title,
    );
    track.artists = match value["artists"].as_array() {
        Some(names) => names
            .iter()
            .filter_map(|n| n.as_str().map(str::to_owned))
            .collect(),
        None => vec![value["artist"].as_str()?.to_owned()],
    };
    track.album = value["album"].as_str().map(str::to_owned);
    track.duration = value["duration"].as_u64().map(Duration::from_secs);
    track.isrc = value["isrc"].as_str().map(str::to_owned);
    track.popularity = value["rank"].as_u64();
    track.official = true;
    Some(track)
}

/// A name without what does not make it another recording. Deliberately not
/// the parser that is measured.
fn plain(title: &str) -> String {
    const SAME: [&str; 15] = [
        "radio edit",
        "extended version",
        "from ",
        "remaster",
        "mono",
        "stereo",
        "single version",
        "album version",
        "original version",
        "original mix",
        "original single",
        "edition",
        "feat.",
        "ft.",
        "with ",
    ];
    let mut name = String::new();
    let lower = title.to_lowercase().replace(" - ", " (");
    for (n, part) in lower.split(['(', '[']).enumerate() {
        if n == 0 || !SAME.iter().any(|word| part.contains(word)) {
            name.extend(part.chars().filter(|c| c.is_alphanumeric()));
        }
    }
    name
}

/// Whether `picked` is what was `wanted`; its length counts only if `exact`.
fn is_right(wanted: &TrackInfo, isrc: Option<&String>, picked: &TrackInfo, exact: bool) -> bool {
    let apart = wanted.duration.zip(picked.duration);
    let close = apart.is_some_and(|(a, b)| a.abs_diff(b) <= Duration::from_secs(3));
    let by = |name: &String| wanted.artists.iter().any(|a| plain(a) == plain(name));
    isrc == wanted.isrc.as_ref()
        || ((close || !exact)
            && plain(&wanted.title) == plain(&picked.title)
            && picked.artists.iter().any(by))
}

#[derive(Default)]
struct Tally {
    right: u32,
    asked: u32,
    wrong: u32,
    absent: u32,
}

impl Tally {
    fn print(&self, name: &str) {
        let (right, wrong) = (f64::from(self.right), f64::from(self.wrong));
        println!(
            "{name:<6} right {:>5}  wrong {:>4}  asks {:>4}  not offered {:>4}  picks right {:.2}%",
            self.right,
            self.wrong,
            self.asked,
            self.absent,
            100.0 * right / (right + wrong).max(1.0)
        );
    }
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: picks <tracks.jsonl>")?;
    let (mut wanted, mut answers, mut codes) = (Vec::new(), HashMap::new(), HashMap::new());
    for line in std::fs::read_to_string(path)?.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(track_) = track(&value) else {
            continue;
        };
        let found: Vec<TrackInfo> = value["found"][0]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(track)
            .collect();
        for one in &found {
            codes.insert(one.id.clone(), one.isrc.clone());
        }
        let typed = format!("{} {}", track_.artists[0], track_.title);
        answers.insert(typed.clone(), found);
        wanted.push((typed, track_));
    }
    let provider = Arc::new(Recorded(answers));
    let mut config = ResonareConfig::default();
    config.search_order = vec![ProviderId::Deezer];
    config.audio_order = vec![ProviderId::Deezer];
    let resolver = Resonare::with_providers(config, vec![provider.clone()])?;
    let options = ResolveOptions::default();
    let (mut typed, mut known) = (Tally::default(), Tally::default());
    let started = Instant::now();
    for (query, track) in &wanted {
        let code = |found: &TrackInfo| codes.get(&found.id).cloned().flatten();
        let offered = |limit, exact| {
            let mut found = provider.0[query].iter().take(limit);
            found.any(|t| is_right(track, t.isrc.as_ref(), t, exact))
        };
        let label = |t: &TrackInfo| {
            let seconds = t.duration.map_or(0, |d| d.as_secs());
            format!("{} - {} [{seconds}]", t.artist_line(), t.title)
        };
        match resolver.resolve(query, &options).await {
            Ok(Resolution::Track(found))
                if is_right(track, code(&found).as_ref(), &found, false) =>
            {
                typed.right += 1;
            }
            _ if !offered(8, false) => typed.absent += 1,
            Ok(Resolution::Track(found)) => {
                typed.wrong += 1;
                println!("typed\twrong\t{}\t{}", label(track), label(&found));
            }
            _ => {
                typed.asked += 1;
                println!("typed\tasks\t{}", label(track));
            }
        }
        let mut link = track.clone();
        link.provider = ProviderId::Spotify;
        link.isrc = None;
        match resolver.resolve_audio(&link, MatchMode::Exact, &[]).await {
            Ok(found) if is_right(track, code(&found.track).as_ref(), &found.track, true) => {
                known.right += 1;
            }
            _ if !offered(20, true) => known.absent += 1,
            Ok(found) => {
                known.wrong += 1;
                println!("known\twrong\t{}\t{}", label(track), label(&found.track));
            }
            Err(_) => {
                known.asked += 1;
                println!("known\tasks\t{}", label(track));
            }
        }
    }
    typed.print("typed");
    known.print("known");
    println!(
        "{} tracks, {:.0} us each",
        wanted.len(),
        started.elapsed().as_micros() as f64 / wanted.len().max(1) as f64
    );
    Ok(())
}
