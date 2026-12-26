//! State shared by the YouTube and YouTube Music providers of one resolver:
//! visitor data, the current player script and the JavaScript engine.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::time::Instant;

use reqwest::header::USER_AGENT;
use serde_json::{Value, json};
use url::Url;

use super::client::{self, BROWSER_USER_AGENT, Call, Cookie, Profile, WEB};
use super::parse::str_at;
use super::solver::{self, Challenge, JsEngine, PlayerScript, Solved};
use crate::cache::{Bounded, json_weight};
use crate::config::{CacheSettings, ResonareConfig};
use crate::error::{Error, Result};
use crate::net::{Http, POOL_IDLE, WARM_UP_EVERY};
use crate::providers::ProviderContext;
use crate::types::ProviderId;

/// A connection used this recently will still be there for the next request.
const STILL_OPEN: Duration = POOL_IDLE.saturating_sub(Duration::from_secs(5));
const VISITOR_TTL: u64 = 6 * 3600;
/// Age at which the next visitor is looked for, so that no lookup finds none.
const VISITOR_OLD: Duration = Duration::from_secs(VISITOR_TTL - 3600);
/// How long to wait after no visitor could be proven.
const PROVE_AGAIN: Duration = Duration::from_secs(15 * 60);
const PLAYER_ID_TTL: u64 = 3600;
const PLAYER_TTL: u64 = 24 * 3600;
/// The `ias` build keeps the string literals the solver relies on.
const PLAYER_PATH: &str = "player_ias.vflset/en_US/base.js";

pub(super) struct Shared {
    pub http: Http,
    pub region: String,
    pub cookie: Option<Cookie>,
    /// When each host last answered.
    answered: Mutex<HashMap<&'static str, Instant>>,
    visitor: Bounded<(), Arc<Visitor>>,
    /// Held while a visitor is compared and dropped.
    replacing: tokio::sync::Mutex<()>,
    /// Held while a visitor is proven; until when not to try that again.
    preparing: tokio::sync::Mutex<Option<Instant>>,
    player_id: Bounded<(), String>,
    players: Bounded<String, Arc<PlayerScript>>,
    /// `player` replies read for a description and not yet used for a stream.
    replies: Bounded<String, Kept>,
    /// The catalogue entries of songs, by the video whose radio was asked for.
    pub songs: Bounded<String, String>,
    solved_n: Bounded<(String, String), String>,
    solved_signatures: Bounded<(String, String), String>,
    /// Held while a player is compared with its copy.
    proving: tokio::sync::Mutex<()>,
    js: JsEngine,
}

/// An anonymous identity.
struct Visitor {
    data: String,
    since: Instant,
    /// A whole stream was delivered to it, which is not so for all of them.
    delivers: AtomicBool,
}

impl Visitor {
    fn new(data: String, delivers: bool) -> Arc<Self> {
        Arc::new(Self {
            data,
            since: Instant::now(),
            delivers: AtomicBool::new(delivers),
        })
    }
}

/// A `player` reply, when it came and for which visitor.
#[derive(Clone)]
struct Kept {
    reply: Arc<Value>,
    answered: Instant,
    visitor: Option<String>,
}

type Registry = Mutex<Vec<(Weak<ResonareConfig>, Weak<Shared>)>>;

impl Shared {
    /// Both providers built from one context get the same instance.
    pub fn for_context(ctx: &ProviderContext) -> Arc<Self> {
        static REGISTRY: Registry = Mutex::new(Vec::new());
        let mut registry = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
        registry.retain(|(_, shared)| shared.strong_count() > 0);
        let key = Arc::downgrade(&ctx.config);
        if let Some(shared) = registry
            .iter()
            .find(|(config, _)| config.ptr_eq(&key))
            .and_then(|(_, shared)| shared.upgrade())
        {
            return shared;
        }
        let shared = Arc::new(Self::new(ctx));
        registry.push((key, Arc::downgrade(&shared)));
        shared
    }

    fn new(ctx: &ProviderContext) -> Self {
        // YouTube is not served in mainland China.
        let region = ctx
            .config
            .market_codes()
            .into_iter()
            .find(|code| code != "CN")
            .unwrap_or_else(|| "US".into());
        let cookie = ctx
            .config
            .credentials
            .youtube_cookie
            .as_deref()
            .and_then(Cookie::parse);
        Self {
            http: ctx.http.clone(),
            region,
            cookie,
            answered: Mutex::default(),
            visitor: Bounded::new(CacheSettings::new(VISITOR_TTL, 1), |_, v| v.data.len()),
            replacing: tokio::sync::Mutex::default(),
            preparing: tokio::sync::Mutex::default(),
            player_id: Bounded::new(CacheSettings::new(PLAYER_ID_TTL, 1), |_, v| v.len()),
            players: Bounded::new(CacheSettings::new(PLAYER_TTL, 2), |_, p| p.weight()),
            // A reply is some hundred kilobytes and wanted within seconds.
            replies: Bounded::new(CacheSettings::new(60, 4).within(8 << 20), |_, kept| {
                json_weight(&kept.reply)
            }),
            songs: Bounded::new(CacheSettings::new(24 * 3600, 256), |_, v| v.len()),
            solved_n: Bounded::new(CacheSettings::new(6 * 3600, 1024), |_, v| v.len()),
            solved_signatures: Bounded::new(CacheSettings::new(6 * 3600, 1024), |_, v| v.len()),
            proving: tokio::sync::Mutex::default(),
            js: JsEngine::default(),
        }
    }

    pub fn trim(&self) {
        self.visitor.sweep();
        self.player_id.sweep();
        self.players.sweep();
        self.replies.sweep();
        self.songs.sweep();
        self.solved_n.sweep();
        self.solved_signatures.sweep();
    }

    /// An InnerTube request. `authed` attaches the configured cookie where the
    /// client accepts one.
    pub async fn call(
        &self,
        provider: ProviderId,
        profile: &Profile,
        endpoint: &str,
        body: Value,
        visitor: Option<&str>,
        authed: bool,
    ) -> Result<Value> {
        let result = client::call(
            &self.http,
            Call {
                provider,
                profile,
                endpoint,
                body,
                region: &self.region,
                visitor,
                cookie: self.cookie.as_ref().filter(|_| authed),
            },
        )
        .await;
        if result.is_ok() {
            self.note_answer(profile.host);
        }
        result
    }

    fn answers(&self) -> std::sync::MutexGuard<'_, HashMap<&'static str, Instant>> {
        self.answered.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note_answer(&self, host: &'static str) {
        self.answers().insert(host, Instant::now());
    }

    fn is_connected(&self, host: &str) -> bool {
        let last = self.answers().get(host).copied();
        last.is_some_and(|last| last.elapsed() < STILL_OPEN)
    }

    /// Opens a connection to `host` unless there is one. A new one takes a
    /// third of a search.
    pub async fn connect(&self, provider: ProviderId, host: &'static str) -> Result<()> {
        if self.is_connected(host) {
            return Ok(());
        }
        let request = self.http.get(format!("https://{host}/generate_204"));
        self.http.send(provider, request).await?;
        self.note_answer(host);
        Ok(())
    }

    /// Keeps the connection to `host` open until the next time this is asked.
    pub async fn keep_open(&self, host: &'static str) -> Result<()> {
        let last = self.answers().get(host).copied();
        if last.is_some_and(|last| last.elapsed() + WARM_UP_EVERY < STILL_OPEN) {
            return Ok(());
        }
        self.http.keep_open(&format!("https://{host}/")).await?;
        self.note_answer(host);
        Ok(())
    }

    /// Anonymous visitor identity. Player requests without one are much more
    /// likely to be challenged, but its absence is not fatal.
    pub async fn visitor(&self, provider: ProviderId) -> Option<String> {
        self.visitor
            .get_or_try((), async {
                let data = self.new_visitor(provider).await?;
                Ok(Visitor::new(data, false))
            })
            .await
            .map_err(|error| tracing::debug!(%error, "visitor data unavailable"))
            .ok()
            .map(|visitor| visitor.data.clone())
    }

    async fn new_visitor(&self, provider: ProviderId) -> Result<String> {
        let response = self
            .call(provider, &WEB, "visitor_id", json!({}), None, false)
            .await?;
        str_at(&response, "/responseContext/visitorData")
            .map(str::to_owned)
            .ok_or_else(|| Error::parse(provider, "no visitor data"))
    }

    /// A whole stream was delivered to `used`.
    pub fn note_delivery(&self, used: &str) {
        if let Some(visitor) = self.visitor.get(&()).filter(|v| v.data == used) {
            visitor.delivers.store(true, Ordering::Relaxed);
        }
    }

    /// Has a visitor ready to whom whole streams are delivered, as `prove`
    /// finds out. A lookup would only learn it while somebody waits. An old
    /// one stays in use until the next is proven.
    pub async fn prepare_visitor<P: Future<Output = Result<bool>>>(
        &self,
        provider: ProviderId,
        attempts: usize,
        prove: impl Fn(String) -> P,
    ) -> Result<()> {
        let fetch = || self.new_visitor(provider);
        self.prepare_with(attempts, fetch, prove).await
    }

    async fn prepare_with<F, P>(
        &self,
        attempts: usize,
        fetch: impl Fn() -> F,
        prove: impl Fn(String) -> P,
    ) -> Result<()>
    where
        F: Future<Output = Result<String>>,
        P: Future<Output = Result<bool>>,
    {
        let mut not_before = self.preparing.lock().await;
        let current = self.visitor.get(&());
        let delivers = current
            .as_ref()
            .is_some_and(|v| v.delivers.load(Ordering::Relaxed));
        let young = current
            .as_ref()
            .is_some_and(|v| v.since.elapsed() < VISITOR_OLD);
        if delivers && young || not_before.is_some_and(|at| Instant::now() < at) {
            return Ok(());
        }
        *not_before = Some(Instant::now() + PROVE_AGAIN);
        let mut next = current.filter(|_| young).map(|v| v.data.clone());
        for _ in 0..attempts {
            let candidate = match next.take() {
                Some(candidate) => candidate,
                None => fetch().await?,
            };
            if prove(candidate.clone()).await? {
                self.visitor.insert((), Visitor::new(candidate, true));
                *not_before = None;
                return Ok(());
            }
            self.replace_visitor(&candidate).await;
        }
        tracing::debug!("streams are withheld from every visitor");
        Ok(())
    }

    pub fn keep_reply(&self, id: &str, visitor: Option<String>, reply: Value) {
        let kept = Kept {
            reply: Arc::new(reply),
            answered: Instant::now(),
            visitor,
        };
        self.replies.insert(id.to_owned(), kept);
    }

    /// Used once: a second resolution means the first address failed. The
    /// reply to another visitor is dropped: that one has been replaced.
    pub fn take_reply(&self, id: &str, visitor: Option<&str>) -> Option<(Arc<Value>, Instant)> {
        let kept = self.replies.take(&id.to_owned())?;
        (kept.visitor.as_deref() == visitor).then_some((kept.reply, kept.answered))
    }

    pub fn forget_visitor(&self) {
        self.visitor.invalidate(&());
    }

    /// Forgets `used` unless another request has already replaced it.
    pub async fn replace_visitor(&self, used: &str) {
        let _replacing = self.replacing.lock().await;
        if self.visitor.get(&()).is_some_and(|v| v.data == used) {
            self.forget_visitor();
        }
    }

    async fn asset(&self, provider: ProviderId, url: &str) -> Result<String> {
        self.http
            .text(
                provider,
                self.http.get(url).header(USER_AGENT, BROWSER_USER_AGENT),
            )
            .await
    }

    /// The current player script, fetched once per player version.
    pub async fn player(&self, provider: ProviderId) -> Result<Arc<PlayerScript>> {
        let id = self
            .player_id
            .get_or_try((), async {
                let body = self
                    .asset(provider, "https://www.youtube.com/iframe_api")
                    .await?;
                player_id(&body).ok_or_else(|| Error::parse(provider, "player version not found"))
            })
            .await?;
        self.players
            .get_or_try(id.clone(), async {
                self.fetch_player(provider, &id).await.map(Arc::new)
            })
            .await
    }

    async fn fetch_player(&self, provider: ProviderId, id: &str) -> Result<PlayerScript> {
        let url = format!("https://www.youtube.com/s/player/{id}/{PLAYER_PATH}");
        let source = self.asset(provider, &url).await?;
        solver::prepare(id, &source).map_err(|reason| Error::parse(provider, reason))
    }

    /// The current player script, evaluated while the caller asks for a reply
    /// that needs it.
    pub async fn player_ahead(&self, provider: ProviderId) -> Result<Arc<PlayerScript>> {
        let script = self.player(provider).await?;
        self.js.warm(&script);
        Ok(script)
    }

    pub async fn solve(
        &self,
        provider: ProviderId,
        script: &Arc<PlayerScript>,
        challenge: Challenge,
    ) -> Result<Solved> {
        // Answers are fixed for a player version, so each part is looked up on
        // its own and only what is missing goes to the JavaScript thread.
        let n_key = challenge.n.as_ref().map(|n| (script.id.clone(), n.clone()));
        let signature_key = challenge
            .signature
            .as_ref()
            .map(|s| (script.id.clone(), s.clone()));
        let mut solved = Solved::default();
        let mut missing = Challenge::default();
        if let Some(key) = &n_key {
            solved.n = self.solved_n.get(key);
            if solved.n.is_none() {
                missing.n.clone_from(&challenge.n);
            }
        }
        if let Some(key) = &signature_key {
            solved.signature = self.solved_signatures.get(key);
            if solved.signature.is_none() {
                missing.signature.clone_from(&challenge.signature);
            }
        }
        if missing.is_empty() {
            return Ok(solved);
        }
        let whole = async {
            self.players.invalidate(&script.id);
            self.player(provider).await
        };
        let fresh = self.solve_missing(provider, script, missing, whole).await?;
        if let (Some(key), Some(n)) = (n_key, &fresh.n) {
            self.solved_n.insert(key, n.clone());
            solved.n = fresh.n;
        }
        if let (Some(key), Some(signature)) = (signature_key, &fresh.signature) {
            self.solved_signatures.insert(key, signature.clone());
            solved.signature = fresh.signature;
        }
        Ok(solved)
    }

    /// Solves on the JavaScript thread. When the cut player lacks a body the
    /// challenge needs, the whole player, fetched again, solves it and is cut
    /// anew.
    async fn solve_missing(
        &self,
        provider: ProviderId,
        script: &Arc<PlayerScript>,
        missing: Challenge,
        whole: impl Future<Output = Result<Arc<PlayerScript>>>,
    ) -> Result<Solved> {
        match self.js.solve(script.clone(), missing.clone()).await {
            Err(reason) if solver::missed(&reason) => self.js.solve(whole.await?, missing).await,
            other => other,
        }
        .map_err(|reason| Error::parse(provider, reason))
    }

    /// For an address that was refused although unlocked: has the player as
    /// YouTube sends it solve the same challenge, once for each player. `true`
    /// if it finds something else than its copy did, whose place it then takes.
    pub async fn was_mistaken(
        &self,
        provider: ProviderId,
        url: Option<&str>,
        cipher: Option<&str>,
    ) -> Result<bool> {
        let Locked { challenge, .. } = Locked::parse(provider, url, cipher)?;
        if challenge.is_empty() {
            return Ok(false);
        }
        let used = self.player(provider).await?;
        if used.is_proven() {
            return Ok(false);
        }
        let _proving = self.proving.lock().await;
        if !Arc::ptr_eq(&used, &self.player(provider).await?) {
            return Ok(true);
        }
        if used.is_proven() {
            return Ok(false);
        }
        // Once, whatever comes of it: the player is megabytes.
        used.prove();
        let whole = self.fetch_player(provider, &used.id).await?.untouched();
        self.compare(provider, &used, Arc::new(whole), challenge)
            .await
    }

    async fn compare(
        &self,
        provider: ProviderId,
        used: &Arc<PlayerScript>,
        whole: Arc<PlayerScript>,
        challenge: Challenge,
    ) -> Result<bool> {
        let given = self.solve(provider, used, challenge.clone()).await?;
        let right = self
            .js
            .solve(whole.clone(), challenge)
            .await
            .map_err(|reason| Error::parse(provider, reason))?;
        if given == right {
            return Ok(false);
        }
        tracing::warn!(player = %used.id, "the copy of the player was wrong; using it whole");
        self.players.insert(whole.id.clone(), whole);
        self.solved_n.clear();
        self.solved_signatures.clear();
        Ok(true)
    }

    /// Applies the player challenges of one format address.
    pub async fn unlock(
        &self,
        provider: ProviderId,
        url: Option<&str>,
        cipher: Option<&str>,
    ) -> Result<Url> {
        let Locked {
            url: mut parsed,
            signature_param,
            challenge,
        } = Locked::parse(provider, url, cipher)?;
        if challenge.is_empty() {
            return Ok(parsed);
        }
        let script = self.player(provider).await?;
        let solved = self.solve(provider, &script, challenge).await?;
        let mut pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        if let Some(n) = solved.n {
            for pair in pairs.iter_mut().filter(|(key, _)| key == "n") {
                pair.1.clone_from(&n);
            }
        }
        if let Some(signature) = solved.signature {
            pairs.push((signature_param, signature));
        }
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
        Ok(parsed)
    }
}

/// The address of a format and what stands between it and its stream.
struct Locked {
    url: Url,
    signature_param: String,
    challenge: Challenge,
}

impl Locked {
    fn parse(provider: ProviderId, url: Option<&str>, cipher: Option<&str>) -> Result<Self> {
        let bad = || Error::parse(provider, "malformed stream address");
        let mut signature = None;
        let mut signature_param = "signature".to_owned();
        let address = match (url, cipher) {
            (Some(url), _) => url.to_owned(),
            (None, Some(cipher)) => {
                let mut address = None;
                for (key, value) in url::form_urlencoded::parse(cipher.as_bytes()) {
                    match key.as_ref() {
                        "url" => address = Some(value.into_owned()),
                        "s" => signature = Some(value.into_owned()),
                        "sp" => signature_param = value.into_owned(),
                        _ => {}
                    }
                }
                address.ok_or_else(bad)?
            }
            (None, None) => return Err(bad()),
        };
        let parsed = Url::parse(&address).map_err(|_| bad())?;
        if parsed.scheme() != "https" {
            return Err(bad());
        }
        let n = parsed
            .query_pairs()
            .find(|(key, _)| key == "n")
            .map(|(_, value)| value.into_owned());
        Ok(Self {
            url: parsed,
            signature_param,
            challenge: Challenge { signature, n },
        })
    }
}

/// Extracts the player version from the iframe API loader.
fn player_id(body: &str) -> Option<String> {
    body.match_indices("player").find_map(|(at, word)| {
        // `player\/<8 hex>\/` or `player/<8 hex>/`.
        let rest = body[at + word.len()..].trim_start_matches(['\\', '/']);
        let id: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
        (id.len() == 8 && rest[id.len()..].starts_with(['\\', '/'])).then_some(id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_connection_counts_as_open_until_the_pool_may_close_it() {
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        assert!(!shared.is_connected(WEB.host));
        shared.note_answer(WEB.host);
        tokio::time::advance(STILL_OPEN - Duration::from_secs(1)).await;
        assert!(shared.is_connected(WEB.host));
        assert!(!shared.is_connected("music.youtube.com"));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!shared.is_connected(WEB.host));
    }

    #[tokio::test]
    async fn a_kept_player_reply_is_used_once() {
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        let (me, reply) = (Some("me"), serde_json::json!({"x": 1}));
        let keep = || shared.keep_reply("a", me.map(str::to_owned), reply.clone());
        keep();
        assert!(shared.take_reply("b", me).is_none());
        assert_eq!(shared.take_reply("a", me).unwrap().0["x"], 1);
        assert!(shared.take_reply("a", me).is_none());
        // Its addresses were made for a visitor since replaced.
        keep();
        assert!(shared.take_reply("a", Some("next")).is_none());
    }

    #[tokio::test]
    async fn a_visitor_is_replaced_once_for_all_who_used_it() {
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        shared.visitor.insert((), Visitor::new("new".into(), false));
        shared.replace_visitor("old").await;
        assert_eq!(shared.visitor.get(&()).unwrap().data, "new");
        shared.replace_visitor("new").await;
        assert!(shared.visitor.get(&()).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_visitor_is_proven_before_somebody_waits_and_replaced_before_it_ends() {
        use std::cell::{Cell, RefCell};
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        let (fetched, proven) = (Cell::new(0), RefCell::new(Vec::new()));
        // Every visitor whose number is in `good` gets whole streams.
        let prepare = async |good: &[&str]| {
            let fetch = || {
                fetched.set(fetched.get() + 1);
                let name = fetched.get().to_string();
                async { Ok(name) }
            };
            let prove = |who: String| {
                let delivers = good.contains(&who.as_str());
                proven.borrow_mut().push(who);
                async move { Ok(delivers) }
            };
            shared.prepare_with(3, fetch, prove).await.unwrap();
            let now = shared.visitor.get(&()).map(|v| v.data.clone());
            (now, std::mem::take(&mut *proven.borrow_mut()))
        };
        let some = |who: &str| Some(who.to_owned());
        assert_eq!(
            prepare(&["2"]).await,
            (some("2"), vec!["1".into(), "2".into()])
        );
        assert_eq!(prepare(&["2"]).await, (some("2"), vec![]));

        // Old, but the next one is not in use before it is proven.
        tokio::time::advance(VISITOR_OLD).await;
        assert_eq!(
            prepare(&["4"]).await,
            (some("4"), vec!["3".into(), "4".into()])
        );
        tokio::time::advance(VISITOR_OLD).await;
        let tried = vec!["5".into(), "6".into(), "7".into()];
        assert_eq!(prepare(&[]).await, (some("4"), tried));
        // Not at every opportunity.
        assert_eq!(prepare(&["8"]).await, (some("4"), vec![]));
        tokio::time::advance(PROVE_AGAIN).await;
        assert_eq!(prepare(&["8"]).await, (some("8"), vec!["8".into()]));

        // One that a lookup found is tried first, and not if it delivered.
        shared.visitor.insert((), Visitor::new("x".into(), false));
        assert_eq!(prepare(&["x"]).await, (some("x"), vec!["x".into()]));
        shared.visitor.insert((), Visitor::new("y".into(), false));
        shared.note_delivery("x");
        shared.note_delivery("y");
        assert_eq!(prepare(&[]).await, (some("y"), vec![]));
    }

    #[tokio::test]
    async fn solved_challenges_are_not_solved_again() {
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        let script = Arc::new(solver::prepare("abc", solver::tests::PLAYER).unwrap());
        let both = || Challenge {
            signature: Some("abc=def".into()),
            n: Some("12345".into()),
        };
        let first = shared
            .solve(ProviderId::YouTube, &script, both())
            .await
            .unwrap();
        let again = shared
            .solve(ProviderId::YouTube, &script, both())
            .await
            .unwrap();
        assert_eq!(first, again);
        assert_eq!(again.signature.as_deref(), Some("fed=cba"));
        assert_eq!(again.n.as_deref(), Some("54321_x"));
        assert_eq!(shared.js.calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A known `n` with a new signature solves only the signature.
        let mixed = Challenge {
            signature: Some("xyz".into()),
            n: Some("12345".into()),
        };
        let solved = shared
            .solve(ProviderId::YouTube, &script, mixed)
            .await
            .unwrap();
        assert_eq!(solved.signature.as_deref(), Some("zyx"));
        assert_eq!(solved.n.as_deref(), Some("54321_x"));
        assert_eq!(shared.js.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_challenge_the_cut_player_lacks_is_solved_by_the_whole_one() {
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        let branching = solver::tests::PLAYER.replace(
            "Ur.prototype.nf=function(){",
            "var Zz=function(m){m.n='z'+m.n};Ur.prototype.nf=function(){if(/^z/.test(this.m.n))Zz(this.m);",
        );
        let script = Arc::new(solver::prepare("cut", &branching).unwrap());
        let n = |n: &str| Challenge {
            signature: None,
            n: Some(n.into()),
        };
        for value in ["12345", "678"] {
            shared
                .solve(ProviderId::YouTube, &script, n(value))
                .await
                .unwrap();
        }
        assert!(script.is_cut());
        let fetched = std::sync::atomic::AtomicBool::new(false);
        let whole = async {
            fetched.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Arc::new(solver::prepare("cut", &branching).unwrap()))
        };
        let solved = shared
            .solve_missing(ProviderId::YouTube, &script, n("zz"), whole)
            .await
            .unwrap();
        assert_eq!(solved.n.as_deref(), Some("zzz_x"));
        assert!(fetched.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_wrong_answer_is_replaced_by_that_of_the_player_as_it_is_sent() {
        use solver::tests::{POSITION, player_with};
        let shared = Shared::new(&ProviderContext {
            http: Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap(),
            config: Arc::new(crate::config::ResonareConfig::default()),
        });
        let yt = ProviderId::YouTube;
        let n = || Challenge {
            signature: None,
            n: Some("ab".into()),
        };
        let prepared = |player: &str| solver::prepare("abc", player).unwrap();
        let whole = |player: &str| Arc::new(prepared(player).untouched());

        // Counting moves the code, and this player looks where it stands.
        let shifty = player_with("", &format!("this.m.n+={POSITION};"));
        let used = Arc::new(prepared(&shifty));
        let wrong = shared.solve(yt, &used, n()).await.unwrap();
        let compared = shared.compare(yt, &used, whole(&shifty), n()).await;
        assert!(compared.unwrap());
        let now = shared.players.get(&"abc".to_owned()).unwrap();
        let right = shared.solve(yt, &now, n()).await.unwrap();
        assert_ne!(right, wrong);
        assert!(now.is_proven() && !now.is_cut());

        // One that was right stays, and is not looked at twice.
        let plain = solver::tests::PLAYER;
        let used = Arc::new(solver::prepare("def", plain).unwrap());
        let compared = shared.compare(yt, &used, whole(plain), n()).await;
        assert!(!compared.unwrap());
        assert!(shared.players.get(&"def".to_owned()).is_none());
    }

    #[test]
    fn finds_player_version() {
        let body =
            r"var url='https:\/\/www.youtube.com\/s\/player\/4478f82b\/www-widgetapi.vflset';";
        assert_eq!(player_id(body).as_deref(), Some("4478f82b"));
        assert_eq!(
            player_id("/s/player/0000abcd/base.js").as_deref(),
            Some("0000abcd")
        );
        assert_eq!(player_id("the player is loading"), None);
    }

    #[test]
    fn providers_of_one_resolver_share_state() {
        let config = Arc::new(ResonareConfig::default());
        let http = Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap();
        let ctx = ProviderContext { http, config };
        let first = Shared::for_context(&ctx);
        assert!(Arc::ptr_eq(&first, &Shared::for_context(&ctx)));
        let other = ProviderContext {
            http: ctx.http.clone(),
            config: Arc::new(ResonareConfig::default()),
        };
        assert!(!Arc::ptr_eq(&first, &Shared::for_context(&other)));
    }

    #[tokio::test]
    async fn plain_addresses_need_no_player() {
        let config = Arc::new(ResonareConfig::default());
        let http = Http::new(std::time::Duration::from_secs(1), 1, 16, false).unwrap();
        let shared = Shared::for_context(&ProviderContext { http, config });
        let url = "https://r1.googlevideo.com/videoplayback?expire=1&itag=251";
        let unlocked = shared
            .unlock(ProviderId::YouTube, Some(url), None)
            .await
            .unwrap();
        assert_eq!(unlocked.as_str(), url);
        assert!(
            shared
                .unlock(ProviderId::YouTube, Some("http://x.example/a"), None)
                .await
                .is_err()
        );
    }
}
