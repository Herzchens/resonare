//! Measures automatic selection against labeled queries. It uses the network
//! and the providers' live catalogs, so the figures move over time.
//!
//! ```text
//! cargo run --release --example precision -- eval/auto_select.tsv
//! ```
//!
//! Each line is `query<TAB>artist<TAB>title`; a pick is right when it contains
//! both and is not another version of the recording.

use resonare::{Resolution, ResolveOptions, Resonare, ResonareConfig};

const VERSIONS: [&str; 9] = [
    "live",
    "remix",
    "cover",
    "karaoke",
    "instrumental",
    "sped up",
    "slowed",
    "acoustic",
    "beat",
];

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: precision <file.tsv>")?;
    let labels = std::fs::read_to_string(path)?;
    let resolver = Resonare::new(ResonareConfig::default())?;
    let options = ResolveOptions {
        auto_select: true,
        ..ResolveOptions::default()
    };
    let (mut total, mut picked, mut right) = (0, 0, 0);
    for line in labels.lines().filter(|l| !l.starts_with('#')) {
        let mut fields = line.split('\t');
        let (Some(query), Some(artist), Some(title)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(format!("bad line: {line}").into());
        };
        total += 1;
        match resolver.resolve(query, &options).await {
            Ok(Resolution::Track(track)) => {
                picked += 1;
                let name = track.title.to_lowercase();
                let ok = track
                    .artist_line()
                    .to_lowercase()
                    .contains(&artist.to_lowercase())
                    && name.contains(&title.to_lowercase())
                    && !VERSIONS.iter().any(|v| name.contains(v));
                if ok {
                    right += 1;
                } else {
                    println!(
                        "WRONG   {query}: {} - {} [{}]",
                        track.artist_line(),
                        track.title,
                        track.provider.key()
                    );
                }
            }
            Ok(Resolution::Choices(_)) => println!("MENU    {query}"),
            Ok(Resolution::Collection(_)) => println!("OTHER   {query}"),
            Err(error) => println!("ERROR   {query}: {error}"),
        }
    }
    println!("{total} queries, {picked} picked automatically, {right} of those right");
    Ok(())
}
