<div align="center">

# Resonare

Finds music across more than twenty services, for Rust programs.

[![Version](https://img.shields.io/crates/v/resonare?label=Version&color=3B82F6)](https://crates.io/crates/resonare)
[![Docs](https://img.shields.io/docsrs/resonare?label=Docs)](https://docs.rs/resonare)
[![Downloads](https://img.shields.io/crates/d/resonare?label=Downloads&color=5865F2)](https://crates.io/crates/resonare)
[![CI](https://github.com/Herzchens/resonare/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Herzchens/resonare/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Rust-1.96%2B-B7410E)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/License-MPL--2.0-3B82F6)](#license)

[Install](#-installation) · [Use](#-use) · [Providers](#-providers) · [Accuracy](#-how-often-it-picks-the-right-song) · [Safety](#-safety) · [Development](#development) · [Credits](#credits) · [Docs](https://docs.rs/resonare) · [Issues](https://github.com/Herzchens/resonare/issues)

</div>

Give Resonare a link or a few words, and get the track, album or playlist, and when you ask for it, the address of the sound or the picture with everything needed to play it.

It is the resolver of the Discord music bot [Serenya](https://github.com/Herzchens/Serenya-Bot), and knows nothing about Discord itself.

## Why Resonare

- **One API for all of them.** Links, search, playlists, related songs and lyrics with timing.
- **The right recording.** A song from a catalog without audio, such as Spotify or Deezer, is matched by title, artist and length, and played from elsewhere. When it is not sure, it offers a choice instead of guessing.
- **Sound and picture apart.** `resolve_audio` finds the sound, also of a video. `resolve_video` finds the picture on the six services that have one. Each does only its own work.
- **No player.** Resonare describes a stream and does not download, decode or play it.

## 📦 Installation

```toml
[dependencies]
resonare = "0.1"
```

Rust 1.96 or later. The build needs a C compiler and CMake for `aws-lc-rs`, and for QuickJS with `youtube`.

All providers are built by default. To build only what you need:

```toml
resonare = { version = "0.1", default-features = false, features = ["youtube", "deezer", "lyrics"] }
```

`http-client` is off by default. It gives you the guarded `reqwest` client, and is the one part of the API that follows the version of `reqwest`.

## 🎧 Use

| To get | Call |
|---|---|
| What a link or a search means | `resolve` |
| The sound of a track | `resolve_audio` |
| The picture of a video | `resolve_video` |
| Songs like this one | `related` |
| Lyrics with their times | `LyricsService::fetch` |
| Which providers are ready | `status`, `health_check` |

### Find a song and its sound

```rust,no_run
use resonare::{Resolution, ResolveOptions, Resonare, ResonareConfig};

async fn demo() -> resonare::Result<()> {
    let resolver = Resonare::new(ResonareConfig::default())?;
    let options = ResolveOptions::default();
    if let Resolution::Track(track) = resolver.resolve("artist title", &options).await? {
        let audio = resolver.resolve_audio(&track, options.mode, &[]).await?;
        // `audio.source.url` is signed: do not log or store it.
        println!("{} from {}", track.title, audio.source.provider.key());
    }
    Ok(())
}
```

A runnable version:

```sh
cargo run --example resolve -- "artist title"
```

### Find the picture of a video

Here the best of up to 1080 lines, or the smallest if all are larger. Of an upright video the shorter side counts:

```rust,no_run
use resonare::{MatchMode, Resonare, TrackInfo};

async fn watch(resolver: &Resonare, track: &TrackInfo) -> Result<(), resonare::Error> {
    let video = resolver.resolve_video(track, Some(1080)).await?;
    println!("{:?} {:?} {:?}", video.codec, video.width, video.height);
    if !video.sound {
        // Most large pictures come without sound. `Strict` finds that of the video
        // itself, and not another recording of its song.
        let audio = resolver.resolve_audio(track, MatchMode::Strict, &[]).await?;
        println!("{:?}", audio.source.codec);
    }
    Ok(())
}
```

### Show the lyrics

By line, or by word where a provider has the times:

```rust,no_run
use resonare::lyrics::{LyricsConfig, LyricsRequest, LyricsService};
use resonare::{Resonare, TrackInfo};

async fn sing(resolver: &Resonare, track: &TrackInfo) -> Result<(), Box<dyn std::error::Error>> {
    let service = LyricsService::new(resolver.http().clone(), LyricsConfig::default());
    for line in service.fetch(track, &LyricsRequest::default()).await?.lines {
        println!("{:?} {}", line.start, line.text);
    }
    Ok(())
}
```

### In a program that keeps running

- Call `Resonare::warm_up` in the background at the start and every `net::WARM_UP_EVERY` from then on. No lookup then waits for a connection.
- Call `Resonare::trim` now and then when it is quiet, to free the memory of expired cache entries.
- Addresses expire, often within hours. Keep the `TrackInfo` and ask again.

## 🎵 Providers

| Provider | Feature | Search | Playlists or albums | Audio | Video | Needs |
|---|---|---|---|---|---|---|
| YouTube, YouTube Music | `youtube` | yes | yes | yes | yes | |
| SoundCloud | `soundcloud` | yes | yes | yes | | |
| Bandcamp | `bandcamp` | yes | yes | yes | | |
| Audius | `audius` | yes | yes | yes | | |
| hearthis.at | `hearthis` | yes | yes | yes | | |
| Internet Archive | `archive` | yes | yes | yes | | |
| Bilibili | `bilibili` | yes | yes | yes | yes | |
| Niconico | `niconico` | yes | yes | yes | yes | |
| NetEase Cloud Music | `netease` | yes | yes | yes | | |
| QQ Music | `qqmusic` | yes | yes | with a cookie | | |
| Jamendo | `jamendo` | yes | yes | yes | | client ID |
| Audiomack | `audiomack` | yes | yes | yes | | consumer key and secret |
| Spotify | `spotify` | yes | yes | from others | | `sp_dc` cookie, or client ID and secret |
| Apple Music | `apple` | yes | yes | from others | | |
| Deezer | `deezer` | yes | yes | from others | | |
| Internet radio | `radio` | yes | | yes | | |
| Twitch | `twitch` | unreliable | yes | yes | yes | |
| TikTok | `tiktok` | | | yes | yes | |
| Facebook | `facebook` | | | yes | yes | |
| Google Drive | `gdrive` | | | yes | | |
| Links to audio files and streams | `direct` | | | yes | | |

"From others" means that `resolve_audio` looks for the same recording on the providers in `audio_order`, by default YouTube Music, YouTube and SoundCloud, and says so in `substituted`. Keys and cookies go into `ResonareConfig::credentials`. `Resonare::status` shows what is ready, and `health_check` contacts a provider.

### Some things to know

- **Twitch** often refuses anonymous searches ("failed integrity check"). Links to channels, videos, clips and collections are not affected. A broadcast may begin with advertisements.
- **Pictures** are as large as a visitor without an account may see: 480 lines on Bilibili, up to 4K on YouTube. Formats differ, so look at `codec` before you play one.
- **Audiomack** follows the published API, but has not been tried with a real key yet.

These are third-party services. They can change or stop working at any time, and their terms apply to your use of them.

## 📊 How often it picks the right song

Measured with labeled queries in English, Korean, Japanese, Chinese and Vietnamese, from one connection in Vietnam:

| Queries | Picked by itself | Of those, right | Offered a choice |
|---|---|---|---|
| 50, on 2027-01-01 | 48 | 48 | 2 |
| 383, on 2026-12-06 | 359 | about 98% | 23, and 1 failed |

The labels, and the reading of what the automatic check did not accept, are the author's own: 3 answers in the first row, 35 in the second. The mistakes were covers and re-recordings, for queries that name no artist or are written in pinyin. To repeat it in the repository:

```sh
cargo run --release --example precision -- eval/auto_select.tsv
```

## 🔒 Safety

- Requests only reach public addresses; loopback and private networks are refused, including after redirects and DNS resolution.
- Response sizes, concurrency, collection sizes and timeouts are bounded by the configuration.
- `unsafe` code is forbidden in this crate.

## Development

```sh
cargo test
```

```sh
cargo clippy --all-targets --all-features -- -D warnings
```

Before 1.0 a minor version may change the API; [CHANGELOG.md](https://github.com/Herzchens/resonare/blob/main/CHANGELOG.md) says how.

Tests run against local servers. The `live-tests` feature enables the ones that contact real services.

## Credits

Developed by [Herzchens](https://github.com/Herzchens), with thanks to the authors and contributors of:

- [yt-dlp](https://github.com/yt-dlp/yt-dlp) and its solver [ejs](https://github.com/yt-dlp/ejs). The YouTube provider is a port of their methods to Rust.
- [tiktok-cli](https://github.com/tamnd/tiktok-cli), which showed how to read a TikTok post from its page.
- [tiktok-api-dl](https://github.com/TobyG74/tiktok-api-dl), for the feed that is asked when the page does not answer.

## License

Licensed under the [Mozilla Public License 2.0](https://github.com/Herzchens/resonare/blob/main/LICENSE). You can use Resonare in any program, also a closed one. If you change its files and distribute the result, publish those files under the same license. Contributions are accepted under the same terms.

⭐ If Resonare is useful to you, [give it a star](https://github.com/Herzchens/resonare): it helps others find it.
