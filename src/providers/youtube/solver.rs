//! Solves the signature and `n` challenges with the functions of YouTube's own
//! player script, evaluated in a sandboxed QuickJS runtime.
//!
//! The player builds stream URLs with one function
//! `f(url, signatureParam, signature)` that returns a URL object; the object
//! transforms `n` lazily. It is located textually and exported, then the whole
//! player is evaluated once per player version. The calling convention follows
//! the Unlicense solver of <https://github.com/yt-dlp/ejs>. After its first
//! challenge a player is cut down to the functions that ran (see `slice`).

use std::cell::Cell;
use std::io::{Read, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{CatchResultExt, Context, Function, Runtime};
use tokio::sync::oneshot;

use super::slice;

/// A whole player uses about 15 MiB of heap and a cut one about 2 MiB; this
/// stops a runaway script.
const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
const STACK_LIMIT: usize = 8 * 1024 * 1024;
const THREAD_STACK: usize = 16 * 1024 * 1024;
const LOAD_BUDGET: Duration = Duration::from_secs(20);
const CALL_BUDGET: Duration = Duration::from_secs(5);
/// The evaluated player is dropped after this long without work. Evaluating it
/// again takes some 60 ms, which pass while YouTube answers (see `warm`).
#[cfg(not(test))]
const IDLE_RELEASE: Duration = Duration::from_secs(10);
#[cfg(test)]
const IDLE_RELEASE: Duration = Duration::from_millis(100);
const QUEUE_DEPTH: usize = 32;
const EXPORT: &str = "__resonare_url";

/// Browser globals the player touches while loading, and what the counted and
/// cut copies call. A missing body is noted as well as thrown, since the
/// player may catch the error and carry on to a wrong answer. A function that
/// is asked for its source gives that of the whole player, and counts as one
/// that ran, so that the cut copy has the same to give.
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
globalThis.__resonare_ran = [];
globalThis.\u0266 = function (k) { __resonare_ran[k] = 1; };
globalThis.__resonare_missed = false;
globalThis.\u0271 = function () {
    __resonare_missed = true;
    throw new Error("__resonare_missed");
};
Function.prototype.toString = new Proxy(Function.prototype.toString, {
    apply: function (original, self) {
        var source = Reflect.apply(original, self, []);
        if (source.indexOf("\u0271()") >= 0) \u0271();
        return source.replace(/\u0266\((\d+)\);/g, function (call, k) {
            __resonare_ran[k] = 1;
            return "";
        });
    }
});
"#;

/// The indexes of the bodies that ran, comma separated.
const RAN: &str = "(function(){var o=[];for(var i=0;i<__resonare_ran.length;i++)if(__resonare_ran[i])o.push(i);return o.join(',')})()";

/// Extra challenges solved while counting, so that the cut player covers more
/// than the paths of one input.
const PROBES: [(&str, &str); 2] = [
    (
        "AOq0QJ8wRgIhAKmVJbNAfh0GYxXUdmJDf6E3V5H2JMtsWCw3QmFsKsGWAiEAw-Xd6aGHtMqyZD_oZQf3DqqQrPgHkQKw5GZp3H7VtDQ=",
        "ZdZIqFPQK-Ty8wId",
    ),
    (
        "Xk3_9q-Lw2mBzT7vYcRaJ0sNdEu4FhGi8oPx1KyWbVnC5jQ6tHlDgSfMr2UeAOI=",
        "q8Wn-3vR_t0YbLmk",
    ),
];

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
    code: Mutex<Code>,
    weight: usize,
    /// Its answers are known to be those of the player as YouTube sends it.
    proven: AtomicBool,
}

#[derive(Debug, Clone)]
enum Code {
    /// The whole player, to be counted and cut on its first challenge.
    Whole(Arc<str>),
    /// The whole player, which could not be cut.
    Uncut(Arc<str>),
    /// Only the bodies that ran; the others throw `__resonare_missed`. It is
    /// kept for a day and read seldom, so it is kept compressed.
    Cut(Arc<[u8]>),
}

impl PlayerScript {
    pub fn weight(&self) -> usize {
        self.weight
    }

    /// This player as YouTube sends it, to be neither counted nor cut.
    pub fn untouched(self) -> Self {
        if let Code::Whole(code) = self.code() {
            self.set_code(Code::Uncut(code));
        }
        self.prove();
        self
    }

    pub fn is_proven(&self) -> bool {
        self.proven.load(Ordering::Relaxed)
    }

    pub fn prove(&self) {
        self.proven.store(true, Ordering::Relaxed);
    }

    fn code(&self) -> Code {
        self.code
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_code(&self, code: Code) {
        *self.code.lock().unwrap_or_else(PoisonError::into_inner) = code;
    }

    #[cfg(test)]
    pub fn is_cut(&self) -> bool {
        matches!(self.code(), Code::Cut(_))
    }
}

fn compress(code: &str) -> std::io::Result<Arc<[u8]>> {
    let mut out = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    out.write_all(code.as_bytes())?;
    Ok(out.finish()?.into())
}

fn decompress(code: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::DeflateDecoder::new(code).read_to_end(&mut out)?;
    Ok(out)
}

/// Whether a challenge failed because it needed a body the cut player lacks.
/// The whole player, fetched again, solves it.
pub(super) fn missed(reason: &str) -> bool {
    reason.contains("__resonare_missed")
}

#[derive(Debug, Clone, Default)]
pub(super) struct Challenge {
    pub signature: Option<String>,
    pub n: Option<String>,
}

impl Challenge {
    pub fn is_empty(&self) -> bool {
        self.signature.is_none() && self.n.is_none()
    }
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
        weight: code.len(),
        proven: AtomicBool::new(false),
        code: Mutex::new(Code::Whole(code.into())),
    })
}

/// The whole player a counted copy was made from, and its bodies.
struct Counting {
    whole: Arc<str>,
    bodies: Vec<(usize, usize)>,
}

struct Loaded {
    /// The very script this came from: one fetched again has the same ID.
    script: Weak<PlayerScript>,
    /// A counted copy, to be cut once it has solved a challenge.
    counting: Option<Counting>,
    context: Context,
    runtime: Runtime,
    deadline: Rc<Cell<Instant>>,
}

fn sloppy() -> EvalOptions {
    let mut options = EvalOptions::default();
    options.strict = false;
    options
}

fn load(script: &Arc<PlayerScript>, code: impl Into<Vec<u8>>) -> Result<Loaded, String> {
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
            .eval_with_options::<(), _>(code, sloppy())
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
        script: Arc::downgrade(script),
        counting: None,
        context,
        runtime,
        deadline,
    })
}

fn solve(loaded: &Loaded, challenge: &Challenge) -> Result<Solved, String> {
    loaded.deadline.set(Instant::now() + CALL_BUDGET);
    let json = loaded.context.with(|ctx| {
        let missed = || ctx.globals().get("__resonare_missed").unwrap_or(true);
        let function: Function = ctx
            .globals()
            .get("__resonare_solve")
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        let answer = function
            .call::<_, String>((challenge.signature.clone(), challenge.n.clone()))
            .catch(&ctx)
            .map_err(|e| format!("challenge: {e}"));
        if missed() {
            return Err("challenge: __resonare_missed".to_owned());
        }
        answer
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

/// Evaluates what is left of `script`: the whole player with its bodies
/// counted, or the copy already cut.
fn open(script: &Arc<PlayerScript>) -> Result<Loaded, String> {
    let whole = match script.code() {
        Code::Cut(code) => {
            let code = decompress(&code).map_err(|e| format!("cut player: {e}"))?;
            return load(script, code);
        }
        Code::Uncut(code) => return load(script, code.as_bytes()),
        Code::Whole(code) => code,
    };
    let counted = slice::function_bodies(&whole)
        .and_then(|bodies| Some((slice::instrument(&whole, &bodies)?, bodies)));
    let Some((counted, bodies)) = counted else {
        script.set_code(Code::Uncut(whole.clone()));
        return load(script, whole.as_bytes());
    };
    // The counted copy goes to QuickJS by value: a copy of a player is about
    // 3 MiB, at the peak of the first challenge.
    let mut loaded = load(script, counted.into_bytes())?;
    loaded.counting = Some(Counting { whole, bodies });
    Ok(loaded)
}

/// The player of `script`, evaluated now unless `loaded` holds it already.
fn ready<'a>(
    loaded: &'a mut Option<Loaded>,
    script: &Arc<PlayerScript>,
) -> Result<&'a Loaded, String> {
    if !loaded
        .as_ref()
        .is_some_and(|l| std::ptr::eq(l.script.as_ptr(), Arc::as_ptr(script)))
    {
        // Release the previous player before building the next one.
        *loaded = None;
        *loaded = Some(open(script)?);
    }
    loaded.as_ref().ok_or_else(|| "no player".to_owned())
}

struct Job {
    script: Arc<PlayerScript>,
    /// Without a question the player is only made ready for the next one.
    question: Option<Question>,
}

struct Question {
    challenge: Challenge,
    reply: oneshot::Sender<Result<Solved, String>>,
}

/// Runs challenges until it has been idle for `IDLE_RELEASE`, then ends. The
/// thread ends rather than only dropping its player because glibc keeps the
/// freed heap of a live thread: an evaluated player is about 30 MiB of RSS
/// that comes back only when its thread exits.
fn worker(jobs: Receiver<Job>) {
    let mut loaded: Option<Loaded> = None;
    while let Ok(Job { script, question }) = jobs.recv_timeout(IDLE_RELEASE) {
        let Some(Question { challenge, reply }) = question else {
            if let Err(reason) = ready(&mut loaded, &script) {
                // The challenge that follows reports it to its caller.
                tracing::debug!(player = %script.id, %reason, "player not ready ahead");
            }
            continue;
        };
        // The caller gave up while the job was queued.
        if reply.is_closed() {
            continue;
        }
        let result = ready(&mut loaded, &script).and_then(|player| solve(player, &challenge));
        // A failed runtime may be out of memory or interrupted mid-update.
        if result.is_err() {
            loaded = None;
        } else if let Some(current) = &loaded {
            current.runtime.run_gc();
        }
        let solved = result.clone().ok();
        // The receiver may have been dropped, which needs no handling.
        let _ = reply.send(result);
        // Cutting waits until the caller has its answer.
        if let Some(solved) = solved
            && let Some(current) = loaded.take()
        {
            loaded = cut_player(&script, current, &challenge, &solved);
        }
    }
    // Made ready for a challenge that never came. The script stays cached for
    // a day, and cut it is a fraction of its size.
    if let Some(player) = loaded.filter(|l| l.counting.is_some())
        && let Some(script) = player.script.upgrade()
    {
        let probe = probe(PROBES[0]);
        if let Ok(solved) = solve(&player, &probe) {
            cut_player(&script, player, &probe, &solved);
        }
    }
}

fn probe((signature, n): (&str, &str)) -> Challenge {
    Challenge {
        signature: Some(signature.to_owned()),
        n: Some(n.to_owned()),
    }
}

/// Replaces the script of a player that has been counted with its cut copy,
/// once the copy solves the challenge and the probes exactly as the whole
/// player did. The copy is kept loaded; on any doubt the whole player stays. A player that is
/// not counted is returned as it is.
fn cut_player(
    script: &Arc<PlayerScript>,
    mut player: Loaded,
    challenge: &Challenge,
    solved: &Solved,
) -> Option<Loaded> {
    let Some(Counting { whole, bodies }) = player.counting.take() else {
        return Some(player);
    };
    // A probe the player refuses still marks the bodies it ran.
    let probes = PROBES.map(probe);
    let answers = probes.each_ref().map(|probe| solve(&player, probe).ok());
    let ran = player.context.with(|ctx| ctx.eval::<String, _>(RAN).ok());
    drop(player);
    let Some(ran) = ran else {
        script.set_code(Code::Uncut(whole));
        return None;
    };
    let mut marks = vec![false; bodies.len()];
    for index in ran.split(',').filter_map(|i| i.parse::<usize>().ok()) {
        if let Some(mark) = marks.get_mut(index) {
            *mark = true;
        }
    }
    let code = slice::cut(&whole, &bodies, &marks);
    let checked = load(script, code.as_bytes()).ok().filter(|checked| {
        solve(checked, challenge).ok().as_ref() == Some(solved)
            && probes.each_ref().map(|probe| solve(checked, probe).ok()) == answers
    });
    let Some(checked) = checked else {
        tracing::debug!(player = %script.id, "the cut player differs; keeping it whole");
        script.set_code(Code::Uncut(whole));
        return None;
    };
    checked.runtime.run_gc();
    tracing::debug!(
        player = %script.id,
        whole = whole.len(),
        cut = code.len(),
        "player cut to the functions its challenges ran"
    );
    match compress(&code) {
        Ok(code) => script.set_code(Code::Cut(code)),
        Err(error) => {
            tracing::warn!(%error, "the cut player could not be compressed");
            script.set_code(Code::Uncut(code.into()));
        }
    }
    Some(checked)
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

    /// Has `script` evaluated by the time its first challenge comes. The
    /// request that brings the challenge takes longer than that.
    pub fn warm(&self, script: &Arc<PlayerScript>) {
        for _ in 0..2 {
            let Ok(sender) = self.sender() else { return };
            let job = Job {
                script: script.clone(),
                question: None,
            };
            match sender.try_send(job) {
                // A full queue has a player at work already.
                Ok(()) | Err(TrySendError::Full(_)) => return,
                Err(TrySendError::Disconnected(_)) => self.ended(&sender),
            }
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
                question: Some(Question {
                    challenge: challenge.clone(),
                    reply,
                }),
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
        let Code::Whole(code) = script.code() else {
            panic!("a new player is whole")
        };
        assert!(code.contains("'use strict';g.__resonare_url="));
        assert!(code.contains("return Qa.apply"));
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
    async fn a_player_is_cut_after_its_first_challenge_and_throws_on_a_missing_path() {
        // `n` starting with "z" takes a path no counted challenge ran.
        let branching = PLAYER.replace(
            "Ur.prototype.nf=function(){",
            "var Zz=function(m){m.n='z'+m.n};Ur.prototype.nf=function(){if(/^z/.test(this.m.n))Zz(this.m);",
        );
        let engine = JsEngine::default();
        let script = Arc::new(prepare("cut", &branching).unwrap());
        let challenge = |n: &str| Challenge {
            signature: Some("abc=def".into()),
            n: Some(n.into()),
        };
        let first = engine
            .solve(script.clone(), challenge("12345"))
            .await
            .unwrap();
        assert_eq!(first.n.as_deref(), Some("54321_x"));
        // The cut happens after the answer, before the next challenge.
        engine.solve(script.clone(), challenge("1")).await.unwrap();
        assert!(script.is_cut());

        // A new thread loads the cut copy, which solves the counted paths.
        tokio::time::sleep(IDLE_RELEASE * 5).await;
        let again = engine
            .solve(script.clone(), challenge("678"))
            .await
            .unwrap();
        assert_eq!(again.signature.as_deref(), Some("fed=cba"));
        assert_eq!(again.n.as_deref(), Some("876_x"));
        let missing = engine.solve(script, challenge("zz")).await.unwrap_err();
        assert!(missed(&missing), "{missing}");

        // The whole player solves it.
        let whole = Arc::new(prepare("cut", &branching).unwrap());
        let solved = engine.solve(whole, challenge("zz")).await.unwrap();
        assert_eq!(solved.n.as_deref(), Some("zzz_x"));
    }

    #[tokio::test]
    async fn a_player_made_ready_ahead_solves_and_is_cut_even_without_a_challenge() {
        let engine = JsEngine::default();
        let used = Arc::new(prepare("used", PLAYER).unwrap());
        engine.warm(&used);
        let solved = engine.solve(used, challenge(Some("abc=def"), "ab")).await;
        let solved = solved.unwrap();
        assert_eq!(solved.signature.as_deref(), Some("fed=cba"));
        assert_eq!(solved.n.as_deref(), Some("ba_x"));

        // Loaded on a thread that then ends without a question.
        let unused = Arc::new(prepare("unused", PLAYER).unwrap());
        engine.warm(&unused);
        tokio::time::sleep(IDLE_RELEASE * 5).await;
        assert!(unused.is_cut());
        let solved = engine.solve(unused, challenge(None, "cd")).await;
        assert_eq!(solved.unwrap().n.as_deref(), Some("dc_x"));
        assert_eq!(engine.threads.load(std::sync::atomic::Ordering::SeqCst), 2);

        // One that cannot be loaded leaves the thread fit for the next.
        let bad = Arc::new(prepare("bad", &PLAYER.replace("var Ur", "var var Ur")).unwrap());
        engine.warm(&bad);
        assert!(engine.solve(bad, challenge(None, "ab")).await.is_err());
        let good = Arc::new(prepare("good", PLAYER).unwrap());
        assert!(engine.solve(good, challenge(None, "ab")).await.is_ok());
    }

    #[tokio::test]
    async fn a_player_whose_cut_copy_differs_stays_whole() {
        // No two answers of this one agree.
        let player = player_with("", "this.m.n+=Math.random();");
        let engine = JsEngine::default();
        let script = Arc::new(prepare("random", &player).unwrap());
        for _ in 0..2 {
            let solved = engine.solve(script.clone(), challenge(None, "ab")).await;
            solved.unwrap();
        }
        assert!(!script.is_cut());
    }

    /// Where a line of code stands differs between a player and its copies.
    pub(in super::super) const POSITION: &str = r"new Error().stack.replace(/\D/g,'')";

    #[tokio::test]
    async fn a_player_whose_cut_copy_differs_on_a_probe_stays_whole() {
        let first = format!("if(this.m.n.length>15)this.m.n+={POSITION};");
        let player = player_with("var unused=function(){return 1};", &first);
        let engine = JsEngine::default();
        let script = Arc::new(prepare("probed", &player).unwrap());
        for _ in 0..2 {
            let solved = engine.solve(script.clone(), challenge(None, "ab")).await;
            solved.unwrap();
        }
        assert!(!script.is_cut());
    }

    #[tokio::test]
    async fn a_function_whose_source_is_read_is_not_cut() {
        // `clone` never runs; its source is read once while the player loads.
        let player = PLAYER.replace(
            "missingBrowserGlobal.init();",
            "var text=String(Ur.prototype.clone);",
        );
        let player = player.replace("+'_x'", "+text.length");
        let engine = JsEngine::default();
        let script = Arc::new(prepare("inspect", &player).unwrap());
        for _ in 0..2 {
            let solved = engine.solve(script.clone(), challenge(None, "ab")).await;
            assert_eq!(solved.unwrap().n.as_deref(), Some("ba23"));
        }
        assert!(script.is_cut());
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

    fn challenge(signature: Option<&str>, n: &str) -> Challenge {
        Challenge {
            signature: signature.map(Into::into),
            n: Some(n.into()),
        }
    }

    /// `first` runs at the start of the function that transforms `n`.
    pub(in super::super) fn player_with(helpers: &str, first: &str) -> String {
        PLAYER.replace(
            "Ur.prototype.nf=function(){",
            &format!("{helpers}Ur.prototype.nf=function(){{{first}"),
        )
    }

    #[tokio::test]
    async fn a_missing_path_the_player_catches_is_still_missing() {
        let catching = player_with(
            "var Zz=function(m){m.n='z'+m.n};",
            "if(/^z/.test(this.m.n)){try{Zz(this.m)}catch(e){this.m.n='bad'}};",
        );
        let engine = JsEngine::default();
        let script = Arc::new(prepare("caught", &catching).unwrap());
        for n in ["12345", "1"] {
            let challenge = challenge(Some("abc=def"), n);
            engine.solve(script.clone(), challenge).await.unwrap();
        }
        assert!(script.is_cut());
        let missing = engine.solve(script, challenge(None, "zz")).await;
        assert!(missed(&missing.unwrap_err()));
    }

    #[tokio::test]
    async fn a_loaded_player_is_kept_for_the_next_challenge() {
        // Counts its own calls, so each answer tells how long it was kept.
        let player = player_with("var calls=0;", "this.m.n+=++calls;");
        let engine = JsEngine::default();
        let script = Arc::new(prepare("calls", &player).unwrap());
        let mut answers = Vec::new();
        for _ in 0..4 {
            let solved = engine.solve(script.clone(), challenge(None, "n")).await;
            answers.push(solved.unwrap().n.unwrap());
        }
        // The cut copy answered the first one again and then both probes.
        assert_eq!(answers, ["1n_x", "4n_x", "5n_x", "6n_x"]);
    }

    #[tokio::test]
    async fn the_whole_player_is_not_answered_for_by_a_loaded_cut_copy() {
        let branching = player_with(
            "var Zz=function(m){m.n='z'+m.n};",
            "if(/^z/.test(this.m.n))Zz(this.m);",
        );
        let engine = JsEngine::default();
        let cut = Arc::new(prepare("same", &branching).unwrap());
        for n in ["12345", "1"] {
            let challenge = challenge(Some("abc=def"), n);
            engine.solve(cut.clone(), challenge).await.unwrap();
        }
        assert!(cut.is_cut());
        // Fetched again for one challenge while another keeps the copy loaded.
        let whole = Arc::new(prepare("same", &branching).unwrap());
        let solved = engine.solve(whole, challenge(None, "zz")).await.unwrap();
        assert_eq!(solved.n.as_deref(), Some("zzz_x"));
    }

    #[tokio::test]
    async fn counting_does_not_change_what_the_player_computes() {
        let strict = "var check=function(){'use strict';return this===undefined};";
        let source =
            "var check=function(){return String(Ur.prototype.clone)==='function(){return this}'};";
        for helper in [strict, source] {
            let player = player_with(helper, "this.m.n=(check()?'S':'L')+this.m.n;");
            let engine = JsEngine::default();
            let script = Arc::new(prepare("same", &player).unwrap());
            for _ in 0..2 {
                let solved = engine.solve(script.clone(), challenge(None, "abc")).await;
                assert_eq!(solved.unwrap().n.as_deref(), Some("cbaS_x"), "{helper}");
            }
        }
    }
}
