//! Reads the user's YouTube cookies from a browser or a cookies.txt file, like yt-dlp's
//! `--cookies-from-browser` and `--cookies`. Only cookies for youtube.com are ever read out.

use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Browser { browser: Browser, profile: Option<String>, container: Option<String> },
    File(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    Brave,
    Chrome,
    Chromium,
    Edge,
    Firefox,
    Opera,
    Vivaldi,
    Whale,
}

impl Browser {
    fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "brave" => Browser::Brave,
            "chrome" => Browser::Chrome,
            "chromium" => Browser::Chromium,
            "edge" => Browser::Edge,
            "firefox" => Browser::Firefox,
            "opera" => Browser::Opera,
            "vivaldi" => Browser::Vivaldi,
            "whale" => Browser::Whale,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Browser::Brave => "Brave",
            Browser::Chrome => "Chrome",
            Browser::Chromium => "Chromium",
            Browser::Edge => "Edge",
            Browser::Firefox => "Firefox",
            Browser::Opera => "Opera",
            Browser::Vivaldi => "Vivaldi",
            Browser::Whale => "Whale",
        }
    }

    /// Where a Chromium-based browser keeps its profiles.
    fn chromium_dir(self) -> Option<PathBuf> {
        let (var, path) = match self {
            Browser::Brave => ("LOCALAPPDATA", r"BraveSoftware\Brave-Browser\User Data"),
            Browser::Chrome => ("LOCALAPPDATA", r"Google\Chrome\User Data"),
            Browser::Chromium => ("LOCALAPPDATA", r"Chromium\User Data"),
            Browser::Edge => ("LOCALAPPDATA", r"Microsoft\Edge\User Data"),
            Browser::Opera => ("APPDATA", r"Opera Software\Opera Stable"),
            Browser::Vivaldi => ("LOCALAPPDATA", r"Vivaldi\User Data"),
            Browser::Whale => ("LOCALAPPDATA", r"Naver\Naver Whale\User Data"),
            Browser::Firefox => return None,
        };
        Some(PathBuf::from(std::env::var_os(var)?).join(path))
    }
}

/// Parses yt-dlp's `BROWSER[:PROFILE][::CONTAINER]`.
pub fn parse_browser(spec: &str) -> Result<Source, String> {
    let spec = spec.trim();
    let (name, rest) = spec.split_at(spec.find(':').unwrap_or(spec.len()));
    let browser = Browser::parse(name.trim()).ok_or_else(|| format!("\"{}\" is not a supported browser", name.trim()))?;
    let (profile, container) = match rest.split_once("::") {
        Some((p, c)) => (p, Some(c)),
        None => (rest, None),
    };
    let clean = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let container = container.and_then(clean);
    if container.is_some() && browser != Browser::Firefox {
        return Err("Only Firefox has containers".to_string());
    }
    Ok(Source::Browser { browser, profile: clean(profile.trim_start_matches(':')), container })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cookie {
    host: String,
    name: String,
    value: String,
    path: String,
    /// Unix seconds; 0 for a session cookie.
    expires: i64,
}

/// Cookies that apply to https://www.youtube.com/.
#[derive(Clone, Default)]
pub struct Jar(Vec<(String, String)>);

impl Jar {
    fn from_cookies(cookies: Vec<Cookie>) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        let mut jar: Vec<(String, String)> = Vec::new();
        for c in cookies {
            let sendable = !c.name.is_empty()
                && c.name.bytes().all(|b| b.is_ascii_graphic() && b != b';' && b != b'=')
                && c.value.bytes().all(|b| (0x20..0x7f).contains(&b) && b != b';');
            if !is_youtube_host(&c.host) || c.path != "/" || !sendable || (c.expires > 0 && c.expires <= now) {
                continue;
            }
            match jar.iter_mut().find(|(n, _)| *n == c.name) {
                Some(slot) => slot.1 = c.value,
                None => jar.push((c.name, c.value)),
            }
        }
        Jar(jar)
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    pub fn is_logged_in(&self) -> bool {
        self.get("LOGIN_INFO").is_some()
            && ["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"].iter().any(|n| self.get(n).is_some())
    }

    /// Value for the `Cookie` request header.
    pub fn header(&self) -> String {
        let mut parts: Vec<String> = self.0.iter().map(|(n, v)| format!("{}={}", n, v)).collect();
        // Without a consent choice YouTube may answer with a consent page instead (in the EU).
        if self.get("SOCS").is_none() {
            parts.push("SOCS=CAI".to_string());
        }
        parts.join("; ")
    }
}

fn is_youtube_host(host: &str) -> bool {
    matches!(host.trim_start_matches('.').to_ascii_lowercase().as_str(), "youtube.com" | "www.youtube.com")
}

/// Loads the cookies and makes sure they include a YouTube login.
pub fn load(source: &Source) -> Result<Jar, String> {
    let (jar, place) = match source {
        Source::File(path) => (load_file(path)?, "The cookies file".to_string()),
        Source::Browser { browser: Browser::Firefox, profile, container } => {
            (load_firefox(profile.as_deref(), container.as_deref())?, "Firefox".to_string())
        }
        Source::Browser { browser, profile, .. } => (load_chromium(*browser, profile.as_deref())?, browser.label().to_string()),
    };
    if !jar.is_logged_in() {
        return Err(format!("{} has no YouTube login. Sign in to YouTube there first", place));
    }
    Ok(jar)
}

// --- cookies.txt -----------------------------------------------------------------------------

fn load_file(path: &Path) -> Result<Jar, String> {
    let bytes = fs::read(path).map_err(|e| format!("Could not read the cookies file: {}", e))?;
    parse_netscape(&String::from_utf8_lossy(&bytes)).map(Jar::from_cookies)
}

fn parse_netscape(text: &str) -> Result<Vec<Cookie>, String> {
    let text = text.trim_start_matches('\u{feff}');
    if text.trim_start().starts_with(['{', '[']) {
        return Err("The cookies file is in JSON format. Export it in Netscape (cookies.txt) format instead".to_string());
    }
    let cookies: Vec<Cookie> = text
        .lines()
        .filter_map(|line| {
            let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
            if line.starts_with('#') {
                return None;
            }
            // domain, include subdomains, path, secure, expiry, name, value
            let f: Vec<&str> = line.split('\t').collect();
            if f.len() != 7 {
                return None;
            }
            Some(Cookie {
                host: f[0].trim().to_string(),
                path: f[2].to_string(),
                expires: f[4].trim().parse::<f64>().unwrap_or(0.0) as i64,
                name: f[5].to_string(),
                value: f[6].trim_end().to_string(),
            })
        })
        .collect();
    if cookies.is_empty() {
        return Err("The cookies file has no cookies in Netscape (cookies.txt) format".to_string());
    }
    Ok(cookies)
}

// --- Databases -------------------------------------------------------------------------------

/// A private copy of a browser's database, since the browser may have it open. Deleted on drop.
struct DbCopy {
    dir: PathBuf,
}

impl DbCopy {
    fn new(db: &Path) -> std::io::Result<Self> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let copy = DbCopy { dir: std::env::temp_dir().join(format!("ytpipe-{}-{}", std::process::id(), nanos)) };
        fs::create_dir(&copy.dir)?;
        fs::copy(db, copy.path())?;
        // Recent changes may still be in the write-ahead log.
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        if Path::new(&wal).is_file() {
            let _ = fs::copy(&wal, copy.dir.join("cookies.db-wal"));
        }
        Ok(copy)
    }

    fn path(&self) -> PathBuf {
        self.dir.join("cookies.db")
    }

    fn open(&self) -> rusqlite::Result<Connection> {
        Connection::open_with_flags(self.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)
    }
}

impl Drop for DbCopy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn newest(files: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    files.into_iter().filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p))).max().map(|(_, p)| p)
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
}

fn is_path(s: &str) -> bool {
    s.contains(['\\', '/'])
}

const YOUTUBE_HOSTS: &str = "('youtube.com', '.youtube.com', 'www.youtube.com', '.www.youtube.com')";

// --- Firefox ---------------------------------------------------------------------------------

fn firefox_roots() -> Vec<PathBuf> {
    [
        ("APPDATA", r"Mozilla\Firefox\Profiles"),
        ("LOCALAPPDATA", r"Packages\Mozilla.Firefox_n80bbvh6b1yt2\LocalCache\Roaming\Mozilla\Firefox\Profiles"),
    ]
    .iter()
    .filter_map(|(var, path)| Some(PathBuf::from(std::env::var_os(var)?).join(path)))
    .collect()
}

fn load_firefox(profile: Option<&str>, container: Option<&str>) -> Result<Jar, String> {
    let roots = match profile {
        None => firefox_roots(),
        Some(p) if is_path(p) => vec![PathBuf::from(p)],
        // Profile folders are called "<random>.<name>"; accept the plain name too.
        Some(p) => firefox_roots()
            .iter()
            .flat_map(|r| subdirs(r))
            .filter(|d| {
                let name = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
                name.eq_ignore_ascii_case(p) || name.split_once('.').map_or(false, |(_, n)| n.eq_ignore_ascii_case(p))
            })
            .collect(),
    };
    let dbs = roots.iter().flat_map(|r| {
        let mut dirs = vec![r.clone()];
        dirs.extend(subdirs(r));
        dirs.extend(subdirs(&r.join("Profiles")));
        dirs.into_iter().map(|d| d.join("cookies.sqlite")).filter(|f| f.is_file()).collect::<Vec<_>>()
    });
    let db = newest(dbs).ok_or_else(|| match profile {
        Some(p) => format!("Could not find the Firefox profile \"{}\"", p),
        None => "Could not find Firefox's cookies. Is Firefox installed?".to_string(),
    })?;
    let container_id = match container {
        None | Some("none") => None,
        Some(name) => Some(firefox_container_id(&db, name)?),
    };
    let copy = DbCopy::new(&db).map_err(|e| format!("Could not copy Firefox's cookies: {}", e))?;
    read_firefox_db(&copy, container == Some("none"), container_id)
        .map(Jar::from_cookies)
        .map_err(|e| format!("Could not read Firefox's cookies: {}", e))
}

fn firefox_container_id(db: &Path, name: &str) -> Result<i64, String> {
    let text = fs::read_to_string(db.with_file_name("containers.json"))
        .map_err(|e| format!("Could not read Firefox's containers: {}", e))?;
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Could not read Firefox's containers: {}", e))?;
    // Built-in containers have no name, only an ID like "userContextWork.label" or "user-context-work".
    let builtin = |c: &serde_json::Value| {
        let id = c["l10nID"].as_str().or(c["l10nId"].as_str()).unwrap_or("").to_ascii_lowercase();
        let id = id.trim_end_matches(".label").replace('-', "");
        id.strip_prefix("usercontext").map_or(false, |n| n.eq_ignore_ascii_case(name))
    };
    json["identities"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"].as_str() == Some(name) || builtin(c))
        .and_then(|c| c["userContextId"].as_i64())
        .ok_or_else(|| format!("Could not find the Firefox container \"{}\"", name))
}

fn read_firefox_db(copy: &DbCopy, no_container: bool, container_id: Option<i64>) -> rusqlite::Result<Vec<Cookie>> {
    let db = copy.open()?;
    let schema: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let sql = format!(
        "SELECT host, name, value, path, expiry, originAttributes FROM moz_cookies WHERE host IN {}",
        YOUTUBE_HOSTS
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        let expiry: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
        Ok((
            Cookie {
                host: r.get(0)?,
                name: r.get(1)?,
                value: r.get(2)?,
                path: r.get(3)?,
                // Milliseconds since schema 16 (Firefox 142).
                expires: if schema >= 16 { expiry / 1000 } else { expiry },
            },
            r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (cookie, attributes) = row?;
        let id = attributes
            .trim_start_matches('^')
            .split('&')
            .find_map(|a| a.strip_prefix("userContextId="))
            .and_then(|v| v.parse::<i64>().ok());
        if (no_container && id.is_some()) || (container_id.is_some() && id != container_id) {
            continue;
        }
        out.push(cookie);
    }
    Ok(out)
}

// --- Chromium-based browsers -----------------------------------------------------------------

fn load_chromium(browser: Browser, profile: Option<&str>) -> Result<Jar, String> {
    let label = browser.label();
    let mut root = browser.chromium_dir().ok_or("Could not find your user folder")?;
    let search = match profile {
        None => root.clone(),
        Some(p) if is_path(p) => {
            let p = PathBuf::from(p);
            // "Local State", which holds the key, is beside the profile folders.
            if !p.join("Local State").is_file() {
                root = p.parent().map(Path::to_path_buf).unwrap_or_else(|| p.clone());
            } else {
                root = p.clone();
            }
            p
        }
        Some(p) => root.join(p),
    };
    let mut dirs = vec![search.clone()];
    dirs.extend(subdirs(&search));
    let dbs = dirs.iter().flat_map(|d| [d.join("Network").join("Cookies"), d.join("Cookies")]).filter(|f| f.is_file());
    let db = newest(dbs).ok_or_else(|| match profile {
        Some(p) => format!("Could not find the {} profile \"{}\"", label, p),
        None => format!("Could not find {}'s cookies. Is {} installed?", label, label),
    })?;
    let copy = DbCopy::new(&db).map_err(|e| match e.raw_os_error() {
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
        Some(32 | 33) => format!("{} is locking its cookies. Close {} completely and try again", label, label),
        _ => format!("Could not copy {}'s cookies: {}", label, e),
    })?;
    let rows = read_chromium_db(&copy).map_err(|e| format!("Could not read {}'s cookies: {}", label, e))?;

    let mut key: Option<Vec<u8>> = None;
    let mut app_bound = false;
    let mut cookies = Vec::new();
    for (mut cookie, encrypted, hash_prefix) in rows {
        if cookie.value.is_empty() && !encrypted.is_empty() {
            let plain = if encrypted.starts_with(b"v20") {
                app_bound = true;
                None
            } else if let Some(data) = encrypted.strip_prefix(b"v10") {
                if key.is_none() {
                    key = Some(chromium_key(&root).map_err(|e| format!("Could not unlock {}'s cookies: {}", label, e))?);
                }
                key.as_deref().and_then(|k| decrypt_v10(k, data, hash_prefix))
            } else {
                dpapi_decrypt(&encrypted)
            };
            match plain.and_then(|p| String::from_utf8(p).ok()) {
                Some(v) => cookie.value = v,
                None => continue,
            }
        }
        cookies.push(cookie);
    }
    let jar = Jar::from_cookies(cookies);
    if app_bound && !jar.is_logged_in() {
        return Err(format!(
            "{} doesn't let other programs read its cookies. Use Firefox, or export a cookies.txt file instead",
            label
        ));
    }
    Ok(jar)
}

/// Returns each cookie with its encrypted value and whether that starts with a hash of the host.
fn read_chromium_db(copy: &DbCopy) -> rusqlite::Result<Vec<(Cookie, Vec<u8>, bool)>> {
    let db = copy.open()?;
    let version: i64 = db
        .query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'version'", [], |r| r.get(0))
        .unwrap_or(0);
    let sql = format!(
        "SELECT host_key, name, value, encrypted_value, path, expires_utc FROM cookies WHERE host_key IN {}",
        YOUTUBE_HOSTS
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt.query_map([], |r| {
        let expires: i64 = r.get(5)?;
        Ok((
            Cookie {
                host: r.get(0)?,
                name: r.get(1)?,
                value: r.get(2)?,
                path: r.get(4)?,
                // Microseconds since 1601.
                expires: if expires == 0 { 0 } else { expires / 1_000_000 - 11_644_473_600 },
            },
            r.get(3)?,
            version >= 24,
        ))
    })?;
    rows.collect()
}

fn chromium_key(root: &Path) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let text = fs::read_to_string(root.join("Local State")).map_err(|e| e.to_string())?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let key = json["os_crypt"]["encrypted_key"].as_str().ok_or("no key found")?;
    let key = base64::engine::general_purpose::STANDARD.decode(key).map_err(|e| e.to_string())?;
    let key = key.strip_prefix(b"DPAPI").ok_or("unknown key type")?;
    dpapi_decrypt(key).ok_or_else(|| "Windows could not decrypt the key".to_string())
}

fn decrypt_v10(key: &[u8], data: &[u8], hash_prefix: bool) -> Option<Vec<u8>> {
    use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
    if data.len() < 12 + 16 {
        return None;
    }
    let (nonce, sealed) = data.split_at(12);
    let plain = Aes256Gcm::new_from_slice(key).ok()?.decrypt(Nonce::from_slice(nonce), sealed).ok()?;
    if hash_prefix { plain.get(32..).map(<[u8]>::to_vec) } else { Some(plain) }
}

/// Windows' per-user decryption, used by Chromium before app-bound encryption.
#[cfg(windows)]
fn dpapi_decrypt(data: &[u8]) -> Option<Vec<u8>> {
    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut u8,
            prompt: *mut u8,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(p: *mut u8) -> *mut u8;
    }
    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 1;
    let input = Blob { len: data.len().try_into().ok()?, data: data.as_ptr() as *mut u8 };
    let mut output = Blob { len: 0, data: std::ptr::null_mut() };
    unsafe {
        let null = std::ptr::null_mut();
        let ok = CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), null, null, CRYPTPROTECT_UI_FORBIDDEN, &mut output);
        if ok == 0 || output.data.is_null() {
            return None;
        }
        let plain = std::slice::from_raw_parts(output.data, output.len as usize).to_vec();
        LocalFree(output.data);
        Some(plain)
    }
}

#[cfg(not(windows))]
fn dpapi_decrypt(_data: &[u8]) -> Option<Vec<u8>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("ytpipe-cookies-{}-{}", name, std::process::id()));
            fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const FAR: i64 = 4_000_000_000;

    #[test]
    fn browser_specs() {
        let b = |browser, p: Option<&str>, c: Option<&str>| {
            Ok(Source::Browser { browser, profile: p.map(Into::into), container: c.map(Into::into) })
        };
        assert_eq!(parse_browser("firefox"), b(Browser::Firefox, None, None));
        assert_eq!(parse_browser(" Firefox:my_home_profile "), b(Browser::Firefox, Some("my_home_profile"), None));
        assert_eq!(parse_browser("firefox:p::Work"), b(Browser::Firefox, Some("p"), Some("Work")));
        assert_eq!(parse_browser("firefox::none"), b(Browser::Firefox, None, Some("none")));
        assert_eq!(parse_browser(r"chrome:C:\x\Profile 1"), b(Browser::Chrome, Some(r"C:\x\Profile 1"), None));
        assert!(parse_browser("safari").is_err());
        assert!(parse_browser("").is_err());
        assert!(parse_browser("chrome::Work").is_err());
    }

    #[test]
    fn cookies_txt() {
        let text = format!(
            "\u{feff}# Netscape HTTP Cookie File\r\n\
             .youtube.com\tTRUE\t/\tTRUE\t{FAR}\tSAPISID\tabc/def\r\n\
             #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t{FAR}\tLOGIN_INFO\tAFm:xyz==\r\n\
             .youtube.com\tTRUE\t/\tTRUE\t0\tSESSION\ts\r\n\
             .youtube.com\tTRUE\t/\tTRUE\t1000\tOLD\texpired\r\n\
             .google.com\tTRUE\t/\tTRUE\t{FAR}\tSID\tsecret\r\n\
             .notyoutube.com\tTRUE\t/\tTRUE\t{FAR}\tEVIL\tx\r\n"
        );
        let jar = Jar::from_cookies(parse_netscape(&text).unwrap());
        assert!(jar.is_logged_in());
        assert_eq!(jar.header(), "SAPISID=abc/def; LOGIN_INFO=AFm:xyz==; SESSION=s; SOCS=CAI");
        assert!(parse_netscape("[{\"name\": \"x\"}]").unwrap_err().contains("JSON"));
        assert!(parse_netscape("hello").is_err());
    }

    #[test]
    fn missing_login_is_explained() {
        let d = TempDir::new("nologin");
        let f = d.0.join("cookies.txt");
        fs::write(&f, format!(".youtube.com\tTRUE\t/\tTRUE\t{FAR}\tPREF\tx\n")).unwrap();
        assert!(load(&Source::File(f)).err().unwrap().contains("no YouTube login"));
        assert!(load(&Source::File(d.0.join("nope.txt"))).err().unwrap().contains("Could not read"));
    }

    #[test]
    fn firefox_profile() {
        let d = TempDir::new("firefox");
        let db = Connection::open(d.0.join("cookies.sqlite")).unwrap();
        db.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; PRAGMA user_version = 16;
             CREATE TABLE moz_cookies (host TEXT, name TEXT, value TEXT, path TEXT, expiry INTEGER, originAttributes TEXT);
             INSERT INTO moz_cookies VALUES
               ('.youtube.com', 'SAPISID', 'main', '/', {0}, ''),
               ('.youtube.com', 'LOGIN_INFO', 'main', '/', {0}, ''),
               ('.youtube.com', 'OLD', 'x', '/', 1000000, ''),
               ('.google.com', 'SID', 'secret', '/', {0}, ''),
               ('.youtube.com', 'SAPISID', 'work', '/', {0}, '^userContextId=2'),
               ('.youtube.com', 'LOGIN_INFO', 'work', '/', {0}, '^userContextId=2&partitionKey=x');",
            FAR * 1000
        ))
        .unwrap();
        fs::write(d.0.join("containers.json"), r#"{"identities":[{"userContextId":2,"l10nID":"userContextWork.label"}]}"#).unwrap();
        let path = d.0.to_str().unwrap();
        // The connection stays open, as when the browser is running.
        let jar = load_firefox(Some(path), Some("none")).unwrap();
        assert_eq!(jar.header(), "SAPISID=main; LOGIN_INFO=main; SOCS=CAI");
        assert_eq!(load_firefox(Some(path), Some("Work")).unwrap().get("SAPISID"), Some("work"));
        assert!(load_firefox(Some(path), Some("Bank")).is_err());
        assert!(load_firefox(Some(r"C:\no\such\profile"), None).is_err());
        drop(db);
    }

    fn chromium_db(dir: &Path, rows: &[(&str, Vec<u8>)]) {
        fs::create_dir_all(dir.join("Network")).unwrap();
        let db = Connection::open(dir.join("Network").join("Cookies")).unwrap();
        db.execute_batch(
            "CREATE TABLE meta (key TEXT, value TEXT); INSERT INTO meta VALUES ('version', '24');
             CREATE TABLE cookies (host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB, path TEXT, expires_utc INTEGER);",
        )
        .unwrap();
        for (name, value) in rows {
            db.execute(
                "INSERT INTO cookies VALUES ('.youtube.com', ?1, '', ?2, '/', ?3)",
                rusqlite::params![name, value, (FAR + 11_644_473_600) * 1_000_000],
            )
            .unwrap();
        }
    }

    #[test]
    fn chromium_app_bound_cookies_are_explained() {
        let d = TempDir::new("chromium");
        chromium_db(&d.0.join("Default"), &[("SAPISID", b"v20xxxx".to_vec()), ("LOGIN_INFO", b"v20xxxx".to_vec())]);
        let profile = d.0.join("Default");
        let e = load_chromium(Browser::Chrome, profile.to_str()).err().unwrap();
        assert!(e.contains("doesn't let other programs"), "{}", e);
    }

    #[test]
    fn chromium_v10_decryption() {
        use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
        let key = [7u8; 32];
        let mut plain = vec![0xffu8; 32];
        plain.extend_from_slice(b"hello");
        let mut data = vec![1u8; 12];
        data.extend(Aes256Gcm::new_from_slice(&key).unwrap().encrypt(Nonce::from_slice(&[1u8; 12]), plain.as_slice()).unwrap());
        assert_eq!(decrypt_v10(&key, &data, true).unwrap(), b"hello");
        assert_eq!(decrypt_v10(&key, &data, false).unwrap().len(), 37);
        assert!(decrypt_v10(&[8u8; 32], &data, true).is_none());
        assert!(decrypt_v10(&key, b"short", true).is_none());
    }
}
