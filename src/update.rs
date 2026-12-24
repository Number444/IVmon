use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_LOCATION,
};

const CACHE_TTL_OK_SECS: u64 = 6 * 3600;
const CACHE_TTL_ERR_SECS: u64 = 3600;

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
            let ttl = if cache.ok {
                CACHE_TTL_OK_SECS
            } else {
                CACHE_TTL_ERR_SECS
            };
            if now_s.saturating_sub(cache.checked_at_s) < ttl {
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

fn read_cache() -> Option<UpdateCache> {
    let txt = std::fs::read_to_string(cache_path()).ok()?;
    serde_json::from_str(txt.trim_start_matches('\u{feff}')).ok()
}

fn write_cache(cache: &UpdateCache) {
    let path = cache_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(txt) = serde_json::to_string(cache) {
        let _ = std::fs::write(&path, txt);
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
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Extract version tag from a redirect Location header like `/Number4444/IVmon/-/releases/tag/v0.2.1`.
pub(crate) fn extract_version_from_location(loc: &str) -> Option<String> {
    let idx = loc.rfind("/tag/")?;
    let after = &loc[idx + 5..];
    let tag = after.split(['?', '#', '/']).next()?.trim();
    let ver = tag.trim_start_matches(['v', 'V']);
    parse_semver_triple(ver)?;
    Some(ver.to_string())
}

fn fetch_latest_release() -> Option<(String, String, String)> {
    // 1. Primary: CNB (direct & fast in China, zero auth needed via HEAD 307 Location header)
    if let Some(loc) = winhttp_head_location(CNB_HOST, CNB_LATEST_PATH) {
        if let Some(ver) = extract_version_from_location(&loc) {
            return Some((
                ver.clone(),
                format!("{CNB_RELEASE_PREFIX}{ver}"),
                CNB_DOWNLOAD_URL.to_string(),
            ));
        }
    }
    // 2. Fallback: GitHub mirror
    if let Some(loc) = winhttp_head_location(GITHUB_HOST, GITHUB_LATEST_PATH) {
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

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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

fn winhttp_head_location(host: &str, path: &str) -> Option<String> {
    let ua = to_wide(&format!("IVmon/{}", env!("CARGO_PKG_VERSION")));
    let host_w = to_wide(host);
    let path_w = to_wide(path);
    let method_w = to_wide("HEAD");

    unsafe {
        let mut h_session = WinHttpOpen(
            ua.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if h_session.is_null() {
            h_session = WinHttpOpen(
                ua.as_ptr(),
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
            method_w.as_ptr(),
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

        let mut buf_bytes: u32 = 0;
        let _ = WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_LOCATION,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut buf_bytes,
            std::ptr::null_mut(),
        );
        if buf_bytes == 0 || buf_bytes > 8192 {
            return None;
        }
        let mut buf: Vec<u16> = vec![0u16; (buf_bytes as usize / 2) + 1];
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
        assert!(!is_newer_version("0.2.1", "0.2.1"));
        assert!(!is_newer_version("0.2.2", "0.2.1"));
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
            extract_version_from_location("/Number4444/IVmon/-/releases"),
            None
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
