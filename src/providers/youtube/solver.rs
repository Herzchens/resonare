//! Solves the signature and `n` challenges with the functions of YouTube's own
//! player script, evaluated in a sandboxed QuickJS runtime.
//!
//! The player builds stream URLs with one function
//! `f(url, signatureParam, signature)` that returns a URL object; the object
//! transforms `n` lazily. It is located textually and exported, then the whole
//! player is evaluated once per player version. The calling convention follows
//! the Unlicense solver of <https://github.com/yt-dlp/ejs>.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use tokio::sync::oneshot;

/// A loaded player uses about 15 MiB; this stops a runaway script.
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
const STACK_LIMIT: usize = 8 * 1024 * 1024;
const THREAD_STACK: usize = 16 * 1024 * 1024;
const LOAD_BUDGET: Duration = Duration::from_secs(20);
const CALL_BUDGET: Duration = Duration::from_secs(5);
/// The evaluated player is dropped after this long without work. Building it
/// again takes well under a second.
#[cfg(not(test))]
const IDLE_RELEASE: Duration = Duration::from_secs(60);
#[cfg(test)]
const IDLE_RELEASE: Duration = Duration::from_millis(100);
const QUEUE_DEPTH: usize = 32;
const EXPORT: &str = "__resonare_url";

/// Browser globals the player touches while loading.
const STUBS: &str = r#"
globalThis.XMLHttpRequest = { prototype: {} };
globalThis.location = {
    hash: "", host: "www.youtube.com", hostname: "www.youtube.com",
    href: "https://www.youtube.com/watch?v=yt-dlp-wins",
    origin: "https://www.youtube.com", password: "", pathname: "/watch",
    port: "", protocol: "https:", search: "?v=yt-dlp-wins", username: ""
};
globalThis.document = Object.create(null);
globalThis.navigator = Object.create(null);
globalThis.self = globalThis;
globalThis.window = globalThis;
"#;

const SOLVE: &str = r#"
globalThis.__resonare_solve = function (sig, n) {
    var url = _yt_player.__resonare_url(
        "https://youtube.com/watch?v=yt-dlp-wins", "s",
        sig ? encodeURIComponent(sig) : undefined);
    if (n) url.set("n", n);
    var proto = Object.getPrototypeOf(url);
    var keys = Object.keys(proto).concat(Object.getOwnPropertyNames(proto));
    for (var i = 0; i < keys.length; i++) {
        if (["constructor", "set", "get", "clone"].indexOf(keys[i]) < 0) {
            url[keys[i]]();
            break;
        }
    }
    var s = url.get("s");
    return JSON.stringify([sig && s ? decodeURIComponent(s) : null, n ? url.get("n") : null]);
};
"#;

/// A player script prepared for evaluation.
#[derive(Debug)]
pub(super) struct PlayerScript {
    pub id: String,
    /// `signatureTimestamp` the player API must be told about.
    pub sts: u32,
    code: String,
}

impl PlayerScript {
    pub fn weight(&self) -> usize {
        self.code.len()
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Challenge {
    pub signature: Option<String>,
    pub n: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Solved {
    pub signature: Option<String>,
    pub n: Option<String>,
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_ident_char) && !s.starts_with(|c: char| c.is_ascii_digit())
}

/// The longest identifier that ends `s`.
fn trailing_ident(s: &str) -> Option<&str> {
    let start = s
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()?
        .0;
    Some(&s[start..]).filter(|name| is_ident(name))
}

/// Finds the three-parameter function that does
/// `url = new X(url, ..); url.set("alr", "yes")`.
fn find_url_function(source: &str) -> Option<&str> {
    const MARKER: &str = ".set(\"alr\",\"yes\")";
    const LOOK_BACK: usize = 600;
    for (at, _) in source.match_indices(MARKER) {
        let mut from = at.saturating_sub(LOOK_BACK);
        while !source.is_char_boundary(from) {
            from += 1;
        }
        let window = &source[from..at];
        let Some(function_at) = window.rfind("=function(") else {
            continue;
        };
        let after = &window[function_at + "=function(".len()..];
        let Some((params, body)) = after.split_once(')') else {
            continue;
        };
        let params: Vec<&str> = params.split(',').map(str::trim).collect();
        if params.len() != 3 || !params.iter().all(|p| is_ident(p)) {
            continue;
        }
        if !body.contains(&format!("{}=new ", params[0])) {
            continue;
        }
        if let Some(name) = trailing_ident(window[..function_at].trim_end()) {
            return Some(name);
        }
    }
    None
}

fn find_signature_timestamp(source: &str) -> Option<u32> {
    for marker in ["signatureTimestamp", "sts"] {
        for (at, _) in source.match_indices(marker) {
            let rest = source[at + marker.len()..].trim_start();
            let Some(rest) = rest.strip_prefix([':', '=']) else {
                continue;
            };
            let digits: String = rest
                .trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if digits.len() == 5
                && let Ok(value) = digits.parse()
            {
                return Some(value);
            }
        }
    }
    None
}

/// Injects the export at the start of the player closure. The wrapper reads the
/// function lazily, so a failure later in the top-level code does not lose it.
pub(super) fn prepare(id: &str, source: &str) -> Result<PlayerScript, &'static str> {
    let sts = find_signature_timestamp(source).ok_or("player has no signature timestamp")?;
    let name = find_url_function(source).ok_or("player URL function not found")?;
    let open = source
        .find("(function(g){")
        .ok_or("unexpected player structure")?
        + "(function(g){".len();
    let mut insert_at = open;
    for directive in ["'use strict';", "\"use strict\";"] {
        let trimmed = source[open..].trim_start();
        if trimmed.starts_with(directive) {
            insert_at = open + (source[open..].len() - trimmed.len()) + directive.len();
        }
    }
    let export = format!("g.{EXPORT}=function(){{return {name}.apply(null,arguments)}};");
    let mut code = String::with_capacity(source.len() + export.len());
    code.push_str(&source[..insert_at]);
    code.push_str(&export);
    code.push_str(&source[insert_at..]);
    Ok(PlayerScript {
        id: id.to_owned(),
        sts,
        code,
    })
}

struct Loaded {
    id: String,
    context: Context,
    runtime: Runtime,
    deadline: Rc<Cell<Instant>>,
}

fn sloppy() -> EvalOptions {
    let mut options = EvalOptions::default();
    options.strict = false;
    options
}

fn load(script: &PlayerScript) -> Result<Loaded, String> {
    let runtime = Runtime::new().map_err(|e| format!("runtime: {e}"))?;
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    let deadline = Rc::new(Cell::new(Instant::now() + LOAD_BUDGET));
    let watched = deadline.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= watched.get())));
    let context = Context::full(&runtime).map_err(|e| format!("context: {e}"))?;
    context.with(|ctx| {
        ctx.eval_with_options::<(), _>(STUBS, sloppy())
            .catch(&ctx)
            .map_err(|e| format!("stubs: {e}"))?;
        // Top-level player code may fail on missing browser features after the
        // export is already in place, so only the export is required.
        let loaded = ctx
            .eval_with_options::<(), _>(script.code.as_str(), sloppy())
            .catch(&ctx)
            .map_err(|e| e.to_string());
        ctx.eval_with_options::<(), _>(SOLVE, sloppy())
            .catch(&ctx)
            .map_err(|e| format!("helper: {e}"))?;
        let exported: bool = ctx
            .eval(format!(
                "typeof _yt_player==='object'&&typeof _yt_player.{EXPORT}==='function'"
            ))
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        match (exported, loaded) {
            (true, _) => Ok(()),
            (false, Err(error)) => Err(format!("player evaluation: {error}")),
            (false, Ok(())) => Err("player export missing".to_owned()),
        }
    })?;
    Ok(Loaded {
        id: script.id.clone(),
        context,
        runtime,
        deadline,
    })
}

fn solve(loaded: &Loaded, challenge: &Challenge) -> Result<Solved, String> {
    loaded.deadline.set(Instant::now() + CALL_BUDGET);
    let json = loaded.context.with(|ctx| {
        let function: Function = ctx
            .globals()
            .get("__resonare_solve")
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        function
            .call::<_, String>((challenge.signature.clone(), challenge.n.clone()))
            .catch(&ctx)
            .map_err(|e| format!("challenge: {e}"))
    })?;
    let (signature, n): (Option<String>, Option<String>) =
        serde_json::from_str(&json).map_err(|e| format!("solver output: {e}"))?;
    if challenge.signature.is_some() && signature.as_ref().is_none_or(String::is_empty) {
        return Err("signature was not solved".into());
    }
    if let Some(input) = &challenge.n
        && n.as_ref()
            .is_none_or(|out| out.is_empty() || out == input || out.starts_with("enhanced_except"))
    {
        return Err("n challenge was not solved".into());
    }
    Ok(Solved { signature, n })
}

struct Job {
    script: Arc<PlayerScript>,
    challenge: Challenge,
    reply: oneshot::Sender<Result<Solved, String>>,
}

/// Runs challenges until it has been idle for `IDLE_RELEASE`, then ends. The
/// thread ends rather than only dropping its player because glibc keeps the
/// freed heap of a live thread: an evaluated player is about 30 MiB of RSS
/// that comes back only when its thread exits.
fn worker(jobs: Receiver<Job>) {
    let mut loaded: Option<Loaded> = None;
    loop {
        let job = match jobs.recv_timeout(IDLE_RELEASE) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return,
        };
        // The caller gave up while the job was queued.
        if job.reply.is_closed() {
            continue;
        }
        if loaded.as_ref().is_none_or(|l| l.id != job.script.id) {
            // Release the previous player before building the next one.
            loaded = None;
        }
        let result = match &loaded {
            Some(current) => solve(current, &job.challenge),
            None => load(&job.script).and_then(|fresh| {
                let result = solve(&fresh, &job.challenge);
                loaded = Some(fresh);
                result
            }),
        };
        // A failed runtime may be out of memory or interrupted mid-update.
        if result.is_err() {
            loaded = None;
        } else if let Some(current) = &loaded {
            current.runtime.run_gc();
        }
        // The receiver may have been dropped, which needs no handling.
        let _ = job.reply.send(result);
    }
}

/// One JavaScript thread holding at most one evaluated player, started on the
/// first challenge and again on the first one after it ended.
#[derive(Debug, Default)]
pub(super) struct JsEngine {
    jobs: Mutex<Option<Arc<SyncSender<Job>>>>,
    /// Challenges sent to the JavaScript thread.
    #[cfg(test)]
    pub calls: std::sync::atomic::AtomicUsize,
    /// JavaScript threads started.
    #[cfg(test)]
    pub threads: std::sync::atomic::AtomicUsize,
}

impl JsEngine {
    fn sender(&self) -> Result<Arc<SyncSender<Job>>, String> {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = jobs.as_ref() {
            return Ok(Arc::clone(sender));
        }
        let (tx, rx) = mpsc::sync_channel(QUEUE_DEPTH);
        std::thread::Builder::new()
            .name("resonare-yt-js".into())
            .stack_size(THREAD_STACK)
            .spawn(move || worker(rx))
            .map_err(|_| "JavaScript thread could not start".to_owned())?;
        #[cfg(test)]
        self.threads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tx = Arc::new(tx);
        *jobs = Some(Arc::clone(&tx));
        Ok(tx)
    }

    /// The thread behind `sender` has ended; the next challenge starts another.
    fn ended(&self, sender: &Arc<SyncSender<Job>>) {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        // Another caller may already have started the next thread.
        if jobs
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, sender))
        {
            *jobs = None;
        }
    }

    pub async fn solve(
        &self,
        script: Arc<PlayerScript>,
        challenge: Challenge,
    ) -> Result<Solved, String> {
        #[cfg(test)]
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The thread may end between the check and the send, or with this job
        // still queued; either way the job never ran, so it goes to a new one.
        for _ in 0..2 {
            let sender = self.sender()?;
            let (reply, answer) = oneshot::channel();
            let job = Job {
                script: script.clone(),
                challenge: challenge.clone(),
                reply,
            };
            match sender.try_send(job) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => return Err("JavaScript solver is overloaded".into()),
                Err(TrySendError::Disconnected(_)) => {
                    self.ended(&sender);
                    continue;
                }
            }
            match answer.await {
                Ok(result) => return result,
                Err(_) => self.ended(&sender),
            }
        }
        Err("JavaScript solver stopped".into())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Same shape as the real player: a URL class that transforms `n` in one
    /// of its prototype methods and a function that appends the signature.
    pub(in super::super) const PLAYER: &str = concat!(
        "var _yt_player={};(function(g){'use strict';var window=this;",
        "var Ur,Qa,cfg={signatureTimestamp:20788};",
        "Ur=function(u){this.m={};var q=u.split('?')[1]||'';",
        "q.split('&').forEach(function(p){var kv=p.split('=');if(kv[0])this.m[kv[0]]=kv[1]},this)};",
        "Ur.prototype.set=function(k,v){this.m[k]=v};",
        "Ur.prototype.get=function(k){return this.m[k]};",
        "Ur.prototype.nf=function(){if(this.m.n)this.m.n=this.m.n.split('').reverse().join('')+'_x'};",
        "Ur.prototype.clone=function(){return this};",
        "Qa=function(a,b,c){b=b===void 0?\"\":b;c=c===void 0?\"\":c;a=new Ur(a,!0);",
        "a.set(\"alr\",\"yes\");c&&(c=decodeURIComponent(c).split('').reverse().join(''),",
        "a.set(b,encodeURIComponent(c)));return a};",
        "missingBrowserGlobal.init();",
        "})(_yt_player);",
    );

    #[test]
    fn prepares_a_player() {
        let script = prepare("abc", PLAYER).unwrap();
        assert_eq!(script.sts, 20788);
        assert!(script.code.contains("'use strict';g.__resonare_url="));
        assert!(script.code.contains("return Qa.apply"));
    }

    #[test]
    fn rejects_unknown_players() {
        assert!(prepare("x", "var a=1;").is_err());
        assert!(prepare("x", "sts:12345;(function(g){})(x)").is_err());
    }

    #[test]
    fn finds_function_next_to_other_set_calls() {
        let source =
            "c.set(\"alr\",\"yes\");aQ$=function(a,b,c){a=new g.Ca(a,!0);a.set(\"alr\",\"yes\")";
        assert_eq!(find_url_function(source), Some("aQ$"));
    }

    #[tokio::test]
    async fn solves_signature_and_n_and_reuses_the_runtime() {
        let engine = JsEngine::default();
        let script = Arc::new(prepare("abc", PLAYER).unwrap());
        for _ in 0..2 {
            let solved = engine
                .solve(
                    script.clone(),
                    Challenge {
                        signature: Some("abc=def".into()),
                        n: Some("12345".into()),
                    },
                )
                .await
                .unwrap();
            assert_eq!(solved.signature.as_deref(), Some("fed=cba"));
            assert_eq!(solved.n.as_deref(), Some("54321_x"));
        }
        let only_n = engine
            .solve(
                script,
                Challenge {
                    signature: None,
                    n: Some("ab".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(only_n.signature, None);
        assert_eq!(only_n.n.as_deref(), Some("ba_x"));

        // Idle, the thread ends, and with it the memory of its player; glibc
        // keeps a thread's freed heap until the thread exits. The next
        // challenge starts a new one.
        assert_eq!(engine.threads.load(std::sync::atomic::Ordering::SeqCst), 1);
        tokio::time::sleep(IDLE_RELEASE * 5).await;
        let again = engine
            .solve(
                Arc::new(prepare("abc", PLAYER).unwrap()),
                Challenge {
                    signature: None,
                    n: Some("ab".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(again.n.as_deref(), Some("ba_x"));
        assert_eq!(engine.threads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn runaway_scripts_are_interrupted_and_the_engine_recovers() {
        let looping = PLAYER.replace("missingBrowserGlobal.init();", "");
        let looping = looping.replace("this.m.n=this.m.n", "for(;;){};this.m.n=this.m.n");
        let engine = JsEngine::default();
        let challenge = Challenge {
            signature: None,
            n: Some("abc".into()),
        };
        let bad = Arc::new(prepare("loop", &looping).unwrap());
        assert!(engine.solve(bad, challenge.clone()).await.is_err());
        let good = Arc::new(prepare("good", PLAYER).unwrap());
        assert!(engine.solve(good, challenge).await.is_ok());
    }

    #[tokio::test]
    async fn memory_hungry_scripts_fail_without_aborting() {
        let hungry = PLAYER.replace(
            "missingBrowserGlobal.init();",
            "var keep=[];for(;;){keep.push(new Array(1e6).fill(1.5))}",
        );
        let engine = JsEngine::default();
        let challenge = Challenge {
            signature: None,
            n: Some("abc".into()),
        };
        // Whether or not the failed player stays usable, the process survives
        // and the engine accepts the next one.
        let script = Arc::new(prepare("hungry", &hungry).unwrap());
        let _ = engine.solve(script, challenge.clone()).await;
        let good = Arc::new(prepare("good", PLAYER).unwrap());
        assert!(engine.solve(good, challenge).await.is_ok());
    }
}
