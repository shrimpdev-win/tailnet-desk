//! Map the visible frame in screen coordinates and its restore bounds in
//! WINDOWPLACEMENT workspace coordinates, including negative desktop origins.
use super::{Result, WindowMoveError::*};
use tailnet_desk_protocol::MonitorInfo;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::{
        Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS},
        Gdi::{
            GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFOEXW,
            MONITOR_DEFAULTTONULL,
        },
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            GetWindowPlacement, GetWindowRect, IsIconic, MONITORINFOF_PRIMARY, SW_SHOWMAXIMIZED,
            SW_SHOWNORMAL, WINDOWPLACEMENT,
        },
    },
};

pub(super) const MIXED_DPI_TOLERANCE: i32 = 2;

pub(super) fn rect_within(a: RECT, b: RECT, tolerance: i32) -> bool {
    let tol = i64::from(tolerance.max(0));
    (i64::from(a.left) - i64::from(b.left)).abs() <= tol
        && (i64::from(a.top) - i64::from(b.top)).abs() <= tol
        && (i64::from(a.right) - i64::from(b.right)).abs() <= tol
        && (i64::from(a.bottom) - i64::from(b.bottom)).abs() <= tol
}

/// Allow small physical-pixel rounding/cell-snap drift on Undo across mixed-DPI monitors.
pub(super) fn undo_tolerance(from_dpi: u32, to_dpi: u32) -> i32 {
    if from_dpi == to_dpi {
        MIXED_DPI_TOLERANCE
    } else {
        ((2 * i64::from(from_dpi.max(to_dpi)) + 48) / 96).max(i64::from(MIXED_DPI_TOLERANCE)) as i32
    }
}

/// Correct only an identifiable second DPI conversion at the requested origin.
/// A different rectangle on the same monitor is not evidence of scaling.
pub(super) fn rescaled(now: RECT, target: RECT, from_dpi: u32, to_dpi: u32) -> bool {
    let tolerance = undo_tolerance(from_dpi, to_dpi);
    if from_dpi == to_dpi
        || rect_within(now, target, tolerance)
        || now.left.abs_diff(target.left) > tolerance as u32
        || now.top.abs_diff(target.top) > tolerance as u32
    {
        return false;
    }
    let (Ok((width, height)), Ok((wanted_width, wanted_height))) = (size(now), size(target)) else {
        return false;
    };
    let scaled = |num: u32, den: u32| {
        let close = |actual: i32, wanted: i32| {
            (i64::from(actual) * i64::from(den) - i64::from(wanted) * i64::from(num)).abs()
                <= i64::from(tolerance) * i64::from(den)
        };
        close(width, wanted_width) && close(height, wanted_height)
    };
    scaled(to_dpi, from_dpi) || scaled(from_dpi, to_dpi)
}

pub(super) fn extended_frame_bounds(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: DWMWA_EXTENDED_FRAME_BOUNDS writes a single RECT in physical coordinates.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
        .ok()?;
    }
    size(rect).ok()?;
    Some(rect)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Screen {
    monitor: HMONITOR,
    work: RECT,
    origin: POINT,
    dpi: u32,
}

pub(super) fn size(rect: RECT) -> Result<(i32, i32)> {
    let width = rect.right.checked_sub(rect.left).filter(|n| *n > 0);
    let height = rect.bottom.checked_sub(rect.top).filter(|n| *n > 0);
    width.zip(height).ok_or(Unavailable)
}

impl Screen {
    pub(super) fn for_window(monitors: &[MonitorInfo], hwnd: HWND) -> Result<(&MonitorInfo, Self)> {
        // SAFETY: Resolve the borrowed window once. Only the monitor that
        // actually contains it must match the host snapshot, including DPI.
        let actual = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
        if actual.is_invalid() {
            return Err(Unavailable);
        }
        let display = monitors
            .iter()
            .find(|m| {
                let origin = POINT {
                    x: m.origin_x,
                    y: m.origin_y,
                };
                // SAFETY: A read-only query. An absent screen must never select the primary.
                unsafe { MonitorFromPoint(origin, MONITOR_DEFAULTTONULL) == actual }
            })
            .ok_or(WrongMonitor)?;
        let screen = Self::resolve(display)?;
        if screen.monitor != actual {
            return Err(Unavailable);
        }
        Ok((display, screen))
    }

    pub(super) fn resolve(expected: &MonitorInfo) -> Result<Self> {
        let origin = POINT {
            x: expected.origin_x,
            y: expected.origin_y,
        };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let (mut dpi, mut y) = (0u32, 0u32);
        // SAFETY: Query only the monitor at the advertised origin. The first field of
        // MONITORINFOEXW is a MONITORINFO; cbSize requests the complete device name.
        let monitor = unsafe {
            let mon = MonitorFromPoint(origin, MONITOR_DEFAULTTONULL);
            if mon.is_invalid() || !GetMonitorInfoW(mon, (&raw mut mi).cast()).as_bool() {
                return Err(Unavailable);
            }
            GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi, &mut y).map_err(|_| Unavailable)?;
            mon
        };
        Self::validated(expected, monitor, &mi, dpi, y)
    }

    fn validated(
        expected: &MonitorInfo,
        monitor: HMONITOR,
        mi: &MONITORINFOEXW,
        dpi: u32,
        y: u32,
    ) -> Result<Self> {
        let n = mi
            .szDevice
            .iter()
            .position(|&u| u == 0)
            .ok_or(Unavailable)?;
        let info = mi.monitorInfo;
        let bounds = info.rcMonitor;
        let work = info.rcWork;
        let (w, h) = size(bounds)?;
        size(work)?;
        if !String::from_utf16_lossy(&mi.szDevice[..n]).eq_ignore_ascii_case(&expected.name)
            || bounds.left != expected.origin_x
            || bounds.top != expected.origin_y
            || w as u32 != expected.width
            || h as u32 != expected.height
            || (info.dwFlags & MONITORINFOF_PRIMARY != 0) != expected.is_primary
            || work.left < bounds.left
            || work.right > bounds.right
            || work.top < bounds.top
            || work.bottom > bounds.bottom
            || !(48..=960).contains(&dpi)
            || dpi != y
            || (dpi * 100 + 48) / 96 != u32::from(expected.dpi_scale_percent)
        {
            return Err(Unavailable);
        }
        let origin = POINT {
            x: bounds.left,
            y: bounds.top,
        };
        Ok(Self {
            monitor,
            work,
            origin,
            dpi,
        })
    }

    // Candidate excludes child and tool windows. Windows stores the restore
    // position of these top-level frames relative to the work area. A top/left
    // taskbar displaces the work area, but not the saved workspace rectangle.
    fn workspace(self) -> Result<Self> {
        let (width, height) = size(self.work)?;
        let POINT { x, y } = self.origin;
        Ok(Self {
            work: RECT {
                left: x,
                top: y,
                right: x.checked_add(width).ok_or(Unavailable)?,
                bottom: y.checked_add(height).ok_or(Unavailable)?,
            },
            ..self
        })
    }

    fn restore_on_workspace(self, ws: RECT, restore: RECT) -> Result<bool> {
        let (rw, rh) = size(restore)?;
        let tol = self.dwm_border_tolerance();
        let ix =
            (i64::from(restore.right.min(ws.right)) - i64::from(restore.left.max(ws.left))).max(0);
        let iy =
            (i64::from(restore.bottom.min(ws.bottom)) - i64::from(restore.top.max(ws.top))).max(0);
        let inside = i128::from(ix) * i128::from(iy);
        let total = i128::from(rw) * i128::from(rh);
        Ok(inside * 2 > total
            && restore.left >= ws.left.saturating_sub(tol)
            && restore.top >= ws.top.saturating_sub(tol)
            && restore.right <= ws.right.saturating_add(tol)
            && restore.bottom <= ws.bottom.saturating_add(tol))
    }

    /// Return the Phase 1 workspace rectangle (`SW_SHOWNOACTIVATE`) for a
    /// two-phase maximized move. Always anchored at the destination workspace
    /// origin and pre-compensated for `WM_DPICHANGED` scaling so neither DPI
    /// rescaling nor `WM_GETMINMAXINFO` (`ptMinTrackSize`) can push the
    /// transient unmaximized frame onto an adjacent monitor.
    pub(super) fn maximized_landing(self, from: Screen, restore: RECT) -> Result<RECT> {
        let ws = self.workspace()?;
        let w = ws.work;
        let (ws_w, ws_h) = size(w)?;
        let (rw, rh) = size(restore)?;
        let (from_dpi, to_dpi) = (i64::from(from.dpi), i64::from(self.dpi));
        // Both the initial frame and the app's rounded-up WM_DPICHANGED
        // response must fit, even when Undo carries a larger monitor's bounds.
        let landing_size = |saved: i32, work: i32| {
            let work = i64::from(work);
            let limit = (work * from_dpi / to_dpi).clamp(1, work);
            ((i64::from(saved) * from_dpi + to_dpi / 2) / to_dpi).clamp(1, limit) as i32
        };
        let lw = landing_size(rw, ws_w);
        let lh = landing_size(rh, ws_h);
        let landing = RECT {
            left: w.left,
            top: w.top,
            right: w.left.checked_add(lw).ok_or(Unavailable)?,
            bottom: w.top.checked_add(lh).ok_or(Unavailable)?,
        };
        size(landing)?;
        Ok(landing)
    }

    /// Choose the `rcNormalPosition` to pass to Phase 2 (`SW_SHOWMAXIMIZED`).
    ///
    /// Windows enforces `WM_GETMINMAXINFO` (`ptMinTrackSize`) on `rcNormalPosition`
    /// before choosing which monitor to maximize onto. Reuse `restore` directly
    /// (avoiding an extra `SaveRestore` write) only when both `restore` itself and
    /// `restore` expanded to the actual Phase 1 unmaximized size stay on `self`;
    /// otherwise maximize using the origin-anchored `landing` and let
    /// `Step::SaveRestore` (`SW_SHOWNA`) record `restore` afterward.
    pub(super) fn maximize_restore(self, restore: RECT, landing: RECT, actual: RECT) -> RECT {
        let Ok(ws) = self.workspace() else {
            return landing;
        };
        let w = ws.work;
        let (Ok((rw, rh)), Ok((aw, ah))) = (size(restore), size(actual)) else {
            return landing;
        };
        let expanded = RECT {
            left: restore.left,
            top: restore.top,
            right: restore.left.saturating_add(rw.max(aw)),
            bottom: restore.top.saturating_add(rh.max(ah)),
        };
        if self.restore_on_workspace(w, restore) == Ok(true)
            && self.restore_on_workspace(w, expanded) == Ok(true)
        {
            restore
        } else {
            landing
        }
    }

    pub(super) fn dpi(self) -> u32 {
        self.dpi
    }

    pub(super) fn contains(self, hwnd: HWND) -> bool {
        // SAFETY: Both handles are borrowed. Removed monitors never fall back to the primary.
        unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) == self.monitor }
    }

    fn dwm_border_tolerance(self) -> i32 {
        // Windows 10/11 DWM invisible resize border is ~7-8px at 96 DPI and scales with DPI.
        ((8 * i64::from(self.dpi) + 48) / 96).clamp(8, 32) as i32
    }

    #[cfg(test)]
    pub(super) fn fits(self, placement: Placement) -> bool {
        self.fits_with_bounds(placement, None)
    }

    pub(super) fn matches_frame(
        self,
        hwnd: HWND,
        placement: Placement,
        target: RECT,
        from: Screen,
    ) -> bool {
        self.matches_bounds(from, placement, target, extended_frame_bounds(hwnd))
    }

    fn matches_bounds(
        self,
        from: Screen,
        placement: Placement,
        target: RECT,
        visible: Option<RECT>,
    ) -> bool {
        if !self.fits_from(from, placement, visible) {
            return false;
        }
        // Maximized frames are anchored to the work area by fits_from. A normal
        // frame must agree with our specific request, not merely fit the monitor.
        if placement.restore.is_some() {
            return rect_within(target, self.work, self.dwm_border_tolerance());
        }
        let tolerance = undo_tolerance(from.dpi, self.dpi);
        rect_within(placement.rect, target, tolerance)
            || visible.is_some_and(|bounds| {
                rect_within(bounds, target, tolerance)
                    && rect_within(placement.rect, bounds, self.dwm_border_tolerance())
            })
    }

    #[cfg(test)]
    fn fits_with_bounds(self, placement: Placement, visible_bounds: Option<RECT>) -> bool {
        self.fits_from(self, placement, visible_bounds)
    }

    fn fits_from(self, from: Screen, placement: Placement, visible_bounds: Option<RECT>) -> bool {
        let w = self.work;
        if placement.restore.is_some() {
            // Maximized frames can extend past the work area by their resize border,
            // while DWM visible bounds or mixed-DPI transitions can sit within ±2px.
            let fits = |r: RECT, border: i32| {
                r.left <= w.left.saturating_add(MIXED_DPI_TOLERANCE)
                    && r.top <= w.top.saturating_add(MIXED_DPI_TOLERANCE)
                    && r.right >= w.right.saturating_sub(MIXED_DPI_TOLERANCE)
                    && r.bottom >= w.bottom.saturating_sub(MIXED_DPI_TOLERANCE)
                    && r.left >= w.left.saturating_sub(border)
                    && r.top >= w.top.saturating_sub(border)
                    && r.right <= w.right.saturating_add(border)
                    && r.bottom <= w.bottom.saturating_add(border)
            };
            // Only a visible frame matching the work area can justify a larger
            // invisible source border. Never widen the DWM or fallback check.
            let border = 2 * self.dwm_border_tolerance();
            let outer = match visible_bounds {
                Some(r) if rect_within(r, w, MIXED_DPI_TOLERANCE) => {
                    border.max(from.dwm_border_tolerance())
                }
                _ => border,
            };
            fits(placement.rect, outer) && visible_bounds.is_none_or(|r| fits(r, border))
        } else {
            let (r, tol) = match visible_bounds {
                Some(frame) => (frame, MIXED_DPI_TOLERANCE),
                None => (placement.rect, self.dwm_border_tolerance()),
            };
            let overlaps =
                r.right > w.left && r.left < w.right && r.bottom > w.top && r.top < w.bottom;
            overlaps
                && r.left >= w.left.saturating_sub(tol)
                && r.top >= w.top.saturating_sub(tol)
                && r.right <= w.right.saturating_add(tol)
                && r.bottom <= w.bottom.saturating_add(tol)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Placement {
    /// Current frame in physical screen coordinates.
    pub(super) rect: RECT,
    /// Maximized frames have an independent saved normal position.
    pub(super) restore: Option<RECT>,
}

impl Placement {
    pub(super) fn matches(self, other: Self, tolerance: i32) -> bool {
        rect_within(self.rect, other.rect, tolerance)
            && match (self.restore, other.restore) {
                (Some(a), Some(b)) => rect_within(a, b, tolerance),
                (None, None) => true,
                _ => false,
            }
    }
    pub(super) fn read(hwnd: HWND) -> Result<Self> {
        let mut rect = RECT::default();
        let mut saved = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: Both queries use a per-monitor-aware thread and live buffers.
        unsafe {
            GetWindowRect(hwnd, &mut rect).map_err(|_| Changed)?;
            GetWindowPlacement(hwnd, &mut saved).map_err(|_| Changed)?;
            if IsIconic(hwnd).as_bool() {
                return Err(Changed);
            }
        }
        let restore = if saved.showCmd == SW_SHOWMAXIMIZED.0 as u32 {
            size(saved.rcNormalPosition)?;
            Some(saved.rcNormalPosition)
        } else if saved.showCmd == SW_SHOWNORMAL.0 as u32 {
            None
        } else {
            return Err(Changed);
        };
        size(rect)?;
        Ok(Self { rect, restore })
    }

    pub(super) fn mapped(self, from: Screen, to: Screen) -> Result<Self> {
        let restore = self
            .restore
            .map(|rect| {
                Self {
                    rect,
                    restore: None,
                }
                .map_frame(from.workspace()?, to.workspace()?)
            })
            .transpose()?;
        Ok(Self {
            rect: self.map_frame(from, to)?,
            restore,
        })
    }

    /// Use the remaining travel on each axis to keep an edge-aligned window at that
    /// edge. Maximized windows can have invisible resize borders outside the work area.
    fn map_frame(self, from: Screen, to: Screen) -> Result<RECT> {
        let (width, height) = size(self.rect)?;
        let (sw, sh) = size(from.work)?;
        let (dw, dh) = size(to.work)?;
        let scaled =
            |v: i64| (v * i64::from(to.dpi) + i64::from(from.dpi) / 2) / i64::from(from.dpi);
        let axis = |pos: i32,
                    length: i32,
                    origin: i32,
                    src: i32,
                    dest: i32,
                    dst: i32|
         -> Result<(i32, i32)> {
            let offset = i64::from(pos) - i64::from(origin);
            let free = i64::from(src - length);
            let space = i64::from(dst);
            let start = i64::from(dest);
            let (a, b) = if self.restore.is_some() {
                let border = |overflow: i64| {
                    scaled(overflow.clamp(0, i64::from(from.dwm_border_tolerance())))
                        .min(i64::from(to.dwm_border_tolerance()))
                };
                let before = border(-offset);
                let after = border(offset - free);
                (start - before, start + space + after)
            } else {
                let span = scaled(i64::from(length)).clamp(1, space);
                let remaining = space - span;
                let shift = if free > 0 {
                    (offset.clamp(0, free) * remaining + free / 2) / free
                } else {
                    remaining / 2
                };
                (start + shift, start + shift + span)
            };
            Ok((
                i32::try_from(a).map_err(|_| Unavailable)?,
                i32::try_from(b).map_err(|_| Unavailable)?,
            ))
        };
        let (left, right) = axis(self.rect.left, width, from.work.left, sw, to.work.left, dw)?;
        let (top, bottom) = axis(self.rect.top, height, from.work.top, sh, to.work.top, dh)?;
        let mapped = RECT {
            left,
            top,
            right,
            bottom,
        };
        size(mapped)?;
        Ok(mapped)
    }
}

#[cfg(test)]
pub(crate) fn connected_screens() -> Vec<MonitorInfo> {
    use windows::Win32::{
        Foundation::{BOOL, LPARAM},
        Graphics::Gdi::{EnumDisplayMonitors, HDC},
    };

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: The synchronous caller supplies the unique pointer below.
        unsafe { (*(data.0 as *mut Vec<HMONITOR>)).push(monitor) };
        true.into()
    }

    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: Both queries are read-only. All buffers remain alive through enumeration.
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM((&raw mut monitors) as isize),
        )
        .ok()
        .unwrap();
        monitors
            .iter()
            .enumerate()
            .map(|(i, &monitor)| {
                let mut mi = MONITORINFOEXW::default();
                mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
                GetMonitorInfoW(monitor, (&raw mut mi).cast()).ok().unwrap();
                let mut dpi = 0;
                let mut y = 0;
                GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut y).unwrap();
                let rect = mi.monitorInfo.rcMonitor;
                let (w, h) = size(rect).unwrap();
                let n = mi.szDevice.iter().position(|&unit| unit == 0).unwrap();
                MonitorInfo {
                    id: i as u32,
                    name: String::from_utf16_lossy(&mi.szDevice[..n]),
                    width: w as u32,
                    height: h as u32,
                    origin_x: rect.left,
                    origin_y: rect.top,
                    dpi_scale_percent: ((dpi * 100 + 48) / 96) as u16,
                    is_primary: mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                    is_virtual: false,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn screen(work: RECT, dpi: u32) -> Screen {
        Screen {
            monitor: HMONITOR::default(),
            origin: POINT {
                x: work.left,
                y: work.top,
            },
            work,
            dpi,
        }
    }

    #[test]
    fn removed_replaced_resized_or_rescaled_screen_never_falls_back() {
        let display = MonitorInfo {
            id: 17,
            name: r"\\.\DISPLAY2".to_owned(),
            origin_x: -1920,
            origin_y: 10,
            width: 1920,
            height: 1080,
            dpi_scale_percent: 125,
            is_primary: false,
            is_virtual: true,
        };
        let mut mi = MONITORINFOEXW::default();
        for (out, c) in mi.szDevice.iter_mut().zip(display.name.encode_utf16()) {
            *out = c;
        }
        mi.monitorInfo.rcMonitor = rect(-1920, 10, 0, 1090);
        mi.monitorInfo.rcWork = rect(-1920, 50, 0, 1090);
        let validate = |d: &MonitorInfo, mi: &MONITORINFOEXW, x, y| {
            Screen::validated(d, HMONITOR::default(), mi, x, y)
        };
        let found = validate(&display, &mi, 120, 120).unwrap();
        assert_eq!(found.work, mi.monitorInfo.rcWork);
        for stale in [
            MonitorInfo {
                name: r"\\.\DISPLAY4".into(),
                ..display.clone()
            },
            MonitorInfo {
                origin_x: 0,
                ..display.clone()
            },
            MonitorInfo {
                origin_y: 0,
                ..display.clone()
            },
            MonitorInfo {
                width: 1024,
                ..display.clone()
            },
            MonitorInfo {
                height: 900,
                ..display.clone()
            },
            MonitorInfo {
                is_primary: true,
                ..display.clone()
            },
            MonitorInfo {
                dpi_scale_percent: 150,
                ..display.clone()
            },
        ] {
            assert!(matches!(validate(&stale, &mi, 120, 120), Err(Unavailable)));
        }
        assert!(matches!(validate(&display, &mi, 120, 96), Err(Unavailable)));
        mi.monitorInfo.rcWork.top = 0;
        assert!(matches!(
            validate(&display, &mi, 120, 120),
            Err(Unavailable)
        ));
    }

    #[test]
    fn negative_origins_taskbars_and_mixed_dpi() {
        let source = screen(rect(0, 40, 1920, 1080), 96);
        let destination = screen(rect(-2500, -180, 0, 1260), 144);
        let p = Placement {
            rect: rect(1120, 40, 1920, 540),
            restore: None,
        };
        assert_eq!(
            p.mapped(source, destination).unwrap().rect,
            rect(-1200, -180, 0, 570)
        );
        let p = Placement {
            rect: rect(-300, -210, 300, 250),
            restore: None,
        };
        assert_eq!(
            p.mapped(source, destination).unwrap().rect,
            rect(-2500, -180, -1600, 510)
        );
    }

    #[test]
    fn maximized_restore_uses_workspaces_and_survives_a_round_trip() {
        let source = Screen {
            origin: POINT { x: 0, y: 0 },
            ..screen(rect(30, 40, 1950, 1120), 96)
        };
        let destination = Screen {
            origin: POINT { x: -2600, y: -200 },
            ..screen(rect(-2540, -160, 20, 1270), 144)
        };
        let original = Placement {
            rect: rect(22, 32, 1958, 1128),
            restore: Some(rect(1120, 580, 1920, 1080)),
        };
        let moved = original.mapped(source, destination).unwrap();
        assert_eq!(moved.rect, rect(-2552, -172, 32, 1282));
        assert_eq!(moved.restore, Some(rect(-1240, 480, -40, 1230)));
        assert_eq!(moved.mapped(destination, source).unwrap(), original);
    }

    #[test]
    fn shrink_oversized_windows_and_preserve_invisible_maximized_borders() {
        let source = screen(rect(0, 0, 1920, 1040), 96);
        let destination = screen(rect(100, 1080, 1380, 1820), 144);
        let mut p = Placement {
            rect: rect(-8, -8, 1928, 1048),
            restore: None,
        };
        assert_eq!(
            p.mapped(source, destination).unwrap().rect,
            destination.work
        );
        p.restore = Some(rect(10, 10, 800, 550));
        assert_eq!(
            p.mapped(source, destination).unwrap().rect,
            rect(88, 1068, 1392, 1832)
        );
    }

    #[test]
    fn mixed_dpi_and_extreme_aspect_ratios_keep_the_frame_in_work_area() {
        for src_dpi in [96, 120, 144, 192, 240] {
            let from = screen(rect(40, -1024, 3480, -24), src_dpi);
            for dest_dpi in [96, 120, 144, 192, 240] {
                let to = screen(rect(-1080, 40, -80, 2048), dest_dpi);
                for rect in [
                    rect(50, -1000, 3440, -40),
                    rect(1000, -1600, 1500, 300),
                    rect(3000, -700, 3740, -280),
                    rect(3000, -400, 3001, -399),
                ] {
                    let p = Placement {
                        rect,
                        restore: None,
                    };
                    let mapped = p.mapped(from, to).unwrap();
                    assert!(to.fits(mapped));
                    assert!(size(mapped.rect).is_ok());
                }
            }
        }
    }

    #[test]
    fn malformed_or_overflowing_rectangles_are_rejected() {
        for r in [
            rect(0, 0, 0, 500),
            rect(0, 1, 500, 1),
            rect(i32::MIN, 0, i32::MAX, 1),
        ] {
            assert_eq!(size(r), Err(Unavailable));
        }
        let source = screen(rect(0, 0, 1600, 900), 96);
        let dest = screen(rect(i32::MIN, 0, 0, 1), 96);
        let p = Placement {
            rect: rect(-8, -8, 1608, 908),
            restore: Some(rect(0, 0, 300, 200)),
        };
        assert_eq!(p.mapped(source, dest), Err(Unavailable));
    }

    #[test]
    fn dwm_invisible_resize_borders_and_extended_bounds_fit_target_screen() {
        let fhd_100 = screen(rect(0, 0, 1920, 1040), 96);
        // Snapped left on Windows 11 with 7px invisible DWM shadow on left/right/bottom.
        let snapped_100 = Placement {
            rect: rect(-7, 0, 967, 1047),
            restore: None,
        };
        assert!(fhd_100.fits(snapped_100));
        assert!(fhd_100.fits_with_bounds(snapped_100, Some(rect(0, 0, 960, 1040))));

        // Scaled 150% DPI monitor (11px invisible DWM shadow).
        let qhd_150 = screen(rect(1920, 0, 4480, 1380), 144);
        let snapped_150 = Placement {
            rect: rect(1909, 0, 3211, 1391),
            restore: None,
        };
        assert!(qhd_150.fits(snapped_150));
        assert!(qhd_150.fits_with_bounds(snapped_150, Some(rect(1920, 0, 3200, 1380))));

        // Maximized window with DWM extended frame equal to work area (or ±1px DPI rounding).
        let maximized = Placement {
            rect: rect(-8, -8, 1928, 1048),
            restore: Some(rect(100, 100, 900, 700)),
        };
        assert!(fhd_100.fits(maximized));
        assert!(fhd_100.fits_with_bounds(maximized, Some(rect(1, 0, 1919, 1040))));

        // A border from a 150% screen still fits. A frame that kept its minimum size of
        // 2200 x 1048 hides its buttons, whichever of the two bounds is known.
        let wider_border = Placement {
            rect: rect(-12, -12, 1932, 1052),
            ..maximized
        };
        assert!(fhd_100.fits(wider_border));
        let too_wide = Placement {
            rect: rect(-8, -8, 2192, 1048),
            ..maximized
        };
        assert!(!fhd_100.fits(too_wide));
        assert!(!fhd_100.fits_with_bounds(too_wide, Some(rect(0, 0, 2184, 1040))));
        let too_high = Placement {
            rect: rect(-8, -8, 1928, 1300),
            ..maximized
        };
        assert!(!fhd_100.fits(too_high));

        // Truly overflowing or completely outside windows are still rejected.
        let overflowing = Placement {
            rect: rect(-40, 0, 960, 1040),
            restore: None,
        };
        assert!(!fhd_100.fits(overflowing));
        assert!(!fhd_100.fits_with_bounds(overflowing, Some(rect(-33, 0, 953, 1033))));
        let outside_margin = Placement {
            rect: rect(-8, 0, -2, 100),
            restore: None,
        };
        assert!(!fhd_100.fits(outside_margin));
    }

    #[test]
    fn maximized_source_border_requires_visible_confirmation_on_a_smaller_screen() {
        let source = screen(rect(0, 0, 3840, 2080), 288);
        let target = screen(rect(-800, 0, 0, 560), 96);
        let original = Placement {
            rect: rect(-24, -24, 3864, 2104),
            restore: Some(rect(0, 0, 3000, 1800)),
        };
        let mapped = original.mapped(source, target).unwrap();
        assert_eq!(mapped.rect, rect(-808, -8, 8, 568));
        assert_eq!(mapped.restore, Some(target.work));

        let retained = Placement {
            rect: rect(-824, -24, 24, 584),
            ..mapped
        };
        let visible = Some(target.work);
        assert!(target.fits_from(source, retained, visible));
        assert!(target.fits_from(source, retained, Some(rect(-798, 0, 0, 560))));
        assert!(!target.fits_from(source, retained, None));
        assert!(!target.fits_from(source, retained, Some(rect(-800, 0, 3, 560))));
        assert!(!target.fits_from(source, retained, Some(retained.rect)));
        assert!(!target.fits_from(source, original, visible));
        let oversized = Placement {
            rect: rect(-824, -24, 25, 584),
            ..mapped
        };
        assert!(!target.fits_from(source, oversized, visible));
    }

    #[test]
    fn maximized_mapping_caps_each_border_before_and_after_scaling() {
        let source = screen(rect(0, 0, 800, 560), 96);
        let target = screen(rect(800, 0, 3360, 1360), 192);
        let oversized = Placement {
            rect: rect(-100, -4, 1000, 720),
            restore: Some(rect(0, 0, 500, 300)),
        };
        let mapped = oversized.mapped(source, target).unwrap();
        assert_eq!(mapped.rect, rect(784, -8, 3376, 1376));
        assert_eq!(mapped.restore, Some(rect(800, 0, 1800, 600)));
        assert!(target.fits_from(source, mapped, Some(target.work)));

        // At 102 DPI the rounded 9px border would scale to 17px on the target.
        let fractional = Screen { dpi: 102, ..source };
        let mapped = oversized.mapped(fractional, target).unwrap();
        assert_eq!(mapped.rect, rect(784, -8, 3376, 1376));

        // The source limit of 32px scales down to 13px, below the target cap.
        let dense = Screen { dpi: 480, ..source };
        let mapped = oversized.mapped(dense, target).unwrap();
        assert_eq!(mapped.rect, rect(787, -2, 3373, 1373));
    }

    #[test]
    fn maximized_bounds_must_agree_on_a_negative_high_dpi_work_area() {
        let target = Screen {
            origin: POINT { x: -2560, y: -1440 },
            ..screen(rect(-2480, -1440, 0, 0), 192)
        };
        let maximized = Placement {
            rect: rect(-2496, -1456, 16, 16),
            restore: Some(rect(-2400, -1200, -800, -200)),
        };
        let rounded = rect(-2478, -1438, -2, -2);
        assert!(target.fits_with_bounds(maximized, Some(rounded)));
        assert!(target.fits(Placement {
            rect: rect(-2512, -1472, 32, 32),
            ..maximized
        }));

        for bounds in [
            rect(-2560, -1440, 0, 0), // Covers the left taskbar.
            rect(-2513, -1440, 0, 0),
            rect(-2480, -1473, 0, 0),
            rect(-2480, -1440, 33, 0),
            rect(-2480, -1440, 0, 33),
            rect(-2477, -1440, 0, 0), // Leaves a gap beyond rounding tolerance.
        ] {
            let misplaced = Placement {
                rect: bounds,
                ..maximized
            };
            assert!(!target.fits(misplaced));
            assert!(!target.fits_with_bounds(misplaced, Some(target.work)));
            assert!(!target.fits_with_bounds(maximized, Some(bounds)));
        }

        let snapped = Placement {
            rect: rect(-2496, -1440, -1224, 16),
            restore: None,
        };
        let visible = Some(rect(-2480, -1440, -1240, 0));
        assert!(target.fits_with_bounds(snapped, visible));
        assert!(!target.fits_with_bounds(maximized, visible));
    }

    #[test]
    fn normal_move_needs_the_requested_frame_not_just_the_correct_screen() {
        let source = screen(rect(0, 0, 1920, 1040), 96);
        let dest = screen(rect(-1920, 0, 0, 1040), 96);
        let target = rect(-1920, 40, -1120, 640);
        let normalized = Placement {
            rect: rect(-1927, 40, -1113, 647),
            restore: None,
        };
        // An invisible resize border needs corroboration by the visible frame.
        assert!(dest.matches_bounds(source, normalized, target, Some(target)));
        assert!(!dest.matches_bounds(source, normalized, target, None));
        let rounded = Placement {
            rect: rect(-1919, 40, -1118, 639),
            restore: None,
        };
        assert!(dest.matches_bounds(source, rounded, target, Some(rounded.rect)));
        assert!(!dest.matches_bounds(source, rounded, target, Some(rect(0, 40, 800, 640))));
        for actual in [rect(-1800, 40, -1000, 640), rect(-1920, 40, -720, 840)] {
            let misplaced = Placement {
                rect: actual,
                restore: None,
            };
            assert!(dest.fits(misplaced));
            assert!(!dest.matches_bounds(source, misplaced, target, Some(actual)));
            assert!(!dest.matches_bounds(source, misplaced, target, Some(target)));
        }
    }

    #[test]
    fn only_a_window_that_was_resized_for_another_scale_is_placed_again() {
        let source = screen(rect(0, 0, 1920, 1040), 96);
        let destination = screen(rect(1920, 0, 4480, 1380), 144);
        let window = Placement {
            rect: rect(100, 100, 900, 700),
            restore: None,
        };
        let target = window.mapped(source, destination).unwrap().rect;
        assert_eq!(size(target), Ok((1200, 900)));
        // 150% twice. It would still fit on the screen.
        let twice = rect(
            target.left,
            target.top,
            target.left + 1800,
            target.top + 1350,
        );
        assert!(rescaled(twice, target, 96, 144));
        assert!(rescaled(twice, target, 144, 96));
        assert!(!rescaled(twice, target, 96, 96), "the app chose this size");
        assert!(!rescaled(target, target, 96, 144));
        let rounded = rect(target.left, target.top, target.right + 1, target.bottom - 2);
        assert!(!rescaled(rounded, target, 96, 144));
        let shifted = rect(twice.left + 20, twice.top, twice.right + 20, twice.bottom);
        assert!(!rescaled(shifted, target, 96, 144));
        let stretched = rect(target.left, target.top, twice.right, target.bottom);
        assert!(!rescaled(stretched, target, 96, 144));
    }

    #[test]
    fn mixed_dpi_undo_tolerance_accepts_small_rounding_and_rejects_manual_move() {
        assert_eq!(undo_tolerance(96, 96), 2);
        assert_eq!(undo_tolerance(96, 144), 3);
        assert_eq!(undo_tolerance(96, 192), 4);

        let moved = Placement {
            rect: rect(1920, 40, 3120, 840),
            restore: Some(rect(2000, 100, 2800, 600)),
        };
        let dpi_rounded = Placement {
            rect: rect(1921, 39, 3118, 842),
            restore: Some(rect(2001, 100, 2799, 601)),
        };
        assert!(!moved.matches(dpi_rounded, 0));
        assert!(moved.matches(dpi_rounded, undo_tolerance(96, 144)));

        let manually_dragged = Placement {
            rect: rect(1960, 40, 3160, 840),
            restore: moved.restore,
        };
        assert!(!moved.matches(manually_dragged, undo_tolerance(96, 144)));
        assert!(!moved.matches(
            Placement {
                rect: moved.rect,
                restore: None,
            },
            undo_tolerance(96, 144)
        ));
    }

    #[test]
    fn minimum_height_after_dpi_change_respects_the_workspace_bottom() {
        let source = screen(rect(0, 0, 1920, 1040), 120);
        let destination = Screen {
            origin: POINT { x: -1920, y: -1080 },
            ..screen(rect(-1864, -1024, 0, 0), 168)
        };
        // The top taskbar puts the workspace bottom at -56, not screen y = 0.
        let restore = rect(-756, -476, -56, -56);
        let landing = rect(-1920, -1080, -1420, -780);
        assert_eq!(destination.maximized_landing(source, restore), Ok(landing));

        // At 175% the 500x300 landing grows to 700x420. Only the minimum
        // height changes further; 14px can be a DWM border, 15px cannot.
        let actual = |height| rect(-1864, -1024, -1164, -1024 + height);
        assert_eq!(
            destination.maximize_restore(restore, landing, actual(434)),
            restore
        );
        assert_eq!(
            destination.maximize_restore(restore, landing, actual(435)),
            landing
        );
    }

    #[test]
    fn maximized_landing_guards_same_dpi_foreign_and_mixed_dpi_bounds() {
        let monitor = Screen {
            origin: POINT { x: -1920, y: 0 },
            ..screen(rect(-1880, 40, 0, 1080), 96)
        };
        let same_src = screen(rect(0, 0, 1920, 1040), 96);
        // Workspace for `monitor` is (-1920, 0, -40, 1040) (1880x1040).
        // Phase 1 always anchors at the workspace origin so ptMinTrackSize cannot push
        // right/bottom-aligned restore bounds onto an adjacent monitor, while Phase 2
        // still applies on-screen restore bounds directly when actual size fits.
        let on_screen = rect(-1800, 100, -600, 800);
        let landing = monitor.maximized_landing(same_src, on_screen).unwrap();
        assert_eq!(landing, rect(-1920, 0, -720, 700));
        assert_eq!(
            monitor.maximize_restore(on_screen, landing, landing),
            on_screen
        );

        // Same-DPI edge-snapped restore with a 7px invisible DWM border keeps its exact
        // restore rectangle in Phase 2 when Phase 1 did not expand past it.
        let edge_snapped = rect(-1927, 0, -960, 1047);
        let landing = monitor.maximized_landing(same_src, edge_snapped).unwrap();
        assert_eq!(landing, rect(-1920, 0, -953, 1040));
        assert_eq!(
            monitor.maximize_restore(edge_snapped, landing, landing),
            edge_snapped
        );

        // If ptMinTrackSize expanded the Phase 1 frame past a right-aligned on-screen
        // restore rect, Phase 2 must maximize using the origin-anchored landing so
        // SetWindowPlacement(SW_SHOWMAXIMIZED) cannot spill onto an adjacent monitor.
        let small_right = rect(-466, 40, -40, 384); // 426x344 at right edge of workspace
        let landing = monitor.maximized_landing(same_src, small_right).unwrap();
        assert_eq!(landing, rect(-1920, 0, -1494, 344));
        let min_track_actual = rect(-1920, 0, -640, 720); // 1280x720 enforced by WM_GETMINMAXINFO
        assert_eq!(
            monitor.maximize_restore(small_right, landing, min_track_actual),
            landing
        );

        // A tiny sliver mostly outside the monitor anchors at the workspace origin
        // and falls back to `landing` in Phase 2.
        let mostly_outside = rect(-1928, 0, -1918, 100);
        let landing = monitor.maximized_landing(same_src, mostly_outside).unwrap();
        assert_eq!(landing, rect(-1920, 0, -1910, 100));
        assert_eq!(
            monitor.maximize_restore(mostly_outside, landing, landing),
            landing
        );

        // An undo whose saved restore rect belonged to another monitor anchors at the
        // workspace origin and uses `landing` in Phase 2 (then Step::SaveRestore runs).
        let foreign = rect(200, 120, 1000, 720);
        let landing = monitor.maximized_landing(same_src, foreign).unwrap();
        assert_eq!(landing, rect(-1920, 0, -1120, 600));
        assert_eq!(monitor.maximize_restore(foreign, landing, landing), landing);

        // Oversized foreign restore rectangles clamp to the full monitor workspace.
        let oversized = rect(-2500, -200, 500, 2000);
        let landing = monitor.maximized_landing(same_src, oversized).unwrap();
        assert_eq!(landing, rect(-1920, 0, -40, 1040));
        assert_eq!(
            monitor.maximize_restore(oversized, landing, landing),
            landing
        );

        // Mixed DPI (96 -> 192): right-aligned target.restore is pre-scaled down and
        // anchored at workspace origin for Phase 1 so 2x WM_DPICHANGED expansion stays
        // strictly inside the destination monitor, while Phase 2 applies target.restore.
        let hi_dest = Screen {
            origin: POINT { x: -1920, y: 0 },
            ..screen(rect(-1880, 40, 0, 1080), 192)
        };
        let right_aligned = rect(-840, 240, -40, 1040); // 800x800 at right/bottom edge
        let landing = hi_dest.maximized_landing(same_src, right_aligned).unwrap();
        assert_eq!(landing, rect(-1920, 0, -1520, 400));
        // Simulate 2x WM_DPICHANGED rescaling anchored at (landing.left, landing.top).
        let (lw, lh) = size(landing).unwrap();
        let ws = hi_dest.workspace().unwrap().work;
        let post_dpi = rect(
            landing.left,
            landing.top,
            landing.left + lw * 2,
            landing.top + lh * 2,
        );
        assert!(post_dpi.right <= ws.right);
        assert!(post_dpi.bottom <= ws.bottom);
        assert_eq!(
            hi_dest.maximize_restore(right_aligned, landing, post_dpi),
            right_aligned
        );

        // Undo to a 250% display: a foreign 4500px restore must not become
        // wider than the destination again when the app handles WM_DPICHANGED.
        let dense = screen(rect(0, 0, 1920, 1041), 240);
        let huge = rect(-4500, 0, 0, 2400);
        let landing = dense.maximized_landing(same_src, huge).unwrap();
        assert_eq!(size(landing).unwrap(), (768, 416));
        let expanded = rect(0, 0, 1920, 1040);
        assert_eq!(dense.maximize_restore(huge, landing, expanded), landing);

        // Mixed DPI (192 -> 96): right-aligned target.restore is pre-scaled up (capped
        // to workspace) and anchored at workspace origin so pre-WM_DPICHANGED
        // ptMinTrackSize stays on-screen.
        let hi_src = screen(rect(0, 0, 1920, 1040), 192);
        let lo_dest = screen(rect(-1920, 0, 0, 1040), 96);
        let small_right = rect(-400, 440, 0, 1040); // 400x600 at right edge
        let landing = lo_dest.maximized_landing(hi_src, small_right).unwrap();
        assert_eq!(landing, rect(-1920, 0, -1120, 1040));
        // After WM_DPICHANGED scales down 0.5x to 400x520, Phase 2 applies small_right.
        let shrunk_after_dpi = rect(-1920, 0, -1520, 520);
        assert_eq!(
            lo_dest.maximize_restore(small_right, landing, shrunk_after_dpi),
            small_right
        );
        // If a DPI-unaware app stayed at 800x1040, Phase 2 conservatively uses landing.
        assert_eq!(
            lo_dest.maximize_restore(small_right, landing, landing),
            landing
        );

        // Degenerate 1x1 restore never underflows to zero across all DPI pairs.
        for src_dpi in [96, 120, 144, 192, 288] {
            for dst_dpi in [96, 120, 144, 192, 288] {
                let s = screen(rect(0, 0, 1920, 1040), src_dpi);
                let d = screen(rect(-1920, 0, 0, 1040), dst_dpi);
                let tiny = rect(-10, 10, -9, 11);
                let landing = d.maximized_landing(s, tiny).unwrap();
                assert!(size(landing).is_ok());
                let (lw, lh) = size(landing).unwrap();
                let scaled_w = (i64::from(lw) * i64::from(dst_dpi) + i64::from(src_dpi) - 1)
                    / i64::from(src_dpi);
                let scaled_h = (i64::from(lh) * i64::from(dst_dpi) + i64::from(src_dpi) - 1)
                    / i64::from(src_dpi);
                assert!(i64::from(landing.left) + scaled_w <= 0);
                assert!(i64::from(landing.top) + scaled_h <= 1040);
            }
        }
    }
}
