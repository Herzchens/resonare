# Resonare

Multi-provider media resolution for Rust. Resonare turns a link or a search query into track metadata and, only when asked, into a description of the audio stream behind it. It knows nothing about Discord, storage or playback.

It is the resolver of [Serenya](https://github.com/Herzchens/Serenya-Bot). Before 1.0 a minor version may change the API; [CHANGELOG.md](https://github.com/Herzchens/resonare/blob/main/CHANGELOG.md) says how.

## Use

```toml
[dependencies]
resonare = "0.1"
```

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

```powershell
cargo run --example resolve -- "artist title"
```

A host can call `Resonare::warm_up` in the background when it starts and every `net::WARM_UP_EVERY` from then on, so that no lookup waits for a connection or for what every lookup needs. A host that goes quiet can call `Resonare::trim` now and then: expired cache entries are never used, but otherwise stay in memory until they are asked for.

Rust 1.96 or later. The build needs a C compiler and CMake for `aws-lc-rs`, and for QuickJS with `youtube`.

## Providers

Each provider is a Cargo feature, and `all-providers` (default) enables all of them: `youtube` (also YouTube Music), `spotify`, `soundcloud`, `apple`, `deezer`, `netease`, `qqmusic`, `bilibili`, `niconico`, `audius`, `jamendo`, `audiomack`, `bandcamp`, `hearthis`, `archive`, `gdrive`, `twitch`, `radio`, `direct`. `lyrics` adds the lyrics engine. To build only what you need:

```toml
resonare = { version = "0.1", default-features = false, features = ["youtube", "deezer"] }
```

`http-client` is off by default. It gives the host the guarded `reqwest` client, and is the one part of the API that follows the version of `reqwest`.

Not every provider can deliver audio. For metadata-only items, `resolve_audio` looks for the same recording on the providers in `audio_order` and reports the substitution. Spotify, Jamendo and Audiomack need credentials in `ResonareConfig::credentials`; `Resonare::status` shows what was initialised and `health_check` contacts a provider.

Providers are third-party services without compatibility promises, and their terms apply to your use of them.

## Selection precision

In the repository, `cargo run --release --example precision -- eval/auto_select.tsv` resolves labeled queries with automatic selection on.

Measured 2026-12-05 from one residential connection in Vietnam, default configuration: 50 queries (English, Korean, Japanese, Chinese, Vietnamese), 49 picked automatically, 1 offered as a menu. The checker accepted 46 picks. The other 3 were read by hand and are the intended recordings under another credit or spelling. Two of the picks are video uploads, which may not match the released audio exactly.

A sample this small with no confirmed error only bounds the error rate at about 6% (95% confidence). It does not show the 99% target; that needs about 300 queries without an error, and labels checked by someone other than their author.

A second, wider set, `eval/auto_select_wide.tsv` (383 queries: Western pop and rock, K-pop, J-pop, Chinese in characters and in pinyin, classical, film music), was run on 2026-12-06 from the same connection, first without and then with a rule that asks instead of picking an upload (YouTube, SoundCloud and similar) whose credit the query does not name. Before: 369 picked automatically, 21 wrong by hand (covers, lyric videos and fan uploads, mostly for pinyin queries and classical works), about 94% right. After: 359 picked, 23 offered as a menu, 1 failed; the checker accepted 324 picks, and reading the other 35 by hand (their author, so not independent) 28 were the right recording that the checker rejected for a spelling, accent, apostrophe or script difference or because a title contains "beat" or "live", and 7 were wrong, all covers or re-recordings in a catalog (Deezer) for queries without an artist or written in pinyin. That is about 98% right among automatic picks, still short of 99%, and the set and labels are mine.

## Safety

- Requests only reach public addresses; loopback and private networks are refused, including after redirects and DNS resolution.
- Response sizes, concurrency, collection sizes and timeouts are bounded by the configuration.
- `unsafe` code is forbidden in this crate.

## Development

```powershell
cargo test --all-features
```

```powershell
cargo clippy --all-targets --all-features -- -D warnings
```

Tests run against local servers. The `live-tests` feature enables the ones that contact real services.

## License

Licensed under either [Apache-2.0](https://github.com/Herzchens/resonare/blob/main/LICENSE-APACHE) or [MIT](https://github.com/Herzchens/resonare/blob/main/LICENSE-MIT), at your option. Contributions are accepted under the same terms.
