//! Measures `matching::verify` against labeled recording pairs, offline and
//! deterministically, so two builds can be compared case by case.
//!
//! ```text
//! python3 eval/build_recording_pairs.py eval/recording_pairs.tsv
//! cargo run --release --example recording_pairs -- eval/recording_pairs.tsv
//! ```
//!
//! A pair labeled `same` is right only when verified `Same`, since only that
//! is played without asking; a pair labeled `different` is right unless it is
//! verified `Same`. Each line of output past the summary names a wrong case.

use std::collections::BTreeMap;
use std::time::Duration;

use resonare::matching::verify;
use resonare::{ProviderId, TrackInfo, Verdict};

fn track(provider: ProviderId, title: &str, artists: &str, ms: &str) -> Result<TrackInfo, String> {
    let mut track = TrackInfo::new(provider, title, "", title);
    track.artists = artists.split("; ").map(str::to_owned).collect();
    let ms: u64 = ms.parse().map_err(|_| format!("bad duration: {ms}"))?;
    track.duration = Some(Duration::from_millis(ms));
    Ok(track)
}

/// 95% Wilson interval of `right` out of `total`.
fn wilson(right: u32, total: u32) -> (f64, f64) {
    if total == 0 {
        return (0.0, 0.0);
    }
    let (n, p, z) = (f64::from(total), f64::from(right) / f64::from(total), 1.96);
    let centre = p + z * z / (2.0 * n);
    let margin = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt();
    let scale = 1.0 + z * z / n;
    ((centre - margin) / scale, (centre + margin) / scale)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: recording_pairs <file.tsv>")?;
    let mut tally: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    let mut wrong = Vec::new();
    for line in std::fs::read_to_string(path)?.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        let [
            category,
            expected,
            ref_title,
            ref_artists,
            ref_ms,
            isrc,
            title,
            artists,
            ms,
            source,
        ] = f[..]
        else {
            return Err(format!("bad line: {line}").into());
        };
        let mut reference = track(ProviderId::Deezer, ref_title, ref_artists, ref_ms)?;
        reference.isrc = Some(isrc.to_owned());
        let mut candidate = track(ProviderId::YouTube, title, artists, ms)?;
        // From the catalog of a service, whose credits say who performs.
        candidate.official = source.starts_with("deezer");
        let assessment = verify(&reference, &candidate);
        let right = match expected {
            "same" => assessment.verdict == Verdict::Same,
            "different" => assessment.verdict != Verdict::Same,
            other => return Err(format!("bad label: {other}").into()),
        };
        let entry = tally.entry(category.to_owned()).or_default();
        entry.1 += 1;
        if right {
            entry.0 += 1;
        } else {
            wrong.push(format!(
                "{category}\t{expected}\t{:?}\t{}\t{ref_artists} - {ref_title}  |  {artists} - {title}",
                assessment.verdict, assessment.reason
            ));
        }
    }
    let (mut right, mut total) = (0, 0);
    for (category, (r, t)) in &tally {
        let (low, high) = wilson(*r, *t);
        println!(
            "{category:<10} {r:>4}/{t:<4} {:>6.1}%  95% CI {:.1}-{:.1}%",
            100.0 * f64::from(*r) / f64::from(*t),
            100.0 * low,
            100.0 * high
        );
        right += r;
        total += t;
    }
    let (low, high) = wilson(right, total);
    println!(
        "{:<10} {right:>4}/{total:<4} {:>6.1}%  95% CI {:.1}-{:.1}%",
        "all",
        100.0 * f64::from(right) / f64::from(total.max(1)),
        100.0 * low,
        100.0 * high
    );
    for case in wrong {
        println!("WRONG\t{case}");
    }
    Ok(())
}
