use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const IOS_PLAYER_URL: &str = "https://youtubei.googleapis.com/youtubei/v1/player?prettyPrint=false";
const ANDROID_VR_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?key=AIzaSyAO_FJ2SlqU8Q4STEHLGCilw_Y9_11qcW8";

const VISIONOS_UA: &str = "com.google.visionos.youtube/1.02(RealityDevice14,1; U; CPU visionOS 25_6_0 like Mac OS X; GB)";

const STREAM_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
const TV_CLIENT_VERSION: &str = "5.20260707";
const TV_UA: &str = "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version";

// Never trust a cached stream URL longer than this, even if `expire=` says otherwise.
const MAX_CACHE_AGE: Duration = Duration::from_secs(3 * 3600);
// Treat a URL as expired this long before its `expire=` timestamp.
const EXPIRY_MARGIN_SECS: u64 = 10 * 60;
const MAX_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration_seconds: u32,
    pub stream_url: String,
    pub mime_type: String,
    /// The visitor identity the link was made for, if any.
    pub(crate) visitor: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SearchItem {
    pub id: String,
    pub title: String,
    pub channel: String,
    pub duration_str: String,
    pub duration_seconds: u32,
}

#[derive(Debug)]
pub enum FetchError {
    /// The stream URL is no longer valid (expired / forbidden). Caller should re-resolve.
    Expired(String),
    Other(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Expired(s) | FetchError::Other(s) => f.write_str(s),
        }
    }
}

/// What YouTube says about a video even when it refuses to play it.
#[derive(Debug, Clone, Default)]
struct Details {
    title: Option<String>,
    channel: Option<String>,
    duration_seconds: Option<u32>,
}

impl Details {
    fn from_response(json: &serde_json::Value) -> Self {
        let d = &json["videoDetails"];
        let text = |key: &str| d[key].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        Details {
            title: text("title"),
            channel: text("author"),
            duration_seconds: text("lengthSeconds").and_then(|s| s.parse().ok()),
        }
    }

    fn or(self, other: Details) -> Self {
        Details {
            title: self.title.or(other.title),
            channel: self.channel.or(other.channel),
            duration_seconds: self.duration_seconds.or(other.duration_seconds),
        }
    }
}

#[derive(Debug)]
enum PlayerError {
    /// YouTube answered, but won't play the video.
    Refused { reason: String, details: Details },
    /// Network problems and the like.
    Other(String),
}

impl From<String> for PlayerError {
    fn from(e: String) -> Self {
        PlayerError::Other(e)
    }
}

impl std::fmt::Display for PlayerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlayerError::Refused { reason, .. } => write!(f, "Playability status: {}", reason),
            PlayerError::Other(e) => f.write_str(e),
        }
    }
}

impl PlayerError {
    /// YouTube wants a login, but because of who is asking rather than because of the video.
    fn is_distrusted(&self) -> bool {
        matches!(self, PlayerError::Refused { reason, .. }
            if reason.starts_with("LOGIN_REQUIRED") && !reason.to_ascii_lowercase().contains("private"))
            && !self.is_age_restriction()
    }

    fn is_age_restriction(&self) -> bool {
        let PlayerError::Refused { reason, .. } = self else { return false };
        let reason = reason.to_ascii_lowercase();
        ["confirm your age", "age-restricted", "inappropriate for some users", "age_verification", "age_check"]
            .iter()
            .any(|s| reason.contains(s))
    }
}

type PlayerResult = Result<VideoInfo, PlayerError>;

struct CacheEntry {
    info: VideoInfo,
    client: &'static str,
    fetched_at: Instant,
    expires_unix: Option<u64>,
}

impl CacheEntry {
    fn is_fresh(&self) -> bool {
        if self.fetched_at.elapsed() >= MAX_CACHE_AGE {
            return false;
        }
        match self.expires_unix {
            Some(exp) => unix_now() + EXPIRY_MARGIN_SECS < exp,
            None => true,
        }
    }
}

static CACHE: OnceLock<Mutex<HashMap<String, CacheEntry>>> = OnceLock::new();

/// Lock a mutex, recovering from poisoning instead of panicking (panics must never cross the C ABI).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn get_cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn query_param<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or(query);
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

/// Take the leading path segment (up to `?`, `&`, `#`, `/`) and validate it as a video ID.
fn leading_id(s: &str) -> Option<String> {
    let end = s.find(['?', '&', '#', '/']).unwrap_or(s.len());
    let id = &s[..end];
    is_valid_video_id(id).then(|| id.to_string())
}

pub fn extract_video_id(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }

    if is_valid_video_id(s) {
        return Some(s.to_string());
    }

    for scheme in ["youtube://", "yt://"] {
        if s.len() >= scheme.len() && s[..scheme.len()].eq_ignore_ascii_case(scheme) {
            return leading_id(s[scheme.len()..].trim_start_matches('/'));
        }
    }

    if let Some(v) = query_param(s, "v") {
        if is_valid_video_id(v) {
            return Some(v.to_string());
        }
    }

    for marker in ["youtu.be/", "/shorts/", "/embed/", "/live/", "/v/", "/e/"] {
        if let Some(idx) = s.find(marker) {
            if let Some(id) = leading_id(&s[idx + marker.len()..]) {
                return Some(id);
            }
        }
    }

    None
}

/// Forget all resolved links, e.g. because the login changed.
pub fn clear_cache() {
    lock(get_cache()).clear();
}

/// About a third of new visitor identities are not trusted from the start (seen in December
/// 2026). One that is trusted stays so for a long time.
const IDENTITY_TRIES: usize = 5;
/// A link rejected this soon after it was made never worked, rather than having expired.
const NEVER_WORKED: Duration = Duration::from_secs(60);
/// How long to avoid a client for a video after that.
const AVOID_CLIENT: Duration = Duration::from_secs(60);

static AVOIDED: Mutex<Vec<(String, &'static str, Instant)>> = Mutex::new(Vec::new());

fn is_avoided(video_id: &str, client: &str) -> bool {
    let mut avoided = lock(&AVOIDED);
    avoided.retain(|(_, _, since)| since.elapsed() < AVOID_CLIENT);
    let failures = avoided.iter().filter(|(v, c, _)| v == video_id && *c == client).count();
    // The first client gets more chances, since a new visitor identity usually helps it.
    failures >= if client == "VISIONOS" { IDENTITY_TRIES } else { 1 }
}

/// With an identity YouTube has stopped trusting, new links are rejected as well. Does nothing if
/// it was already replaced, as when several requests are refused at once.
fn forget_visitor(distrusted: &str) {
    let mut v = lock(VISITOR_DATA.get_or_init(|| Mutex::new(None)));
    if v.as_ref().map_or(false, |(current, _)| current == distrusted) {
        *v = None;
    }
}

pub fn invalidate(video_id: &str) {
    let removed = lock(get_cache()).remove(video_id);
    if let Some(visitor) = removed.as_ref().and_then(|e| e.info.visitor.as_deref()) {
        forget_visitor(visitor);
    }
    if let Some(entry) = removed.filter(|e| e.fetched_at.elapsed() < NEVER_WORKED) {
        // The same client would only hand out another bad link.
        lock(&AVOIDED).push((video_id.to_string(), entry.client, Instant::now()));
    }
}

fn cache_insert(info: &VideoInfo, client: &'static str) {
    let expires_unix = query_param(&info.stream_url, "expire").and_then(|e| e.parse::<u64>().ok());
    let mut cache = lock(get_cache());
    cache.retain(|_, e| e.is_fresh());
    if cache.len() >= MAX_CACHE_ENTRIES {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, e)| e.fetched_at)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(
        info.id.clone(),
        CacheEntry {
            info: info.clone(),
            client,
            fetched_at: Instant::now(),
            expires_unix,
        },
    );
}

pub fn get_video_info(video_id: &str) -> Result<VideoInfo, String> {
    {
        let cache = lock(get_cache());
        if let Some(entry) = cache.get(video_id) {
            if entry.is_fresh() {
                return Ok(entry.info.clone());
            }
        }
    }

    let clients: [(&'static str, fn(&str) -> PlayerResult); 3] = [
        ("VISIONOS", fetch_via_visionos),
        ("IOS", fetch_via_ios),
        ("ANDROID_VR", fetch_via_android_vr),
    ];

    let mut errors = Vec::new();
    let mut refused: Option<Details> = None;
    let mut age_restricted = false;
    for (name, fetch) in clients {
        if is_avoided(video_id, name) {
            errors.push(format!("{}: its link was rejected", name));
            refused.get_or_insert_with(Details::default);
            continue;
        }
        match fetch(video_id) {
            Ok(info) => {
                cache_insert(&info, name);
                return Ok(info);
            }
            Err(e) => {
                eprintln!("[ytpipe_core] {} client failed for {}: {}", name, video_id, e);
                errors.push(format!("{}: {}", name, e));
                let age = e.is_age_restriction();
                if let PlayerError::Refused { details, .. } = e {
                    refused = Some(refused.unwrap_or_default().or(details));
                }
                if age {
                    // The other app clients get the same answer, so don't spend time on them.
                    age_restricted = true;
                    break;
                }
            }
        }
    }

    // Only now, when YouTube has said no to an anonymous request, is the user's login used.
    if let Some(details) = refused.filter(|_| crate::auth::is_configured()) {
        match fetch_signed_in(video_id, details) {
            Ok(info) => {
                cache_insert(&info, "TV");
                return Ok(info);
            }
            Err(e) => {
                let e = match e {
                    PlayerError::Refused { reason, .. } => reason,
                    PlayerError::Other(e) => e,
                };
                return Err(format!("Video {} needs a YouTube login, but that failed: {}", video_id, e));
            }
        }
    }
    if age_restricted {
        return Err(format!(
            "Video {} is age-restricted. YouTube only plays it with the cookies of a signed-in account, and none are set up",
            video_id
        ));
    }

    Err(format!(
        "Failed to retrieve playable audio for video {} ({})",
        video_id,
        errors.join("; ")
    ))
}

fn random_string(len: usize) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    // splitmix64-style mixing so consecutive calls produce unrelated strings
    let mut state = nanos ^ n.wrapping_mul(0x9E3779B97F4A7C15);
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        state = state.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^= z >> 31;
        out.push(ALPHABET[(z % ALPHABET.len() as u64) as usize] as char);
    }
    out
}

pub(crate) fn api_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout(Duration::from_secs(15))
            .build()
    })
}

static VISITOR_DATA: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();

fn visionos_client_context() -> serde_json::Value {
    serde_json::json!({
        "clientName": "VISIONOS",
        "clientVersion": "1.02",
        "clientScreen": "WATCH",
        "platform": "MOBILE",
        "deviceMake": "Apple",
        "deviceModel": "RealityDevice14,1",
        "osName": "visionOS",
        "osVersion": "25.6.0.23O471",
        "hl": "en-GB",
        "gl": "GB",
        "utcOffsetMinutes": 0
    })
}

fn get_visitor_data() -> Result<String, String> {
    let mutex = VISITOR_DATA.get_or_init(|| Mutex::new(None));
    {
        let guard = lock(mutex);
        if let Some((ref vd, fetched_at)) = *guard {
            if fetched_at.elapsed() < Duration::from_secs(24 * 3600) {
                return Ok(vd.clone());
            }
        }
    }

    let payload = serde_json::json!({ "context": { "client": visionos_client_context() } });

    let resp = api_agent()
        .post("https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false")
        .set("Content-Type", "application/json")
        .set("User-Agent", VISIONOS_UA)
        .send_json(payload)
        .map_err(|e| format!("Failed to fetch visitor_id: {}", e))?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("Failed to parse visitor_id response: {}", e))?;

    let vd = json["responseContext"]["visitorData"]
        .as_str()
        .ok_or_else(|| "visitorData missing in response".to_string())?
        .to_string();

    *lock(mutex) = Some((vd.clone(), Instant::now()));
    Ok(vd)
}

/// The only app client whose links work for the whole file (the others' usually stop after about
/// 1 MB), and only with a visitor identity YouTube trusts. So it is worth trying a new one.
fn fetch_via_visionos(video_id: &str) -> PlayerResult {
    let mut tried = 0;
    loop {
        tried += 1;
        let visitor = get_visitor_data().unwrap_or_default();
        match visionos_request(video_id, &visitor) {
            Err(e) if e.is_distrusted() && tried < IDENTITY_TRIES => {
                eprintln!("[ytpipe_core] Trying {} with a new visitor identity: {}", video_id, e);
                forget_visitor(&visitor);
            }
            result => return result.map(|info| VideoInfo { visitor: Some(visitor), ..info }),
        }
    }
}

fn visionos_request(video_id: &str, visitor_data: &str) -> PlayerResult {
    let t_param = random_string(12);
    let cpn = random_string(16);

    let mut client = visionos_client_context();
    if !visitor_data.is_empty() {
        client["visitorData"] = serde_json::Value::String(visitor_data.to_string());
    }

    let payload = serde_json::json!({
        "context": {
            "client": client,
            "request": {
                "internalExperimentFlags": [],
                "useSsl": true
            },
            "user": {
                "lockedSafetyMode": false
            }
        },
        "videoId": video_id,
        "cpn": cpn,
        "contentCheckOk": true,
        "racyCheckOk": true
    });

    let url = format!(
        "https://youtubei.googleapis.com/youtubei/v1/player?prettyPrint=false&t={}&id={}",
        t_param, video_id
    );

    let resp = api_agent()
        .post(&url)
        .set("Content-Type", "application/json")
        .set("User-Agent", VISIONOS_UA)
        .set("X-Goog-Api-Format-Version", "2")
        .send_json(payload)
        .map_err(|e| format!("VISIONOS player request failed: {}", e))?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("Failed to parse VISIONOS response JSON: {}", e))?;

    parse_player_response(video_id, &cpn, &json)
}

fn fetch_via_ios(video_id: &str) -> PlayerResult {
    let cpn = random_string(16);
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "IOS",
                "clientVersion": "21.03.2",
                "deviceMake": "Apple",
                "deviceModel": "iPhone16,2",
                "osName": "iOS",
                "osVersion": "18.7.2.22H124",
                "hl": "en",
                "gl": "US"
            }
        },
        "videoId": video_id,
        "cpn": cpn,
        "contentCheckOk": true,
        "racyCheckOk": true
    });

    let resp = api_agent()
        .post(IOS_PLAYER_URL)
        .set("Content-Type", "application/json")
        .set("User-Agent", "com.google.ios.youtube/21.03.2 (iPhone16,2; U; CPU iOS 18_7_2 like Mac OS X; en_US)")
        .set("X-Goog-Api-Format-Version", "2")
        .send_json(payload)
        .map_err(|e| format!("IOS HTTP request failed: {}", e))?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("Failed to parse response JSON: {}", e))?;

    parse_checked_response(video_id, &cpn, &json)
}

fn fetch_via_android_vr(video_id: &str) -> PlayerResult {
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "ANDROID_VR",
                "clientVersion": "1.56.21",
                "hl": "en",
                "gl": "US"
            }
        },
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true
    });

    let resp = api_agent()
        .post(ANDROID_VR_PLAYER_URL)
        .set("Content-Type", "application/json")
        .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
        .send_json(payload)
        .map_err(|e| format!("ANDROID_VR HTTP request failed: {}", e))?;

    let json: serde_json::Value = resp
        .into_json()
        .map_err(|e| format!("Failed to parse response JSON: {}", e))?;

    parse_checked_response(video_id, "", &json)
}

/// Resolves a video with the user's login. `details` is what is already known about it.
fn fetch_signed_in(video_id: &str, details: Details) -> PlayerResult {
    let session = crate::auth::session()?;
    // The TV client leaves out the title. It is only still unknown for private videos.
    let details = if details.title.is_none() {
        let known = crate::browse::signed_in_player(&session, video_id).map(|json| Details::from_response(&json));
        details.or(known.unwrap_or_default())
    } else {
        details
    };
    match fetch_via_tv(video_id, Some(&session), &details) {
        // Browsers renew their cookies from time to time, so try once with fresh ones.
        Err(PlayerError::Refused { .. }) if crate::auth::discard(&session) => {
            fetch_via_tv(video_id, Some(&*crate::auth::session()?), &details)
        }
        result => result,
    }
}

/// The TV client accepts a login, unlike the app clients. Its links are scrambled.
fn fetch_via_tv(video_id: &str, session: Option<&crate::auth::Session>, details: &Details) -> PlayerResult {
    let result = tv_request(video_id, session, details, &crate::solver::player()?);
    // YouTube says this when it no longer accepts the player version.
    let outdated = matches!(&result, Err(PlayerError::Refused { reason, .. }) if reason.contains("needs to be reloaded"));
    if outdated && crate::solver::refresh()? {
        return tv_request(video_id, session, details, &crate::solver::player()?);
    }
    result
}

/// The playback being reported to the signed-in user's watch history.
struct Reporting {
    video_id: String,
    play_id: u32,
    /// Ties the reports of one playback together.
    cpn: String,
    playback_url: String,
    watchtime_url: String,
    started: Instant,
}

/// Tells YouTube that the user listened from `from` to `to` (seconds). That puts the video in their
/// history, and YouTube offers to continue from `to` (not for short and music videos). Calls with the same `play_id` belong to one
/// playback of the video; `stopped` ends it, and is what makes YouTube reliably save the position.
/// The same reports as YouTube's own player sends.
pub fn report_playback(video_id: &str, play_id: u32, from: f64, to: f64, stopped: bool) -> Result<(), String> {
    static CURRENT: Mutex<Option<Reporting>> = Mutex::new(None);
    // Held throughout, so that reports arrive in order.
    let mut current = lock(&CURRENT);
    let session = crate::auth::session()?;
    let is_same = current.as_ref().map_or(false, |r| r.video_id == video_id && r.play_id == play_id);
    if !is_same {
        *current = None;
        let player = crate::solver::player()?;
        let json = crate::browse::signed_in_playback(&session, video_id, player.signature_timestamp)?;
        let address = |key: &str| {
            json["playbackTracking"][key]["baseUrl"].as_str().map(str::to_string).ok_or_else(|| {
                let reason = json["playabilityStatus"]["reason"].as_str().unwrap_or("no reason given");
                format!("YouTube gave no address to report to ({})", reason)
            })
        };
        let new = Reporting {
            video_id: video_id.to_string(),
            play_id,
            cpn: random_string(16),
            playback_url: address("videostatsPlaybackUrl")?,
            watchtime_url: address("videostatsWatchtimeUrl")?,
            // The first report comes when `to` was reached.
            started: Instant::now().checked_sub(Duration::from_secs_f64((to - from).clamp(0.0, 86_400.0))).unwrap_or_else(Instant::now),
        };
        session.report(&report_url(&new.playback_url, &new.cpn, from, 0.0, None)).map_err(not_taken)?;
        *current = Some(new);
    }
    let Some(r) = current.as_ref() else { return Ok(()) };
    let url = report_url(&r.watchtime_url, &r.cpn, to, r.started.elapsed().as_secs_f64(), Some((from, to)));
    let state = if stopped { "&state=paused&final=1" } else { "&state=playing" };
    session.report(&(url + state)).map_err(not_taken)
}

fn not_taken(e: String) -> String {
    format!("YouTube didn't take the report: {}", e)
}

/// `elapsed` is the time since the playback began.
fn report_url(base: &str, cpn: &str, position: f64, elapsed: f64, listened: Option<(f64, f64)>) -> String {
    let seconds = |s: f64| format!("{:.3}", s.max(0.0));
    let mut set = vec![("ver", "2".to_string()), ("cpn", cpn.to_string()), ("cmt", seconds(position)), ("el", "detailpage".to_string()), ("rt", seconds(elapsed))];
    if let Some((from, to)) = listened {
        set.extend([("st", seconds(from)), ("et", seconds(to))]);
    }
    let (path, query) = base.split_once('?').unwrap_or((base, ""));
    let kept = query.split('&').filter(|kv| {
        let key = kv.split('=').next().unwrap_or("");
        !key.is_empty() && !set.iter().any(|(k, _)| *k == key)
    });
    let all: Vec<String> = kept.map(str::to_string).chain(set.iter().map(|(k, v)| format!("{}={}", k, v))).collect();
    format!("{}?{}", path, all.join("&"))
}

/// How long YouTube holds back the links because of an ad before the video. Asking sooner is
/// answered with HTTP 403.
fn ad_wait(json: &serde_json::Value) -> Duration {
    fn seconds(renderer: &serde_json::Value) -> f64 {
        let video = &renderer["instreamVideoAdRenderer"];
        let number = |v: &serde_json::Value| v.as_f64().or_else(|| v.as_str()?.parse().ok());
        // A skippable ad only has to be waited for until it can be skipped.
        if let Some(ms) = number(&video["skipOffsetMilliseconds"]) {
            return ms / 1000.0;
        }
        video["playerVars"]
            .as_str()
            .and_then(|vars| vars.split('&').find_map(|kv| kv.strip_prefix("length_seconds=")))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0)
    }
    let mut total = 0.0;
    for p in json["adPlacements"].as_array().into_iter().flatten().map(|p| &p["adPlacementRenderer"]) {
        if p["config"]["adPlacementConfig"]["kind"] == "AD_PLACEMENT_KIND_START" {
            total += seconds(&p["renderer"]);
        }
    }
    for slot in json["adSlots"].as_array().into_iter().flatten().map(|s| &s["adSlotRenderer"]) {
        if slot["adSlotMetadata"]["triggerEvent"] == "SLOT_TRIGGER_EVENT_BEFORE_CONTENT" {
            let layout = |l: &serde_json::Value| l["playerBytesAdLayoutRenderer"]["renderingContent"].clone();
            let content = layout(&slot["fulfillmentContent"]["fulfilledLayout"]);
            total += seconds(&content);
            let several = &content["playerBytesSequentialLayoutRenderer"]["sequentialLayouts"];
            total += several.as_array().into_iter().flatten().map(|l| seconds(&layout(l))).sum::<f64>();
        }
    }
    if total > 0.0 {
        // A little extra, because being early costs far more than being late.
        Duration::from_secs_f64((total + 0.5).min(60.0))
    } else {
        Duration::ZERO
    }
}

fn tv_request(
    video_id: &str,
    session: Option<&crate::auth::Session>,
    details: &Details,
    player: &std::sync::Arc<crate::solver::Player>,
) -> PlayerResult {
    let cpn = random_string(16);
    let visitor_data = match session.and_then(|s| s.visitor_data()) {
        Some(v) => v.to_string(),
        None => get_visitor_data().unwrap_or_default(),
    };
    let mut client = serde_json::json!({
        "clientName": "TVHTML5",
        "clientVersion": TV_CLIENT_VERSION,
        "userAgent": TV_UA,
        "hl": "en",
        "utcOffsetMinutes": 0
    });
    if !visitor_data.is_empty() {
        client["visitorData"] = serde_json::Value::String(visitor_data.clone());
    }
    let payload = serde_json::json!({
        "context": { "client": client },
        "videoId": video_id,
        "cpn": cpn,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "playbackContext": {
            "contentPlaybackContext": {
                "html5Preference": "HTML5_PREF_WANTS",
                "signatureTimestamp": player.signature_timestamp
            },
            // Asks for no ad before the video, like yt-dlp's use_ad_playback_context. With an ad,
            // the links only start working once it would be over (see ad_wait).
            "adPlaybackContext": { "pyv": true }
        }
    });

    let endpoint = "player?prettyPrint=false";
    let req = match session {
        Some(s) => s.post(endpoint),
        None => api_agent()
            .post(&format!("https://www.youtube.com/youtubei/v1/{}", endpoint))
            .set("Content-Type", "application/json")
            .set("Origin", "https://www.youtube.com")
            .set("X-Goog-Visitor-Id", &visitor_data),
    };
    let mut json: serde_json::Value = req
        .set("User-Agent", TV_UA)
        .set("X-YouTube-Client-Name", "7")
        .set("X-YouTube-Client-Version", TV_CLIENT_VERSION)
        .send_json(payload)
        .map_err(|e| format!("TV player request failed: {}", e))?
        .into_json()
        .map_err(|e| format!("Failed to parse TV response JSON: {}", e))?;

    let available_at = Instant::now() + ad_wait(&json);
    if json["videoDetails"].is_object() {
        let d = Details::from_response(&json).or(details.clone());
        json["videoDetails"]["title"] = d.title.into();
        json["videoDetails"]["author"] = d.channel.into();
        json["videoDetails"]["lengthSeconds"] = d.duration_seconds.map(|s| s.to_string()).into();
    }

    // Unscramble just the format that will be played, then handle it like the other clients'.
    let best = json["streamingData"]["adaptiveFormats"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["mimeType"].as_str().unwrap_or("").starts_with("audio/"))
        .filter(|f| f["url"].is_string() || f["signatureCipher"].is_string())
        .max_by_key(|f| format_rank(f))
        .cloned();
    if let Some(mut format) = best {
        format["url"] = serde_json::Value::String(crate::solver::stream_url(player, &format)?);
        json["streamingData"]["adaptiveFormats"] = serde_json::json!([format]);
    }
    let info = parse_player_response(video_id, &cpn, &json)?;
    hold_back(&info.stream_url, available_at);
    Ok(info)
}

/// Links that may not be used yet.
static HELD_BACK: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn hold_back(url: &str, until: Instant) {
    let now = Instant::now();
    let mut held = lock(&HELD_BACK);
    held.retain(|(_, t)| *t > now);
    if until > now {
        held.push((url.to_string(), until));
    }
}

/// Waits until YouTube allows `url` to be used. Links of the normal clients never wait.
fn wait_until_available(url: &str) {
    let until = lock(&HELD_BACK).iter().find(|(u, _)| u == url).map(|(_, t)| *t);
    if let Some(wait) = until.and_then(|t| t.checked_duration_since(Instant::now())) {
        std::thread::sleep(wait);
    }
}

/// Ranking key for an audio format; higher is better.
/// Original-language track beats auto-dubbed ones, non-DRC beats DRC, then bitrate.
fn format_rank(f: &serde_json::Value) -> (bool, bool, u64) {
    let track = &f["audioTrack"];
    let is_default = if track.is_object() {
        track["audioIsDefault"].as_bool().unwrap_or(false)
            || track["displayName"]
                .as_str()
                .map(|n| n.to_ascii_lowercase().contains("original"))
                .unwrap_or(false)
    } else {
        true
    };
    let is_drc = f["isDrc"].as_bool().unwrap_or(false);
    let bitrate = f["bitrate"].as_u64().unwrap_or(0);
    (is_default, !is_drc, bitrate)
}

fn parse_player_response(video_id: &str, cpn: &str, json: &serde_json::Value) -> PlayerResult {
    parse_response(video_id, cpn, json, |_| true)
}

/// For the backup clients: YouTube's servers reject some of the links these are given, so use
/// the best one that works.
fn parse_checked_response(video_id: &str, cpn: &str, json: &serde_json::Value) -> PlayerResult {
    parse_response(video_id, cpn, json, link_works)
}

/// Asks for the start and the end, since some links only give out the first part of a file.
/// Only the answer's headers are waited for.
fn link_works(url: &str) -> bool {
    let size = query_param(url, "clen").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let mut ranges = vec![(0, 1024 * 1024 - 1)];
    if size > 1024 * 1024 {
        ranges.push((size - 1024, size - 1));
    }
    ranges.into_iter().all(|(start, end)| {
        let answer = get_stream_agent()
            .get(url)
            .set("User-Agent", STREAM_UA)
            .set("Range", &format!("bytes={}-{}", start, end))
            .call();
        // A network problem says nothing about the link.
        !matches!(answer, Err(ureq::Error::Status(..)))
    })
}

fn parse_response(
    video_id: &str,
    cpn: &str,
    json: &serde_json::Value,
    usable: impl Fn(&str) -> bool,
) -> PlayerResult {
    let status = json["playabilityStatus"]["status"].as_str().unwrap_or("UNKNOWN");

    if status != "OK" {
        let reason = json["playabilityStatus"]["reason"]
            .as_str()
            .unwrap_or("Video unplayable");
        return Err(PlayerError::Refused {
            reason: format!("{} ({})", status, reason),
            details: Details::from_response(json),
        });
    }

    let details = &json["videoDetails"];
    if let Some(returned_id) = details["videoId"].as_str() {
        if returned_id != video_id {
            return Err(format!("Player returned a different video ({})", returned_id).into());
        }
    }
    let title = details["title"].as_str().unwrap_or("Unknown Title").to_string();
    let channel = details["author"].as_str().unwrap_or("Unknown Channel").to_string();
    let duration_sec = details["lengthSeconds"]
        .as_str()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);

    let mut formats: Vec<&serde_json::Value> = json["streamingData"]["adaptiveFormats"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["mimeType"].as_str().unwrap_or("").starts_with("audio/"))
        .filter(|f| f["url"].as_str().is_some())
        .collect();
    if formats.is_empty() {
        return Err("No direct playable audio streams found in response".to_string().into());
    }
    formats.sort_by_key(|f| std::cmp::Reverse(format_rank(f)));
    let with_cpn = |f: &serde_json::Value| format!("{}&cpn={}", f["url"].as_str().unwrap_or_default(), cpn);
    let fmt = formats.into_iter().find(|f| usable(&with_cpn(f))).ok_or_else(|| PlayerError::Refused {
        reason: "OK (but all its links were rejected)".to_string(),
        details: Details::from_response(json),
    })?;

    let mut raw_url = fmt["url"].as_str().unwrap_or_default().to_string();
    let mime_type = fmt["mimeType"].as_str().unwrap_or("audio/webm").to_string();

    let sep = |u: &str| if u.contains('?') { '&' } else { '?' };

    // Append client playback nonce (cpn) to avoid CDN chunk throttling
    if !cpn.is_empty() && query_param(&raw_url, "cpn").is_none() {
        let s = sep(&raw_url);
        raw_url.push_str(&format!("{}cpn={}", s, cpn));
    }

    // Extension hint so foobar2000's input manager recognizes the container
    if query_param(&raw_url, "file").is_none() {
        let ext = if mime_type.contains("webm") || mime_type.contains("opus") {
            Some("webm")
        } else if mime_type.contains("mp4") || mime_type.contains("m4a") || mime_type.contains("aac") {
            Some("m4a")
        } else {
            None
        };
        if let Some(ext) = ext {
            let s = sep(&raw_url);
            raw_url.push_str(&format!("{}file=audio.{}", s, ext));
        }
    }

    Ok(VideoInfo {
        id: video_id.to_string(),
        title,
        channel,
        duration_seconds: duration_sec,
        stream_url: raw_url,
        mime_type,
        visitor: None,
    })
}

pub fn search(query: &str, max_results: usize) -> Result<Vec<SearchItem>, String> {
    let page = crate::browse::search_page(query, crate::browse::ItemKind::Video, None)?;
    Ok(page
        .items
        .into_iter()
        .take(max_results)
        .map(|i| SearchItem {
            id: i.id,
            title: i.title,
            channel: i.channel,
            duration_str: i.info,
            duration_seconds: i.duration_seconds,
        })
        .collect())
}

fn get_stream_agent() -> &'static ureq::Agent {
    static STREAM_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    STREAM_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(15))
            .build()
    })
}

/// Fetch bytes [start, end] into `out`. Returns (bytes written, total resource size or 0 if unknown).
pub fn fetch_range(url: &str, start: u64, end: u64, out: &mut [u8]) -> Result<(usize, u64), FetchError> {
    if end < start {
        return Err(FetchError::Other(format!("Invalid range {}-{}", start, end)));
    }
    wait_until_available(url);
    let range_header = format!("bytes={}-{}", start, end);

    let resp = match get_stream_agent()
        .get(url)
        .set("User-Agent", STREAM_UA)
        .set("Range", &range_header)
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::Status(code @ (401 | 403 | 404 | 410), _)) => {
            return Err(FetchError::Expired(format!("Stream URL rejected with HTTP {}", code)));
        }
        Err(e) => return Err(FetchError::Other(format!("HTTP Range request failed: {}", e))),
    };

    let status = resp.status();
    let total_size;
    match status {
        206 => {
            // Content-Range: bytes <first>-<last>/<total>
            let cr = resp.header("Content-Range").unwrap_or("");
            let (range_part, total_part) = cr.rsplit_once('/').unwrap_or(("", ""));
            total_size = total_part.trim().parse::<u64>().unwrap_or(0);
            let first = range_part
                .trim()
                .trim_start_matches("bytes")
                .trim()
                .split('-')
                .next()
                .and_then(|s| s.trim().parse::<u64>().ok());
            if let Some(first) = first {
                if first != start {
                    return Err(FetchError::Other(format!(
                        "Server returned range starting at {} instead of {}",
                        first, start
                    )));
                }
            }
        }
        200 => {
            // Server ignored Range. Only usable when we asked from the beginning.
            if start != 0 {
                return Err(FetchError::Other("Server ignored Range header".to_string()));
            }
            total_size = resp
                .header("Content-Length")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
        }
        _ => {
            return Err(FetchError::Other(format!("Unexpected HTTP status {}", status)));
        }
    }

    let wanted = ((end - start + 1).min(out.len() as u64)) as usize;
    let mut reader = resp.into_reader().take(wanted as u64);
    let mut filled = 0usize;
    while filled < wanted {
        match reader.read(&mut out[filled..wanted]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if filled == 0 {
                    return Err(FetchError::Other(format!("Failed to read stream bytes: {}", e)));
                }
                break;
            }
        }
    }

    if filled == 0 {
        return Err(FetchError::Other("Empty response body".to_string()));
    }
    Ok((filled, total_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        let id = "dQw4w9WgXcQ";
        for s in [
            "dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=10",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RD",
            "https://m.youtube.com/watch?v=dQw4w9WgXcQ#t=3",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ?autoplay=1",
            "https://www.youtube.com/live/dQw4w9WgXcQ?si=x",
            "youtube://dQw4w9WgXcQ",
            "yt://dQw4w9WgXcQ",
            "YouTube://dQw4w9WgXcQ",
            "  dQw4w9WgXcQ  ",
        ] {
            assert_eq!(extract_video_id(s).as_deref(), Some(id), "{}", s);
        }
        for s in ["", "hello", "youtube://short", "https://example.com/watch?v=bad", "https://youtu.be/"] {
            assert_eq!(extract_video_id(s), None, "{}", s);
        }
    }

    #[test]
    #[ignore = "hits the network; run with --ignored"]
    fn live_pipeline() {
        let results = search("rick astley never gonna give you up", 5).expect("search");
        assert!(!results.is_empty());
        let info = get_video_info(&results[0].id).expect("player");
        assert!(info.mime_type.starts_with("audio/"));
        let mut buf = vec![0u8; 64 * 1024];
        let (n, total) = fetch_range(&info.stream_url, 0, buf.len() as u64 - 1, &mut buf).expect("range0");
        assert_eq!(n, buf.len());
        assert!(total > buf.len() as u64);
        let (n2, _) = fetch_range(&info.stream_url, 1000, 1999, &mut buf).expect("range1000");
        assert_eq!(n2, 1000);
        println!("{} | {} | {} | {} bytes", info.title, info.channel, info.mime_type, total);
    }

    fn refusal(status: &str, reason: &str) -> PlayerError {
        let json = serde_json::json!({
            "playabilityStatus": { "status": status, "reason": reason },
            "videoDetails": { "title": "T", "author": "A", "lengthSeconds": "142" }
        });
        parse_player_response("dQw4w9WgXcQ", "", &json).unwrap_err()
    }

    #[test]
    fn refusals_are_recognised() {
        assert!(refusal("LOGIN_REQUIRED", "Sign in to confirm your age").is_age_restriction());
        assert!(refusal("LOGIN_REQUIRED", "This video may be inappropriate for some users.").is_age_restriction());
        let bot = refusal("LOGIN_REQUIRED", "Sign in to confirm you're not a bot");
        assert!(!bot.is_age_restriction() && bot.is_distrusted());
        assert!(!refusal("LOGIN_REQUIRED", "Sign in to confirm your age").is_distrusted());
        assert!(!refusal("LOGIN_REQUIRED", "This video is private").is_distrusted());
        assert!(!refusal("UNPLAYABLE", "Video unavailable").is_distrusted());
        assert!(!PlayerError::Other("confirm your age".into()).is_age_restriction());
        let PlayerError::Refused { details, .. } = refusal("LOGIN_REQUIRED", "x") else { panic!() };
        assert_eq!((details.title.as_deref(), details.duration_seconds), (Some("T"), Some(142)));
    }

    #[test]
    fn next_best_format_is_used_when_a_link_is_rejected() {
        let f = |mime: &str, rate: u32| serde_json::json!({ "mimeType": mime, "bitrate": rate, "url": format!("https://h/v?r={}", rate) });
        let json = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": { "adaptiveFormats": [f("audio/webm", 50), f("audio/mp4", 130), f("audio/webm", 160), f("video/mp4", 900)] }
        });
        let pick = |usable: fn(&str) -> bool| parse_response("dQw4w9WgXcQ", "c", &json, usable);
        assert!(pick(|_| true).unwrap().stream_url.contains("r=160"));
        let second = pick(|u| !u.contains("r=160")).unwrap();
        assert!(second.stream_url.contains("r=130") && second.mime_type == "audio/mp4");
        assert!(matches!(pick(|_| false), Err(PlayerError::Refused { .. })));
    }

    #[test]
    fn client_with_a_dead_link_is_avoided() {
        let info = VideoInfo {
            id: "avoidtest01".into(),
            title: String::new(),
            channel: String::new(),
            duration_seconds: 0,
            stream_url: "https://h/v".into(),
            mime_type: String::new(),
            visitor: None,
        };
        cache_insert(&info, "IOS");
        invalidate("avoidtest01");
        assert!(is_avoided("avoidtest01", "IOS"));
        assert!(!is_avoided("avoidtest01", "VISIONOS") && !is_avoided("avoidtest02", "IOS"));
        for _ in 1..IDENTITY_TRIES {
            cache_insert(&info, "VISIONOS");
            invalidate("avoidtest01");
            assert!(!is_avoided("avoidtest01", "VISIONOS"), "gets more chances");
        }
        cache_insert(&info, "VISIONOS");
        invalidate("avoidtest01");
        assert!(is_avoided("avoidtest01", "VISIONOS"));
    }

    #[test]
    fn only_the_distrusted_identity_is_forgotten() {
        let set = |v: &str| *lock(VISITOR_DATA.get_or_init(|| Mutex::new(None))) = Some((v.into(), Instant::now()));
        let known = || lock(VISITOR_DATA.get_or_init(|| Mutex::new(None))).is_some();
        set("new");
        forget_visitor("old");
        assert!(known(), "it was already replaced");
        forget_visitor("new");
        assert!(!known(), "replaced at once, however new it is");
    }

    /// Whole songs must be readable. YouTube now and then rejects a good link partway, which has to
    /// be solved by at most five new ones, as foo_ytpyp does.
    #[test]
    #[ignore = "hits the network; run with --ignored"]
    fn live_whole_song() {
        for id in ["MbJ72KO5khs", "DcKXiQOagZ8", "HsUATh_Nc2U"] {
            let t = Instant::now();
            let mut info = get_video_info(id).expect("resolve");
            println!("{} after {:?}, client {:?}", info.title, t.elapsed(), query_param(&info.stream_url, "c"));
            let mut buf = vec![0u8; 1 << 20];
            let (mut at, mut total, mut new_links) = (0u64, 1u64, 0);
            while at < total {
                match fetch_range(&info.stream_url, at, at + (1 << 20) - 1, &mut buf) {
                    Ok((n, size)) => {
                        assert!(total == 1 || size == total, "a different file");
                        (at, total) = (at + n as u64, size);
                    }
                    Err(FetchError::Expired(e)) if new_links < 5 => {
                        println!("  at {}: {}", at, e);
                        new_links += 1;
                        invalidate(id);
                        info = get_video_info(id).expect("new link");
                    }
                    Err(e) => panic!("at {}: {}", at, e),
                }
            }
            println!("  read all {} bytes with {} new links", total, new_links);
        }
    }

    /// The iPhone client hands out dead links for this video; what is chosen must stream.
    #[test]
    #[ignore = "hits the network; run with --ignored"]
    fn live_backup_client_links_work() {
        for id in ["MbJ72KO5khs", "DcKXiQOagZ8"] {
            let t = Instant::now();
            match fetch_via_ios(id) {
                Ok(info) => {
                    println!("{}: {} after {:?}", info.title, info.mime_type, t.elapsed());
                    let mut buf = vec![0u8; 1 << 20];
                    let (_, total) = fetch_range(&info.stream_url, 0, (1 << 20) - 1, &mut buf).expect("start");
                    for part in 1..4 {
                        let at = total * part / 4;
                        fetch_range(&info.stream_url, at, at + 99_999, &mut buf).expect("later part");
                    }
                }
                Err(e) => {
                    println!("{}: {} after {:?}", id, e, t.elapsed());
                    assert!(matches!(e, PlayerError::Refused { .. }));
                }
            }
        }
    }

    #[test]
    fn watched_reports() {
        assert_eq!(
            report_url("https://s.youtube.com/api/stats/playback?docid=x&len=213&el=shorts&ei=a%2Cb", "C", 5.0, 0.0, None),
            "https://s.youtube.com/api/stats/playback?docid=x&len=213&ei=a%2Cb&ver=2&cpn=C&cmt=5.000&el=detailpage&rt=0.000"
        );
        assert!(report_url("https://h/w?len=213", "C", 65.5, 61.0, Some((5.0, 65.5))).ends_with("&cmt=65.500&el=detailpage&rt=61.000&st=5.000&et=65.500"));
    }

    /// Adds a video to the watch history of the account in YTPIPE_TEST_COOKIES.
    #[test]
    #[ignore = "needs a YouTube login"]
    fn signed_in_report_playback() {
        let Some(file) = std::env::var_os("YTPIPE_TEST_COOKIES") else { return println!("skipped: no cookies") };
        crate::auth::set_source(Some(crate::cookies::Source::File(file.into())));
        // 888 seconds long: YouTube doesn't keep positions for short and music videos. Only says how
        // far this one was watched; the rest of the history is nobody's business.
        let id = "eRsGyueVLvQ";
        // In real time, since YouTube ignores some reports of more than could have been heard.
        let listen_from = |play_id, from: f64| {
            std::thread::sleep(Duration::from_secs(8));
            report_playback(id, play_id, from, from + 8.0, false).expect("report");
            std::thread::sleep(Duration::from_secs(6));
            report_playback(id, play_id, from + 8.0, from + 14.0, true).expect("report");
            std::thread::sleep(Duration::from_secs(4));
            let session = crate::auth::session().expect("login");
            crate::browse::signed_in_watched_percent(&session, id).expect("history")
        };
        let play = unix_now() as u32;
        let later = listen_from(play, 500.0);
        let earlier = listen_from(play + 1, 200.0);
        println!("stopped at 514 s: {:?} %, then at 214 s: {:?} %", later, earlier);
        assert_eq!((later, earlier), (Some(57), Some(24)));
    }

    #[test]
    fn ad_waits() {
        let ad = |extra: serde_json::Value| {
            let mut v = serde_json::json!({ "playerVars": "a=1&length_seconds=15&b=2" });
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::json!({ "instreamVideoAdRenderer": v })
        };
        let placement = |kind: &str, ad: &serde_json::Value| {
            serde_json::json!({ "adPlacementRenderer": { "config": { "adPlacementConfig": { "kind": kind } }, "renderer": ad } })
        };
        let long = ad(serde_json::json!({}));
        let skippable = ad(serde_json::json!({ "skipOffsetMilliseconds": 5000 }));
        assert_eq!(ad_wait(&serde_json::json!({})), Duration::ZERO);
        assert_eq!(ad_wait(&serde_json::json!({ "adPlacements": [placement("AD_PLACEMENT_KIND_END", &long)] })), Duration::ZERO);
        assert_eq!(ad_wait(&serde_json::json!({ "adPlacements": [placement("AD_PLACEMENT_KIND_START", &long)] })), Duration::from_millis(15_500));
        let layout = |c: &serde_json::Value| serde_json::json!({ "playerBytesAdLayoutRenderer": { "renderingContent": c } });
        let several = serde_json::json!({ "playerBytesSequentialLayoutRenderer": { "sequentialLayouts": [layout(&skippable), layout(&skippable)] } });
        let slots = serde_json::json!({ "adSlots": [{ "adSlotRenderer": {
            "adSlotMetadata": { "triggerEvent": "SLOT_TRIGGER_EVENT_BEFORE_CONTENT" },
            "fulfillmentContent": { "fulfilledLayout": layout(&several) } } }] });
        assert_eq!(ad_wait(&slots), Duration::from_millis(10_500));
    }

    /// The TV client's links must stream after being unscrambled. No login involved.
    #[test]
    #[ignore = "hits the network; run with --ignored"]
    fn live_tv_client() {
        let _alone = lock(&crate::solver::GLOBAL_PLAYER_TEST);
        let t = Instant::now();
        crate::solver::player().expect("player script");
        println!("player script ready after {:?}", t.elapsed());
        // Just one: YouTube soon asks anonymous TV clients to prove they aren't a bot.
        for id in ["dQw4w9WgXcQ"] {
            let t = Instant::now();
            let known = Details { title: Some("Known title".into()), ..Default::default() };
            let info = fetch_via_tv(id, None, &known).expect("tv client");
            assert!(info.title != "Unknown Title" && info.duration_seconds > 0, "{:?}", info);
            println!("{} resolved in {:?}", info.title, t.elapsed());
            let mut buf = vec![0u8; 50_000];
            let (n, total) = fetch_range(&info.stream_url, 100_000, 149_999, &mut buf).expect("range");
            assert!(n == buf.len() && total > 150_000);
            println!("  first audio after {:?}", t.elapsed());
            assert!(t.elapsed() < Duration::from_secs(4), "held back by an ad");
            let t = Instant::now();
            fetch_range(&info.stream_url, 0, 49_999, &mut buf).expect("range");
            println!("  next piece after {:?}", t.elapsed());
        }
    }

    #[test]
    #[ignore = "hits the network; run with --ignored"]
    fn live_age_restricted_without_cookies() {
        let t = Instant::now();
        let e = get_video_info("Tq92D6wQ1mg").unwrap_err();
        println!("refused after {:?}: {}", t.elapsed(), e);
        assert!(e.contains("age-restricted"), "{}", e);
    }

    #[test]
    fn randoms_differ() {
        assert_ne!(random_string(16), random_string(16));
        assert_eq!(random_string(12).len(), 12);
    }

    #[test]
    fn format_ranking_prefers_original_track() {
        let dubbed = serde_json::json!({"bitrate": 200000, "audioTrack": {"audioIsDefault": false, "displayName": "French"}});
        let orig = serde_json::json!({"bitrate": 100000, "audioTrack": {"audioIsDefault": true, "displayName": "English original"}});
        let drc = serde_json::json!({"bitrate": 300000, "isDrc": true});
        let plain = serde_json::json!({"bitrate": 130000});
        assert!(format_rank(&orig) > format_rank(&dubbed));
        assert!(format_rank(&plain) > format_rank(&drc));
    }
}
