//! Stream resolution: client rotation, format selection and delivery proof.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, RANGE, USER_AGENT};
use serde_json::Value;
use tokio::time::Instant;
use url::Url;

use super::client::{ANDROID_VR, Profile, TV, VISIONOS};
use super::player::{self, Format, Playability};
use super::session::Shared;
use super::solver::Challenge;
use crate::error::{Error, Result};
use crate::providers::picture;
use crate::types::{Codec, Container, Delivery, MediaSource, ProviderId, Rendition, VideoSource};

/// Tried in order. VISIONOS needs no JavaScript; TV covers what it refuses.
const CLIENTS: [&Profile; 3] = [&VISIONOS, &TV, &ANDROID_VR];
const PROBE_BYTES: u64 = 1024;
/// Anonymous visitors tried before the next client. YouTube serves some of
/// them, a tenth to a third, only the first range of every stream, for as long
/// as they are used; a new one costs about half a second, the next client the
/// length of an advertisement.
const VISITORS: usize = 3;

enum Failure {
    Refused(Playability),
    /// The item is playable but no stream could be proven to deliver.
    Delivery(String),
    /// The stream address was refused.
    Withheld(String),
    Transport(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Transport(error)
    }
}

/// Keeps the most meaningful reason across clients. Transient causes outrank
/// restrictions so that they are never cached as a permanent answer.
#[derive(Default)]
struct Failures {
    delivery: Option<Error>,
    transport: Option<Error>,
    restricted: Option<Error>,
    missing: Option<Error>,
    unplayable: Option<Error>,
}

impl Failures {
    fn record(&mut self, provider: ProviderId, failure: Failure) {
        match failure {
            Failure::Delivery(reason) | Failure::Withheld(reason) => {
                self.delivery = Some(Error::unavailable(provider, reason));
            }
            Failure::Transport(error) => self.transport = Some(error),
            Failure::Refused(playability) => {
                let slot = match playability {
                    Playability::AgeRestricted | Playability::SignInRequired(_) => {
                        &mut self.restricted
                    }
                    Playability::Missing(_) => &mut self.missing,
                    _ => &mut self.unplayable,
                };
                *slot = playability.error(provider);
            }
        }
    }

    fn into_error(self, provider: ProviderId) -> Error {
        self.delivery
            .or(self.transport)
            .or(self.restricted)
            .or(self.missing)
            .or(self.unplayable)
            .unwrap_or_else(|| Error::unavailable(provider, "no client could be tried"))
    }
}

pub(super) async fn resolve(
    shared: &Shared,
    provider: ProviderId,
    id: &str,
) -> Result<MediaSource> {
    let audio = |profile, visitor| attempt(shared, provider, profile, id, visitor);
    rotate(shared, provider, id, audio).await
}

/// The best picture of at most `max_height` lines, or else the smallest.
pub(super) async fn resolve_video(
    shared: &Shared,
    provider: ProviderId,
    id: &str,
    max_height: Option<u32>,
) -> Result<VideoSource> {
    let video =
        |profile, visitor| attempt_video(shared, provider, profile, id, visitor, max_height);
    rotate(shared, provider, id, video).await
}

/// Attempts it as one client after another.
async fn rotate<T: fmt::Debug, A: Future<Output = Result<T, Failure>>>(
    shared: &Shared,
    provider: ProviderId,
    id: &str,
    attempt: impl Fn(&'static Profile, Option<String>) -> A,
) -> Result<T> {
    let attempt = &attempt;
    let mut failures = Failures::default();
    let mut challenged = false;
    for profile in CLIENTS {
        // After a bot check only a signed-in request is worth sending.
        if challenged && !profile.cookies {
            continue;
        }
        let visitors = if profile.name == VISIONOS.name {
            VISITORS
        } else {
            1
        };
        let result = with_visitors(
            visitors,
            || shared.visitor(provider),
            |used| async move { shared.replace_visitor(&used).await },
            |visitor| async move {
                let result = attempt(profile, visitor.clone()).await;
                if let (Ok(_), Some(visitor)) = (&result, visitor) {
                    shared.note_delivery(&visitor);
                }
                result
            },
        )
        .await;
        match result {
            Ok(source) => {
                tracing::debug!(client = profile.name, video = id, ?source, "resolved");
                return Ok(source);
            }
            Err(Failure::Refused(Playability::BotCheck)) => {
                tracing::warn!(client = profile.name, "YouTube bot check");
                shared.forget_visitor();
                challenged = true;
                if shared.cookie.is_none() || profile.cookies {
                    break;
                }
            }
            Err(failure) => {
                let reason = match &failure {
                    Failure::Refused(playability) => format!("{playability:?}"),
                    Failure::Delivery(reason) | Failure::Withheld(reason) => reason.clone(),
                    Failure::Transport(error) => error.to_string(),
                };
                tracing::debug!(client = profile.name, video = id, %reason, "client failed");
                failures.record(provider, failure);
            }
        }
    }
    if challenged {
        return Err(Playability::BotCheck
            .error(provider)
            .unwrap_or(Error::Timeout));
    }
    Err(failures.into_error(provider))
}

/// Has a visitor ready to whom the whole stream of `id` is delivered, and with
/// it whatever else a stream needs.
pub(super) async fn prepare(shared: &Shared, provider: ProviderId, id: &str) -> Result<()> {
    let prove = |visitor: String| async move {
        match attempt(shared, provider, &VISIONOS, id, Some(visitor)).await {
            Ok(_) => Ok(true),
            Err(Failure::Withheld(_)) => Ok(false),
            Err(failure) => {
                let mut failures = Failures::default();
                failures.record(provider, failure);
                Err(failures.into_error(provider))
            }
        }
    };
    shared.prepare_visitor(provider, VISITORS, prove).await
}

/// Repeats `attempt` as another visitor while the stream is withheld.
async fn with_visitors<T, V, R, A>(
    mut left: usize,
    mut visitor: impl FnMut() -> V,
    mut replace: impl FnMut(String) -> R,
    mut attempt: impl FnMut(Option<String>) -> A,
) -> Result<T, Failure>
where
    V: Future<Output = Option<String>>,
    R: Future<Output = ()>,
    A: Future<Output = Result<T, Failure>>,
{
    loop {
        let used = visitor().await;
        let result = attempt(used.clone()).await;
        left -= 1;
        match (&result, used) {
            (Err(Failure::Withheld(reason)), Some(used)) if left > 0 => {
                tracing::debug!(%reason, "streams are withheld from this visitor");
                replace(used).await;
            }
            _ => return result,
        }
    }
}

async fn attempt(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    id: &str,
    visitor: Option<String>,
) -> Result<MediaSource, Failure> {
    // The description of a link was read from this client's reply moments ago.
    let kept = match profile.name == VISIONOS.name {
        true => shared.take_reply(id, visitor.as_deref()),
        false => None,
    };
    let (response, answered) = match kept {
        Some(kept) => kept,
        None => {
            let response = ask(shared, provider, profile, id, visitor).await?;
            (Arc::new(response), Instant::now())
        }
    };
    playable(&response, id)?;
    let formats = player::audio_formats(&response);
    if player::is_live(&response) || formats.is_empty() {
        return live(shared, provider, profile, &response).await;
    }

    let ready_at = answered + player::ad_delay(&response);
    // The best rendition, then the best of the other codec.
    let alternative = formats.iter().find(|f| f.codec != formats[0].codec);
    let mut last = Failure::Delivery("no stream address".into());
    for format in formats.first().into_iter().chain(alternative) {
        match proven(shared, provider, profile, format, ready_at).await {
            Ok(mut source) => {
                source.lighter = lighter(shared, provider, format, &formats).await;
                return Ok(source);
            }
            Err(failure) => last = failure,
        }
    }
    Err(last)
}

async fn ask(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    id: &str,
    visitor: Option<String>,
) -> Result<Value, Failure> {
    let sts = match profile.needs_player {
        true => Some(shared.player_ahead(provider).await?.sts),
        false => None,
    };
    let body = player::request(id, sts);
    let visitor = visitor.as_deref();
    let response = shared.call(provider, profile, "player", body, visitor, true);
    Ok(response.await?)
}

fn playable(response: &Value, id: &str) -> Result<(), Failure> {
    if !player::is_for(response, id) {
        return Err(Failure::Delivery("a different video was returned".into()));
    }
    match Playability::of(response) {
        Playability::Ok => Ok(()),
        playability => Err(Failure::Refused(playability)),
    }
}

/// Like [`attempt`], but leaves a kept reply to it: whoever wants the picture
/// may want the sound next.
async fn attempt_video(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    id: &str,
    visitor: Option<String>,
    max_height: Option<u32>,
) -> Result<VideoSource, Failure> {
    let response = ask(shared, provider, profile, id, visitor).await?;
    let ready_at = Instant::now() + player::ad_delay(&response);
    playable(&response, id)?;
    let formats = player::video_formats(provider, &response);
    if player::is_live(&response) || formats.is_empty() {
        let (address, playlist) = master(shared, provider, profile, &response).await?;
        let mut media = MediaSource::progressive(provider, String::from(address));
        media.delivery = Delivery::Hls;
        media.headers = vec![("User-Agent".into(), profile.user_agent.into())];
        media.expires_at = player::expiry(&media.url);
        let all = picture::variants(&playlist, &media);
        let video = picture::best(all, max_height, |video| video).ok_or_else(no_manifest)?;
        let address = Url::parse(&video.url).map_err(|_| no_manifest())?;
        newest_segment(shared, provider, profile, &address).await?;
        return Ok(video);
    }
    let (format, picture) = picture::best(formats, max_height, |(_, video)| video)
        .ok_or_else(|| Failure::Delivery("no video formats".into()))?;
    let media = proven(shared, provider, profile, &format, ready_at).await?;
    Ok(VideoSource {
        url: media.url,
        headers: media.headers,
        expires_at: media.expires_at,
        content_length: media.content_length,
        ..picture
    })
}

/// The formats that differ from `chosen` only in being smaller.
fn smaller<'a>(
    chosen: &'a Format,
    formats: &'a [Format],
) -> impl Iterator<Item = (&'a Format, u32)> {
    formats.iter().filter_map(move |f| {
        let bitrate = f.bitrate?;
        let same = (f.codec, f.container, f.original, f.drc)
            == (chosen.codec, chosen.container, chosen.original, chosen.drc);
        (same && bitrate < chosen.bitrate?).then_some((f, bitrate))
    })
}

/// Addresses of the smaller formats. One with a signature of its own is left
/// out: solving it would cost every track more than it could save a few.
async fn lighter(
    shared: &Shared,
    provider: ProviderId,
    chosen: &Format,
    formats: &[Format],
) -> Vec<Rendition> {
    let mut found = Vec::new();
    for (format, bitrate_bps) in smaller(chosen, formats) {
        let (Some(url), None) = (&format.url, &format.cipher) else {
            continue;
        };
        // All formats of a reply carry one throttling challenge, which the
        // chosen format has just had solved.
        if throttling(url) != chosen.url.as_deref().and_then(throttling) {
            continue;
        }
        if let Ok(url) = shared.unlock(provider, Some(url), None).await {
            found.push(Rendition {
                url: url.into(),
                bitrate_bps,
                content_length: format.content_length,
            });
        }
    }
    found
}

/// The throttling challenge of a stream address.
fn throttling(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let mut pairs = url.query_pairs();
    let (_, value) = pairs.find(|(key, _)| key == "n")?;
    Some(value.into_owned())
}

/// [`progressive`], once more where a challenge had been answered wrongly.
async fn proven(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    format: &Format,
    ready_at: Instant,
) -> Result<MediaSource, Failure> {
    let result = progressive(shared, provider, profile, format, ready_at).await;
    if let Err(Failure::Withheld(_)) = &result {
        let (url, cipher) = (format.url.as_deref(), format.cipher.as_deref());
        match shared.was_mistaken(provider, url, cipher).await {
            Ok(true) => return progressive(shared, provider, profile, format, ready_at).await,
            Ok(false) => {}
            Err(error) => tracing::debug!(%error, "the player could not be checked"),
        }
    }
    result
}

async fn progressive(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    format: &Format,
    ready_at: Instant,
) -> Result<MediaSource, Failure> {
    let url = shared
        .unlock(provider, format.url.as_deref(), format.cipher.as_deref())
        .await?;
    tokio::time::sleep_until(ready_at).await;

    // Some clients serve the first range and refuse later ones, so both ends
    // of the resource must answer.
    let ends = both_ends(format.content_length, |start, end| {
        probe(shared, provider, profile, &url, start, end)
    });
    let (head, length) = ends.await?;
    if !head.partial {
        return Err(Failure::Delivery("stream ignores range requests".into()));
    }

    let mut source = MediaSource::progressive(provider, String::from(url));
    source.headers = vec![("User-Agent".into(), profile.user_agent.into())];
    source.expires_at = player::expiry(&source.url);
    source.container = format.container;
    source.codec = format.codec;
    source.bitrate_bps = format.bitrate;
    source.sample_rate = format.sample_rate;
    source.content_length = length;
    Ok(source)
}

/// Reads the start and the end, at once when the length is known.
async fn both_ends<R: Future<Output = Result<Probe, Failure>>>(
    known: Option<u64>,
    read: impl Fn(u64, u64) -> R,
) -> Result<(Probe, Option<u64>), Failure> {
    let head = read(0, PROBE_BYTES - 1);
    let tail = |length: u64| read(length - PROBE_BYTES, length - 1);
    let long = |length: &u64| *length > PROBE_BYTES;
    if let Some(length) = known.filter(long) {
        let (head, _) = tokio::try_join!(head, tail(length))?;
        return Ok((head, known));
    }
    let head = head.await?;
    let length = known.or(head.total);
    if let Some(length) = length.filter(long) {
        tail(length).await?;
    }
    Ok((head, length))
}

struct Probe {
    partial: bool,
    total: Option<u64>,
    first_byte: u8,
}

/// Reads the first chunk of a small ranged request.
async fn probe(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    url: &Url,
    start: u64,
    end: u64,
) -> Result<Probe, Failure> {
    let request = shared
        .http
        .get(url.as_str())
        .header(USER_AGENT, profile.user_agent)
        .header(RANGE, format!("bytes={start}-{end}"));
    let mut response = shared
        .http
        .send_media(provider, request)
        .await
        .map_err(|error| {
            // A refused stream address is a delivery problem of this client, not a
            // statement about the item.
            match error {
                Error::AccessDenied { .. } | Error::NotFound(_) => {
                    Failure::Withheld(format!("stream probe refused: {error}"))
                }
                other => Failure::Transport(other),
            }
        })?;
    let partial = response.status() == StatusCode::PARTIAL_CONTENT;
    let total = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit_once('/'))
        .and_then(|(_, total)| total.parse().ok());
    let first_byte = tokio::time::timeout(shared.http.timeout(), response.chunk())
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(Error::from_http)?
        .and_then(|chunk| chunk.first().copied())
        .ok_or_else(|| Failure::Delivery("stream delivered no bytes".into()))?;
    Ok(Probe {
        partial,
        total,
        first_byte,
    })
}

async fn fetch_playlist(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    url: &Url,
) -> Result<String> {
    shared
        .http
        .text(
            provider,
            shared
                .http
                .get(url.as_str())
                .header(USER_AGENT, profile.user_agent),
        )
        .await
}

fn no_manifest() -> Failure {
    Failure::Delivery("no formats or HLS manifest".into())
}

/// The playlist of all renditions, and where it is.
async fn master(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    response: &Value,
) -> Result<(Url, String), Failure> {
    let mut manifest = player::hls_manifest(response)
        .and_then(|m| Url::parse(m).ok())
        .filter(|m| m.scheme() == "https")
        .ok_or_else(no_manifest)?;
    if profile.needs_player {
        let n = manifest.path_segments().and_then(|mut segments| {
            segments.find(|s| *s == "n")?;
            segments.next().map(str::to_owned)
        });
        if let Some(n) = n {
            let script = shared.player(provider).await?;
            let challenge = Challenge {
                signature: None,
                n: Some(n.clone()),
            };
            if let Some(solved) = shared.solve(provider, &script, challenge).await?.n {
                let path = manifest
                    .path()
                    .replace(&format!("/n/{n}/"), &format!("/n/{solved}/"));
                manifest.set_path(&path);
            }
        }
    }
    let playlist = fetch_playlist(shared, provider, profile, &manifest).await?;
    Ok((manifest, playlist))
}

/// Proves that what a media playlist names is delivered.
async fn newest_segment(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    media: &Url,
) -> Result<Probe, Failure> {
    let playlist = fetch_playlist(shared, provider, profile, media).await?;
    let segment = player::last_segment(&playlist, media)
        .ok_or_else(|| Failure::Delivery("empty HLS playlist".into()))?;
    probe(shared, provider, profile, &segment, 0, PROBE_BYTES - 1).await
}

/// Live streams are delivered as HLS.
async fn live(
    shared: &Shared,
    provider: ProviderId,
    profile: &Profile,
    response: &Value,
) -> Result<MediaSource, Failure> {
    let (manifest, master) = master(shared, provider, profile, response).await?;
    let media = player::hls_audio(&master, &manifest).ok_or_else(no_manifest)?;
    let probe = newest_segment(shared, provider, profile, &media).await?;

    let mut source = MediaSource::progressive(provider, String::from(media));
    source.delivery = Delivery::Hls;
    source.headers = vec![("User-Agent".into(), profile.user_agent.into())];
    source.expires_at = player::expiry(&source.url);
    source.codec = Codec::Aac;
    source.container = match probe.first_byte {
        // MPEG-TS sync byte, or an ID3 tag in front of packed ADTS audio.
        0x47 => Container::MpegTs,
        b'I' => Container::Aac,
        _ => Container::Unknown,
    };
    source.seekable = false;
    Ok(source)
}

/// Upper bound for the whole rotation, including advertisement waits.
pub(super) const RESOLVE_BUDGET: Duration = Duration::from_secs(45);

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDER: ProviderId = ProviderId::YouTube;

    #[test]
    fn only_smaller_formats_of_the_same_kind_are_lighter() {
        let format = |itag, codec, bitrate, original| Format {
            itag,
            container: Container::WebM,
            codec,
            bitrate,
            sample_rate: None,
            content_length: None,
            url: None,
            cipher: None,
            original,
            drc: false,
        };
        let formats = [
            format(251, Codec::Opus, Some(130_000), true),
            format(250, Codec::Opus, Some(70_000), true),
            format(249, Codec::Opus, Some(50_000), true),
            format(1, Codec::Opus, None, true),
            format(2, Codec::Vorbis, Some(60_000), true),
            // A dub.
            format(3, Codec::Opus, Some(60_000), false),
        ];
        let found: Vec<u64> = smaller(&formats[0], &formats)
            .map(|(f, _)| f.itag)
            .collect();
        assert_eq!(found, [250, 249]);
        assert_eq!(smaller(&formats[2], &formats).count(), 0);
        assert_eq!(
            throttling("https://r1.example.com/videoplayback?a=1&n=xyz").as_deref(),
            Some("xyz")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn both_ends_are_read_at_once_when_the_length_is_known() {
        let read = async |known, total, refused: Option<u64>| {
            let began = Instant::now();
            let asked = std::cell::RefCell::new(Vec::new());
            let ends = both_ends(known, |start, end| {
                asked.borrow_mut().push((start, end));
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    if refused == Some(start) {
                        return Err(Failure::Withheld("refused".into()));
                    }
                    Ok(Probe {
                        partial: true,
                        total,
                        first_byte: 0,
                    })
                }
            });
            let length = ends.await.map(|(_, length)| length).ok();
            (length, asked.into_inner(), began.elapsed().as_millis())
        };
        let size = PROBE_BYTES * 10;
        let both = vec![(0, PROBE_BYTES - 1), (size - PROBE_BYTES, size - 1)];
        assert_eq!(
            read(Some(size), None, None).await,
            (Some(Some(size)), both.clone(), 50)
        );
        // Only the first answer tells it here.
        assert_eq!(
            read(None, Some(size), None).await,
            (Some(Some(size)), both.clone(), 100)
        );
        let small = vec![(0, PROBE_BYTES - 1)];
        assert_eq!(read(Some(9), None, None).await, (Some(Some(9)), small, 50));
        for end in [0, size - PROBE_BYTES] {
            assert_eq!(read(Some(size), None, Some(end)).await.0, None);
        }
    }

    #[tokio::test]
    async fn a_visitor_from_whom_streams_are_withheld_is_replaced() {
        use std::cell::{Cell, RefCell};
        // Visitors are numbered; `good` is the first that gets whole streams.
        let run = async |good: usize, failure: fn() -> Failure| {
            let current = Cell::new(0);
            let asked = RefCell::new(Vec::new());
            let result = with_visitors(
                VISITORS,
                || async { Some(current.get().to_string()) },
                |used| {
                    assert_eq!(used, current.get().to_string());
                    current.set(current.get() + 1);
                    async {}
                },
                |visitor| {
                    let visitor: usize = visitor.unwrap().parse().unwrap();
                    asked.borrow_mut().push(visitor);
                    async move {
                        if visitor < good {
                            return Err(failure());
                        }
                        Ok(visitor)
                    }
                },
            )
            .await;
            (result.ok(), asked.into_inner())
        };
        let withheld = || Failure::Withheld("403".into());
        assert_eq!(run(0, withheld).await, (Some(0), vec![0]));
        assert_eq!(run(2, withheld).await, (Some(2), vec![0, 1, 2]));
        assert_eq!(run(9, withheld).await, (None, vec![0, 1, 2]));
        // Another visitor would not change these.
        let missing = || Failure::Refused(Playability::Missing("gone".into()));
        assert_eq!(run(9, missing).await, (None, vec![0]));
    }

    #[test]
    fn transient_causes_outrank_restrictions() {
        let mut failures = Failures::default();
        failures.record(
            PROVIDER,
            Failure::Refused(Playability::Missing("gone".into())),
        );
        failures.record(PROVIDER, Failure::Transport(Error::Timeout));
        assert!(matches!(failures.into_error(PROVIDER), Error::Timeout));

        let mut failures = Failures::default();
        failures.record(
            PROVIDER,
            Failure::Refused(Playability::Unplayable("kids".into())),
        );
        failures.record(PROVIDER, Failure::Refused(Playability::AgeRestricted));
        let error = failures.into_error(PROVIDER);
        assert!(matches!(error, Error::AccessDenied { .. }));
        assert!(error.is_cacheable_negative());

        let mut failures = Failures::default();
        failures.record(PROVIDER, Failure::Delivery("403".into()));
        failures.record(PROVIDER, Failure::Refused(Playability::AgeRestricted));
        assert!(matches!(
            failures.into_error(PROVIDER),
            Error::Unavailable { .. }
        ));
    }
}
