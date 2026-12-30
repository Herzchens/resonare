# Changelog

Before 1.0 a minor version may change the API.

## 0.1.0 (unreleased)

First release. For those who used the crate from Git:

- `cache`, `error`, `metrics`, `providers`, `resolver` and `types` are private. What they offered to hosts is at the root, such as `resonare::ProviderStatus`.
- Most structs and enums are `#[non_exhaustive]`. Take the default or call `new`, then set fields. `Collection`, `CollectionSummary` and `Rendition` have a `new` for this.
- `ProviderId::ALL` and `LyricsProvider::ALL` are slices.
- `net::guarded_client_builder`, `net::Http::client` and `ClientTuning::new` need the feature `http-client`. Nothing else shows types of `reqwest`.
- `net::Http::fetch` downloads a link that came from a user.
- The default configuration leaves out providers that are not built. It used to be refused unless all of them were.
- `Resonare::trim`, `LyricsService::trim` and `Provider::trim` drop what has expired, for a host that has gone quiet. `Resonare::cache_stats` and `Resonare::invalidate_audio` are no longer `async`.
- `Resonare::warm_up` fetches what the first lookup would wait for. Called every `net::WARM_UP_EVERY`, it also keeps the connections open and replaces what is about to expire. For YouTube it finds out whether whole streams are delivered to its visitor, which a lookup used to learn while somebody waited.
- A song of a catalog without audio is first looked for among what YouTube Music suggests while somebody types, and only then searched for. Spotify describes a track to its own player faster than its page does, so that is asked first where a page was read before.
- `Provider::expect_search` tells a provider that a search is about to follow. YouTube opens its connection then, so a song of a catalog without audio, such as Spotify, starts sooner.
- `Error::OnlySimilar` names up to three recordings that may be the one asked for when none is verified to be. It used to be `NoVerifiedMatch`. Both now mean that every provider answered: otherwise `complete` is false, or the failure itself is returned.
- `Resonare::related` works for a track of any provider. For one that knows no related tracks, such as Spotify, it starts from the same recording at another. After a music video of YouTube it gives songs and not more videos.
- `Resonare::suspend` is replaced by `take_offline` and `bring_back`: a provider stays offline until the host has seen it work again, and `ProviderStatus::offline` says why and since when.
- A query answered about as well by the same song from two performers returns `Resolution::Choices`, also when both recordings last as long.
- A connection that has died is noticed within seconds and not used for the next requests. With HTTP/2 those all share one, and failed until the system gave it up.
- `max_concurrent_requests` is 64 by default. With 16, a few links to servers that do not answer kept everybody else waiting.
- One provider holds at most three quarters of `max_concurrent_requests`.
- Replies of YouTube are read without the menus, buttons and tracking in them, which takes a third of the time and memory. After a playlist of 500 songs a process kept 43 MiB and now keeps 18 MiB.
- `Resonare::warm_up` also keeps a connection for searches on Bandcamp, Deezer and Apple Music.
- Public videos and Reels on Facebook play from their link, with the feature `facebook`. When the page names the song in a video, `TrackInfo::excerpt` is set, and `Resonare::resolve_audio` plays the song from another provider if it finds a verified recording, and the sound of the video if not.
- Public videos and photo posts on TikTok play from their link, with the feature `tiktok`. Released songs in them are treated as in videos on Facebook. A sound that its author uploaded plays from its own file, with 128 kbit/s instead of the 32 kbit/s in the video. A link is looked up in about half a second.
- `ProviderCredentials::twitch_auth_token` watches Twitch as an account, which has no advertisements with Turbo or a subscription to the channel. Without it, or when Twitch refuses it, anybody may watch as before.
- A Twitch channel that records its broadcast in public is heard from that recording, which has no advertisements and is some seconds behind.
- A search asks its second three providers as soon as the first answer does not fit, and waits for the rest at most 250 ms once a song that can be played fits. It took twice as long for a song the first three do not know, and 800 ms longer when one of them hung.
- A link to Bandcamp is answered as soon as the page has said what is needed, about 130 ms before the rest of it has arrived.
- The songs of a SoundCloud set are still asked for 50 at a time, but up to four such requests are now under way at once.
- A link of a provider that is not configured, such as one to Spotify, fails with `Error::Disabled` and its name. It used to be read as a direct link and called a web page.
