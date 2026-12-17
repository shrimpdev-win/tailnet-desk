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

    pub(super) fn fits_window(self, hwnd: HWND, placement: Placement) -> bool {
        self.fits_with_bounds(placement, extended_frame_bounds(hwnd))
    }

    pub(super) fn fits_with_bounds(
        self,
        placement: Placement,
        visible_bounds: Option<RECT>,
    ) -> bool {
        let w = self.work;
        if placement.restore.is_some() {
            let r = visible_bounds.unwrap_or(placement.rect);
            // Maximized frames can extend past the work area by their resize border,
            // while DWM visible bounds or mixed-DPI transitions can sit within ±2px.
            r.left <= w.left + MIXED_DPI_TOLERANCE
                && r.top <= w.top + MIXED_DPI_TOLERANCE
                && r.right >= w.right - MIXED_DPI_TOLERANCE
                && r.bottom >= w.bottom - MIXED_DPI_TOLERANCE
        } else {
            let (r, tol) = match visible_bounds {
                Some(frame) => (frame, MIXED_DPI_TOLERANCE),
                None => (placement.rect, self.dwm_border_tolerance()),
            };
            let overlaps =
                r.right > w.left && r.left < w.right && r.bottom > w.top && r.top < w.bottom;
            overlaps
                && r.left >= w.left - tol
                && r.top >= w.top - tol
                && r.right <= w.right + tol
                && r.bottom <= w.bottom + tol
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
                let before = scaled((-offset).clamp(0, 64));
                let after = scaled((offset - free).clamp(0, 64));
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
pub(super) fn connected_screens() -> Vec<MonitorInfo> {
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
}
