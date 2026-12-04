//! Resolves a link or a search query and describes the stream behind it.
//!
//! ```text
//! cargo run --example resolve -- "artist title"
//! ```
//!
//! Stream addresses are signed and short lived, so they are never printed.

use resonare::{Resolution, ResolveOptions, Resonare, ResonareConfig, TrackInfo};

fn line(track: &TrackInfo) -> String {
    format!(
        "{} - {} [{}] {}",
        track.artist_line(),
        track.title,
        track.provider.key(),
        track.url
    )
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    if input.is_empty() {
        return Err("usage: resolve <link or search terms>".into());
    }
    let resolver = Resonare::new(ResonareConfig::default())?;
    let options = ResolveOptions::default();

    match resolver.resolve(&input, &options).await? {
        Resolution::Track(track) => {
            println!("{}", line(&track));
            let audio = resolver.resolve_audio(&track, options.mode, &[]).await?;
            let source = &audio.source;
            println!(
                "audio from {}: {:?} {:?} {:?}, {:?}",
                source.provider.key(),
                source.delivery,
                source.container,
                source.codec,
                source.bitrate_bps
            );
            if audio.substituted {
                println!("taken from a matching recording: {}", line(&audio.track));
            }
        }
        Resolution::Collection(collection) => {
            println!("{} ({} tracks)", collection.title, collection.tracks.len());
            for track in collection.tracks.iter().take(10) {
                println!("  {}", line(track));
            }
        }
        Resolution::Choices(tracks) => {
            println!("no single match; candidates:");
            for track in &tracks {
                println!("  {}", line(track));
            }
        }
    }
    Ok(())
}
