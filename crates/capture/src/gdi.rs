//! GDI capture fallback for verified interactive Default and opt-in Winlogon desktops.
use crate::CaptureError;
use std::ffi::c_void;
use tailnet_desk_protocol::DesktopKind;

// The capture crate does not enable the StationsAndDesktops bindings.
#[link(name = "user32")]
unsafe extern "system" {
    fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> *mut c_void;
    fn GetUserObjectInformationW(
        object: *mut c_void,
        index: i32,
        data: *mut c_void,
        bytes: u32,
        needed: *mut u32,
    ) -> i32;
    fn CloseDesktop(desktop: *mut c_void) -> i32;
    fn SetThreadDesktop(desktop: *mut c_void) -> i32;
    fn GetThreadDesktop(thread: u32) -> *mut c_void;
    fn GetProcessWindowStation() -> *mut c_void;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    fn WTSGetActiveConsoleSessionId() -> u32;
}

fn object_name(handle: *mut c_void) -> String {
    let mut name = [0u16; 64];
    let mut needed = 0;
    // SAFETY: UOI_NAME writes at most the provided byte length. Handles are borrowed here.
    if !handle.is_null()
        && unsafe {
            GetUserObjectInformationW(
                handle,
                2,
                name.as_mut_ptr().cast(),
                size_of_val(&name) as u32,
                &mut needed,
            )
        } != 0
    {
        crate::display::wide(&name)
    } else {
        String::new()
    }
}

fn active_console(session: u32, console: u32) -> bool {
    session != 0 && session != u32::MAX && session == console
}

const DESKTOP_READOBJECTS: u32 = 0x0001;
const DESKTOP_CREATEWINDOW: u32 = 0x0002;
const DESKTOP_ENUMERATE: u32 = 0x0040;
const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
const DESKTOP_ALL_SPECIFIC: u32 = 0x01FF;
const DESKTOP_FALLBACK_ACCESS: u32 = DESKTOP_READOBJECTS
    | DESKTOP_CREATEWINDOW
    | DESKTOP_ENUMERATE
    | DESKTOP_WRITEOBJECTS
    | DESKTOP_SWITCHDESKTOP;
const DESKTOP_MIN_SWITCH_ACCESS: u32 =
    DESKTOP_READOBJECTS | DESKTOP_CREATEWINDOW | DESKTOP_ENUMERATE | DESKTOP_SWITCHDESKTOP;

fn allowed_input_desktop(allow_winlogon: bool, input: &str) -> Result<DesktopKind, CaptureError> {
    if input.eq_ignore_ascii_case("Default") {
        Ok(DesktopKind::Default)
    } else if allow_winlogon && input.eq_ignore_ascii_case("Winlogon") {
        Ok(DesktopKind::Winlogon)
    } else {
        Err(CaptureError::DesktopSwitchAccessLost)
    }
}

fn verified_desktop(
    allow_winlogon: bool,
    station: &str,
    input: &str,
    thread: &str,
) -> Result<DesktopKind, CaptureError> {
    if !station.eq_ignore_ascii_case("WinSta0") {
        return Err(CaptureError::DesktopSwitchAccessLost);
    }
    let kind = allowed_input_desktop(allow_winlogon, input)?;
    if thread.eq_ignore_ascii_case(input) {
        Ok(kind)
    } else {
        Err(CaptureError::DesktopSwitchAccessLost)
    }
}

/// # Safety
/// Caller ensures the Win32 user32 desktop APIs are safe to invoke on the current thread.
unsafe fn open_input_desktop(allow_winlogon: bool) -> *mut c_void {
    if !allow_winlogon {
        // SAFETY: Requests DESKTOP_READOBJECTS only on the active input desktop.
        return unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    }
    for access in [
        DESKTOP_ALL_SPECIFIC,
        DESKTOP_FALLBACK_ACCESS,
        DESKTOP_MIN_SWITCH_ACCESS,
        DESKTOP_READOBJECTS,
    ] {
        // SAFETY: Attempts to open the active input desktop with non-inheritable rights.
        let handle = unsafe { OpenInputDesktop(0, 0, access) };
        if !handle.is_null() {
            return handle;
        }
    }
    std::ptr::null_mut()
}

// The first pre-switch thread desktop is borrowed. Only opened handles are owned.
struct Assignment {
    original: *mut c_void,
    owned: *mut c_void,
}

impl Assignment {
    fn release(&mut self) -> bool {
        if self.owned.is_null() {
            return true;
        }
        // SAFETY: The original handle is borrowed. Restore it only when
        // this thread is still using our handle. Never close a live binding.
        unsafe {
            let current = GetThreadDesktop(GetCurrentThreadId());
            if current.is_null()
                || (current == self.owned && SetThreadDesktop(self.original) == 0)
                || CloseDesktop(self.owned) == 0
            {
                return false;
            }
        }
        self.owned = std::ptr::null_mut();
        true
    }
}

impl Drop for Assignment {
    fn drop(&mut self) {
        // Fallback on thread exit or when replacing a detached assignment.
        self.release();
    }
}

thread_local! {
    static ASSIGNED: std::cell::RefCell<Option<Assignment>> = const { std::cell::RefCell::new(None) };
}

/// Release this crate's thread-local desktop binding after dropping windows
/// and hooks. Call on the owning worker before exit or reuse. On failure the
/// handle stays owned so the worker can retry cleanup before exiting.
pub fn release_thread_desktop() -> std::result::Result<(), CaptureError> {
    ASSIGNED.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(binding) = slot.as_mut() {
            if !binding.release() {
                return Err(CaptureError::DesktopSwitchAccessLost);
            }
            *slot = None;
        }
        Ok(())
    })
}

fn verify_switch(
    allow: bool,
    expected: &str,
    station: &str,
    live: &str,
    thread: &str,
) -> Result<DesktopKind, CaptureError> {
    if !expected.eq_ignore_ascii_case(live) {
        return Err(CaptureError::DesktopSwitchAccessLost);
    }
    verified_desktop(allow, station, live, thread)
}

/// Verify that this thread is on the active console's allowed input desktop.
///
/// - Any caller can return a reused thread to the active Default desktop.
/// - When `allow_winlogon == true` (for the `LocalSystem` host service), `"Default"` and
///   `"Winlogon"` are accepted and `SetThreadDesktop` synchronizes the calling thread if needed.
///   `"ScreenSaver"` and all other desktops are strictly rejected.
pub fn sync_thread_to_input_desktop(allow_winlogon: bool) -> Result<DesktopKind, CaptureError> {
    // SAFETY: GetProcessWindowStation and GetThreadDesktop return borrowed handles.
    // Owned handles live until replacement, explicit release or thread exit.
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0
            || !active_console(session, WTSGetActiveConsoleSessionId())
        {
            return Err(CaptureError::DesktopSwitchAccessLost);
        }
        let station_name = object_name(GetProcessWindowStation());
        if !station_name.eq_ignore_ascii_case("WinSta0") {
            return Err(CaptureError::DesktopSwitchAccessLost);
        }
        let previous = GetThreadDesktop(GetCurrentThreadId());
        let thread_name = object_name(previous);
        if thread_name.is_empty() {
            return Err(CaptureError::DesktopSwitchAccessLost);
        }
        let input =
            open_input_desktop(allow_winlogon || !thread_name.eq_ignore_ascii_case("Default"));
        if input.is_null() {
            return Err(CaptureError::DesktopSwitchAccessLost);
        }
        let input_name = object_name(input);
        if thread_name.eq_ignore_ascii_case(&input_name) {
            if CloseDesktop(input) == 0 || !active_console(session, WTSGetActiveConsoleSessionId())
            {
                return Err(CaptureError::DesktopSwitchAccessLost);
            }
            return verified_desktop(allow_winlogon, &station_name, &input_name, &thread_name);
        }
        if allowed_input_desktop(allow_winlogon, &input_name).is_err()
            || SetThreadDesktop(input) == 0
        {
            CloseDesktop(input);
            return Err(CaptureError::DesktopSwitchAccessLost);
        }

        // The desktop can change while SetThreadDesktop is in flight.
        let live = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        let live_name = object_name(live);
        let result = if live.is_null()
            || CloseDesktop(live) == 0
            || !active_console(session, WTSGetActiveConsoleSessionId())
        {
            Err(CaptureError::DesktopSwitchAccessLost)
        } else {
            verify_switch(
                allow_winlogon,
                &input_name,
                &object_name(GetProcessWindowStation()),
                &live_name,
                &object_name(GetThreadDesktop(GetCurrentThreadId())),
            )
        };
        if result.is_err() && SetThreadDesktop(previous) != 0 {
            CloseDesktop(input);
            return result;
        }
        // Even on rollback failure retain ownership of the assigned handle.
        ASSIGNED.with(|slot| {
            let mut slot = slot.borrow_mut();
            let original = slot
                .as_ref()
                .filter(|a| a.owned == previous)
                .map_or(previous, |a| a.original);
            *slot = Some(Assignment {
                original,
                owned: input,
            });
        });
        result
    }
}

pub(super) fn require_default() -> Result<(), CaptureError> {
    sync_thread_to_input_desktop(false).map(|_| ())
}

// A switch during an acquisition or a CPU cache copy also invalidates its result.
pub(super) fn guarded<T>(
    mut check: impl FnMut() -> Result<(), CaptureError>,
    operation: impl FnOnce() -> Result<T, CaptureError>,
) -> Result<T, CaptureError> {
    check()?;
    let result = operation();
    check()?;
    result
}
use crate::{display, dxgi::cpu_error, CursorState, MonitorInfo, RawFrame, RectHint};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::{
        Dxgi::{IDXGIFactory1, IDXGIOutput},
        Gdi::*,
    },
    UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL, ICONINFO,
    },
};

pub(super) struct GdiCapture {
    monitor: MonitorInfo,
    desktop: DesktopKind,
    surface: Option<Surface>,
    winlogon_output: Option<WinlogonOutput>,
    last: Option<Instant>,
    allow_secure_desktop: bool,
}

fn gdi_rop(desktop: DesktopKind) -> ROP_CODE {
    if desktop == DesktopKind::Winlogon {
        ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0)
    } else {
        SRCCOPY
    }
}

fn gdi_min_interval(desktop: DesktopKind) -> Duration {
    if desktop == DesktopKind::Winlogon {
        Duration::from_millis(55)
    } else {
        Duration::from_millis(100)
    }
}

impl GdiCapture {
    pub fn open_with_policy(
        monitor: MonitorInfo,
        allow_secure_desktop: bool,
    ) -> Result<Self, CaptureError> {
        let desktop = sync_thread_to_input_desktop(allow_secure_desktop)?;
        let _dpi = display::physical_dpi()?;
        let mut winlogon_output = None;
        validate_monitor(&monitor, desktop, &mut winlogon_output)?;
        Ok(Self {
            monitor,
            desktop,
            surface: None,
            winlogon_output,
            last: None,
            allow_secure_desktop,
        })
    }

    pub fn set_allow_secure_desktop(&mut self, allow: bool) {
        self.allow_secure_desktop = allow;
    }

    pub(crate) fn reset_throttle(&mut self) {
        self.last = None;
    }

    fn verify_same_desktop(&self) -> Result<(), CaptureError> {
        if sync_thread_to_input_desktop(self.allow_secure_desktop)? == self.desktop {
            Ok(())
        } else {
            Err(CaptureError::DesktopSwitchAccessLost)
        }
    }

    pub fn capture(
        &mut self,
        sequence: u64,
        capture_cursor: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        if self
            .last
            .is_some_and(|t| t.elapsed() < gdi_min_interval(self.desktop))
        {
            return Ok(None);
        }
        self.snapshot(sequence, capture_cursor).map(Some)
    }

    pub fn snapshot(
        &mut self,
        sequence: u64,
        capture_cursor: bool,
    ) -> Result<RawFrame, CaptureError> {
        self.verify_same_desktop()?;
        self.last = Some(Instant::now());
        let _dpi = display::physical_dpi()?;
        let m = &self.monitor;
        validate_monitor(m, self.desktop, &mut self.winlogon_output)?;
        let (width, height) = (m.width, m.height);
        let len = crate::codec::image_len(width, height)?;
        if len > 128 * 1024 * 1024 {
            return Err(CaptureError::UnsupportedFormat(
                "GDI image too large".into(),
            ));
        }
        let screen = Screen::acquire()?;
        Surface::ensure(&mut self.surface, screen.0, (width, height))?;
        self.verify_same_desktop()?;
        let surface = self.surface.as_ref().ok_or(CaptureError::AccessLost)?;
        // SAFETY: The screen DC belongs to this thread. The selected DIB covers the full copy.
        unsafe {
            BitBlt(
                surface.dc,
                0,
                0,
                width as i32,
                height as i32,
                screen.0,
                m.origin_x,
                m.origin_y,
                gdi_rop(self.desktop),
            )
            .map_err(cpu_error)?;
        }
        let (cursor, cursor_rect) = if capture_cursor {
            match draw_cursor(surface.dc, m) {
                Some((state, rect)) => (Some(state), rect),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        // SAFETY: Flush before reading the initialized top-down, 32-bit, DWORD-aligned DIB.
        if !unsafe { GdiFlush() }.as_bool() {
            return Err(CaptureError::Backend("GDI flush failed".into()));
        }
        drop(screen);
        self.verify_same_desktop()?;
        validate_monitor(m, self.desktop, &mut self.winlogon_output)?;
        // SAFETY: The selected DIB stays alive through this copy. Its pitch is exactly 4*w.
        let pixels = unsafe { std::slice::from_raw_parts(surface.bits.cast::<u8>(), len) };
        let mut bgra = crate::take_bgra_copy(pixels)?;
        for pixel in bgra.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        self.verify_same_desktop()?;
        Ok(RawFrame {
            monitor_id: m.id,
            sequence,
            width,
            height,
            stride: 4 * width,
            bgra,
            cursor,
            cursor_rect,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            dirty_rects: vec![RectHint {
                x: 0,
                y: 0,
                width,
                height,
            }],
        })
    }
}

// Winlogon can hide HMONITOR. Retain a verified output and recheck its live
// descriptor on both sides of BitBlt, periodically refreshing CCD identity.
struct WinlogonOutput {
    output: IDXGIOutput,
    factory: IDXGIFactory1,
    verified: Instant,
}

impl WinlogonOutput {
    fn can_reuse(age: Duration, topology_current: impl FnOnce() -> bool) -> bool {
        age < Duration::from_secs(1) && topology_current()
    }

    fn current(&self) -> bool {
        Self::can_reuse(self.verified.elapsed(), || {
            // SAFETY: The retained factory owns the adapter enumeration used for this output.
            unsafe { self.factory.IsCurrent() }.as_bool()
        })
    }

    fn resolve(m: &MonitorInfo) -> Result<Self, CaptureError> {
        let output = display::OutputIds::default()
            .outputs()?
            .into_iter()
            .find(|o| {
                o.info.id == m.id
                    && o.info.name == m.name
                    && o.info.origin_x == m.origin_x
                    && o.info.origin_y == m.origin_y
                    && o.info.width == m.width
                    && o.info.height == m.height
            })
            .ok_or(CaptureError::DisplayModeChanged)?;
        // SAFETY: The enumeration returned this adapter from an IDXGIFactory1.
        let factory = unsafe { output.adapter.GetParent::<IDXGIFactory1>()? };
        Ok(Self {
            output: output.output,
            factory,
            verified: Instant::now(),
        })
    }
}

fn matches_monitor(m: &MonitorInfo, name: &[u16], rect: RECT) -> bool {
    name.iter()
        .copied()
        .take_while(|&c| c != 0)
        .eq(m.name.encode_utf16())
        && rect.left == m.origin_x
        && rect.top == m.origin_y
        && rect.left.checked_add_unsigned(m.width) == Some(rect.right)
        && rect.top.checked_add_unsigned(m.height) == Some(rect.bottom)
}

fn validate_monitor(
    m: &MonitorInfo,
    desktop: DesktopKind,
    cached: &mut Option<WinlogonOutput>,
) -> Result<(), CaptureError> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: MONITORINFO is the first field of this correctly sized MONITORINFOEXW.
    let found = unsafe {
        let monitor = MonitorFromPoint(
            POINT {
                x: m.origin_x,
                y: m.origin_y,
            },
            MONITOR_DEFAULTTONULL,
        );
        !monitor.is_invalid() && GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool()
    };
    let valid = if found {
        matches_monitor(m, &info.szDevice, info.monitorInfo.rcMonitor)
    } else if desktop == DesktopKind::Winlogon {
        if cached.as_ref().is_none_or(|output| !output.current()) {
            *cached = Some(WinlogonOutput::resolve(m)?);
        }
        let output = cached.as_ref().ok_or(CaptureError::DisplayModeChanged)?;
        // SAFETY: The retained COM reference remains valid for this descriptor query.
        let desc = unsafe { output.output.GetDesc()? };
        desc.AttachedToDesktop.as_bool()
            && matches_monitor(m, &desc.DeviceName, desc.DesktopCoordinates)
    } else {
        false
    };
    if !valid {
        *cached = None;
        return Err(CaptureError::DisplayModeChanged);
    }
    Ok(())
}

fn clipped_cursor_rect(
    draw_x: i32,
    draw_y: i32,
    icon_w: u32,
    icon_h: u32,
    width: u32,
    height: u32,
) -> Option<RectHint> {
    let left = i64::from(draw_x);
    let top = i64::from(draw_y);
    let right = (left + i64::from(icon_w)).min(i64::from(width));
    let bottom = (top + i64::from(icon_h)).min(i64::from(height));
    let x0 = left.max(0);
    let y0 = top.max(0);
    if right <= x0 || bottom <= y0 {
        return None;
    }
    Some(RectHint {
        x: x0 as u32,
        y: y0 as u32,
        width: (right - x0) as u32,
        height: (bottom - y0) as u32,
    })
}

/// # Safety
/// Caller holds valid bitmap handles from `GetIconInfo` prior to `DeleteObject`.
unsafe fn icon_bitmap_dimensions(icon: &ICONINFO) -> (u32, u32) {
    let mut bm = BITMAP::default();
    if !icon.hbmColor.is_invalid()
        && unsafe {
            GetObjectW(
                icon.hbmColor,
                size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            )
        } > 0
        && bm.bmWidth != 0
        && bm.bmHeight != 0
    {
        return (bm.bmWidth.unsigned_abs(), bm.bmHeight.unsigned_abs());
    }
    if !icon.hbmMask.is_invalid()
        && unsafe {
            GetObjectW(
                icon.hbmMask,
                size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            )
        } > 0
        && bm.bmWidth != 0
        && bm.bmHeight != 0
    {
        // Monochrome cursors pack AND + XOR bitmaps vertically in hbmMask.
        let h = (bm.bmHeight.unsigned_abs() / 2).max(1);
        return (bm.bmWidth.unsigned_abs(), h);
    }
    (32, 32)
}

fn draw_cursor(dc: HDC, m: &MonitorInfo) -> Option<(CursorState, Option<RectHint>)> {
    let mut ci = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    let mut icon = ICONINFO::default();
    // SAFETY: GetIconInfo returns owned bitmap copies and a borrowed cursor. Only the copies are deleted.
    unsafe {
        GetCursorInfo(&mut ci).ok()?;
        if ci.flags != CURSOR_SHOWING {
            return None;
        }
        let x = ci.ptScreenPos.x.checked_sub(m.origin_x)?;
        let y = ci.ptScreenPos.y.checked_sub(m.origin_y)?;
        if x < 0 || y < 0 || x as u32 >= m.width || y as u32 >= m.height {
            return None;
        }
        GetIconInfo(ci.hCursor, &mut icon).ok()?;
        let (icon_w, icon_h) = icon_bitmap_dimensions(&icon);
        for bitmap in [icon.hbmMask, icon.hbmColor] {
            if !bitmap.is_invalid() {
                let _ = DeleteObject(bitmap);
            }
        }
        let draw_x = x.saturating_sub(icon.xHotspot as i32);
        let draw_y = y.saturating_sub(icon.yHotspot as i32);
        DrawIconEx(dc, draw_x, draw_y, ci.hCursor, 0, 0, 0, None, DI_NORMAL).ok()?;
        let cursor_rect = clipped_cursor_rect(draw_x, draw_y, icon_w, icon_h, m.width, m.height);
        Some((
            CursorState {
                x,
                y,
                visible: true,
            },
            cursor_rect,
        ))
    }
}

struct Screen(HDC);

impl Screen {
    fn acquire() -> Result<Self, CaptureError> {
        // SAFETY: GetDC(NULL) borrows the screen DC until this local guard drops.
        let screen = Self(unsafe { GetDC(None) });
        if screen.0.is_invalid()
            || unsafe { GetDeviceCaps(screen.0, RASTERCAPS) } as u32 & RC_BITBLT == 0
        {
            return Err(CaptureError::UnsupportedFormat(
                "GDI raster copy unavailable".into(),
            ));
        }
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: The screen DC is released on its acquiring thread.
            unsafe { ReleaseDC(None, self.0) };
        }
    }
}

#[derive(Default)]
struct Surface {
    size: (u32, u32),
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut c_void,
}

// SAFETY: Exclusive ownership transfers only the memory DC (created with a
// non-null source DC) and its DIB, never the borrowed screen DC. No pointer
// escapes, and GDI drawing is flushed before capture returns.
unsafe impl Send for Surface {}

impl Surface {
    fn ensure(cache: &mut Option<Self>, screen: HDC, size: (u32, u32)) -> Result<(), CaptureError> {
        if cache.as_ref().is_some_and(|surface| surface.size == size) {
            return Ok(());
        }
        let bitmap = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0 as i32,
                biHeight: -(size.1 as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut surface = Self {
            size,
            ..Default::default()
        };
        // SAFETY: The screen is live and Surface owns all newly created resources, even on error.
        unsafe {
            surface.dc = CreateCompatibleDC(screen);
            if surface.dc.is_invalid() {
                return Err(CaptureError::Backend("GDI memory DC unavailable".into()));
            }
            surface.bitmap =
                CreateDIBSection(screen, &bitmap, DIB_RGB_COLORS, &mut surface.bits, None, 0)
                    .map_err(cpu_error)?;
            surface.previous = SelectObject(surface.dc, surface.bitmap);
            if surface.previous.is_invalid() || surface.bits.is_null() {
                return Err(CaptureError::Backend("cannot select GDI surface".into()));
            }
        }
        *cache = Some(surface);
        Ok(())
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Restore the borrowed object and dispose of the memory DC before deleting the DIB.
        unsafe {
            if !self.previous.is_invalid() {
                SelectObject(self.dc, self.previous);
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_surface_reuses_both_handles_until_dimensions_change() {
        // SAFETY: A memory-only source avoids touching any desktop pixels.
        let source = unsafe { CreateCompatibleDC(None) };
        assert!(!source.is_invalid());
        let mut cache = None;
        let handles = |s: &Surface| (s.dc, s.bitmap, s.bits);
        Surface::ensure(&mut cache, source, (32, 16)).unwrap();
        let first = handles(cache.as_ref().unwrap());
        Surface::ensure(&mut cache, source, (32, 16)).unwrap();
        assert_eq!(first, handles(cache.as_ref().unwrap()));
        Surface::ensure(&mut cache, source, (16, 32)).unwrap();
        let second = handles(cache.as_ref().unwrap());
        assert_ne!(first.0, second.0);
        assert_ne!(first.1, second.1);
        drop(cache);
        // SAFETY: This test owns the source DC and has dropped all dependent resources.
        assert!(unsafe { DeleteDC(source) }.as_bool());
    }

    #[test]
    fn winlogon_identity_cache_expires_or_rechecks_topology_before_reuse() {
        assert!(WinlogonOutput::can_reuse(Duration::from_millis(55), || {
            true
        }));
        assert!(!WinlogonOutput::can_reuse(
            Duration::from_millis(55),
            || false
        ));
        assert!(!WinlogonOutput::can_reuse(Duration::from_secs(1), || true));
    }

    #[test]
    fn monitor_validation_requires_exact_device_and_physical_bounds() {
        let monitor = MonitorInfo {
            id: 0,
            name: "display".into(),
            width: 1920,
            height: 1080,
            origin_x: -1920,
            origin_y: -200,
            dpi_scale_percent: 100,
            is_primary: false,
            is_virtual: false,
        };
        let rect = RECT {
            left: -1920,
            top: -200,
            right: 0,
            bottom: 880,
        };
        let name: Vec<_> = "display\0extra".encode_utf16().collect();
        assert!(matches_monitor(&monitor, &name, rect));
        assert!(!matches_monitor(&monitor, &name[..6], rect));
        assert!(!matches_monitor(&monitor, &name, RECT { left: 1, ..rect }));
        assert!(!matches_monitor(
            &monitor,
            &name,
            RECT {
                right: -3840,
                ..rect
            }
        ));
    }

    #[test]
    #[ignore = "requires an active local Default desktop, checks metadata only"]
    fn local_default_desktop_without_capture() {
        for allow in [false, true] {
            assert_eq!(
                sync_thread_to_input_desktop(allow).unwrap(),
                DesktopKind::Default
            );
        }
    }

    #[test]
    fn desktop_release_is_idempotent_on_an_unbound_worker() {
        release_thread_desktop().unwrap();
        release_thread_desktop().unwrap();
    }

    #[test]
    fn switched_desktop_must_still_be_the_selected_live_input() {
        for (live, thread) in [
            ("Default", "Winlogon"),
            ("Default", "Default"),
            ("Winlogon", "Default"),
            ("", "Winlogon"),
        ] {
            assert!(verify_switch(true, "Winlogon", "WinSta0", live, thread).is_err());
        }
        assert_eq!(
            verify_switch(true, "Winlogon", "WinSta0", "WINLOGON", "Winlogon").unwrap(),
            DesktopKind::Winlogon
        );
    }

    #[test]
    fn console_and_desktop_policy_enforces_default_and_opt_in_winlogon() {
        for (session, console) in [(0, 0), (u32::MAX, u32::MAX), (1, 2), (1, u32::MAX)] {
            assert!(!active_console(session, console));
        }
        assert!(active_console(1, 1));
        assert_eq!(
            verified_desktop(true, "WinSta0", "Winlogon", "Winlogon").unwrap(),
            DesktopKind::Winlogon
        );
        assert_eq!(
            verified_desktop(true, "winsta0", "WINLOGON", "winlogon").unwrap(),
            DesktopKind::Winlogon
        );
        assert!(matches!(
            verified_desktop(false, "WinSta0", "Winlogon", "Winlogon"),
            Err(CaptureError::DesktopSwitchAccessLost)
        ));
        for allow in [true, false] {
            assert_eq!(
                verified_desktop(allow, "winsta0", "Default", "DEFAULT").unwrap(),
                DesktopKind::Default
            );
            for names in [
                ("", "Default", "Default"),
                ("Other", "Default", "Default"),
                ("", "Winlogon", "Winlogon"),
                ("Other", "Winlogon", "Winlogon"),
                ("WinSta0", "Winlogon", "Default"),
                ("WinSta0", "Default", "Winlogon"),
                ("WinSta0", "ScreenSaver", "ScreenSaver"),
                ("WinSta0", "Default-2", "Default"),
                ("WinSta0", "Winlogon-2", "Winlogon-2"),
                ("WinSta0", "", "Default"),
                ("WinSta0", "Default", ""),
            ] {
                assert!(matches!(
                    verified_desktop(allow, names.0, names.1, names.2),
                    Err(CaptureError::DesktopSwitchAccessLost)
                ));
            }
        }
    }

    #[test]
    fn secure_desktop_gdi_uses_captureblt_and_winlogon_throttle() {
        assert_eq!(gdi_rop(DesktopKind::Default), SRCCOPY);
        assert_eq!(
            gdi_rop(DesktopKind::Winlogon),
            ROP_CODE(0x00CC0020 | 0x40000000)
        );
        assert_eq!(
            gdi_min_interval(DesktopKind::Winlogon),
            Duration::from_millis(55)
        );
        assert_eq!(
            gdi_min_interval(DesktopKind::Default),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn denied_before_or_during_operation_never_returns_pixels() {
        let denied = || Err(CaptureError::DesktopSwitchAccessLost);
        assert!(matches!(
            guarded::<()>(denied, || panic!("capture must not start")),
            Err(CaptureError::DesktopSwitchAccessLost)
        ));
        let mut checks = [Ok(()), denied()].into_iter();
        let data = std::rc::Rc::new(vec![1, 2, 3, 4]);
        let result = guarded(|| checks.next().unwrap(), || Ok(data.clone()));
        assert!(matches!(result, Err(CaptureError::DesktopSwitchAccessLost)));
        assert_eq!(std::rc::Rc::strong_count(&data), 1);
        assert_eq!(guarded(|| Ok(()), || Ok(2)).unwrap(), 2);
    }

    #[test]
    fn clipped_cursor_rect_clips_edges_and_rejects_offscreen() {
        assert_eq!(
            clipped_cursor_rect(-4, -2, 16, 16, 100, 100),
            Some(RectHint {
                x: 0,
                y: 0,
                width: 12,
                height: 14,
            })
        );
        assert_eq!(
            clipped_cursor_rect(90, 95, 32, 32, 100, 100),
            Some(RectHint {
                x: 90,
                y: 95,
                width: 10,
                height: 5,
            })
        );
        assert_eq!(clipped_cursor_rect(100, 0, 32, 32, 100, 100), None);
        assert_eq!(clipped_cursor_rect(-32, 0, 32, 32, 100, 100), None);
    }
}
