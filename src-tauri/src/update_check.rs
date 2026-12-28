//! Manual-only update check against the official `shrimpdev.win` site.
//!
//! Security boundaries:
//! - Triggered exclusively by an explicit click in **Settings → About** (`main` window only).
//! - Hardcoded HTTPS host (`shrimpdev.win:443`) with `WINHTTP_FLAG_SECURE`, TLS 1.2+, strict
//!   certificate validation (zero ignore flags), and automatic redirects disabled.
//! - Language parameter strictly whitelisted to `["ko", "en", "zh", "ja"]` (fallback `"en"`).
//! - Server `pageUrl` is never trusted or opened; download URLs are always constructed from
//!   the static 4-language whitelist (`https://shrimpdev.win/{lang}/programs/tailnet-desk/`).
//! - Bounded timeouts, 32 KiB response cap, 1 in-flight request limit, and 3-second cooldown.

use crate::state::R;
use serde::{Deserialize, Serialize};
use std::{
    mem::size_of,
    sync::{LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Networking::WinHttp::{
            WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest,
            WinHttpQueryDataAvailable, WinHttpQueryHeaders, WinHttpReadData,
            WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
            INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_REFRESH, WINHTTP_FLAG_SECURE,
            WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
            WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_OPTION_REDIRECT_POLICY,
            WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_OPTION_SECURE_PROTOCOLS,
            WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
        },
        System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        },
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

const EXPECTED_SLUG: &str = "tailnet-desk";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = concat!("TailnetDesk/", env!("CARGO_PKG_VERSION"));
const MAX_RESPONSE_BYTES: usize = 32 * 1024;
const RESOLVE_TIMEOUT_MS: i32 = 5_000;
const CONNECT_TIMEOUT_MS: i32 = 5_000;
const SEND_TIMEOUT_MS: i32 = 5_000;
const RECEIVE_TIMEOUT_MS: i32 = 8_000;
const TOTAL_READ_DEADLINE: Duration = Duration::from_secs(12);
const COOLDOWN: Duration = Duration::from_secs(3);
const MAX_SEMVER_LEN: usize = 32;
const MAX_DATE_CHARS: usize = 32;
const MAX_NOTES: usize = 6;
const MAX_NOTE_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateStatus {
    UpToDate,
    UpdateAvailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckDto {
    pub status: UpdateStatus,
    pub current_version: String,
    pub latest_version: String,
    pub date: Option<String>,
    pub notes: Vec<String>,
    pub download_url: String,
}

#[derive(Debug, Deserialize)]
struct RemoteVersionPayload {
    slug: String,
    version: String,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    notes: Option<Vec<String>>,
}

/// Strictly whitelists the requested UI language to `ko | en | zh | ja` (fallback `"en"`).
pub(crate) fn normalize_lang(lang: Option<&str>) -> &'static str {
    match lang.map(str::trim) {
        Some("ko") => "ko",
        Some("en") => "en",
        Some("zh") => "zh",
        Some("ja") => "ja",
        _ => "en",
    }
}

/// Returns the fixed static API path for a whitelisted language.
pub(crate) fn api_path(lang: Option<&str>) -> &'static str {
    match normalize_lang(lang) {
        "ko" => "/api/version/tailnet-desk?lang=ko",
        "zh" => "/api/version/tailnet-desk?lang=zh",
        "ja" => "/api/version/tailnet-desk?lang=ja",
        _ => "/api/version/tailnet-desk?lang=en",
    }
}

/// Returns the fixed static official download page URL for a whitelisted language.
/// Never interpolates user input or server `pageUrl`.
pub(crate) fn download_page_url(lang: Option<&str>) -> &'static str {
    match normalize_lang(lang) {
        "ko" => "https://shrimpdev.win/ko/programs/tailnet-desk/",
        "zh" => "https://shrimpdev.win/zh/programs/tailnet-desk/",
        "ja" => "https://shrimpdev.win/ja/programs/tailnet-desk/",
        _ => "https://shrimpdev.win/en/programs/tailnet-desk/",
    }
}

/// Parses a strict `MAJOR.MINOR.PATCH` SemVer string with optional leading `'v'`.
/// Rejects control characters, whitespace, negative signs, prerelease suffixes,
/// leading zeros (e.g. `01`), and excessive length.
pub(crate) fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    if raw.is_empty() || raw.len() > MAX_SEMVER_LEN {
        return None;
    }
    let body = raw.strip_prefix('v').unwrap_or(raw);
    let mut parts = body.split('.');
    let major = parse_semver_component(parts.next()?)?;
    let minor = parse_semver_component(parts.next()?)?;
    let patch = parse_semver_component(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_semver_component(part: &str) -> Option<u32> {
    if part.is_empty() || part.len() > 10 {
        return None;
    }
    if part.len() > 1 && part.starts_with('0') {
        return None;
    }
    if !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u32>().ok()
}

fn is_unsafe_display_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn sanitize_text(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !is_unsafe_display_char(c))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

pub(crate) fn parse_update_response(
    body: &[u8],
    lang: Option<&str>,
    current_version: &str,
) -> R<UpdateCheckDto> {
    if body.is_empty() || body.len() > MAX_RESPONSE_BYTES {
        return Err("[td:update.invalidResponse] Unexpected update response size".into());
    }
    let payload: RemoteVersionPayload = serde_json::from_slice(body)
        .map_err(|_| "[td:update.invalidResponse] Invalid update JSON payload")?;
    if payload.slug != EXPECTED_SLUG {
        return Err("[td:update.invalidResponse] Unexpected update slug".into());
    }
    let current = parse_semver(current_version)
        .ok_or("[td:update.invalidResponse] Invalid local app version")?;
    let latest = parse_semver(&payload.version)
        .ok_or("[td:update.invalidResponse] Invalid remote version format")?;

    let status = if latest > current {
        UpdateStatus::UpdateAvailable
    } else {
        UpdateStatus::UpToDate
    };
    let date = payload
        .date
        .as_deref()
        .and_then(|s| sanitize_text(s, MAX_DATE_CHARS));
    let notes = payload
        .notes
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| sanitize_text(&item, MAX_NOTE_CHARS))
        .take(MAX_NOTES)
        .collect();

    Ok(UpdateCheckDto {
        status,
        current_version: format!("{}.{}.{}", current.0, current.1, current.2),
        latest_version: format!("{}.{}.{}", latest.0, latest.1, latest.2),
        date,
        notes,
        download_url: download_page_url(lang).to_owned(),
    })
}

#[derive(Default)]
struct GateState {
    in_flight: bool,
    last_finished: Option<Instant>,
}

pub(crate) struct UpdateCheckGate {
    state: Mutex<GateState>,
    cooldown: Duration,
}

pub(crate) struct GateGuard<'a> {
    gate: &'a UpdateCheckGate,
    released: bool,
}

impl UpdateCheckGate {
    fn new(cooldown: Duration) -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            cooldown,
        }
    }

    pub(crate) fn try_acquire(&self) -> R<GateGuard<'_>> {
        self.try_acquire_at(Instant::now())
    }

    fn try_acquire_at(&self, now: Instant) -> R<GateGuard<'_>> {
        let mut inner = self
            .state
            .lock()
            .map_err(|_| "[td:update.failed] Update check state unavailable")?;
        if inner.in_flight {
            return Err("[td:update.busy] Update check already in progress".into());
        }
        if let Some(last) = inner.last_finished {
            if now.saturating_duration_since(last) < self.cooldown {
                return Err("[td:update.cooldown] Please wait before checking again".into());
            }
        }
        inner.in_flight = true;
        Ok(GateGuard {
            gate: self,
            released: false,
        })
    }

    fn finish_at(&self, at: Instant) {
        if let Ok(mut inner) = self.state.lock() {
            inner.in_flight = false;
            inner.last_finished = Some(at);
        }
    }
}

impl GateGuard<'_> {
    #[cfg(test)]
    fn release_at(mut self, at: Instant) {
        self.gate.finish_at(at);
        self.released = true;
    }
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.gate.finish_at(Instant::now());
        }
    }
}

static GATE: LazyLock<UpdateCheckGate> = LazyLock::new(|| UpdateCheckGate::new(COOLDOWN));

pub(crate) fn acquire_gate() -> R<GateGuard<'static>> {
    GATE.try_acquire()
}

struct WinHttpHandle(*mut core::ffi::c_void);

impl WinHttpHandle {
    fn new(raw: *mut core::ffi::c_void, err: &'static str) -> R<Self> {
        if raw.is_null() {
            Err(err.into())
        } else {
            Ok(Self(raw))
        }
    }

    fn as_ptr(&self) -> *mut core::ffi::c_void {
        self.0
    }
}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid non-null WinHTTP handle exclusively owned by this guard.
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

fn fetch_version_json_winhttp(lang: &'static str) -> R<Vec<u8>> {
    let user_agent_w = HSTRING::from(USER_AGENT);
    let path_w = HSTRING::from(api_path(Some(lang)));
    let accept_types = [w!("application/json"), PCWSTR::null()];

    // SAFETY: WinHTTP handles are validated for non-null and wrapped in RAII `WinHttpHandle`
    // guards that drop in reverse declaration order (request -> connect -> session). All
    // wide string pointers stay live for the duration of their respective WinHTTP calls.
    unsafe {
        let session = WinHttpHandle::new(
            WinHttpOpen(
                &user_agent_w,
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            ),
            "[td:update.failed] Failed to initialize HTTP session",
        )?;

        WinHttpSetTimeouts(
            session.as_ptr(),
            RESOLVE_TIMEOUT_MS,
            CONNECT_TIMEOUT_MS,
            SEND_TIMEOUT_MS,
            RECEIVE_TIMEOUT_MS,
        )
        .map_err(|_| "[td:update.failed] Failed to configure update timeouts")?;

        // Enforce TLS 1.2+ (fall back to TLS 1.2 only on older Windows 10 builds that reject TLS 1.3 bit).
        let tls12_13 = (WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3)
            .to_ne_bytes();
        if WinHttpSetOption(
            Some(session.as_ptr()),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&tls12_13),
        )
        .is_err()
        {
            let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2.to_ne_bytes();
            WinHttpSetOption(
                Some(session.as_ptr()),
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                Some(&tls12),
            )
            .map_err(|_| "[td:update.failed] Failed to configure TLS protocols")?;
        }

        let connect = WinHttpHandle::new(
            WinHttpConnect(
                session.as_ptr(),
                w!("shrimpdev.win"),
                INTERNET_DEFAULT_HTTPS_PORT,
                0,
            ),
            "[td:update.failed] Failed to connect to update host",
        )?;

        let request = WinHttpHandle::new(
            WinHttpOpenRequest(
                connect.as_ptr(),
                w!("GET"),
                &path_w,
                PCWSTR::null(),
                PCWSTR::null(),
                accept_types.as_ptr(),
                WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH,
            ),
            "[td:update.failed] Failed to create update request",
        )?;

        // Fail-closed: strictly disable all automatic HTTP redirects so responses can never leave shrimpdev.win.
        let never_redirect = WINHTTP_OPTION_REDIRECT_POLICY_NEVER.to_ne_bytes();
        WinHttpSetOption(
            Some(request.as_ptr()),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&never_redirect),
        )
        .map_err(|_| "[td:update.failed] Failed to enforce redirect policy")?;

        let disable_redirects = WINHTTP_DISABLE_REDIRECTS.to_ne_bytes();
        WinHttpSetOption(
            Some(request.as_ptr()),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disable_redirects),
        )
        .map_err(|_| "[td:update.failed] Failed to disable redirects")?;

        WinHttpSendRequest(request.as_ptr(), None, None, 0, 0, 0)
            .map_err(|_| "[td:update.failed] Failed to send update request")?;

        WinHttpReceiveResponse(request.as_ptr(), core::ptr::null_mut())
            .map_err(|_| "[td:update.failed] Failed to receive update response")?;

        let mut status_code: u32 = 0;
        let mut status_len = size_of::<u32>() as u32;
        let mut header_index: u32 = 0;
        WinHttpQueryHeaders(
            request.as_ptr(),
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut status_len,
            &mut header_index,
        )
        .map_err(|_| "[td:update.httpError] Failed to read HTTP status code")?;

        if status_code != 200 {
            return Err("[td:update.httpError] Unexpected HTTP status from update server".into());
        }

        let started = Instant::now();
        let mut body = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if started.elapsed() > TOTAL_READ_DEADLINE {
                return Err("[td:update.failed] Update response timed out".into());
            }
            let mut available: u32 = 0;
            WinHttpQueryDataAvailable(request.as_ptr(), &mut available)
                .map_err(|_| "[td:update.failed] Failed to inspect update response")?;
            if available == 0 {
                break;
            }
            let remaining = MAX_RESPONSE_BYTES.saturating_sub(body.len());
            // Allow reading 1 byte past MAX_RESPONSE_BYTES so oversized payloads fail deterministically.
            let to_read = (available as usize)
                .min(chunk.len())
                .min(remaining.saturating_add(1));
            let mut read: u32 = 0;
            WinHttpReadData(
                request.as_ptr(),
                chunk.as_mut_ptr().cast(),
                to_read as u32,
                &mut read,
            )
            .map_err(|_| "[td:update.failed] Failed to read update response")?;
            if read == 0 {
                break;
            }
            if body.len().saturating_add(read as usize) > MAX_RESPONSE_BYTES {
                return Err("[td:update.tooLarge] Update response exceeded 32 KiB limit".into());
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }

        Ok(body)
    }
}

/// Fetches the latest release metadata synchronously using WinHTTP and validates/sanitizes it.
pub(crate) fn check_sync(lang: &'static str) -> R<UpdateCheckDto> {
    let body = fetch_version_json_winhttp(lang)?;
    parse_update_response(&body, Some(lang), CURRENT_VERSION)
}

/// Opens the static official `shrimpdev.win` download page for the whitelisted language
/// in the default browser via `ShellExecuteW` on a dedicated STA thread.
pub(crate) fn open_download_page(lang: Option<&str>) -> R<()> {
    let url: &'static str = download_page_url(lang);
    thread::Builder::new()
        .name("td-open-update-url".into())
        .spawn(move || -> R<()> {
            let url_w = HSTRING::from(url);
            // SAFETY: Fresh STA thread; `url_w` remains live across the synchronous `ShellExecuteW` call,
            // and `url` is strictly one of the 4 static `https://shrimpdev.win/{lang}/programs/tailnet-desk/` literals.
            let result = unsafe {
                let com_ok =
                    CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
                let res = ShellExecuteW(None, w!("open"), &url_w, None, None, SW_SHOWNORMAL);
                if com_ok {
                    CoUninitialize();
                }
                res
            };
            if (result.0 as isize) <= 32 {
                return Err("[td:update.openFailed] Failed to open download page".into());
            }
            Ok(())
        })
        .map_err(|_| "[td:update.openFailed] Failed to spawn browser launcher thread")?
        .join()
        .map_err(|_| "[td:update.openFailed] Browser launcher thread panicked")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_semver_handles_valid_and_malformed_inputs() {
        assert_eq!(parse_semver("1.1.0"), Some((1, 1, 0)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("0.0.0"), Some((0, 0, 0)));
        assert_eq!(parse_semver("10.20.30"), Some((10, 20, 30)));

        for invalid in [
            "",
            "v",
            "1",
            "1.2",
            "1.2.3.4",
            "V1.2.3",
            "vv1.2.3",
            "-1.0.0",
            "1.-2.0",
            "1.2.-3",
            "+1.2.3",
            "1.02.3",
            "01.2.3",
            "1.2.03",
            "1.2.3-beta.1",
            "1.2.3+build",
            " 1.2.3",
            "1.2.3 ",
            "1.2.3\n",
            "1.2.3\u{0000}",
            "99999999999.0.0",
            "1.2.3000000000000000000000000000000",
        ] {
            assert_eq!(parse_semver(invalid), None, "should reject {invalid:?}");
        }
    }

    #[test]
    fn semver_comparison_covers_equal_older_newer_and_invalid() {
        let mk = |ver: &str| {
            format!(
                r#"{{"slug":"tailnet-desk","version":"{ver}","date":"2026-12-19","notes":["ok"]}}"#
            )
        };

        // Equal -> upToDate
        let eq = parse_update_response(mk("1.1.0").as_bytes(), Some("ko"), "1.1.0").unwrap();
        assert_eq!(eq.status, UpdateStatus::UpToDate);
        assert_eq!(eq.current_version, "1.1.0");
        assert_eq!(eq.latest_version, "1.1.0");

        // Older -> upToDate
        for older in ["1.0.9", "0.9.9", "v1.0.0"] {
            let res = parse_update_response(mk(older).as_bytes(), Some("en"), "1.1.0").unwrap();
            assert_eq!(res.status, UpdateStatus::UpToDate, "older {older}");
        }

        // Newer patch / minor / major / multi-digit -> updateAvailable
        for newer in ["1.1.1", "v1.2.0", "2.0.0", "1.10.0"] {
            let res = parse_update_response(mk(newer).as_bytes(), Some("en"), "1.1.0").unwrap();
            assert_eq!(res.status, UpdateStatus::UpdateAvailable, "newer {newer}");
        }

        // Malformed remote version -> Err
        for bad in ["1.2", "1.2.0-rc1", "invalid", ""] {
            assert!(
                parse_update_response(mk(bad).as_bytes(), Some("en"), "1.1.0").is_err(),
                "bad version {bad:?} must fail"
            );
        }
    }

    #[test]
    fn json_parsing_rejects_wrong_slug_sanitizes_fields_and_ignores_malicious_page_url() {
        // Slug mismatch rejected
        let wrong_slug =
            br#"{"slug":"other-app","version":"2.0.0","date":"2026-12-19","notes":[]}"#;
        assert!(parse_update_response(wrong_slug, Some("ko"), "1.1.0").is_err());

        // Missing slug / invalid JSON rejected
        assert!(parse_update_response(br#"{"version":"2.0.0"}"#, Some("ko"), "1.1.0").is_err());
        assert!(parse_update_response(b"not json", Some("ko"), "1.1.0").is_err());
        assert!(parse_update_response(b"", Some("ko"), "1.1.0").is_err());

        // Malicious pageUrl ignored, control chars stripped, notes capped to 6 items & 240 chars, date capped to 32 chars
        let long_korean = "가".repeat(300);
        let long_date = "2026-12-19\r\n\u{0000}\u{202E}-extra-padding-beyond-thirty-two-chars";
        let payload = serde_json::json!({
            "slug": "tailnet-desk",
            "name": "TailnetDesk",
            "nameKo": "테일넷 데스크",
            "version": "v1.2.0",
            "date": long_date,
            "notes": [
                "  \u{0000}\t\r\n  ",
                "첫 번째\u{001B}[31m 변경\u{202E} 사항",
                long_korean,
                "note 3",
                "note 4",
                "note 5",
                "note 6",
                "note 7 should be dropped",
                "note 8 should be dropped"
            ],
            "pageUrl": "https://evil.example/phish?redir=javascript:alert(1)",
            "lang": "ko"
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        let dto = parse_update_response(&raw, Some("ko"), "1.1.0").unwrap();
        assert_eq!(dto.status, UpdateStatus::UpdateAvailable);
        assert_eq!(dto.latest_version, "1.2.0");
        assert_eq!(
            dto.download_url,
            "https://shrimpdev.win/ko/programs/tailnet-desk/"
        );
        let date = dto.date.unwrap();
        assert_eq!(date.chars().count(), MAX_DATE_CHARS);
        assert!(!date.chars().any(is_unsafe_display_char));
        assert!(date.starts_with("2026-12-19-extra"));

        assert_eq!(dto.notes.len(), MAX_NOTES);
        assert_eq!(dto.notes[0], "첫 번째[31m 변경 사항");
        assert_eq!(dto.notes[1].chars().count(), MAX_NOTE_CHARS);
        assert_eq!(dto.notes[5], "note 6");
    }

    #[test]
    fn language_whitelist_and_static_urls_reject_untrusted_inputs() {
        assert_eq!(normalize_lang(Some("ko")), "ko");
        assert_eq!(normalize_lang(Some("en")), "en");
        assert_eq!(normalize_lang(Some("zh")), "zh");
        assert_eq!(normalize_lang(Some("ja")), "ja");
        assert_eq!(
            download_page_url(Some("ko")),
            "https://shrimpdev.win/ko/programs/tailnet-desk/"
        );
        assert_eq!(
            download_page_url(Some("en")),
            "https://shrimpdev.win/en/programs/tailnet-desk/"
        );
        assert_eq!(
            download_page_url(Some("zh")),
            "https://shrimpdev.win/zh/programs/tailnet-desk/"
        );
        assert_eq!(
            download_page_url(Some("ja")),
            "https://shrimpdev.win/ja/programs/tailnet-desk/"
        );
        assert_eq!(api_path(Some("ja")), "/api/version/tailnet-desk?lang=ja");

        for untrusted in [
            None,
            Some(""),
            Some("fr"),
            Some("ko-KR"),
            Some("KO"),
            Some("../evil"),
            Some("ko&foo=bar"),
            Some("en#frag"),
            Some("javascript:alert(1)"),
        ] {
            assert_eq!(normalize_lang(untrusted), "en");
            assert_eq!(
                download_page_url(untrusted),
                "https://shrimpdev.win/en/programs/tailnet-desk/"
            );
            assert_eq!(api_path(untrusted), "/api/version/tailnet-desk?lang=en");
        }
    }

    #[test]
    fn gate_enforces_single_concurrency_and_three_second_cooldown() {
        let gate = UpdateCheckGate::new(Duration::from_secs(3));
        let t0 = Instant::now();

        let g1 = gate.try_acquire_at(t0).unwrap();
        // Concurrent request rejected while in flight
        let busy_err = gate.try_acquire_at(t0).err().unwrap();
        assert!(busy_err.starts_with("[td:update.busy]"), "{busy_err}");

        // Release at t0 + 100ms
        let t1 = t0 + Duration::from_millis(100);
        g1.release_at(t1);

        // Immediate retry within 3s cooldown rejected
        let cd1 = gate
            .try_acquire_at(t1 + Duration::from_millis(2999))
            .err()
            .unwrap();
        assert!(cd1.starts_with("[td:update.cooldown]"), "{cd1}");

        // Retry at exact 3s boundary succeeds
        let g2 = gate.try_acquire_at(t1 + Duration::from_secs(3)).unwrap();
        drop(g2);
    }

    #[test]
    fn response_over_32_kib_is_rejected_by_parser() {
        let huge = vec![b' '; MAX_RESPONSE_BYTES + 1];
        assert!(parse_update_response(&huge, Some("en"), "1.1.0").is_err());
    }
}
