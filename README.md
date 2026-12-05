# Resonare

Multi-provider media resolution for Rust. Resonare turns a link or a search query into track metadata and, only when asked, into a description of the audio stream behind it. It knows nothing about Discord, storage or playback.

It is the resolver of [Serenya](https://github.com/Herzchens/Serenya-Bot). The API is not stable and the crate is not published yet.

## Use

```toml
[dependencies]
resonare = { git = "https://github.com/Herzchens/resonare" }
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

## Providers

Each provider is a Cargo feature, and `all-providers` (default) enables all of them: `youtube` (also YouTube Music), `spotify`, `soundcloud`, `apple`, `deezer`, `netease`, `qqmusic`, `bilibili`, `niconico`, `audius`, `jamendo`, `archive`, `gdrive`, `direct`. `lyrics` adds the lyrics engine.

Not every provider can deliver audio. For metadata-only items, `resolve_audio` looks for the same recording on the providers in `audio_order` and reports the substitution. Spotify and Jamendo need credentials in `ResonareConfig::credentials`; `Resonare::status` shows what was initialised and `health_check` contacts a provider.

Providers are third-party services without compatibility promises, and their terms apply to your use of them.

## Selection precision

`cargo run --release --example precision -- eval/auto_select.tsv` resolves labeled queries with automatic selection on.

Measured 2026-12-05 from one residential connection in Vietnam, default configuration: 50 queries (English, Korean, Japanese, Chinese, Vietnamese), 49 picked automatically, 1 offered as a menu. The checker accepted 46 picks. The other 3 were read by hand and are the intended recordings under another credit or spelling. Two of the picks are video uploads, which may not match the released audio exactly.

A sample this small with no confirmed error only bounds the error rate at about 6% (95% confidence). It does not show the 99% target; that needs about 300 queries without an error, and labels checked by someone other than their author.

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

Licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. Contributions are accepted under the same terms.
