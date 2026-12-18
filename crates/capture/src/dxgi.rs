mod desktop;
mod pointer;

use super::{display, CaptureError, CursorState, FrameSource, MonitorInfo, RawFrame, RectHint};
use std::{
    cell::RefCell,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tailnet_desk_protocol::DesktopKind;
use windows::{
    core::{Error, Interface},
    Win32::{
        Foundation::{E_ACCESSDENIED, E_NOINTERFACE, E_NOTIMPL, HMODULE, RECT},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
    },
};

impl From<Error> for CaptureError {
    fn from(error: Error) -> Self {
        match error.code() {
            DXGI_ERROR_ACCESS_LOST
            | DXGI_ERROR_ACCESS_DENIED
            | E_ACCESSDENIED
            | DXGI_ERROR_SESSION_DISCONNECTED => Self::DesktopSwitchAccessLost,
            DXGI_ERROR_MODE_CHANGE_IN_PROGRESS => Self::DisplayModeChanged,
            DXGI_ERROR_UNSUPPORTED => Self::UnsupportedDxgi(error.to_string()),
            _ => Self::Backend(error.to_string()),
        }
    }
}

fn required<T>(value: Option<T>) -> Result<T, CaptureError> {
    value.ok_or_else(|| CaptureError::Backend("DXGI returned a null resource".into()))
}

fn with_legacy_duplication<T>(
    modern: windows::core::Result<T>,
    legacy: impl FnOnce() -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    match modern {
        Err(e) if matches!(e.code(), E_NOINTERFACE | E_NOTIMPL | DXGI_ERROR_UNSUPPORTED) => {
            legacy()
        }
        other => other,
    }
}

// windows-rs marks these interfaces Send. The immediate context is never shared:
// all frame acquisition and mapping require exclusive access to the source.
struct SessionGraphics {
    duplication: IDXGIOutputDuplication,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    rotation: DXGI_MODE_ROTATION,
}

struct Session {
    desktop: Option<desktop::Desktop>,
    graphics: SessionGraphics,
    pointer: pointer::Pointer,
}

impl Session {
    fn create(output: &display::Output, allow_secure_desktop: bool) -> Result<Self, CaptureError> {
        // Enumeration restores its caller's context. Duplication must use the same
        // physical pixels even in a DPI-unaware host or after switching threads.
        let _dpi = display::physical_dpi()?;
        let mut device = None;
        let mut context = None;
        let adapter: IDXGIAdapter = output.adapter.cast()?;
        // SAFETY: Explicit adapter requires UNKNOWN driver type. Both outputs are writable for the call.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
        }
        let device = required(device)?;
        crate::gdi::sync_thread_to_input_desktop(allow_secure_desktop)?;
        // Request conversion to the single format supported by the readback path.
        // SAFETY: Device and output belong to the same adapter and the format slice
        // remains live throughout the call.
        let duplication = unsafe {
            let modern = output.output.cast::<IDXGIOutput5>().and_then(|iface| {
                iface.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM])
            });
            with_legacy_duplication(modern, || {
                output
                    .output
                    .cast::<IDXGIOutput1>()?
                    .DuplicateOutput(&device)
            })?
        };
        // SAFETY: The freshly created duplication owns the mode descriptor.
        let rotation = unsafe { duplication.GetDesc() }.Rotation;
        Ok(Self {
            graphics: SessionGraphics {
                duplication,
                context: required(context)?,
                device,
                rotation,
            },
            desktop: None,
            pointer: pointer::Pointer::default(),
        })
    }

    fn acquire(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        timeout_ms: u32,
        capture_cursor: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        // Poll for a newer desktop on mode changes, even if the screen is idle.
        let refresh = self.desktop.is_some() && self.pointer.needs_refresh(capture_cursor);
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: No frame is outstanding, and both out parameters are live and exclusive.
        if let Err(error) = unsafe {
            self.graphics.duplication.AcquireNextFrame(
                if refresh {
                    0
                } else {
                    bounded_timeout(timeout_ms)
                },
                &mut info,
                &mut resource,
            )
        } {
            if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                if refresh {
                    return self
                        .frame(monitor_id, sequence, capture_cursor, Vec::new())
                        .map(Some);
                }
                return Ok(None);
            }
            // A failed acquisition can invalidate the image even when the
            // driver reports a device error other than ACCESS_LOST.
            self.desktop = None;
            return Err(error.into());
        }
        let guard = Acquired(Some(self.graphics.duplication.clone()));
        let dirty = self.read(resource, &info, capture_cursor || refresh);
        let release = guard.release();
        if release.is_err() || dirty.is_err() {
            // Invalidating the baseline prevents the next delta from skipping a lost update.
            self.desktop = None;
        }
        release?;
        dirty?
            .map(|rects| self.frame(monitor_id, sequence, capture_cursor, rects))
            .transpose()
    }

    fn read(
        &mut self,
        resource: Option<IDXGIResource>,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        emit_pointer: bool,
    ) -> Result<Option<Vec<RectHint>>, CaptureError> {
        // DXGI only supplies changed shapes. Keep tracking them for re-enabling capture.
        self.pointer.update(&self.graphics.duplication, info)?;
        match desktop::frame_action(info, self.desktop.is_some(), emit_pointer) {
            desktop::FrameAction::Skip => Ok(None),
            desktop::FrameAction::Reuse => Ok(Some(Vec::new())),
            desktop::FrameAction::Update => {
                desktop::Desktop::update(&mut self.desktop, &self.graphics, resource, info)
                    .map(Some)
            }
        }
    }

    fn cached(&mut self) -> Option<CachedDesktop<'_>> {
        let desktop = self.desktop.as_ref()?;
        Some(CachedDesktop {
            size: desktop.dimensions(),
            pixels: &desktop.pixels,
            pointer: &mut self.pointer,
        })
    }

    fn frame(
        &mut self,
        monitor_id: u32,
        sequence: u64,
        capture_cursor: bool,
        dirty_rects: Vec<RectHint>,
    ) -> Result<RawFrame, CaptureError> {
        required(self.cached())?.compose(monitor_id, sequence, capture_cursor, dirty_rects)
    }
}

// Borrow only CPU data. A keyframe request must never block on GPU acquisition.
struct CachedDesktop<'a> {
    size: (u32, u32),
    pixels: &'a [u8],
    pointer: &'a mut pointer::Pointer,
}

impl CachedDesktop<'_> {
    fn snapshot(self, id: u32, sequence: u64, capture_cursor: bool) -> Option<RawFrame> {
        let mut frame = self
            .compose(id, sequence, capture_cursor, Vec::new())
            .ok()?;
        frame.dirty_rects.clear();
        frame.dirty_rects.push(RectHint {
            x: 0,
            y: 0,
            width: frame.width,
            height: frame.height,
        });
        Some(frame)
    }

    fn compose(
        self,
        monitor_id: u32,
        sequence: u64,
        capture_cursor: bool,
        mut dirty_rects: Vec<RectHint>,
    ) -> Result<RawFrame, CaptureError> {
        let (width, height) = self.size;
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| CaptureError::Backend("invalid pitch".into()))?;
        // RawFrame owns a packed image. The clean desktop survives cursor-only updates.
        let mut bgra = crate::take_bgra_copy(self.pixels);
        let cursor = self
            .pointer
            .apply(capture_cursor, width, height, &mut bgra, &mut dirty_rects);
        Ok(RawFrame {
            sequence,
            monitor_id,
            width,
            height,
            stride,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            bgra,
            dirty_rects,
            cursor,
        })
    }
}
fn bounded_timeout(timeout_ms: u32) -> u32 {
    timeout_ms.min(1000)
}

struct Mapping<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
impl Drop for Mapping<'_> {
    fn drop(&mut self) {
        // SAFETY: Guard created only after a successful Map of subresource zero. No row escapes.
        unsafe { self.0.Unmap(self.1, 0) };
    }
}

struct Acquired(Option<IDXGIOutputDuplication>);
impl Acquired {
    fn release(mut self) -> Result<(), CaptureError> {
        let duplication = required(self.0.take())?;
        // SAFETY: Taking the interface consumes the only outstanding acquisition.
        unsafe { duplication.ReleaseFrame()? };
        Ok(())
    }
}
impl Drop for Acquired {
    fn drop(&mut self) {
        if let Some(duplication) = self.0.take() {
            // SAFETY: Unwinding before explicit release leaves the acquired frame outstanding.
            let _ = unsafe { duplication.ReleaseFrame() };
        }
    }
}
#[derive(Clone, Copy)]
struct Surface {
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
}
impl Surface {
    fn dimensions(self) -> (u32, u32) {
        match self.rotation {
            DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270 => (self.height, self.width),
            _ => (self.width, self.height),
        }
    }

    fn point(self, x: u32, y: u32) -> (u32, u32) {
        match self.rotation {
            DXGI_MODE_ROTATION_ROTATE90 => (self.height - 1 - y, x),
            DXGI_MODE_ROTATION_ROTATE180 => (self.width - 1 - x, self.height - 1 - y),
            DXGI_MODE_ROTATION_ROTATE270 => (y, self.width - 1 - x),
            _ => (x, y),
        }
    }

    fn copy_row(self, left: u32, y: u32, row: &[u8], dest: &mut [u8]) {
        if self.rotation == DXGI_MODE_ROTATION_IDENTITY
            || self.rotation == DXGI_MODE_ROTATION_UNSPECIFIED
        {
            let start = (y as usize * self.width as usize + left as usize) * 4;
            dest[start..start + row.len()].copy_from_slice(row);
        } else {
            let (width, _) = self.dimensions();
            for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                let (dx, dy) = self.point(left + x as u32, y);
                let offset = (dy as usize * width as usize + dx as usize) * 4;
                dest[offset..offset + 4].copy_from_slice(pixel);
            }
        }
    }

    fn hint(self, r: RECT) -> Option<RectHint> {
        if r.left < 0
            || r.top < 0
            || r.right <= r.left
            || r.bottom <= r.top
            || r.right as u32 > self.width
            || r.bottom as u32 > self.height
        {
            return None;
        }
        let (x1, y1) = self.point(r.left as u32, r.top as u32);
        let (x2, y2) = self.point(r.right as u32 - 1, r.bottom as u32 - 1);
        Some(RectHint {
            x: x1.min(x2),
            y: y1.min(y2),
            width: x1.abs_diff(x2) + 1,
            height: y1.abs_diff(y2) + 1,
        })
    }
}

/// A lost duplication keeps its sequence but never its pixels or pointer state.
#[derive(Default)]
pub(super) struct OutputCapture {
    session: Option<Session>,
    initial: FirstFrame,
    fallback: Option<crate::gdi::GdiCapture>,
    monitor: Option<MonitorInfo>,
    unsupported: bool,
    suspended: bool,
    sequence: u64,
    allow_secure_desktop: bool,
    winlogon_fallback: bool,
    dxgi_retry: Option<Instant>,
}

const DXGI_RETRY_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Default)]
struct FirstFrame {
    waits: u8,
    waited_ms: u32,
    sent: bool,
}

impl FirstFrame {
    fn timeout(&self, requested: u32) -> u32 {
        if self.sent {
            requested
        } else {
            requested.min(120u32.saturating_sub(self.waited_ms))
        }
    }

    fn needs_snapshot(&mut self, waited_ms: u32) -> bool {
        if self.sent {
            return false;
        }
        self.waits = self.waits.saturating_add(1);
        self.waited_ms = self.waited_ms.saturating_add(waited_ms);
        self.waits >= 3 || self.waited_ms >= 120
    }
}

fn persistent_unsupported<T>(
    mut duplicate: impl FnMut() -> Result<T, CaptureError>,
) -> Result<Option<T>, CaptureError> {
    // Retry only the specific unsupported-mode error. Never fall back on desktop denial.
    match duplicate() {
        Err(CaptureError::UnsupportedDxgi(_)) => match duplicate() {
            Err(CaptureError::UnsupportedDxgi(_)) => Ok(None),
            other => other.map(Some),
        },
        other => other.map(Some),
    }
}

impl OutputCapture {
    fn needs_gdi(&self, error: &CaptureError) -> bool {
        // An acquired texture with the wrong format cannot be read on this session.
        matches!(error, CaptureError::UnsupportedFormat(_))
            || (self.unsupported && matches!(error, CaptureError::UnsupportedDxgi(_)))
    }

    pub(super) fn open_with_policy(
        output: display::Output,
        allow_secure_desktop: bool,
    ) -> Result<Self, CaptureError> {
        let mut capture = Self {
            allow_secure_desktop,
            ..Default::default()
        };
        capture.reopen(output)?;
        Ok(capture)
    }

    pub(super) fn set_allow_secure_desktop(&mut self, allow: bool) {
        self.allow_secure_desktop = allow;
        if let Some(gdi) = self.fallback.as_mut() {
            gdi.set_allow_secure_desktop(allow);
        }
    }

    #[cfg(test)]
    pub(super) fn allow_secure_desktop(&self) -> bool {
        self.allow_secure_desktop
    }

    pub(super) fn needs_dxgi_resume(&self) -> bool {
        self.resume_due(Instant::now())
    }

    fn resume_due(&self, now: Instant) -> bool {
        self.winlogon_fallback || self.dxgi_retry.is_some_and(|deadline| now >= deadline)
    }

    pub(super) fn matches(&self, m: &MonitorInfo) -> bool {
        (self.session.is_some() || self.fallback.is_some()) && self.monitor.as_ref() == Some(m)
    }

    pub(super) fn close(&mut self) {
        self.session = None;
        self.initial = FirstFrame::default();
        self.fallback = None;
        self.unsupported = false;
        self.winlogon_fallback = false;
        self.dxgi_retry = None;
    }

    pub(super) fn suspend(&mut self) {
        self.close();
        self.suspended = true;
    }

    pub(super) fn suspended(&self) -> bool {
        self.suspended
    }

    fn enter_gdi(&mut self, winlogon: bool) -> Result<(), CaptureError> {
        self.close();
        let monitor = self.monitor.clone().ok_or(CaptureError::NoActiveOutputs)?;
        self.fallback = Some(crate::gdi::GdiCapture::open_with_policy(
            monitor,
            self.allow_secure_desktop,
        )?);
        self.winlogon_fallback = winlogon;
        if !winlogon {
            self.dxgi_retry = Some(Instant::now() + DXGI_RETRY_INTERVAL);
        }
        self.suspended = false;
        Ok(())
    }

    pub(super) fn reopen(&mut self, output: display::Output) -> Result<(), CaptureError> {
        if self.dxgi_retry.is_some()
            && self.matches(&output.info)
            && crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?
                == DesktopKind::Default
        {
            // One probe per interval. Preserve the working GDI surface in unsupported modes.
            match Session::create(&output, self.allow_secure_desktop) {
                Ok(session) => {
                    self.close();
                    self.session = Some(session);
                }
                Err(CaptureError::UnsupportedDxgi(_)) => {
                    self.dxgi_retry = Some(Instant::now() + DXGI_RETRY_INTERVAL);
                }
                Err(error) => return Err(error),
            }
            return Ok(());
        }
        // DXGI permits only one duplication per process on this output.
        self.close();
        self.monitor = Some(output.info.clone());
        let desktop = crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        if self.allow_secure_desktop && desktop == DesktopKind::Winlogon {
            return self.enter_gdi(true);
        }
        let allow = self.allow_secure_desktop;
        self.session = match persistent_unsupported(|| Session::create(&output, allow)) {
            Ok(session) => session,
            Err(
                CaptureError::DesktopSwitchAccessLost
                | CaptureError::UnsupportedDxgi(_)
                | CaptureError::Backend(_),
            ) if self.allow_secure_desktop
                && crate::gdi::sync_thread_to_input_desktop(true).ok()
                    == Some(DesktopKind::Winlogon) =>
            {
                return self.enter_gdi(true);
            }
            Err(error) => return Err(error),
        };
        if self.session.is_none() {
            return self.enter_gdi(false);
        }
        self.suspended = false;
        Ok(())
    }

    pub(super) fn capture(
        &mut self,
        id: u32,
        timeout_ms: u32,
        capture_cursor: bool,
    ) -> Result<Option<RawFrame>, CaptureError> {
        let desktop = crate::gdi::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        let next = self.sequence.wrapping_add(1);
        if self.allow_secure_desktop && desktop == DesktopKind::Winlogon && !self.winlogon_fallback
        {
            self.enter_gdi(true)?;
        }
        let result = if let Some(gdi) = self.fallback.as_mut() {
            gdi.capture(next, capture_cursor)
        } else {
            let session = self.session.as_mut().ok_or(CaptureError::AccessLost)?;
            let wait = self.initial.timeout(timeout_ms);
            // The first acquisition can be pointer-only and take almost no time.
            // Release it and spend only the remaining first-frame budget on a present.
            let deadline = (wait > 0 && session.desktop.is_none() && !self.initial.sent)
                .then(|| Instant::now() + Duration::from_millis(wait.into()));
            let mut remaining = wait;
            let result = loop {
                let result = session.acquire(id, next, remaining, capture_cursor);
                let Some(deadline) = deadline else {
                    break result;
                };
                remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32;
                if !matches!(result, Ok(None)) || remaining == 0 {
                    break result;
                }
            };
            match result {
                Ok(None) if session.desktop.is_none() && self.initial.needs_snapshot(wait) => {
                    self.force_snapshot(id, capture_cursor).map(Some)
                }
                Err(
                    CaptureError::AccessLost
                    | CaptureError::DesktopSwitchAccessLost
                    | CaptureError::UnsupportedDxgi(_)
                    | CaptureError::UnsupportedFormat(_)
                    | CaptureError::Backend(_),
                ) if self.allow_secure_desktop
                    && crate::gdi::sync_thread_to_input_desktop(true).ok()
                        == Some(DesktopKind::Winlogon) =>
                {
                    self.enter_gdi(true)?;
                    self.fallback
                        .as_mut()
                        .ok_or(CaptureError::AccessLost)?
                        .capture(next, capture_cursor)
                }
                Err(ref error) if self.needs_gdi(error) => {
                    self.enter_gdi(false)?;
                    return Ok(None);
                }
                Err(CaptureError::UnsupportedDxgi(_)) => {
                    self.unsupported = true;
                    return Ok(None);
                }
                other => {
                    self.unsupported = false;
                    other
                }
            }
        };
        match &result {
            Ok(Some(frame)) => {
                if self
                    .monitor
                    .as_ref()
                    .is_some_and(|m| m.width != frame.width || m.height != frame.height)
                {
                    self.close();
                    return Err(CaptureError::DisplayModeChanged);
                }
                self.sequence = frame.sequence;
                self.initial.sent = true;
            }
            Err(
                CaptureError::AccessLost
                | CaptureError::DesktopSwitchAccessLost
                | CaptureError::DisplayModeChanged,
            ) => self.close(),
            _ => {}
        }
        result
    }

    pub(super) fn snapshot(&mut self, id: u32, capture_cursor: bool) -> Option<RawFrame> {
        let frame = self.session.as_mut()?.cached()?.snapshot(
            id,
            self.sequence.wrapping_add(1),
            capture_cursor,
        )?;
        self.sequence = frame.sequence;
        Some(frame)
    }

    pub(super) fn force_snapshot(
        &mut self,
        id: u32,
        capture_cursor: bool,
    ) -> Result<RawFrame, CaptureError> {
        let desktop = crate::sync_thread_to_input_desktop(self.allow_secure_desktop)?;
        if desktop == DesktopKind::Default {
            if let Some(frame) = self.snapshot(id, capture_cursor) {
                return Ok(frame);
            }
        } else if !self.winlogon_fallback {
            self.enter_gdi(true)?;
        }
        let monitor = self
            .monitor
            .as_ref()
            .filter(|m| m.id == id)
            .ok_or(CaptureError::MonitorNotFound(id))?;
        // Keep the duplication alive. A composited GDI snapshot must never
        // become the baseline for DXGI dirty rectangles or pointer updates.
        let mut once;
        let gdi = if let Some(gdi) = self.fallback.as_mut() {
            gdi
        } else {
            once = crate::gdi::GdiCapture::open_with_policy(
                monitor.clone(),
                self.allow_secure_desktop,
            )?;
            &mut once
        };
        let frame = gdi.snapshot(self.sequence.wrapping_add(1), capture_cursor)?;
        self.sequence = frame.sequence;
        self.initial.sent = true;
        Ok(frame)
    }
}

pub struct DxgiFrameSource {
    ids: RefCell<display::OutputIds>,
    selected: Option<u32>,
    capture: OutputCapture,
    capture_cursor: bool,
}

impl DxgiFrameSource {
    pub fn new() -> Result<Self, CaptureError> {
        Ok(Self {
            ids: RefCell::default(),
            selected: None,
            capture: OutputCapture::default(),
            capture_cursor: true,
        })
    }

    /// Controls compositing of the separate DXGI pointer. Enabled by default.
    /// Disable this when the viewer displays its own local cursor.
    pub fn set_capture_cursor(&mut self, enabled: bool) {
        self.capture_cursor = enabled;
    }

    fn on_default<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, CaptureError>,
    ) -> Result<T, CaptureError> {
        let result = crate::gdi::guarded(crate::gdi::require_default, || operation(self));
        if matches!(result, Err(CaptureError::DesktopSwitchAccessLost)) {
            self.capture.suspend();
        }
        result
    }

    fn open_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        let output = self
            .ids
            .borrow_mut()
            .outputs()?
            .into_iter()
            .find(|o| o.info.id == monitor_id)
            .ok_or(CaptureError::MonitorNotFound(monitor_id))?;
        self.selected = Some(monitor_id);
        self.capture.reopen(output)
    }

    /// Copy the current output's last valid desktop without waiting for a present.
    pub fn snapshot_cached_frame(&mut self) -> Option<RawFrame> {
        let id = self.selected?;
        if !self.ids.borrow().contains(id) {
            self.capture.close();
            return None;
        }
        self.on_default(|source| Ok(source.capture.snapshot(id, source.capture_cursor)))
            .ok()
            .flatten()
    }
}

impl FrameSource for DxgiFrameSource {
    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
        Ok(self
            .ids
            .borrow_mut()
            .outputs()?
            .into_iter()
            .map(|o| o.info)
            .collect())
    }
    fn select_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        self.on_default(|source| source.open_monitor(monitor_id))
    }
    fn capture_frame(&mut self, timeout_ms: u32) -> Result<Option<RawFrame>, CaptureError> {
        let id = self.selected.ok_or(CaptureError::NoMonitorSelected)?;
        if !self.ids.borrow().contains(id) {
            self.capture.close();
            return Err(CaptureError::MonitorNotFound(id));
        }
        self.on_default(|source| {
            if source.capture.suspended() || source.capture.needs_dxgi_resume() {
                source.open_monitor(id)?;
            }
            source
                .capture
                .capture(id, timeout_ms, source.capture_cursor)
        })
    }
    fn recover(&mut self) -> Result<(), CaptureError> {
        self.capture.close();
        let id = self.selected.ok_or(CaptureError::NoMonitorSelected)?;
        self.select_monitor(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_duplication_only_retries_missing_or_unsupported_modern_api() {
        for code in [E_NOINTERFACE, E_NOTIMPL, DXGI_ERROR_UNSUPPORTED] {
            let result = with_legacy_duplication(Err(Error::from_hresult(code)), || Ok(42));
            assert_eq!(result.unwrap(), 42);
        }
        for code in [
            E_ACCESSDENIED,
            DXGI_ERROR_ACCESS_DENIED,
            DXGI_ERROR_ACCESS_LOST,
            DXGI_ERROR_MODE_CHANGE_IN_PROGRESS,
            DXGI_ERROR_SESSION_DISCONNECTED,
        ] {
            let result = with_legacy_duplication::<()>(Err(Error::from_hresult(code)), || {
                panic!("desktop, access and mode errors must propagate")
            });
            assert_eq!(result.unwrap_err().code(), code);
        }
        assert_eq!(with_legacy_duplication(Ok(1), || panic!()).unwrap(), 1);
    }

    #[test]
    fn unsupported_fallback_retries_only_after_backoff_and_close_cancels_it() {
        let now = Instant::now();
        let mut capture = OutputCapture {
            dxgi_retry: Some(now + DXGI_RETRY_INTERVAL),
            sequence: 17,
            ..Default::default()
        };
        assert!(!capture.resume_due(now));
        assert!(!capture.resume_due(now + DXGI_RETRY_INTERVAL - Duration::from_millis(1)));
        assert!(capture.resume_due(now + DXGI_RETRY_INTERVAL));
        capture.close();
        assert!(!capture.resume_due(now + DXGI_RETRY_INTERVAL));
        assert_eq!(capture.sequence, 17);
    }

    #[test]
    fn idle_output_requests_one_snapshot_until_reopened() {
        let mut capture = OutputCapture::default();
        assert_eq!(capture.initial.timeout(500), 120);
        assert_eq!(capture.initial.timeout(0), 0);
        assert!(!capture.initial.needs_snapshot(0));
        assert!(!capture.initial.needs_snapshot(0));
        assert!(capture.initial.needs_snapshot(0));
        capture.initial.sent = true;
        assert!(!capture.initial.needs_snapshot(0));
        assert_eq!(capture.initial.timeout(500), 500);
        capture.close();
        assert!(!capture.initial.sent);
        assert_eq!(capture.initial.waits, 0);
        assert!(!capture.initial.needs_snapshot(90));
        assert_eq!(capture.initial.timeout(1000), 30);
        assert!(capture.initial.needs_snapshot(30));
    }

    #[test]
    fn desktop_loss_resets_fallback_history_but_keeps_sequence() {
        let mut capture = OutputCapture {
            unsupported: true,
            winlogon_fallback: true,
            allow_secure_desktop: true,
            sequence: 31,
            ..Default::default()
        };
        assert!(capture.needs_dxgi_resume());
        capture.suspend();
        assert!(capture.suspended());
        assert!(!capture.unsupported);
        assert!(!capture.needs_dxgi_resume());
        assert!(capture.allow_secure_desktop());
        assert!(capture.snapshot(0, true).is_none());
        assert_eq!(capture.sequence, 31);
    }

    #[test]
    fn rotation_keeps_hints_aligned_with_pixels() {
        for (rotation, expected) in [
            (DXGI_MODE_ROTATION_IDENTITY, [1, 2, 3, 4, 5, 6]),
            (DXGI_MODE_ROTATION_ROTATE90, [4, 1, 5, 2, 6, 3]),
            (DXGI_MODE_ROTATION_ROTATE180, [6, 5, 4, 3, 2, 1]),
            (DXGI_MODE_ROTATION_ROTATE270, [3, 6, 2, 5, 1, 4]),
        ] {
            let surface = Surface {
                width: 3,
                height: 2,
                rotation,
            };
            let mut dest = [0; 24];
            surface.copy_row(0, 0, &[1, 2, 3].map(|n| [n; 4]).concat(), &mut dest);
            surface.copy_row(0, 1, &[4, 5, 6].map(|n| [n; 4]).concat(), &mut dest);
            assert_eq!(dest, expected.map(|n| [n; 4]).concat().as_slice());
            let hint = surface
                .hint(RECT {
                    left: 1,
                    top: 1,
                    right: 3,
                    bottom: 2,
                })
                .unwrap();
            let (width, _) = surface.dimensions();
            assert_eq!(hint.width * hint.height, 2);
            surface.copy_row(1, 1, &[8; 8], &mut dest);
            for y in hint.y..hint.y + hint.height {
                for x in hint.x..hint.x + hint.width {
                    assert!(expected[(y * width + x) as usize] >= 5);
                    assert_eq!(dest[(y * width + x) as usize * 4], 8);
                }
            }
        }
    }

    #[test]
    fn acquisition_timeout_is_finite_and_preserves_polling() {
        assert_eq!(bounded_timeout(0), 0);
        assert_eq!(bounded_timeout(500), 500);
        assert_eq!(bounded_timeout(1000), 1000);
        assert_eq!(bounded_timeout(u32::MAX), 1000);
    }

    #[test]
    fn unsupported_texture_selects_gdi_immediately_without_masking_access_loss() {
        let mut capture = OutputCapture::default();
        let format = CaptureError::UnsupportedFormat("R10G10B10A2_UNORM".into());
        let unsupported = CaptureError::UnsupportedDxgi("test".into());
        assert!(capture.needs_gdi(&format));
        assert!(!capture.needs_gdi(&unsupported));
        capture.unsupported = true;
        assert!(capture.needs_gdi(&unsupported));
        assert!(!capture.needs_gdi(&CaptureError::DesktopSwitchAccessLost));
        assert!(!capture.needs_gdi(&CaptureError::DisplayModeChanged));
    }

    #[test]
    fn only_persistent_unsupported_selects_gdi() {
        let mut calls = 0;
        assert!(persistent_unsupported::<()>(|| {
            calls += 1;
            Err(CaptureError::UnsupportedDxgi("test".into()))
        })
        .unwrap()
        .is_none());
        assert_eq!(calls, 2);
        for (code, expected) in [
            (DXGI_ERROR_ACCESS_LOST, true),
            (E_ACCESSDENIED, true),
            (DXGI_ERROR_SESSION_DISCONNECTED, true),
            (DXGI_ERROR_MODE_CHANGE_IN_PROGRESS, false),
        ] {
            let mut count = 0;
            let error = persistent_unsupported::<()>(|| {
                count += 1;
                Err(Error::from_hresult(if count == 1 {
                    DXGI_ERROR_UNSUPPORTED
                } else {
                    code
                })
                .into())
            })
            .unwrap_err();
            assert_eq!(
                matches!(error, CaptureError::DesktopSwitchAccessLost),
                expected
            );
            if !expected {
                assert!(matches!(error, CaptureError::DisplayModeChanged));
            }
        }
    }
    #[test]
    fn access_lost_is_distinguished_from_other_errors() {
        assert!(matches!(
            CaptureError::from(Error::from_hresult(DXGI_ERROR_ACCESS_LOST)),
            CaptureError::DesktopSwitchAccessLost
        ));
        assert!(matches!(
            CaptureError::from(Error::from_hresult(DXGI_ERROR_NOT_FOUND)),
            CaptureError::Backend(_)
        ));
        let mut source = DxgiFrameSource::new().unwrap();
        assert!(matches!(
            source.capture_frame(1),
            Err(CaptureError::NoMonitorSelected)
        ));
        assert!(matches!(
            source.recover(),
            Err(CaptureError::NoMonitorSelected)
        ));
    }
}
