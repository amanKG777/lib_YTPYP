//! The user's YouTube login, made from their cookies.
//!
//! Only used for a video or playlist YouTube refuses to give without one. Cookies are read when
//! first needed, kept in memory only, and sent only to www.youtube.com.

use crate::cookies::{self, Jar, Source};
use crate::innertube::lock;
use sha1::{Digest, Sha1};
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ORIGIN: &str = "https://www.youtube.com";
const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const MAX_AGE: Duration = Duration::from_secs(30 * 60);

pub struct Session {
    jar: Jar,
    config: PageConfig,
    created: Instant,
}

/// Account details YouTube puts in its pages.
#[derive(Debug, Default, PartialEq)]
struct PageConfig {
    logged_in: Option<bool>,
    visitor_data: Option<String>,
    session_index: Option<String>,
    /// Set when a brand account (channel) is selected.
    delegated_session_id: Option<String>,
    user_session_id: Option<String>,
}

#[derive(Default)]
struct State {
    source: Option<Source>,
    session: Option<Arc<Session>>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

pub fn set_source(source: Option<Source>) {
    *lock(state()) = State { source, session: None };
}

pub fn is_configured() -> bool {
    lock(state()).source.is_some()
}

/// Forget the login so the cookies are read again. Returns false if it was only just made.
pub fn discard(session: &Arc<Session>) -> bool {
    if session.created.elapsed() < Duration::from_secs(60) {
        return false;
    }
    let mut st = lock(state());
    if st.session.as_ref().map_or(false, |s| Arc::ptr_eq(s, session)) {
        st.session = None;
    }
    true
}

pub fn session() -> Result<Arc<Session>, String> {
    static LOADING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = lock(&LOADING);
    let source = {
        let st = lock(state());
        if let Some(s) = st.session.as_ref().filter(|s| s.created.elapsed() < MAX_AGE) {
            return Ok(s.clone());
        }
        st.source.clone().ok_or("No cookies are set up")?
    };
    let jar = cookies::load(&source)?;
    let config = PageConfig::parse(&fetch_page(&jar)?);
    if config.logged_in == Some(false) {
        return Err("YouTube no longer accepts these cookies. Sign in to YouTube again, or export the cookies file again".to_string());
    }
    let session = Arc::new(Session { jar, config, created: Instant::now() });
    let mut st = lock(state());
    // The setting may have changed meanwhile.
    if st.source.as_ref() == Some(&source) {
        st.session = Some(session.clone());
    }
    Ok(session)
}

/// Never follows redirects, so cookies can't end up on another site.
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .redirects(0)
            .build()
    })
}

fn fetch_page(jar: &Jar) -> Result<String, String> {
    let resp = agent()
        .get("https://www.youtube.com/?hl=en")
        .set("User-Agent", WEB_UA)
        .set("Cookie", &jar.header())
        .call()
        .map_err(|e| format!("Could not sign in to YouTube: {}", e))?;
    if resp.status() != 200 {
        return Err(format!("Could not sign in to YouTube: unexpected answer (HTTP {})", resp.status()));
    }
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(16 << 20)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Could not sign in to YouTube: {}", e))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl PageConfig {
    fn parse(html: &str) -> Self {
        // Values look like "KEY":"text", "KEY":0 or "KEY":true.
        let raw = |key: &str| -> Option<serde_json::Value> {
            let key = format!("\"{}\":", key);
            let rest = &html[html.find(&key)? + key.len()..];
            serde_json::Deserializer::from_str(rest).into_iter().next()?.ok()
        };
        let text = |key: &str| match raw(key)? {
            serde_json::Value::String(s) if !s.is_empty() => Some(s),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        // "<delegated>||<user>" for a brand account, otherwise "<user>||".
        let (mut delegated, mut user) = (None, None);
        if let Some(id) = text("DATASYNC_ID") {
            let (a, b) = id.split_once("||").unwrap_or((&id, ""));
            if b.is_empty() {
                user = Some(a.to_string());
            } else {
                delegated = Some(a.to_string());
                user = Some(b.to_string());
            }
        }
        // These end up in request headers.
        let safe = |s: Option<String>| s.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic()));
        PageConfig {
            logged_in: raw("LOGGED_IN").and_then(|v| v.as_bool()),
            visitor_data: safe(text("VISITOR_DATA")),
            session_index: safe(text("SESSION_INDEX")),
            delegated_session_id: safe(text("DELEGATED_SESSION_ID").or(delegated)),
            user_session_id: safe(text("USER_SESSION_ID").or(user)),
        }
    }
}

impl Session {
    pub fn visitor_data(&self) -> Option<&str> {
        self.config.visitor_data.as_deref()
    }

    /// A signed-in POST to `https://www.youtube.com/youtubei/v1/<endpoint>`.
    pub fn post(&self, endpoint: &str) -> ureq::Request {
        let mut req = agent()
            .post(&format!("{}/youtubei/v1/{}", ORIGIN, endpoint))
            .set("Content-Type", "application/json")
            .set("Origin", ORIGIN)
            .set("X-Origin", ORIGIN)
            .set("Cookie", &self.jar.header())
            .set("Authorization", &self.authorization(unix_now()))
            .set("X-Goog-AuthUser", self.config.session_index.as_deref().unwrap_or("0"));
        if let Some(id) = &self.config.delegated_session_id {
            req = req.set("X-Goog-PageId", id);
        }
        if let Some(v) = self.visitor_data() {
            req = req.set("X-Goog-Visitor-Id", v);
        }
        if self.config.logged_in == Some(true) {
            req = req.set("X-Youtube-Bootstrap-Logged-In", "true");
        }
        req
    }

    /// A signed-in GET to one of the addresses YouTube gives for reporting playback.
    pub fn report(&self, url: &str) -> Result<(), String> {
        if !is_report_url(url) {
            return Err("unexpected address".to_string());
        }
        agent()
            .get(url)
            .set("User-Agent", WEB_UA)
            .set("Cookie", &self.jar.header())
            .call()
            .map(|_| ())
            .map_err(|e| match e {
                // The full error would contain the address, which has account details in it.
                ureq::Error::Status(code, _) => format!("HTTP {}", code),
                ureq::Error::Transport(t) => t.kind().to_string(),
            })
    }

    fn authorization(&self, now: u64) -> String {
        let third = self.jar.get("__Secure-3PAPISID");
        [
            ("SAPISIDHASH", self.jar.get("SAPISID").or(third)),
            ("SAPISID1PHASH", self.jar.get("__Secure-1PAPISID")),
            ("SAPISID3PHASH", third),
        ]
        .into_iter()
        .filter_map(|(scheme, sid)| Some(sid_hash(scheme, sid?, self.config.user_session_id.as_deref(), now)))
        .collect::<Vec<_>>()
        .join(" ")
    }
}

/// Cookies may only go to YouTube itself.
fn is_report_url(url: &str) -> bool {
    ["https://s.youtube.com/api/stats/", "https://www.youtube.com/api/stats/"].iter().any(|p| url.starts_with(p))
}

fn sid_hash(scheme: &str, sid: &str, user: Option<&str>, now: u64) -> String {
    let (prefix, suffix) = user.map_or((String::new(), ""), |u| (format!("{} ", u), "_u"));
    let hash = Sha1::digest(format!("{}{} {} {}", prefix, now, sid, ORIGIN));
    let hex: String = hash.iter().map(|b| format!("{:02x}", b)).collect();
    format!("{} {}_{}{}", scheme, now, hex, suffix)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_config() {
        let c = PageConfig::parse(
            r#"ytcfg.set({"LOGGED_IN":true,"VISITOR_DATA":"Cgt%3D\u003d","SESSION_INDEX":"1","DATASYNC_ID":"brand||me"});"#,
        );
        assert_eq!(c.logged_in, Some(true));
        assert_eq!(c.visitor_data.as_deref(), Some("Cgt%3D="));
        assert_eq!(c.session_index.as_deref(), Some("1"));
        assert_eq!((c.delegated_session_id.as_deref(), c.user_session_id.as_deref()), (Some("brand"), Some("me")));
        let c = PageConfig::parse(r#"{"LOGGED_IN":false,"DATASYNC_ID":"me||","VISITOR_DATA":"a\nb"}"#);
        assert_eq!((c.logged_in, c.delegated_session_id, c.user_session_id.as_deref()), (Some(false), None, Some("me")));
        assert_eq!(c.visitor_data, None);
        assert_eq!(PageConfig::parse("<html>"), PageConfig::default());
    }

    #[test]
    fn reports_only_go_to_youtube() {
        assert!(is_report_url("https://s.youtube.com/api/stats/playback?a=1"));
        assert!(!is_report_url("https://s.youtube.com.example.com/api/stats/playback"));
        assert!(!is_report_url("http://s.youtube.com/api/stats/playback"));
    }

    #[test]
    fn sid_hashes() {
        // Same inputs through Python's hashlib, as yt-dlp computes them.
        assert_eq!(sid_hash("SAPISIDHASH", "sid", None, 1000), "SAPISIDHASH 1000_ae22237656790fb98be11f4bbad55dc27c45d456");
        assert_eq!(sid_hash("SAPISIDHASH", "sid", Some("me"), 1000), "SAPISIDHASH 1000_ad6ba4df569a20c775dc93cf6882eb28da43ff41_u");
    }
}
