//! Physical screen coordinates throughout, including negative virtual desktop origins.
use super::{Result, WindowMoveError::*};
use tailnet_desk_protocol::MonitorInfo;
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFOEXW,
        MONITOR_DEFAULTTONULL,
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{GetWindowRect, IsZoomed, MONITORINFOF_PRIMARY},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Screen {
    monitor: HMONITOR,
    work: RECT,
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
        Ok(Self { monitor, work, dpi })
    }

    pub(super) fn contains(self, hwnd: HWND) -> bool {
        // SAFETY: Both handles are borrowed. Removed monitors never fall back to the primary.
        unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) == self.monitor }
    }

    pub(super) fn fits(self, placement: Placement) -> bool {
        let r = placement.rect;
        let w = self.work;
        if placement.maximized {
            // A maximized frame can extend beyond the visible area by its resize border.
            r.left <= w.left && r.top <= w.top && r.right >= w.right && r.bottom >= w.bottom
        } else {
            r.left >= w.left && r.top >= w.top && r.right <= w.right && r.bottom <= w.bottom
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Placement {
    pub(super) rect: RECT,
    pub(super) maximized: bool,
}

impl Placement {
    pub(super) fn read(hwnd: HWND) -> Result<Self> {
        let mut rect = RECT::default();
        // SAFETY: A per-monitor-aware thread receives physical screen coordinates.
        let maximized = unsafe {
            GetWindowRect(hwnd, &mut rect).map_err(|_| Changed)?;
            IsZoomed(hwnd).as_bool()
        };
        size(rect)?;
        Ok(Self { rect, maximized })
    }

    /// Use the remaining travel on each axis to keep an edge-aligned window at that
    /// edge. Maximized windows can have invisible resize borders outside the work area.
    pub(super) fn mapped(self, from: Screen, to: Screen) -> Result<RECT> {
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
            let (a, b) = if self.maximized {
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
            maximized: false,
        };
        assert_eq!(
            p.mapped(source, destination).unwrap(),
            rect(-1200, -180, 0, 570)
        );
        let p = Placement {
            rect: rect(-300, -210, 300, 250),
            maximized: false,
        };
        assert_eq!(
            p.mapped(source, destination).unwrap(),
            rect(-2500, -180, -1600, 510)
        );
    }

    #[test]
    fn shrink_oversized_windows_and_preserve_invisible_maximized_borders() {
        let source = screen(rect(0, 0, 1920, 1040), 96);
        let destination = screen(rect(100, 1080, 1380, 1820), 144);
        let mut p = Placement {
            rect: rect(-8, -8, 1928, 1048),
            maximized: false,
        };
        assert_eq!(p.mapped(source, destination).unwrap(), destination.work);
        p.maximized = true;
        assert_eq!(
            p.mapped(source, destination).unwrap(),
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
                        maximized: false,
                    };
                    let mapped = Placement {
                        rect: p.mapped(from, to).unwrap(),
                        ..p
                    };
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
            maximized: true,
        };
        assert_eq!(p.mapped(source, dest), Err(Unavailable));
    }
}
