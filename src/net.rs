//! Shared HTTP access with SSRF protection and bounded response bodies.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, SemaphorePermit};

use crate::config::{ClientTuning, RequestRates};
use crate::limit::Limiter;
use crate::metrics::{RequestCounts, Traffic};
use url::{Host, Url};

use crate::error::{Error, Result};
use crate::types::ProviderId;

const MAX_REDIRECTS: usize = 5;

/// The text of a header. Some servers put a name there in plain UTF-8, which
/// `HeaderValue::to_str` refuses.
#[cfg(any(feature = "direct", feature = "gdrive"))]
pub(crate) fn header_text(value: &reqwest::header::HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

/// True for globally routable unicast addresses only.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || a == 10
        || a == 127
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let seg = ip.segments();
    // Only global unicast 2000::/3 is allowed, minus tunnelling and
    // documentation ranges that can embed private IPv4 destinations.
    (seg[0] & 0xe000) == 0x2000
        && !(seg[0] == 0x2001 && seg[1] == 0x0db8)
        && !(seg[0] == 0x2001 && seg[1] == 0x0000)
        && seg[0] != 0x2002
        && seg[0] != 0x3fff
}

/// Validates scheme and literal hosts. Domain names are checked again by the
/// DNS resolver at connection time, so rebinding cannot bypass the policy.
pub fn validate_url(url: &Url, allow_private: bool) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Blocked(format!("scheme `{}`", url.scheme())));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Blocked("credentials in URL".into()));
    }
    let Some(host) = url.host() else {
        return Err(Error::Blocked("missing host".into()));
    };
    if allow_private {
        return Ok(());
    }
    let ok = match host {
        Host::Ipv4(ip) => is_public_v4(ip),
        Host::Ipv6(ip) => is_public_v6(ip),
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain.contains('.')
                && ![".localhost", ".local", ".internal", ".home.arpa"]
                    .iter()
                    .any(|suffix| domain.ends_with(suffix))
        }
    };
    if ok {
        Ok(())
    } else {
        Err(Error::Blocked("non-public destination".into()))
    }
}

/// DNS resolver that refuses to hand out non-public addresses.
#[derive(Debug, Clone, Copy)]
struct PublicResolver {
    allow_private: bool,
}

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|addr| allow_private || is_public_ip(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err("destination resolves to no public address".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Install the TLS provider unless the host already installed one: Graviola
/// where the CPU has the features it needs, otherwise aws-lc-rs. Both offer
/// post-quantum key exchange.
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // A concurrent install is fine; either way a provider exists.
        let _ = crypto_provider(graviola_supported()).install_default();
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn graviola_supported() -> bool {
    graviola::util::is_cpu_supported()
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn graviola_supported() -> bool {
    false
}

fn crypto_provider(graviola: bool) -> rustls::crypto::CryptoProvider {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    if graviola {
        return rustls_graviola::default_provider();
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = graviola;
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Builds a client that only reaches public addresses, for hosts that fetch
/// the media themselves.
#[cfg(feature = "http-client")]
pub fn guarded_client_builder(allow_private: bool) -> reqwest::ClientBuilder {
    client_builder(allow_private)
}

pub(crate) fn client_builder(allow_private: bool) -> reqwest::ClientBuilder {
    ensure_crypto_provider();
    let redirect = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if validate_url(attempt.url(), allow_private).is_err() {
            attempt.error("redirect blocked by URL policy")
        } else {
            attempt.follow()
        }
    });
    let mut builder = reqwest::Client::builder()
        .redirect(redirect)
        .dns_resolver(Arc::new(PublicResolver { allow_private }))
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(POOL_IDLE)
        // Every request to a server shares one connection with HTTP/2. One that
        // died was given each of them until the system noticed, minutes later.
        .http2_keep_alive_interval(SILENCE)
        .http2_keep_alive_timeout(NO_PONG);
    if !allow_private {
        // A system proxy would resolve names itself and bypass the guard.
        builder = builder.no_proxy();
    }
    builder
}

/// Silence during a request after which the server is asked for a sign of life,
/// and how long that may take. Together less than a request may.
const SILENCE: Duration = Duration::from_secs(4);
const NO_PONG: Duration = Duration::from_secs(3);
/// How long a connection nobody uses is kept.
pub(crate) const POOL_IDLE: Duration = Duration::from_secs(30);
/// How often [`Resonare::warm_up`](crate::Resonare::warm_up) has to be called
/// for the connections of the next lookup to stay open.
pub const WARM_UP_EVERY: Duration = Duration::from_secs(20);
/// All response bodies together, whatever the number of requests.
const BODY_BUDGET_KIB: usize = 32 * 1024;
/// How long a body waits for room in that budget.
const BODY_WAIT: Duration = Duration::from_secs(2);

/// A request's place in the concurrency limit, for as long as it is held.
pub(crate) struct Place {
    _share: OwnedSemaphorePermit,
    _permit: OwnedSemaphorePermit,
}

/// A small, cloneable HTTP facade shared by all providers.
#[cfg_attr(
    not(all(feature = "all-providers", feature = "lyrics")),
    allow(
        dead_code,
        reason = "a build with few providers needs only some of these"
    )
)]
#[derive(Debug, Clone)]
pub struct Http {
    client: reqwest::Client,
    permits: Arc<Semaphore>,
    /// The part of `permits` one provider may hold, for each of them.
    shares: Arc<[Arc<Semaphore>; ProviderId::EVERY.len()]>,
    traffic: Arc<Traffic>,
    limiter: Arc<Limiter>,
    /// KiB of response bodies that may be held at once, by all requests.
    bytes: Arc<Semaphore>,
    max_body: usize,
    timeout: Duration,
    allow_private: bool,
}

#[cfg_attr(
    not(all(feature = "all-providers", feature = "lyrics")),
    allow(
        dead_code,
        reason = "a build with few providers needs only some of these"
    )
)]
impl Http {
    #[cfg(test)]
    pub(crate) fn new(
        timeout: Duration,
        max_concurrent: usize,
        max_body: usize,
        allow_private: bool,
    ) -> Result<Self> {
        Self::tuned(
            timeout,
            max_concurrent,
            max_body,
            allow_private,
            &RequestRates::default(),
            None,
        )
    }

    pub(crate) fn tuned(
        timeout: Duration,
        max_concurrent: usize,
        max_body: usize,
        allow_private: bool,
        rates: &RequestRates,
        tuning: Option<&ClientTuning>,
    ) -> Result<Self> {
        let mut builder = client_builder(allow_private);
        if let Some(tuning) = tuning {
            builder = tuning.apply(builder);
        }
        let places = max_concurrent.max(1);
        // A quarter stays free of any one provider, so that one which hangs
        // does not keep the others waiting until they seem to fail as well.
        let share = places - places / 4;
        Ok(Self {
            client: builder.build().map_err(Error::from_http)?,
            permits: Arc::new(Semaphore::new(places)),
            shares: Arc::new(ProviderId::EVERY.map(|_| Arc::new(Semaphore::new(share)))),
            traffic: Arc::default(),
            limiter: Arc::new(Limiter::new(rates)),
            bytes: Arc::new(Semaphore::new(BODY_BUDGET_KIB.max(max_body.div_ceil(1024)))),
            max_body,
            timeout,
            allow_private,
        })
    }

    /// Requests this client and its clones have sent for a provider.
    pub(crate) fn request_counts(&self, provider: ProviderId) -> RequestCounts {
        self.traffic.snapshot(provider)
    }

    /// The underlying client, to share its connections.
    #[cfg(feature = "http-client")]
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub(crate) fn raw(&self) -> &reqwest::Client {
        &self.client
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn get(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.client.get(url.as_ref())
    }

    pub(crate) fn post(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.client.post(url.as_ref())
    }

    /// Opens a connection to the server of `url`, or keeps the one there is
    /// from being closed. One that has died is found here, and not by the next
    /// lookup. Whatever the server answers will do.
    pub(crate) async fn keep_open(&self, url: &str) -> Result<()> {
        let url = self
            .check_url(url)?
            .join("/generate_204")
            .map_err(|_| Error::Blocked("invalid URL".into()))?;
        let request = self.client.head(url).timeout(self.timeout);
        request.send().await.map(drop).map_err(Error::from_http)
    }

    /// The body of a link that came from a user, at most `limit` bytes. The
    /// address has to be public, also after redirects.
    pub async fn fetch(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        self.check_url(url)?;
        self.download(ProviderId::Direct, self.get(url), limit)
            .await
    }

    pub(crate) fn check_url(&self, url: &str) -> Result<Url> {
        let parsed = Url::parse(url).map_err(|_| Error::Blocked("invalid URL".into()))?;
        validate_url(&parsed, self.allow_private)?;
        Ok(parsed)
    }

    /// Sends a request under the concurrency limit and timeout and maps the
    /// common status codes. The body is not read.
    pub(crate) async fn send(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        self.dispatch(provider, request)
            .await
            .map(|(response, _)| response)
    }

    /// [`send`](Self::send) to an address of a single item's audio. A delivery
    /// server that asks for fewer requests speaks for itself, not for the
    /// provider, whose other items may be on another one.
    pub(crate) async fn send_media(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        self.dispatch_as(provider, request, false)
            .await
            .map(|(response, _)| response)
    }

    /// [`send`](Self::send), keeping the request's place in the concurrency
    /// limit for as long as the caller holds it.
    pub(crate) async fn dispatch(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<(reqwest::Response, Place)> {
        self.dispatch_as(provider, request, provider.is_one_service())
            .await
    }

    async fn dispatch_as(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
        speaks_for_provider: bool,
    ) -> Result<(reqwest::Response, Place)> {
        let request = request
            .timeout(self.timeout)
            .build()
            .map_err(Error::from_http)?;
        validate_url(request.url(), self.allow_private)?;
        // Before the concurrency permit, so a paced provider holds none.
        self.limiter
            .turn(provider)
            .await
            .map_err(|left| Error::RateLimited {
                provider,
                retry_after: Some(left),
            })?;
        let closed = |_| Error::unavailable(provider, "client closed");
        let share = self.shares[provider as usize].clone();
        let place = Place {
            _share: share.acquire_owned().await.map_err(closed)?,
            _permit: self.permits.clone().acquire_owned().await.map_err(closed)?,
        };
        // A request ahead of this one may have been told to back off.
        if let Some(left) = self.limiter.held(provider) {
            return Err(Error::RateLimited {
                provider,
                retry_after: Some(left),
            });
        }
        let counters = self.traffic.slot(provider);
        counters.requests.add();
        let response = self
            .client
            .execute(request)
            .await
            .inspect_err(|_| counters.unreachable.add())
            .map_err(Error::from_http)?;
        let status = response.status();
        if status.is_success() {
            return Ok((response, place));
        }
        counters.rejected.add();
        if status.as_u16() == 429 {
            counters.throttled.add();
        }
        let error = match status.as_u16() {
            401 => Error::auth(provider, "HTTP 401"),
            403 => Error::denied(provider, "HTTP 403"),
            404 | 410 => Error::NotFound(format!("{provider}: HTTP {}", status.as_u16())),
            429 => Error::RateLimited {
                provider,
                retry_after: response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse().ok())
                    .map(Duration::from_secs),
            },
            code => Error::unavailable(provider, format!("HTTP {code}")),
        };
        if let Error::RateLimited {
            retry_after: Some(after),
            ..
        } = &error
            && speaks_for_provider
        {
            self.limiter.hold(provider, *after);
        }
        Err(error)
    }

    /// Reads a body, failing as soon as it exceeds the configured maximum.
    pub(crate) async fn read_body(&self, response: reqwest::Response) -> Result<Vec<u8>> {
        let (body, _held) = self.read_within(response, self.max_body).await?;
        Ok(body)
    }

    /// A file of at most `limit` bytes, under the same admission as every
    /// provider request.
    pub(crate) async fn download(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let (response, _permit) = self.dispatch(provider, request).await?;
        let (body, _held) = self.read_within(response, limit).await?;
        Ok(body)
    }

    /// The body, and its share of the byte budget for as long as it is held.
    async fn read_within(
        &self,
        response: reqwest::Response,
        limit: usize,
    ) -> Result<(Vec<u8>, Option<SemaphorePermit<'_>>)> {
        self.read_until(response, None, limit, |_| false).await
    }

    /// The same, but no longer than until there is `enough` of it. What is left
    /// is read in the background, and keeps the `place` for as long.
    async fn read_until(
        &self,
        response: reqwest::Response,
        place: Option<Place>,
        limit: usize,
        mut enough: impl FnMut(&[u8]) -> bool,
    ) -> Result<(Vec<u8>, Option<SemaphorePermit<'_>>)> {
        let too_big = || Error::LimitExceeded(format!("response larger than {limit}"));
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(too_big());
        }
        let mut body = Vec::new();
        let mut held: Option<SemaphorePermit<'_>> = None;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(Error::from_http)?;
            if chunk.len() > limit - body.len() {
                return Err(too_big());
            }
            let total = (body.len() + chunk.len()).div_ceil(1024);
            let have = held.as_ref().map_or(0, SemaphorePermit::num_permits);
            if let Some(more) = u32::try_from(total - have).ok().filter(|more| *more > 0) {
                // Bounded, so that partial bodies cannot wait on each other
                // for ever.
                let permit = tokio::time::timeout(BODY_WAIT, self.bytes.acquire_many(more))
                    .await
                    .ok()
                    .and_then(std::result::Result::ok)
                    .ok_or_else(|| {
                        Error::LimitExceeded("too many large responses at once".into())
                    })?;
                match &mut held {
                    Some(held) => held.merge(permit),
                    None => held = Some(permit),
                }
            }
            body.extend_from_slice(&chunk);
            if enough(&body) {
                // Read to its end, the connection serves the next request.
                let mut left = limit - body.len();
                tokio::spawn(async move {
                    let _place = place;
                    while let Some(Ok(chunk)) = stream.next().await
                        && chunk.len() <= left
                    {
                        left -= chunk.len();
                    }
                });
                break;
            }
        }
        Ok((body, held))
    }

    /// A page as far as it holds the values of all these attributes. One that
    /// lacks any of them is read whole.
    pub(crate) async fn text_with(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
        attributes: &[&str],
    ) -> Result<String> {
        let (response, place) = self.dispatch(provider, request).await?;
        let mut missing: Vec<Attribute> = attributes.iter().copied().map(Attribute::new).collect();
        let (body, _held) = self
            .read_until(response, Some(place), self.max_body, |body| {
                missing.retain_mut(|attribute| !attribute.ended(body));
                missing.is_empty()
            })
            .await?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    pub(crate) async fn text(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<String> {
        let (_, text) = self.text_with_headers(provider, request).await?;
        Ok(text)
    }

    pub(crate) async fn text_with_headers(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<(HeaderMap, String)> {
        // The permit bounds the bodies in memory, not only the requests.
        let (mut response, _permit) = self.dispatch(provider, request).await?;
        let headers = std::mem::take(response.headers_mut());
        let (body, _held) = self.read_within(response, self.max_body).await?;
        Ok((headers, String::from_utf8_lossy(&body).into_owned()))
    }

    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        provider: ProviderId,
        request: reqwest::RequestBuilder,
    ) -> Result<T> {
        let (response, _permit) = self.dispatch(provider, request).await?;
        let (body, _held) = self.read_within(response, self.max_body).await?;
        serde_json::from_slice(&body)
            .map_err(|e| Error::parse(provider, format!("invalid JSON: {e}")))
    }
}

/// Looks for `name="value"` in a page that is still arriving.
struct Attribute {
    /// What comes next: the name, then the end of the value.
    awaited: Vec<u8>,
    begun: bool,
    /// Where to go on looking.
    from: usize,
}

impl Attribute {
    fn new(name: &str) -> Self {
        Self {
            awaited: format!("{name}=\"").into_bytes(),
            begun: false,
            from: 0,
        }
    }

    fn ended(&mut self, page: &[u8]) -> bool {
        loop {
            let unread = &page[self.from..];
            let found = unread
                .windows(self.awaited.len())
                .position(|bytes| bytes == self.awaited);
            let Some(at) = found else {
                // The rest of it may be in the next chunk.
                self.from += (unread.len() + 1).saturating_sub(self.awaited.len());
                return false;
            };
            if self.begun {
                return true;
            }
            self.from += at + self.awaited.len();
            self.awaited = vec![b'"'];
            self.begun = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn an_attribute_is_found_however_the_page_arrives() {
        let page = br#"<a data-x="1" data-xy="{&quot;}" data-x="2">"#;
        let ends = |name: &str, step: usize| {
            let mut attribute = Attribute::new(name);
            (1..=page.len())
                .filter(|end| end % step == 0 || *end == page.len())
                .find(|end| attribute.ended(&page[..*end]))
        };
        assert_eq!(ends("data-x", 1), Some(13));
        assert_eq!(ends("data-xy", 1), Some(32));
        assert_eq!(ends("data-xy", 5), Some(35));
        assert_eq!(ends("data-xy", 1000), Some(page.len()));
        assert_eq!(ends("data-z", 1), None);
    }

    /// Sends the first part of a page at once and the rest when `rest` allows.
    async fn slow_page(first: &'static str, rest: Arc<Semaphore>) -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let rest = rest.clone();
                tokio::spawn(async move {
                    let mut buffer = [0; 4096];
                    while socket.read(&mut buffer).await.is_ok_and(|n| n > 0) {
                        let length = first.len() + 4;
                        let page =
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{first}");
                        socket.write_all(page.as_bytes()).await.unwrap();
                        rest.acquire().await.unwrap().forget();
                        socket.write_all(b"rest").await.unwrap();
                    }
                });
            }
        });
        (url, connections)
    }

    #[tokio::test]
    async fn a_page_is_used_as_soon_as_it_says_enough() {
        let page = r#"<a data-x="1" data-y="2">"#;
        let rest = Arc::new(Semaphore::new(0));
        let (url, connections) = slow_page(page, rest.clone()).await;
        let http = Http::new(Duration::from_secs(5), 4, 8192, true).unwrap();
        let ask = |names| http.text_with(ProviderId::Direct, http.get(url.as_str()), names);
        assert_eq!(ask(&["data-y", "data-x"]).await.unwrap(), page);
        rest.add_permits(1000);
        let whole = ask(&["data-x", "data-z"]).await.unwrap();
        assert_eq!(whole, format!("{page}rest"));
        // What is left of a page is read all the same, which keeps its
        // connection for the next one.
        let before = connections.load(Ordering::SeqCst);
        for _ in 0..50 {
            assert_eq!(ask(&["data-x"]).await.unwrap()[..page.len()], *page);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(connections.load(Ordering::SeqCst) - before < 25);
    }

    #[tokio::test]
    async fn the_rest_of_a_page_counts_as_a_request() {
        let page = r#"<a data-x="1">"#;
        let rest = Arc::new(Semaphore::new(0));
        let (url, _) = slow_page(page, rest.clone()).await;
        let http = Http::new(Duration::from_secs(5), 1, 8192, true).unwrap();
        let ask = || http.text_with(ProviderId::Direct, http.get(url.as_str()), &["data-x"]);
        assert_eq!(ask().await.unwrap(), page);
        // The first is still being read, and there is one place.
        let wait = Duration::from_millis(200);
        assert!(tokio::time::timeout(wait, ask()).await.is_err());
        rest.add_permits(1);
        assert_eq!(ask().await.unwrap(), page);
    }

    #[test]
    fn both_providers_prefer_post_quantum_key_exchange() {
        for graviola in [true, false] {
            let groups = crypto_provider(graviola).kx_groups;
            assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
        }
    }

    #[test]
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn graviola_is_chosen_only_when_the_cpu_supports_it() {
        let chosen = |graviola| format!("{:?}", crypto_provider(graviola).secure_random);
        assert!(chosen(true).contains("RngProvider"), "{}", chosen(true));
        assert!(!chosen(false).contains("RngProvider"), "{}", chosen(false));
    }

    use super::*;

    fn blocked(url: &str) -> bool {
        validate_url(&Url::parse(url).unwrap(), false).is_err()
    }

    #[tokio::test]
    async fn bodies_share_one_byte_budget() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let _ = socket.read(&mut [0; 2048]);
                    let _ = socket.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
                    );
                    let _ = socket.write_all(&[b'a'; 4096]);
                });
            }
        });
        let http = Http::new(Duration::from_secs(5), 4, 8192, true).unwrap();
        // All but 2 KiB of the budget is taken by other bodies.
        let others = u32::try_from(http.bytes.available_permits() - 2).unwrap();
        let others = http.bytes.acquire_many(others).await.unwrap();
        let get = || http.download(ProviderId::Direct, http.get(url.as_str()), 8192);
        assert!(matches!(get().await, Err(Error::LimitExceeded(_))));
        drop(others);
        assert_eq!(get().await.unwrap().len(), 4096);
    }

    #[tokio::test]
    async fn a_hold_placed_while_queued_for_a_place_is_obeyed() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let _ = socket.read(&mut [0; 2048]);
                std::thread::sleep(Duration::from_millis(400));
                let _ = socket.write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 30\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let http = Http::new(Duration::from_secs(5), 1, 16, true).unwrap();
        let get = || {
            let (http, url) = (http.clone(), url.clone());
            tokio::spawn(async move { http.text(ProviderId::Bilibili, http.get(url)).await })
        };
        let (first, second) = (get(), get());
        assert!(first.await.unwrap().is_err());
        assert!(second.await.unwrap().is_err());
        assert_eq!(http.request_counts(ProviderId::Bilibili).requests, 1);
    }

    #[tokio::test]
    async fn one_server_asking_for_silence_does_not_silence_direct_links() {
        use std::io::{Read as _, Write as _};

        let serve = |answer: &'static [u8]| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for mut socket in listener.incoming().flatten() {
                    let _ = socket.read(&mut [0; 2048]);
                    let _ = socket.write_all(answer);
                }
            });
            url
        };
        let busy = serve(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 300\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let other = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let http = Http::new(Duration::from_secs(5), 4, 16, true).unwrap();
        let get = |url: &str| http.text(ProviderId::Direct, http.get(url));
        assert!(matches!(get(&busy).await, Err(Error::RateLimited { .. })));
        assert_eq!(get(&other).await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_provider_that_hangs_leaves_room_for_the_others() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut silent = Vec::new();
            for mut socket in listener.incoming().flatten() {
                let mut head = [0; 2048];
                let read = socket.read(&mut head).unwrap_or(0);
                if head[..read].starts_with(b"GET /hang") {
                    silent.push(socket);
                    continue;
                }
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        let http = Http::new(Duration::from_secs(5), 4, 16, true).unwrap();
        let hanging: Vec<_> = (0..8)
            .map(|_| {
                let (http, url) = (http.clone(), format!("{url}/hang"));
                tokio::spawn(async move { http.text(ProviderId::Bilibili, http.get(url)).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let other = http.text(ProviderId::Deezer, http.get(format!("{url}/api")));
        let other = tokio::time::timeout(Duration::from_secs(2), other).await;
        assert_eq!(other.unwrap().unwrap(), "ok");
        hanging.iter().for_each(tokio::task::JoinHandle::abort);
    }

    #[tokio::test]
    async fn a_busy_delivery_server_does_not_silence_its_provider() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let mut head = [0; 2048];
                let read = socket.read(&mut head).unwrap_or(0);
                let answer: &[u8] = match head[..read].starts_with(b"GET /media") {
                    true => b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 300\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    false => b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                };
                let _ = socket.write_all(answer);
            }
        });
        let http = Http::new(Duration::from_secs(5), 4, 16, true).unwrap();
        let media = http.get(format!("{url}/media"));
        let refused = http.send_media(ProviderId::Bilibili, media).await;
        assert!(matches!(refused, Err(Error::RateLimited { .. })));
        let api = http.text(ProviderId::Bilibili, http.get(format!("{url}/api")));
        assert_eq!(api.await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_request_keeps_its_place_until_the_body_is_read() {
        use std::io::{Read as _, Write as _};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ = socket.read(&mut [0; 2048]);
                    let _ = socket.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n",
                    );
                    std::thread::sleep(Duration::from_millis(600));
                    let _ = socket.write_all(b"ok");
                });
            }
        });
        let http = Http::new(Duration::from_secs(5), 1, 16, true).unwrap();
        let get = || {
            let (http, url) = (http.clone(), url.clone());
            tokio::spawn(async move { http.text(ProviderId::Direct, http.get(url)).await })
        };
        let (first, second) = (get(), get());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "the second request must wait"
        );
        assert_eq!(first.await.unwrap().unwrap(), "ok");
        assert_eq!(second.await.unwrap().unwrap(), "ok");
    }

    #[test]
    fn rejects_private_and_special_destinations() {
        for url in [
            "http://127.0.0.1/a",
            "http://2130706433/a",
            "http://0x7f.1/a",
            "http://10.0.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[fc00::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[64:ff9b::7f00:1]/",
            "http://localhost/",
            "http://printer.local/",
            "http://user:pw@example.com/",
            "file:///etc/passwd",
            "ftp://example.com/",
        ] {
            assert!(blocked(url), "{url} must be blocked");
        }
        for url in [
            "https://example.com/a.mp3",
            "http://93.184.216.34/",
            "https://[2606:4700::1111]/",
        ] {
            assert!(!blocked(url), "{url} must be allowed");
        }
    }

    #[tokio::test]
    async fn names_resolving_to_loopback_are_refused() {
        let http = Http::new(Duration::from_secs(2), 1, 16, false).unwrap();
        // `localtest.me` style names are covered by the resolver filter; the
        // resolver is exercised directly to stay offline.
        let resolver = PublicResolver {
            allow_private: false,
        };
        let name: Name = "localhost".parse().unwrap();
        assert!(resolver.resolve(name).await.is_err());
        assert!(http.check_url("http://127.0.0.1/").is_err());
        let fetched = http.fetch("http://127.0.0.1/", 10).await;
        assert!(matches!(fetched, Err(Error::Blocked(_))), "{fetched:?}");
    }

    #[tokio::test]
    async fn a_connection_that_is_kept_open_serves_the_next_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/a/b?c", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // Only one connection is ever taken.
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut asked = Vec::new();
            for answer in ["404 Not Found", "404 Not Found", "200 OK"] {
                let mut request = [0; 1024];
                let length = socket.read(&mut request).await.unwrap();
                let line = String::from_utf8_lossy(&request[..length]);
                asked.push(line.lines().next().unwrap().to_owned());
                let answer = format!("HTTP/1.1 {answer}\r\ncontent-length: 0\r\n\r\n");
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
            asked
        });
        let http = Http::new(Duration::from_secs(2), 1, 16, true).unwrap();
        http.keep_open(&url).await.unwrap();
        http.keep_open(&url).await.unwrap();
        http.send(ProviderId::Direct, http.get(&url)).await.unwrap();
        let kept = "HEAD /generate_204 HTTP/1.1";
        assert_eq!(server.await.unwrap(), [kept, kept, "GET /a/b?c HTTP/1.1"]);
        assert_eq!(http.request_counts(ProviderId::Direct).requests, 1);
    }

    /// A connection that died was given every later request to its server.
    #[tokio::test]
    async fn a_dead_http2_connection_is_not_used_again() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = connections.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Settings, and those of the client accepted. Then nothing.
                let settings = [0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 4, 1, 0, 0, 0, 0];
                socket.write_all(&settings).await.unwrap();
                let _ = socket.read(&mut [0; 1024]).await;
                open.push(socket);
            }
        });
        let builder = client_builder(true).http2_prior_knowledge();
        let client = builder.build().unwrap();
        let whole = crate::ResonareConfig::default().request_timeout();
        assert!(client.get(&url).timeout(whole).send().await.is_err());
        let soon = Duration::from_millis(500);
        assert!(client.get(&url).timeout(soon).send().await.is_err());
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
