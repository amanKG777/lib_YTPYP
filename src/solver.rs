//! Unscrambles stream links from clients that need YouTube's player JavaScript.
//!
//! Only used for videos the plain app clients are refused. Analysing a new player script takes
//! several seconds, but it is needed only when YouTube releases one, so it is done in the
//! background, saved to disk, and kept loaded. After that a link is solved in milliseconds.
//! The analysis itself is done by yt-dlp's solver (`vendor/ejs`).

use crate::innertube::{api_agent, lock};
use crate::js::{Engine, THREAD_STACK};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SOLVER_LIB: &str = include_str!("../vendor/ejs/yt.solver.lib.min.js");
const SOLVER_CORE: &str = include_str!("../vendor/ejs/yt.solver.core.min.js");
const GLUE: &str = "
function require(name) {
  const r = (lib?.lib ?? lib)[name];
  if (!r) throw 'Missing library: ' + name;
  return r;
}
if (typeof structuredClone !== 'function') {
  globalThis.structuredClone = (x) => JSON.parse(JSON.stringify(x));
}
";

const BUILD_TIMEOUT: Duration = Duration::from_secs(120);
const SOLVE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often to look for a new player script.
const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 3600);
/// Unload the engine after this long without use.
const IDLE_UNLOAD: Duration = Duration::from_secs(20 * 60);
const FILE_MAGIC: &str = "ytpipe-player-1";

/// A player script reduced to its link-solving code.
pub struct Player {
    pub id: String,
    /// Tells YouTube which player's scrambling to use.
    pub signature_timestamp: u32,
    code: String,
}

#[derive(Default)]
struct State {
    cache_dir: Option<PathBuf>,
    player: Option<Arc<Player>>,
    checked_at: Option<Instant>,
    checking: bool,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

/// Its own function so the lock is released before the caller goes on (an `if let` on
/// `lock(state())` would hold it for the whole block).
fn current() -> Option<Arc<Player>> {
    lock(state()).player.clone()
}

/// Held while a player script is being prepared, so it is only done once.
static BUILD: Mutex<()> = Mutex::new(());

pub fn set_cache_dir(dir: Option<PathBuf>) {
    lock(state()).cache_dir = dir;
}

/// Get everything ready in the background so the first restricted video doesn't have to wait.
pub fn prewarm() {
    let _ = std::thread::Builder::new().name("ytpipe-prewarm".into()).spawn(|| {
        lower_priority();
        match player() {
            Ok(p) => {
                let _ = run_job(p, None, None);
            }
            Err(e) => eprintln!("[ytpipe_core] Could not prepare the player script: {}", e),
        }
    });
}

/// The player to use now. A slightly old one is returned at once while a newer one is prepared.
pub fn player() -> Result<Arc<Player>, String> {
    if let Some(p) = current() {
        check_in_background();
        return Ok(p);
    }
    let guard = lock(&BUILD);
    if let Some(p) = current() {
        return Ok(p);
    }
    let dir = lock(state()).cache_dir.clone();
    if let Some(p) = dir.as_deref().and_then(load_from_disk) {
        let p = Arc::new(p);
        lock(state()).player = Some(p.clone());
        drop(guard);
        check_in_background();
        return Ok(p);
    }
    update(&guard)
}

/// Look for a newer player right now. Returns true if there was one.
pub fn refresh() -> Result<bool, String> {
    let before = current().map(|p| p.id.clone());
    let guard = lock(&BUILD);
    let after = update(&guard)?;
    Ok(before.as_deref() != Some(after.id.as_str()))
}

fn check_in_background() {
    {
        let mut st = lock(state());
        if st.checking || st.checked_at.map_or(false, |t| t.elapsed() < CHECK_INTERVAL) {
            return;
        }
        st.checking = true;
    }
    let spawned = std::thread::Builder::new().name("ytpipe-player-check".into()).spawn(|| {
        lower_priority();
        if let Err(e) = refresh() {
            eprintln!("[ytpipe_core] Player script check failed: {}", e);
        }
        let mut st = lock(state());
        st.checking = false;
        // After a failure too, so that being offline doesn't cause a check per video.
        st.checked_at = Some(Instant::now());
    });
    if spawned.is_err() {
        lock(state()).checking = false;
    }
}

fn update(_build_guard: &std::sync::MutexGuard<'_, ()>) -> Result<Arc<Player>, String> {
    let id = latest_player_id()?;
    if let Some(p) = current().filter(|p| p.id == id) {
        lock(state()).checked_at = Some(Instant::now());
        return Ok(p);
    }
    let url = format!("https://www.youtube.com/s/player/{}/player_ias_tcl.vflset/en_US/base.js", id);
    let source = get_text(&url)?;
    let signature_timestamp = find_signature_timestamp(&source).ok_or("Player script has no signature timestamp")?;
    let code = on_js_thread(move || preprocess(&source))??;
    let p = Arc::new(Player { id, signature_timestamp, code });

    let dir = {
        let mut st = lock(state());
        st.player = Some(p.clone());
        st.checked_at = Some(Instant::now());
        st.cache_dir.clone()
    };
    if let Some(dir) = dir {
        if let Err(e) = save_to_disk(&dir, &p) {
            eprintln!("[ytpipe_core] Could not save the player script: {}", e);
        }
    }
    Ok(p)
}

fn get_text(url: &str) -> Result<String, String> {
    use std::io::Read;
    let resp = api_agent().get(url).call().map_err(|e| format!("Player script request failed: {}", e))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(32 << 20)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Player script download failed: {}", e))?;
    String::from_utf8(bytes).map_err(|_| "Player script is not valid text".to_string())
}

fn latest_player_id() -> Result<String, String> {
    find_player_id(&get_text("https://www.youtube.com/iframe_api")?)
        .ok_or_else(|| "Could not find YouTube's current player version".to_string())
}

/// Finds the ID in `.../player/0123abcd/...`, with or without JSON-escaped slashes.
fn find_player_id(text: &str) -> Option<String> {
    let text = text.replace("\\/", "/");
    text.match_indices("player/").find_map(|(i, m)| {
        let id = text.get(i + m.len()..i + m.len() + 8)?;
        let ends = text[i + m.len() + 8..].starts_with('/');
        (ends && is_player_id(id)).then(|| id.to_string())
    })
}

fn is_player_id(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn find_signature_timestamp(js: &str) -> Option<u32> {
    ["signatureTimestamp:", "sts:"].iter().find_map(|key| {
        js.match_indices(key).find_map(|(i, _)| {
            let digits: String = js[i + key.len()..].chars().take_while(char::is_ascii_digit).collect();
            (5..=8).contains(&digits.len()).then(|| digits.parse().ok()).flatten()
        })
    })
}

fn preprocess(player_source: &str) -> Result<String, String> {
    let engine = Engine::new()?;
    engine.eval(&format!("{}\n{}\n{}\n0", SOLVER_LIB, GLUE, SOLVER_CORE), BUILD_TIMEOUT)?;
    let input = json!({ "type": "player", "player": player_source, "output_preprocessed": true, "requests": [] });
    let code = engine.call(
        "(function (i) { return jsc.default(JSON.parse(i)).preprocessed_player })",
        &input.to_string(),
        BUILD_TIMEOUT,
    )?;
    Ok(code)
}

// --- Disk cache ------------------------------------------------------------------------------

fn load_from_disk(dir: &Path) -> Option<Player> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| is_cache_file(&e.file_name().to_string_lossy()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max()
        .and_then(|(_, path)| parse_cache_file(&fs::read_to_string(path).ok()?))
}

fn is_cache_file(name: &str) -> bool {
    name.strip_prefix("player-").and_then(|n| n.strip_suffix(".js")).map_or(false, is_player_id)
}

fn parse_cache_file(text: &str) -> Option<Player> {
    let (header, code) = text.split_once('\n')?;
    let mut parts = header.split(' ');
    if parts.next()? != FILE_MAGIC {
        return None;
    }
    let id = parts.next().filter(|id| is_player_id(id))?.to_string();
    let signature_timestamp = parts.next()?.parse().ok()?;
    let len: usize = parts.next()?.parse().ok()?;
    (code.len() == len).then(|| Player { id, signature_timestamp, code: code.to_string() })
}

fn save_to_disk(dir: &Path, p: &Player) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let name = format!("player-{}.js", p.id);
    let tmp = dir.join(format!("{}.{}.tmp", name, std::process::id()));
    fs::write(&tmp, format!("{} {} {} {}\n{}", FILE_MAGIC, p.id, p.signature_timestamp, p.code.len(), p.code))?;
    if let Err(e) = fs::rename(&tmp, dir.join(&name)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    for old in fs::read_dir(dir)?.flatten() {
        let old_name = old.file_name().to_string_lossy().into_owned();
        if old_name != name && is_cache_file(&old_name) {
            let _ = fs::remove_file(old.path());
        }
    }
    Ok(())
}

// --- Solving ---------------------------------------------------------------------------------

struct Job {
    player: Arc<Player>,
    n: Option<String>,
    sig: Option<String>,
    reply: Sender<Result<Solved, String>>,
}

#[derive(Debug, Default, PartialEq)]
struct Solved {
    n: Option<String>,
    sig: Option<String>,
}

fn run_job(player: Arc<Player>, n: Option<String>, sig: Option<String>) -> Result<Solved, String> {
    static WORKER: Mutex<Option<Sender<Job>>> = Mutex::new(None);
    let (reply, answer) = channel();
    let job = Job { player, n, sig, reply };
    {
        let mut worker = lock(&WORKER);
        let job = match worker.as_ref() {
            Some(tx) => tx.send(job).err().map(|e| e.0),
            None => Some(job),
        };
        if let Some(job) = job {
            let (tx, rx) = channel();
            std::thread::Builder::new()
                .name("ytpipe-solver".into())
                .stack_size(THREAD_STACK)
                .spawn(move || solver_thread(rx))
                .map_err(|e| format!("Could not start the solver: {}", e))?;
            let _ = tx.send(job);
            *worker = Some(tx);
        }
    }
    answer.recv().map_err(|_| "The solver stopped unexpectedly".to_string())?
}

fn solver_thread(jobs: Receiver<Job>) {
    let mut loaded: Option<(String, Engine)> = None;
    loop {
        match jobs.recv_timeout(IDLE_UNLOAD) {
            Ok(job) => {
                let result = solve_job(&mut loaded, &job);
                if result.is_err() {
                    loaded = None;
                }
                let _ = job.reply.send(result);
            }
            Err(RecvTimeoutError::Timeout) => loaded = None,
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn solve_job(loaded: &mut Option<(String, Engine)>, job: &Job) -> Result<Solved, String> {
    if loaded.as_ref().map_or(true, |(id, _)| *id != job.player.id) {
        *loaded = None;
        let engine = Engine::new()?;
        engine.call(
            "(function (code) {
                const r = { n: null, sig: null };
                Function('_result', code)(r);
                globalThis.solvers = r;
                return '';
            })",
            &job.player.code,
            SOLVE_TIMEOUT,
        )?;
        *loaded = Some((job.player.id.clone(), engine));
    }
    let Some((_, engine)) = loaded.as_ref() else { return Err("Solver not loaded".to_string()) };
    if job.n.is_none() && job.sig.is_none() {
        return Ok(Solved::default());
    }
    let out = engine.call(
        "(function (i) {
            i = JSON.parse(i);
            return JSON.stringify({
                n: i.n === null ? null : solvers.n(i.n),
                sig: i.sig === null ? null : solvers.sig(i.sig)
            });
        })",
        &json!({ "n": job.n, "sig": job.sig }).to_string(),
        SOLVE_TIMEOUT,
    )?;
    let out: Value = serde_json::from_str(&out).map_err(|e| format!("Bad solver output: {}", e))?;
    let get = |key: &str, input: &Option<String>| -> Result<Option<String>, String> {
        let Some(input) = input else { return Ok(None) };
        out[key]
            .as_str()
            // On failure the player's own code hands back the input, with or without a prefix.
            .filter(|s| !s.is_empty() && !s.ends_with(input.as_str()))
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| format!("Could not solve the link's '{}' value", key))
    };
    Ok(Solved { n: get("n", &job.n)?, sig: get("sig", &job.sig)? })
}

/// Turns a format's `url` or `signatureCipher` into a working stream URL.
pub fn stream_url(player: &Arc<Player>, format: &Value) -> Result<String, String> {
    let (url, sig, sig_param) = match format["url"].as_str() {
        Some(u) => (u.to_string(), None, String::new()),
        None => {
            let cipher = format["signatureCipher"].as_str().ok_or("Format has no link")?;
            let field = |key: &str| {
                cipher.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == key)).map(|(_, v)| percent_decode(v))
            };
            (
                field("url").ok_or("Scrambled link has no URL")?,
                Some(field("s").ok_or("Scrambled link has no signature")?),
                field("sp").unwrap_or_else(|| "signature".to_string()),
            )
        }
    };
    let raw_n = crate::innertube::query_param(&url, "n").map(str::to_string);
    let solved = run_job(player.clone(), raw_n.as_deref().map(percent_decode), sig)?;

    let mut url = match (raw_n, solved.n) {
        (Some(old), Some(new)) => replace_n(&url, &old, &percent_encode(&new)),
        _ => url,
    };
    if let Some(sig) = solved.sig {
        url.push_str(&format!("&{}={}", sig_param, percent_encode(&sig)));
    }
    Ok(url)
}

fn replace_n(url: &str, old: &str, new: &str) -> String {
    let Some((base, query)) = url.split_once('?') else { return url.to_string() };
    let old = format!("n={}", old);
    let query: Vec<String> =
        query.split('&').map(|kv| if kv == old { format!("n={}", new) } else { kv.to_string() }).collect();
    format!("{}?{}", base, query.join("&"))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{:02X}", b),
        })
        .collect()
}

fn on_js_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    std::thread::Builder::new()
        .name("ytpipe-player-build".into())
        .stack_size(THREAD_STACK)
        .spawn(move || {
            lower_priority();
            f()
        })
        .map_err(|e| format!("Could not start the solver: {}", e))?
        .join()
        .map_err(|_| "The solver crashed".to_string())
}

/// Background work must never make playback stutter.
fn lower_priority() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}

/// Held by tests that use the shared player.
#[cfg(test)]
pub(crate) static GLOBAL_PLAYER_TEST: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// After a restart everything must come from disk, without preparing the script again.
    #[test]
    #[ignore = "hits the network; run with --ignored"]
    fn live_player_survives_restart() {
        let _alone = lock(&GLOBAL_PLAYER_TEST);
        let dir = std::env::temp_dir().join(format!("ytpipe-restart-{}", std::process::id()));
        *lock(state()) = State { cache_dir: Some(dir.clone()), ..State::default() };
        let t = Instant::now();
        let id = player().unwrap().id.clone();
        println!("first preparation {:?}", t.elapsed());

        *lock(state()) = State { cache_dir: Some(dir.clone()), checked_at: Some(Instant::now()), ..State::default() };
        let t = Instant::now();
        let p = player().unwrap();
        assert_eq!(p.id, id);
        println!("from disk {:?}", t.elapsed());
        run_job(p.clone(), Some("abcdefghijklmnop".into()), None).unwrap();
        println!("first link {:?}", t.elapsed());
        assert!(t.elapsed() < Duration::from_secs(5));
        let t = Instant::now();
        run_job(p, Some("ponmlkjihgfedcba".into()), None).unwrap();
        println!("next link {:?}", t.elapsed());
        *lock(state()) = State::default();
        fs::remove_dir_all(&dir).unwrap();
    }

    fn fake_player(id: &str) -> Player {
        Player {
            id: id.into(),
            signature_timestamp: 20802001,
            code: "_result.n = (x) => x.split('').reverse().join(''); _result.sig = (x) => x.slice(1) + '=&';".into(),
        }
    }

    #[test]
    fn finds_player_details() {
        assert_eq!(find_player_id(r"var u='https:\/\/www.youtube.com\/s\/player\/e03ac44d\/www-widgetapi.vflset\/x.js'").as_deref(), Some("e03ac44d"));
        assert_eq!(find_player_id("/s/player/e03ac44d/x"), Some("e03ac44d".into()));
        assert_eq!(find_player_id("/s/player/nothexid/x"), None);
        assert_eq!(find_signature_timestamp("a={sts:1};b={signatureTimestamp:20802001,c:1}"), Some(20802001));
        assert_eq!(find_signature_timestamp("nothing"), None);
    }

    #[test]
    fn loaded_player_is_returned_without_deadlock() {
        let _alone = lock(&GLOBAL_PLAYER_TEST);
        {
            let mut st = lock(state());
            st.player = Some(Arc::new(fake_player("0000000c")));
            st.checked_at = Some(Instant::now());
        }
        let (tx, rx) = channel();
        std::thread::spawn(move || tx.send(player().is_ok()));
        assert!(rx.recv_timeout(Duration::from_secs(5)).expect("deadlock"));
        *lock(state()) = State::default();
    }

    #[test]
    fn unscrambles_links() {
        let p = Arc::new(fake_player("00000001"));
        let f = json!({ "signatureCipher": "s=Xabc&sp=sig&url=https%3A%2F%2Fh%2Fv%3Fxn%3D123%26n%3D123%26e%3D1" });
        assert_eq!(stream_url(&p, &f).unwrap(), "https://h/v?xn=123&n=321&e=1&sig=abc%3D%26");
        assert_eq!(stream_url(&p, &json!({ "url": "https://h/v?n=abc" })).unwrap(), "https://h/v?n=cba");
        assert!(stream_url(&p, &json!({})).is_err());
    }

    #[test]
    fn unchanged_n_is_an_error() {
        let mut p = fake_player("00000002");
        p.code = "_result.n = (x) => 'enhanced_except_' + x;".into();
        assert!(stream_url(&Arc::new(p), &json!({ "url": "https://h/v?n=abc" })).is_err());
    }

    #[test]
    fn disk_cache_round_trip() {
        let dir = std::env::temp_dir().join(format!("ytpipe-test-{}", std::process::id()));
        save_to_disk(&dir, &fake_player("0000000a")).unwrap();
        save_to_disk(&dir, &fake_player("0000000b")).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "old players are removed");
        let p = load_from_disk(&dir).unwrap();
        assert_eq!((p.id.as_str(), p.signature_timestamp), ("0000000b", 20802001));
        fs::write(dir.join("player-0000000b.js"), "ytpipe-player-1 0000000b 20802001 999\ncut off").unwrap();
        assert!(load_from_disk(&dir).is_none(), "damaged files are ignored");
        fs::remove_dir_all(&dir).unwrap();
    }
}
