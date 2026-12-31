//! Identity checks and thread-local desktop bindings for the interactive input owner.
use std::ffi::c_void;
use windows::{
    core::Result,
    Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE},
        Security::{
            GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount,
            GetTokenInformation, IsValidSid, TokenElevation, TokenIntegrityLevel, TokenStatistics,
            SECURITY_MAX_SID_SIZE, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
            TOKEN_STATISTICS,
        },
        System::{
            RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
            Threading::{
                GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    },
};

pub(super) struct OwnedHandle(pub(super) HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: Process and token handles owned by this guard accept CloseHandle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub(super) fn process_token(process: HANDLE) -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: The caller keeps the process open and the output slot is writable.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    Ok(OwnedHandle(token))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseScope {
    pub windows_session_id: u32,
    pub logon_luid: u64,
    pub desktop_epoch: u64,
}

impl ReleaseScope {
    pub(super) fn current(desktop_epoch: u64) -> Option<Self> {
        let mut windows_session_id = 0;
        let mut stats = TOKEN_STATISTICS::default();
        let mut len = 0;
        // SAFETY: The pseudo handle is borrowed. The token outlives the fixed-size query.
        unsafe {
            ProcessIdToSessionId(GetCurrentProcessId(), &mut windows_session_id).ok()?;
            let token = process_token(GetCurrentProcess()).ok()?;
            GetTokenInformation(
                token.0,
                TokenStatistics,
                Some((&raw mut stats).cast()),
                size_of::<TOKEN_STATISTICS>() as u32,
                &mut len,
            )
            .ok()?;
        }
        let id = stats.AuthenticationId;
        Some(Self {
            windows_session_id,
            logon_luid: ((id.HighPart as u64) << 32) | u64::from(id.LowPart),
            desktop_epoch,
        })
    }
}

// Keep these declarations local. The input crate does not enable the
// StationsAndDesktops bindings; desktop switching is opt-in for LocalSystem.
#[link(name = "user32")]
unsafe extern "system" {
    fn GetProcessWindowStation() -> HANDLE;
    fn OpenDesktopW(name: *const u16, flags: u32, inherit: i32, access: u32) -> HANDLE;
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> HANDLE;
    fn GetUserObjectInformationW(
        object: HANDLE,
        index: i32,
        data: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn CloseDesktop(desktop: HANDLE) -> i32;
    fn SetThreadDesktop(desktop: HANDLE) -> i32;
    fn GetThreadDesktop(thread_id: u32) -> HANDLE;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
}

fn matches_ascii_name(name: &[u16], expected: &[u8]) -> bool {
    let Some(end) = name.iter().position(|c| *c == 0) else {
        return false;
    };
    end == expected.len()
        && name[..end]
            .iter()
            .zip(expected)
            .all(|(&c, expected)| u8::try_from(c).is_ok_and(|c| c.eq_ignore_ascii_case(expected)))
}

fn same_ascii_name(a: &[u16], b: &[u16]) -> bool {
    let (Some(a_end), Some(b_end)) = (
        a.iter().position(|c| *c == 0),
        b.iter().position(|c| *c == 0),
    ) else {
        return false;
    };
    a_end == b_end
        && a[..a_end].iter().zip(&b[..b_end]).all(|(&x, &y)| {
            u8::try_from(x)
                .ok()
                .zip(u8::try_from(y).ok())
                .is_some_and(|(x, y)| x.eq_ignore_ascii_case(&y))
        })
}

fn default_name(name: &[u16]) -> bool {
    matches_ascii_name(name, b"Default")
}

fn allowed_desktop_name(name: &[u16], allow_secure_desktop: bool) -> bool {
    default_name(name) || (allow_secure_desktop && matches_ascii_name(name, b"Winlogon"))
}

pub(super) fn active_default() -> bool {
    #[cfg(test)]
    if let Some((session, console, desktop)) = crate::tests::desktop::probe() {
        return check_desktop(session, console, |name| {
            let Some(desktop) = desktop else { return false };
            for (slot, unit) in name.iter_mut().zip(desktop.encode_utf16()) {
                *slot = unit;
            }
            true
        });
    }
    let mut session = 0;
    // SAFETY: The process ID is current and the session output is writable.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_ok()
            && check_desktop(session, WTSGetActiveConsoleSessionId(), read_desktop)
    }
}

pub(super) fn active_desktop_allowed(allow_secure_desktop: bool) -> bool {
    if !allow_secure_desktop {
        return active_default() && leave_winlogon();
    }
    #[cfg(test)]
    if let Some((session, console, desktop)) = crate::tests::desktop::probe() {
        return check_desktop_allowed(session, console, true, |name| {
            let Some(desktop) = desktop else { return false };
            for (slot, unit) in name.iter_mut().zip(desktop.encode_utf16()) {
                *slot = unit;
            }
            true
        });
    }
    let mut session = 0;
    // SAFETY: The process ID is current and the session output is writable.
    unsafe {
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_err() {
            return false;
        }
        let console = WTSGetActiveConsoleSessionId();
        if session == 0 || session == u32::MAX || session != console {
            return false;
        }
        sync_and_verify_secure_desktop(session)
    }
}

/// Whether this thread is bound to the secure desktop. After an accepted input this is
/// the desktop that the input went to. An unreadable name counts as `Default`.
pub(super) fn thread_on_winlogon() -> bool {
    #[cfg(test)]
    if let Some(winlogon) = crate::tests::desktop::sent_on_winlogon() {
        return winlogon;
    }
    let mut name = [0; 256];
    // SAFETY: The desktop handle of the current thread is borrowed for the query.
    unsafe {
        read_object_name(GetThreadDesktop(GetCurrentThreadId()), &mut name)
            && matches_ascii_name(&name, b"Winlogon")
    }
}

// An input that is limited to Default must not be sent from a thread that an earlier
// input moved to the secure desktop.
fn leave_winlogon() -> bool {
    #[cfg(test)]
    if crate::tests::desktop::sent_on_winlogon().is_some() {
        return true;
    }
    !thread_on_winlogon() || attach_default(DEFAULT_WORKER_ACCESS).is_ok()
}

fn check_desktop(session: u32, console: u32, read: impl FnOnce(&mut [u16; 256]) -> bool) -> bool {
    check_desktop_allowed(session, console, false, read)
}

fn check_desktop_allowed(
    session: u32,
    console: u32,
    allow_secure_desktop: bool,
    read: impl FnOnce(&mut [u16; 256]) -> bool,
) -> bool {
    // OpenInputDesktop may return the future desktop of a disconnected session.
    if session == 0 || session == u32::MAX || session != console {
        return false;
    }
    let mut name = [0u16; 256];
    read(&mut name) && allowed_desktop_name(&name, allow_secure_desktop)
}

const DESKTOP_READOBJECTS: u32 = 0x0001;
const DESKTOP_CREATEWINDOW: u32 = 0x0002;
const DESKTOP_HOOKCONTROL: u32 = 0x0008;
const DESKTOP_JOURNALPLAYBACK: u32 = 0x0020;
const DESKTOP_ENUMERATE: u32 = 0x0040;
const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
// Windows refuses every SendInput of a thread whose desktop was opened without playback.
const DEFAULT_WORKER_ACCESS: u32 =
    DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_JOURNALPLAYBACK;
const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
const DESKTOP_ALL_SPECIFIC: u32 = 0x01FF;
const DESKTOP_FALLBACK_ACCESS: u32 = DESKTOP_JOURNALPLAYBACK
    | DESKTOP_READOBJECTS
    | DESKTOP_CREATEWINDOW
    | DESKTOP_ENUMERATE
    | DESKTOP_WRITEOBJECTS
    | DESKTOP_SWITCHDESKTOP;
const DESKTOP_MIN_SWITCH_ACCESS: u32 =
    DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_ENUMERATE | DESKTOP_SWITCHDESKTOP;
const UOI_NAME: i32 = 2;

/// # Safety
/// Caller ensures `handle` is either invalid or a live desktop handle for this call.
unsafe fn read_object_name(handle: HANDLE, name: &mut [u16; 256]) -> bool {
    if handle.is_invalid() {
        return false;
    }
    // SAFETY: Buffer size is passed in bytes and remains valid through the call.
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(name) as u32,
            std::ptr::null_mut(),
        ) != 0
    }
}

fn open_for_switch() -> HANDLE {
    for access in [
        DESKTOP_ALL_SPECIFIC,
        DESKTOP_FALLBACK_ACCESS,
        DESKTOP_MIN_SWITCH_ACCESS,
        DESKTOP_READOBJECTS,
    ] {
        // SAFETY: Non-inheritable desktop open on the current window station.
        let handle = unsafe { OpenInputDesktop(0, 0, access) };
        if !handle.is_invalid() {
            return handle;
        }
    }
    HANDLE::default()
}

trait Desktop: Copy + Eq {
    fn current() -> Option<Self>;
    fn restore(self) -> bool;
    fn close(self) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ThreadDesktop(HANDLE);

impl Desktop for ThreadDesktop {
    fn current() -> Option<Self> {
        // SAFETY: The current thread's handle is borrowed.
        let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        (!current.is_invalid()).then_some(Self(current))
    }

    fn restore(self) -> bool {
        // SAFETY: Assignment retains the original borrowed desktop on this thread.
        unsafe { SetThreadDesktop(self.0) != 0 }
    }

    fn close(self) -> bool {
        // SAFETY: Only called for a detached handle opened by this module.
        unsafe { CloseDesktop(self.0) != 0 }
    }
}

// Both the injector and Default-only jobs use this one chain per worker.
struct Assignment<D: Desktop> {
    original: D,
    owned: Option<D>,
}

impl<D: Desktop> Assignment<D> {
    fn switched(slot: &mut Option<Self>, previous: D, desk: D) {
        let original = slot
            .as_ref()
            .filter(|a| a.owned == Some(previous))
            .map_or(previous, |a| a.original);
        // Drop the displaced handle only after the OS has switched away.
        *slot = Some(Self {
            original,
            owned: Some(desk),
        });
    }

    fn release(&mut self) -> bool {
        let Some(owned) = self.owned else {
            return true;
        };
        let Some(current) = D::current() else {
            return false;
        };
        if (current == owned && !self.original.restore()) || !owned.close() {
            return false;
        }
        self.owned = None;
        true
    }
}

impl<D: Desktop> Drop for Assignment<D> {
    fn drop(&mut self) {
        // Fallback on thread exit or when replacing a detached assignment.
        self.release();
    }
}

thread_local! {
    static ASSIGNED: std::cell::RefCell<Option<Assignment<ThreadDesktop>>> = const { std::cell::RefCell::new(None) };
}

/// Release this crate's thread-local desktop binding after dropping windows
/// and hooks. Call on the owning worker before exit or reuse. On failure the
/// handle stays owned so the worker can retry cleanup before exiting.
pub fn release_thread_desktop() -> std::result::Result<(), crate::InputError> {
    ASSIGNED.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(binding) = slot.as_mut() {
            if !binding.release() {
                return Err(crate::InputError::Win32("Desktop cleanup failed".into()));
            }
            *slot = None;
        }
        Ok(())
    })
}

pub(crate) fn interactive_station() -> bool {
    let mut station = [0; 256];
    // SAFETY: The process window station is borrowed, never closed.
    unsafe {
        read_object_name(GetProcessWindowStation(), &mut station)
            && matches_ascii_name(&station, b"WinSta0")
    }
}

// Takes ownership of one OpenDesktopW or OpenInputDesktop handle.
fn bind_desktop(desk: HANDLE, session: u32, allow_secure: bool) -> bool {
    if desk.is_invalid() {
        return false;
    }
    let mut target = [0; 256];
    let mut thread = [0; 256];
    // SAFETY: Only the opened handle may be closed. All other handles
    // queried here are borrowed for this thread.
    unsafe {
        let previous = GetThreadDesktop(GetCurrentThreadId());
        if !read_object_name(desk, &mut target)
            || !allowed_desktop_name(&target, allow_secure)
            || !read_object_name(previous, &mut thread)
        {
            CloseDesktop(desk);
            return false;
        }
        let still_active = || {
            let mut live = [0; 256];
            interactive_station()
                && read_desktop(&mut live)
                && same_ascii_name(&target, &live)
                && session == WTSGetActiveConsoleSessionId()
        };
        if same_ascii_name(&target, &thread) {
            return CloseDesktop(desk) != 0 && still_active();
        }
        if !still_active() || SetThreadDesktop(desk) == 0 {
            CloseDesktop(desk);
            return false;
        }
        // Retain ownership even if the input desktop changes during the
        // switch. A failed verification never authorizes clipboard access.
        ASSIGNED.with_borrow_mut(|slot| {
            Assignment::switched(slot, ThreadDesktop(previous), ThreadDesktop(desk));
        });
        let mut current = [0; 256];
        read_object_name(GetThreadDesktop(GetCurrentThreadId()), &mut current)
            && same_ascii_name(&target, &current)
            && still_active()
    }
}

fn sync_and_verify_secure_desktop(session: u32) -> bool {
    bind_desktop(open_for_switch(), session, true)
}

/// Bind a clipboard or input worker to the live console Default desktop.
/// Shares the injector's thread-local binding. Do not mix desktop owners
/// on this thread. Recheck before each operation and skip it on failure.
/// The worker must own no windows or hooks when it needs to switch.
pub fn attach_thread_to_default_desktop() -> std::result::Result<(), crate::InputError> {
    attach_default(DEFAULT_WORKER_ACCESS)
}

// Only the single-window WinEvent listener needs hook access, on Default only.
pub(super) fn attach_placement_thread() -> std::result::Result<(), crate::InputError> {
    attach_default(DEFAULT_WORKER_ACCESS | DESKTOP_HOOKCONTROL)
}

fn attach_default(access: u32) -> std::result::Result<(), crate::InputError> {
    let denied = || crate::InputError::Win32("Active console Default desktop unavailable".into());
    let mut session = 0;
    // SAFETY: Only open the fixed local desktop, after checking the live
    // console. bind_desktop owns the handle and repeats the live checks.
    unsafe {
        ProcessIdToSessionId(GetCurrentProcessId(), &mut session).map_err(|_| denied())?;
        if !interactive_station()
            || !check_desktop(session, WTSGetActiveConsoleSessionId(), read_desktop)
        {
            return Err(denied());
        }
        // Clipboard publication creates a message-only owner window on this desktop.
        let desk = OpenDesktopW(windows::core::w!("Default").0, 0, 0, access);
        if !bind_desktop(desk, session, false) {
            return Err(denied());
        }
    }
    Ok(())
}

struct WakeDesktop(HANDLE);

impl Drop for WakeDesktop {
    fn drop(&mut self) {
        // SAFETY: The caller owns the handle until the one-shot worker exits.
        unsafe {
            CloseDesktop(self.0);
        }
    }
}

fn wake_name(name: &[u16], allow_secure: bool) -> bool {
    allowed_desktop_name(name, allow_secure)
        || matches_ascii_name(name, b"ScreenSaver")
        || matches_ascii_name(name, b"Screen-Saver")
}

fn wake_if_current(session: u32, name: &[u16]) {
    let mut live = [0; 256];
    let mut thread = [0; 256];
    // SAFETY: The thread desktop is borrowed for the duration of the query.
    unsafe {
        if read_object_name(GetThreadDesktop(GetCurrentThreadId()), &mut thread)
            && same_ascii_name(name, &thread)
            && read_desktop(&mut live)
            && same_ascii_name(name, &live)
            && session == WTSGetActiveConsoleSessionId()
        {
            super::win32::send_wake_move();
        }
    }
}

// The ScreenSaver exception exists solely for the fixed zero-delta wake event.
pub(super) fn wake_input(allow_secure: bool) {
    #[cfg(test)]
    if let Some((session, console, desktop)) = crate::tests::desktop::probe() {
        let Some(desktop) = desktop else { return };
        let name: Vec<_> = desktop.encode_utf16().chain([0]).collect();
        if session != 0
            && session != u32::MAX
            && session == console
            && wake_name(&name, allow_secure)
        {
            super::win32::send_wake_move();
        }
        return;
    }
    let mut session = 0;
    // SAFETY: Validate the process session before opening the input desktop.
    unsafe {
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session).is_err()
            || session == 0
            || session == u32::MAX
            || session != WTSGetActiveConsoleSessionId()
        {
            return;
        }
        let original = GetThreadDesktop(GetCurrentThreadId());
        if original.is_invalid() {
            return;
        }
        let opened = open_for_switch();
        if opened.is_invalid() {
            return;
        }
        let _guard = WakeDesktop(opened);
        let mut name = [0; 256];
        let mut thread = [0; 256];
        if !read_object_name(opened, &mut name)
            || !wake_name(&name, allow_secure)
            || !read_object_name(original, &mut thread)
        {
            return;
        }
        if same_ascii_name(&name, &thread) {
            wake_if_current(session, &name);
            return;
        }

        // Never assign a screen saver desktop to a pooled caller. The process
        // handle stays open through join, even when restoration fails.
        let raw = opened.0 as usize;
        if let Ok(worker) = std::thread::Builder::new()
            .name("display-wake".into())
            .spawn(move || {
                let previous = GetThreadDesktop(GetCurrentThreadId());
                if previous.is_invalid() || SetThreadDesktop(HANDLE(raw as *mut c_void)) == 0 {
                    return;
                }
                wake_if_current(session, &name);
                if SetThreadDesktop(previous) == 0 {
                    tracing::warn!("Desktop restore failed on retiring display wake thread");
                }
            })
        {
            let _ = worker.join();
        }
    }
}

fn read_desktop(name: &mut [u16; 256]) -> bool {
    // SAFETY: Only a local, non-inheritable read handle is requested. The query
    // receives a live byte-sized buffer and the handle is closed on either result.
    unsafe {
        let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desk.is_invalid() {
            return false;
        }
        let queried = read_object_name(desk, name);
        CloseDesktop(desk) != 0 && queried
    }
}

pub(super) const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;

pub(super) fn token_elevated(token: HANDLE) -> Result<bool> {
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0;
    // SAFETY: The token remains open and the output is a fixed-size TOKEN_ELEVATION.
    unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )?;
        if len as usize != size_of_val(&elevation) || elevation.TokenIsElevated != 0 {
            return Ok(true);
        }
    }
    Ok(token_integrity_rid(token)?.is_none_or(|rid| rid > SECURITY_MANDATORY_MEDIUM_RID))
}

// An unreadable label must never be mistaken for a low-integrity user process.
pub(super) fn token_integrity_rid(token: HANDLE) -> Result<Option<u32>> {
    let mut len = 0;
    // SAFETY: The aligned buffer holds both the label and its SID for the whole query.
    unsafe {
        #[repr(C)]
        struct LabelBuffer {
            header: TOKEN_MANDATORY_LABEL,
            sid: [u8; SECURITY_MAX_SID_SIZE as usize],
        }
        let mut label = LabelBuffer {
            header: TOKEN_MANDATORY_LABEL::default(),
            sid: [0; SECURITY_MAX_SID_SIZE as usize],
        };
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some((&raw mut label).cast()),
            size_of::<LabelBuffer>() as u32,
            &mut len,
        )?;
        let sid = label.header.Label.Sid;
        if (len as usize) < size_of::<TOKEN_MANDATORY_LABEL>()
            || sid.0.is_null()
            || !IsValidSid(sid).as_bool()
            || *GetSidSubAuthorityCount(sid) != 1
            || (*GetSidIdentifierAuthority(sid)).Value != [0, 0, 0, 0, 0, 16]
        {
            return Ok(None);
        }
        Ok(Some(*GetSidSubAuthority(sid, 0)))
    }
}

fn foreground_elevated() -> Result<bool> {
    let mut pid = 0;
    // SAFETY: HWND is borrowed and the PID slot is writable. Only query access is requested.
    let process = unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() || GetWindowThreadProcessId(window, Some(&mut pid)) == 0 || pid == 0
        {
            return Ok(false);
        }
        OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?)
    };
    let token = process_token(process.0)?;
    token_elevated(token.0)
}

fn elevation_hint(result: Result<bool>) -> bool {
    result.unwrap_or_else(|error| error.code() == ERROR_ACCESS_DENIED.to_hresult())
}

/// Advisory only. An inaccessible foreground process can also cause UIPI-like failures.
pub fn is_foreground_elevated() -> bool {
    elevation_hint(foreground_elevated())
}

/// Windows drops the keys that this process sends while a window of an administrator is in
/// front, but answers that it took them.
#[cfg(not(test))]
pub(super) fn keys_unheard() -> bool {
    static ELEVATED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        // SAFETY: The pseudo handle of this process is always valid and needs no closing.
        process_token(unsafe { GetCurrentProcess() })
            .and_then(|token| token_elevated(token.0))
            .unwrap_or(true)
    });
    !*ELEVATED && is_foreground_elevated()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use windows::{core::Error, Win32::Foundation::ERROR_INVALID_PARAMETER};

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct FakeDesktop(u8);

    #[derive(Default)]
    struct DesktopState {
        current: FakeDesktop,
        fail_restore: bool,
        restores: Vec<FakeDesktop>,
        closed: Vec<FakeDesktop>,
    }

    thread_local! {
        static STATE: RefCell<DesktopState> = RefCell::default();
    }

    impl Desktop for FakeDesktop {
        fn current() -> Option<Self> {
            Some(STATE.with_borrow(|s| s.current))
        }

        fn restore(self) -> bool {
            STATE.with_borrow_mut(|s| {
                s.restores.push(self);
                if s.fail_restore || s.closed.contains(&self) {
                    return false;
                }
                s.current = self;
                true
            })
        }

        fn close(self) -> bool {
            STATE.with_borrow_mut(|s| {
                assert_ne!(s.current, self);
                s.closed.push(self);
                true
            })
        }
    }

    fn alternating_bindings() -> Assignment<FakeDesktop> {
        STATE.set(DesktopState::default());
        let mut slot = None;
        // Secure injector -> Default-only action -> secure injector again.
        for next in [FakeDesktop(1), FakeDesktop(2), FakeDesktop(3)] {
            let previous = STATE.with_borrow_mut(|s| std::mem::replace(&mut s.current, next));
            Assignment::switched(&mut slot, previous, next);
            assert_eq!(slot.as_ref().unwrap().original, FakeDesktop(0));
        }
        STATE.with_borrow(|s| {
            assert!(s.restores.is_empty());
            assert_eq!(s.closed, [FakeDesktop(1), FakeDesktop(2)]);
        });
        slot.unwrap()
    }

    #[test]
    fn alternating_input_and_default_restore_the_original_once() {
        let mut binding = alternating_bindings();
        assert!(binding.release());
        drop(binding);
        STATE.with_borrow(|s| {
            assert_eq!(s.current, FakeDesktop(0));
            assert_eq!(s.restores, [FakeDesktop(0)]);
            assert_eq!(s.closed, [FakeDesktop(1), FakeDesktop(2), FakeDesktop(3)]);
        });
    }

    #[test]
    fn failed_restore_keeps_the_last_binding_for_retry() {
        let mut binding = alternating_bindings();
        STATE.with_borrow_mut(|s| s.fail_restore = true);
        assert!(!binding.release());
        assert_eq!(binding.owned, Some(FakeDesktop(3)));
        STATE.with_borrow_mut(|s| {
            assert_eq!(s.current, FakeDesktop(3));
            assert_eq!(s.closed, [FakeDesktop(1), FakeDesktop(2)]);
            s.fail_restore = false;
        });
        assert!(binding.release());
        drop(binding);
        STATE.with_borrow(|s| {
            assert_eq!(s.current, FakeDesktop(0));
            assert_eq!(s.restores, [FakeDesktop(0); 2]);
            assert_eq!(s.closed, [FakeDesktop(1), FakeDesktop(2), FakeDesktop(3)]);
        });
    }

    #[test]
    fn desktop_release_is_idempotent_on_an_unbound_worker() {
        release_thread_desktop().unwrap();
        release_thread_desktop().unwrap();
    }

    #[test]
    fn clipboard_worker_requires_live_default_in_the_same_session() {
        for (session, console, value, ok) in [
            (1, 1, "Default", true),
            (1, 1, "Winlogon", false),
            (1, 1, "ScreenSaver", false),
            (1, 1, "Screen-Saver", false),
            (1, 1, "Unknown", false),
            (0, 0, "Default", false),
            (1, 2, "Default", false),
            (u32::MAX, u32::MAX, "Default", false),
        ] {
            assert_eq!(
                check_desktop(session, console, |name| {
                    for (slot, unit) in name.iter_mut().zip(value.encode_utf16()) {
                        *slot = unit;
                    }
                    true
                }),
                ok
            );
        }
        assert!(!check_desktop(1, 1, |_| false));
    }

    #[test]
    #[ignore = "requires an active console Default desktop, never opens the clipboard"]
    fn local_default_worker_binding() {
        std::thread::spawn(|| {
            for _ in 0..3 {
                attach_thread_to_default_desktop().unwrap();
                crate::clipboard::check_owner_window(|| {});
            }
            release_thread_desktop().unwrap();
        })
        .join()
        .unwrap();
    }

    /// Whether Windows takes input from this thread. Moves the pointer by nothing.
    fn sends_input() -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_MOUSE, MOUSEEVENTF_MOVE,
        };
        let mut input = INPUT {
            r#type: INPUT_MOUSE,
            ..Default::default()
        };
        input.Anonymous.mi.dwFlags = MOUSEEVENTF_MOVE;
        // SAFETY: One initialized relative move, without a distance, button or key.
        unsafe { SendInput(&[input], size_of::<INPUT>() as i32) == 1 }
    }

    #[test]
    fn a_worker_on_the_default_desktop_may_send_input() {
        assert_ne!(DEFAULT_WORKER_ACCESS & DESKTOP_JOURNALPLAYBACK, 0);
    }

    #[test]
    #[ignore = "requires an active console and permission to create an inactive desktop"]
    fn local_default_worker_binding_from_an_inactive_desktop() {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn CreateDesktopW(
                name: *const u16,
                device: *const u16,
                mode: *const c_void,
                flags: u32,
                access: u32,
                security: *const c_void,
            ) -> HANDLE;
        }

        let name = windows::core::HSTRING::from(format!("TailnetDeskTest-{}", std::process::id()));
        // SAFETY: The test owns the inactive desktop through worker exit. Only
        // the test thread is reassigned; the visible desktop never changes.
        let desk = unsafe {
            CreateDesktopW(
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                DEFAULT_WORKER_ACCESS,
                std::ptr::null(),
            )
        };
        assert!(!desk.is_invalid(), "{}", std::io::Error::last_os_error());
        let _guard = WakeDesktop(desk);
        let raw = desk.0 as usize;
        std::thread::spawn(move || {
            let original = ThreadDesktop::current().unwrap();
            let inactive = HANDLE(raw as *mut c_void);
            // SAFETY: The parent holds the desktop until join. This worker owns no windows.
            assert_ne!(unsafe { SetThreadDesktop(inactive) }, 0);
            assert!(!sends_input());
            attach_thread_to_default_desktop().unwrap();
            // The way back from the secure desktop once UAC control has been turned off.
            assert!(sends_input(), "{}", std::io::Error::last_os_error());
            crate::clipboard::check_owner_window(|| {
                // A live owner window prevents restoring the inactive desktop.
                assert!(release_thread_desktop().is_err());
                assert_ne!(ThreadDesktop::current().unwrap().0, inactive);
            });
            release_thread_desktop().unwrap();
            assert_eq!(ThreadDesktop::current().unwrap().0, inactive);
            // The injector's desktop check must use the same release path.
            assert!(active_desktop_allowed(true));
            assert_ne!(ThreadDesktop::current().unwrap().0, inactive);
            attach_thread_to_default_desktop().unwrap();
            release_thread_desktop().unwrap();
            assert_eq!(ThreadDesktop::current().unwrap().0, inactive);
            assert!(original.restore());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn desktop_name_requires_exact_terminated_default() {
        for (name, accepted) in [
            ("Default\0", true),
            ("default\0", true),
            ("Winlogon\0", false),
            ("ScreenSaver\0", false),
            ("Default", false),
            ("Default2\0", false),
            ("\0", false),
        ] {
            let wide = name.encode_utf16().collect::<Vec<_>>();
            assert_eq!(default_name(&wide), accepted);
            assert_eq!(allowed_desktop_name(&wide, false), accepted);
        }
    }

    #[test]
    fn both_screen_saver_names_are_wake_only() {
        for text in ["ScreenSaver", "screen-saver", "SCREEN-SAVER"] {
            let name: Vec<_> = text.encode_utf16().chain([0]).collect();
            for secure in [true, false] {
                assert!(wake_name(&name, secure));
                assert!(!allowed_desktop_name(&name, secure));
            }
        }
        for text in ["ScreenSaver2", "screen-saver ", "Winlogon"] {
            let name: Vec<_> = text.encode_utf16().chain([0]).collect();
            assert!(!wake_name(&name, false));
        }
    }

    #[test]
    fn secure_desktop_name_allows_default_and_winlogon_only() {
        for (name, accepted) in [
            ("Default\0", true),
            ("default\0", true),
            ("Winlogon\0", true),
            ("WINLOGON\0", true),
            ("ScreenSaver\0", false),
            ("Winlogon", false),
            ("Winlogon2\0", false),
            ("\0", false),
        ] {
            let wide = name.encode_utf16().collect::<Vec<_>>();
            assert_eq!(allowed_desktop_name(&wide, true), accepted);
        }
        assert!(same_ascii_name(
            &"Winlogon\0".encode_utf16().collect::<Vec<_>>(),
            &"winlogon\0".encode_utf16().collect::<Vec<_>>(),
        ));
        assert!(!same_ascii_name(
            &"Winlogon\0".encode_utf16().collect::<Vec<_>>(),
            &"Default\0".encode_utf16().collect::<Vec<_>>(),
        ));
    }

    #[test]
    fn access_denied_is_an_advisory_hint_other_failures_are_not() {
        assert!(elevation_hint(Ok(true)));
        assert!(!elevation_hint(Ok(false)));
        assert!(elevation_hint(Err(Error::from_hresult(
            ERROR_ACCESS_DENIED.to_hresult()
        ))));
        assert!(!elevation_hint(Err(Error::from_hresult(
            ERROR_INVALID_PARAMETER.to_hresult()
        ))));
    }
}
