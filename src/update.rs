use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE,
};

const CACHE_TTL_OK_SECS: u64 = 6 * 3600;
const CACHE_TTL_ERR_SECS: u64 = 3600;
const MAX_CACHE_FILE_BYTES: usize = 64 * 1024;

const CNB_HOST: &str = "cnb.cool";
const CNB_LATEST_PATH: &str = "/Number4444/IVmon/-/releases/latest";
const CNB_RELEASE_PREFIX: &str = "https://cnb.cool/Number4444/IVmon/-/releases/tag/v";
const CNB_DOWNLOAD_URL: &str =
    "https://cnb.cool/Number4444/IVmon/-/releases/latest/download/ivmon.exe";

const GITHUB_HOST: &str = "github.com";
const GITHUB_LATEST_PATH: &str = "/Number444/IVmon/releases/latest";
const GITHUB_RELEASE_PREFIX: &str = "https://github.com/Number444/IVmon/releases/tag/v";
const GITHUB_DOWNLOAD_URL: &str =
    "https://github.com/Number444/IVmon/releases/latest/download/ivmon.exe";

const fn const_wide_len(s: &str) -> usize {
    s.len() + 1
}

const fn ascii_to_wide<const N: usize>(s: &str) -> [u16; N] {
    let bytes = s.as_bytes();
    assert!(bytes.len() + 1 == N);
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i] < 128);
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out[bytes.len()] = 0;
    out
}

const USER_AGENT: &str = concat!("IVmon/", env!("CARGO_PKG_VERSION"));
const USER_AGENT_W: [u16; const_wide_len(USER_AGENT)] = ascii_to_wide(USER_AGENT);
const CNB_HOST_W: [u16; const_wide_len(CNB_HOST)] = ascii_to_wide(CNB_HOST);
const CNB_LATEST_PATH_W: [u16; const_wide_len(CNB_LATEST_PATH)] = ascii_to_wide(CNB_LATEST_PATH);
const GITHUB_HOST_W: [u16; const_wide_len(GITHUB_HOST)] = ascii_to_wide(GITHUB_HOST);
const GITHUB_LATEST_PATH_W: [u16; const_wide_len(GITHUB_LATEST_PATH)] =
    ascii_to_wide(GITHUB_LATEST_PATH);
const HEAD_W: [u16; const_wide_len("HEAD")] = ascii_to_wide("HEAD");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateNotice {
    pub current: String,
    pub latest: String,
    pub release_url: String,
    pub download_url: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateCache {
    checked_at_s: u64,
    ok: bool,
    latest_version: Option<String>,
    release_url: Option<String>,
    download_url: Option<String>,
}

pub struct UpdateChecker {
    rx: Option<mpsc::Receiver<Option<UpdateNotice>>>,
    cached: Option<UpdateNotice>,
    resolved: bool,
}

impl UpdateChecker {
    /// Read local update cache only without spawning WinHTTP/TLS threads.
    pub fn check_cached_only() -> Option<UpdateNotice> {
        if env_disabled() {
            return None;
        }
        let current = env!("CARGO_PKG_VERSION");
        let now_s = epoch_secs();
        let cache = read_cache()?;
        if is_cache_fresh(&cache, now_s) {
            build_notice_from_cache(current, &cache)
        } else {
            None
        }
    }

    /// Start non-blocking update check (uses 6h local TTL cache; spawns tiny WinHTTP HEAD thread only on cache miss).
    pub fn start(disabled: bool) -> Self {
        if disabled || env_disabled() {
            return Self {
                rx: None,
                cached: None,
                resolved: true,
            };
        }

        let current = env!("CARGO_PKG_VERSION").to_string();
        let now_s = epoch_secs();

        if let Some(cache) = read_cache() {
            if is_cache_fresh(&cache, now_s) {
                let notice = build_notice_from_cache(&current, &cache);
                return Self {
                    rx: None,
                    cached: notice,
                    resolved: true,
                };
            }
        }

        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let res = fetch_latest_release();
            let cache = match res {
                Some((ver, rel_url, dl_url)) => UpdateCache {
                    checked_at_s: epoch_secs(),
                    ok: true,
                    latest_version: Some(ver),
                    release_url: Some(rel_url),
                    download_url: Some(dl_url),
                },
                None => UpdateCache {
                    checked_at_s: epoch_secs(),
                    ok: false,
                    latest_version: None,
                    release_url: None,
                    download_url: None,
                },
            };
            write_cache(&cache);
            let notice = build_notice_from_cache(&current, &cache);
            let _ = tx.send(notice);
        });

        Self {
            rx: Some(rx),
            cached: None,
            resolved: false,
        }
    }

    /// Non-blocking check (never waits; returns immediately if cache or background thread already finished).
    #[allow(dead_code)]
    pub fn peek_ready(&mut self) -> Option<UpdateNotice> {
        if !self.resolved {
            if let Some(ref rx) = self.rx {
                if let Ok(val) = rx.try_recv() {
                    self.cached = val;
                    self.resolved = true;
                    self.rx = None;
                }
            }
        }
        self.cached.clone()
    }

    /// Wait up to `max_wait` for the background check to complete and return any update notice.
    pub fn finish(&mut self, max_wait: Duration) -> Option<UpdateNotice> {
        if !self.resolved {
            if let Some(rx) = self.rx.take() {
                match rx.recv_timeout(max_wait) {
                    Ok(val) => {
                        self.cached = val;
                        self.resolved = true;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        self.resolved = true;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        self.rx = Some(rx);
                    }
                }
            }
        }
        self.cached.clone()
    }
}

fn env_disabled() -> bool {
    std::env::var("IVMON_NO_UPDATE_CHECK")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cache_path() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return PathBuf::from(local_app_data)
                .join("IVmon")
                .join("update_check.json");
        }
    }
    std::env::temp_dir().join("ivmon_update_check.json")
}

fn parse_cache_str(txt: &str) -> Option<UpdateCache> {
    if txt.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    serde_json::from_str(txt.trim_start_matches('\u{feff}')).ok()
}

fn is_cache_fresh(cache: &UpdateCache, now_s: u64) -> bool {
    if cache.checked_at_s > now_s {
        return false;
    }
    let ttl = if cache.ok {
        CACHE_TTL_OK_SECS
    } else {
        CACHE_TTL_ERR_SECS
    };
    now_s - cache.checked_at_s < ttl
}

fn read_cache() -> Option<UpdateCache> {
    let path = cache_path();
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > MAX_CACHE_FILE_BYTES as u64 {
        return None;
    }
    let txt = std::fs::read_to_string(path).ok()?;
    parse_cache_str(&txt)
}

fn write_cache(cache: &UpdateCache) {
    let path = cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(txt) = serde_json::to_string(cache) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &txt).is_ok() {
            if std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::write(&path, txt);
            }
        } else {
            let _ = std::fs::write(&path, txt);
        }
    }
}

fn build_notice_from_cache(current: &str, cache: &UpdateCache) -> Option<UpdateNotice> {
    let latest = cache.latest_version.as_deref()?;
    if !is_newer_version(current, latest) {
        return None;
    }
    let release_url = cache
        .release_url
        .clone()
        .unwrap_or_else(|| format!("{CNB_RELEASE_PREFIX}{latest}"));
    let download_url = cache
        .download_url
        .clone()
        .unwrap_or_else(|| CNB_DOWNLOAD_URL.to_string());
    let message = format!(
        "New IVmon release v{latest} is available (current v{current}). Release: {release_url} | Download: {download_url}"
    );
    Some(UpdateNotice {
        current: current.to_string(),
        latest: latest.to_string(),
        release_url,
        download_url,
        message,
    })
}

/// Parse `major.minor.patch` (ignoring optional leading `v`/`V` and trailing `-prerelease`/`+build`).
pub(crate) fn parse_semver_triple(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub(crate) fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver_triple(current), parse_semver_triple(latest)) {
        (Some(cur), Some(lat)) => {
            if lat != cur {
                lat > cur
            } else {
                // Stable release (no `-prerelease`) is newer than a prerelease of the same triple
                let cur_pre = current.trim().split('+').next().is_some_and(|s| s.contains('-'));
                let lat_pre = latest.trim().split('+').next().is_some_and(|s| s.contains('-'));
                cur_pre && !lat_pre
            }
        }
        _ => false,
    }
}

/// Extract stable version tag from a redirect Location header like `/Number4444/IVmon/-/releases/tag/v0.2.1`.
pub(crate) fn extract_version_from_location(loc: &str) -> Option<String> {
    if loc.len() > 2048 {
        return None;
    }
    let idx = loc.rfind("/tag/")?;
    let after = &loc[idx + 5..];
    let tag = after.split(['?', '#', '/']).next()?.trim();
    let ver = tag.trim_start_matches(['v', 'V']);
    // Skip prerelease tags (e.g. v0.3.1-rc1) so stable installs aren't prompted with unstable releases
    if ver.is_empty() || ver.len() > 32 || ver.contains('-') {
        return None;
    }
    let (maj, min, pat) = parse_semver_triple(ver)?;
    Some(format!("{maj}.{min}.{pat}"))
}

fn fetch_latest_release() -> Option<(String, String, String)> {
    // 1. Primary: CNB (direct & fast in China, zero auth needed via HEAD 307 Location header)
    if let Some(loc) = winhttp_head_location(&CNB_HOST_W, &CNB_LATEST_PATH_W) {
        if let Some(ver) = extract_version_from_location(&loc) {
            return Some((
                ver.clone(),
                format!("{CNB_RELEASE_PREFIX}{ver}"),
                CNB_DOWNLOAD_URL.to_string(),
            ));
        }
    }
    // 2. Fallback: GitHub mirror
    if let Some(loc) = winhttp_head_location(&GITHUB_HOST_W, &GITHUB_LATEST_PATH_W) {
        if let Some(ver) = extract_version_from_location(&loc) {
            return Some((
                ver.clone(),
                format!("{GITHUB_RELEASE_PREFIX}{ver}"),
                GITHUB_DOWNLOAD_URL.to_string(),
            ));
        }
    }
    None
}

struct WinHttpGuard(*mut core::ffi::c_void);
impl Drop for WinHttpGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn winhttp_head_location(host_w: &[u16], path_w: &[u16]) -> Option<String> {
    unsafe {
        let mut h_session = WinHttpOpen(
            USER_AGENT_W.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_session.is_null() {
            h_session = WinHttpOpen(
                USER_AGENT_W.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
        }
        if h_session.is_null() {
            return None;
        }
        let _g_session = WinHttpGuard(h_session);

        // Short strict timeouts: resolve 800ms, connect 1200ms, send 800ms, receive 1200ms
        let _ = WinHttpSetTimeouts(h_session, 800, 1200, 800, 1200);

        let h_connect = WinHttpConnect(h_session, host_w.as_ptr(), INTERNET_DEFAULT_HTTPS_PORT, 0);
        if h_connect.is_null() {
            return None;
        }
        let _g_connect = WinHttpGuard(h_connect);

        let h_req = WinHttpOpenRequest(
            h_connect,
            HEAD_W.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if h_req.is_null() {
            return None;
        }
        let _g_req = WinHttpGuard(h_req);

        // Disable redirects so we read the 302/307 Location header directly without fetching HTML
        let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            h_req,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &policy as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );

        if WinHttpSendRequest(
            h_req,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            0,
            0,
        ) == 0
        {
            return None;
        }
        if WinHttpReceiveResponse(h_req, std::ptr::null_mut()) == 0 {
            return None;
        }

        let mut status_code: u32 = 0;
        let mut status_size: u32 = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status_code as *mut u32 as *mut core::ffi::c_void,
            &mut status_size,
            std::ptr::null_mut(),
        ) == 0
        {
            return None;
        }
        if !matches!(status_code, 301 | 302 | 303 | 307 | 308) {
            return None;
        }

        let mut buf = [0u16; 1024];
        let mut buf_bytes: u32 = (buf.len() * std::mem::size_of::<u16>()) as u32;
        if WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_LOCATION,
            std::ptr::null(),
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut buf_bytes,
            std::ptr::null_mut(),
        ) == 0
        {
            return None;
        }
        let char_len = (buf_bytes as usize) / 2;
        let slice = &buf[..char_len.min(buf.len())];
        let trimmed_len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Some(String::from_utf16_lossy(&slice[..trimmed_len]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer_version("0.2.0", "0.2.1"));
        assert!(is_newer_version("0.2.1", "0.10.0"));
        assert!(is_newer_version("0.2.1", "1.0.0"));
        assert!(is_newer_version("0.3.0-dev", "0.3.0"));
        assert!(is_newer_version("v0.2.9", "0.3"));
        assert!(!is_newer_version("0.2.1", "0.2.1"));
        assert!(!is_newer_version("0.2.2", "0.2.1"));
        assert!(!is_newer_version("0.3.0", "0.3.0-rc1"));
        assert!(!is_newer_version("0.2.1", "invalid"));
    }

    #[test]
    fn extract_version_from_cnb_and_github_locations() {
        assert_eq!(
            extract_version_from_location("/Number4444/IVmon/-/releases/tag/v0.2.1"),
            Some("0.2.1".to_string())
        );
        assert_eq!(
            extract_version_from_location(
                "https://github.com/Number444/IVmon/releases/tag/v1.3.0?foo=bar"
            ),
            Some("1.3.0".to_string())
        );
        assert_eq!(
            extract_version_from_location("/Number4444/IVmon/-/releases/tag/v0.3.1-rc1"),
            None
        );
        assert_eq!(
            extract_version_from_location("/Number4444/IVmon/-/releases"),
            None
        );
    }

    #[test]
    fn disabled_checker_resolves_immediately_without_blocking() {
        let mut checker = UpdateChecker::start(true);
        assert!(checker.peek_ready().is_none());
        assert!(checker.finish(Duration::from_millis(10)).is_none());
    }

    #[test]
    fn corrupt_oversized_and_skewed_caches_are_rejected_safely() {
        assert!(parse_cache_str("").is_none());
        assert!(parse_cache_str("{not json").is_none());
        assert!(parse_cache_str(&"x".repeat(MAX_CACHE_FILE_BYTES + 1)).is_none());

        let bom_ok = "\u{feff}{\"checked_at_s\":1000,\"ok\":true,\"latest_version\":\"0.4.0\"}";
        let parsed = parse_cache_str(bom_ok).unwrap();
        assert!(is_cache_fresh(&parsed, 1000 + CACHE_TTL_OK_SECS - 1));
        assert!(!is_cache_fresh(&parsed, 1000 + CACHE_TTL_OK_SECS));
        // Future timestamp (backward clock skew / corrupt value) must not stay valid forever
        assert!(!is_cache_fresh(&parsed, 999));

        // Oversized or build-tagged Location headers are normalized/rejected safely
        let long_loc = format!("https://example.com/{}/tag/v0.4.0", "a".repeat(2100));
        assert_eq!(extract_version_from_location(&long_loc), None);
        assert_eq!(
            extract_version_from_location("/Number4444/IVmon/-/releases/tag/v0.4.0+build9"),
            Some("0.4.0".to_string())
        );
    }

    #[test]
    fn build_notice_only_when_newer() {
        let cache = UpdateCache {
            checked_at_s: 1,
            ok: true,
            latest_version: Some("0.2.2".to_string()),
            release_url: Some("https://cnb.cool/Number4444/IVmon/-/releases/tag/v0.2.2".to_string()),
            download_url: Some(CNB_DOWNLOAD_URL.to_string()),
        };
        let n = build_notice_from_cache("0.2.1", &cache).unwrap();
        assert_eq!(n.current, "0.2.1");
        assert_eq!(n.latest, "0.2.2");
        assert!(n.message.contains("v0.2.2"));
        assert!(build_notice_from_cache("0.2.2", &cache).is_none());
        assert!(build_notice_from_cache("0.3.0", &cache).is_none());
    }
}
