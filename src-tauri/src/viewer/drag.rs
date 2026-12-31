//! Hit testing for a drag that starts in one window and moves over another.
//!
//! Pointer capture stays in the source WebView, so the window under the pointer is looked up
//! natively. All coordinates are physical pixels and every Win32 call here is read-only.

use tailnet_desk_protocol::{InputEvent, MonitorInfo};

#[cfg(all(windows, test))]
mod desktop;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hit {
    pub(crate) hwnd: isize,
    /// Physical client position inside `hwnd`.
    pub(crate) x: i32,
    pub(crate) y: i32,
    /// Client size of `hwnd`.
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// `x`/`y` are physical client pixels of the `source` top-level window. Returns a hit only when the
/// point is over the client area of another shown top-level window; whether that window takes part
/// in the drag is up to the caller.
///
/// `WindowFromPoint` can send `WM_NCHITTEST` to windows of this process, so call this without
/// holding `AppState`.
#[cfg(windows)]
pub(crate) fn hit_test(source: isize, x: i32, y: i32) -> Option<Hit> {
    use windows::Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::{ClientToScreen, ScreenToClient},
        UI::WindowsAndMessaging::{
            GetAncestor, GetClientRect, IsIconic, IsWindowVisible, WindowFromPoint, GA_ROOT,
        },
    };

    let source = HWND(source as *mut std::ffi::c_void);
    let mut point = POINT { x, y };
    // SAFETY: Read-only queries; a null or stale handle only makes them fail. The out pointers
    // refer to live locals.
    unsafe {
        let shown = |hwnd: HWND| IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool();
        if !shown(source) || !ClientToScreen(source, &mut point).as_bool() {
            return None;
        }
        let root = GetAncestor(WindowFromPoint(point), GA_ROOT);
        if root == source || !shown(root) || !ScreenToClient(root, &mut point).as_bool() {
            return None;
        }
        let mut client = RECT::default();
        GetClientRect(root, &mut client).ok()?;
        contains([0, 0, client.right, client.bottom], point.x, point.y).then_some(Hit {
            hwnd: root.0 as isize,
            x: point.x,
            y: point.y,
            width: client.right,
            height: client.bottom,
        })
    }
}

#[cfg(not(windows))]
pub(crate) fn hit_test(_source: isize, _x: i32, _y: i32) -> Option<Hit> {
    None
}

/// Where one remote screen is drawn in a window, as `[left, top, right, bottom)` physical client
/// pixels.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Region {
    pub(crate) monitor_id: u32,
    /// The whole picture, including what the pane scrolls out of view.
    pub(crate) image: [i32; 4],
    /// The pane that shows it.
    pub(crate) clip: [i32; 4],
}

impl Region {
    /// The pointer move for a window client point that shows a part of `monitor`.
    pub(crate) fn motion(&self, x: i32, y: i32, monitor: &MonitorInfo) -> Option<InputEvent> {
        if monitor.id != self.monitor_id
            || !contains(self.image, x, y)
            || !contains(self.clip, x, y)
        {
            return None;
        }
        let [left, top, right, bottom] = self.image;
        Some(InputEvent::MouseMove {
            monitor_id: self.monitor_id,
            norm_x: axis_norm(x, left, right, monitor.width),
            norm_y: axis_norm(y, top, bottom, monitor.height),
        })
    }
}

fn contains([left, top, right, bottom]: [i32; 4], x: i32, y: i32) -> bool {
    x >= left && x < right && y >= top && y < bottom
}

/// `axisNorm` in `ui/scripts/viewer.js` for a whole physical pixel `at` inside `start..end`.
/// The host multiplies the ratio by `remote - 1`, so this is a pixel index over that.
fn axis_norm(at: i32, start: i32, end: i32, remote: u32) -> f32 {
    // Wide enough for any i32 span multiplied by any u32 size.
    let index = i128::from(at) - i128::from(start);
    let count = i128::from(end) - i128::from(start);
    let remote = i128::from(remote);
    if remote <= 1 || count < 2 {
        return (index as f64 / count as f64) as f32;
    }
    // Enlarged or 1:1: the remote pixel under the pointer. Reduced: spread evenly so both edges
    // stay reachable.
    let pixel = if remote <= count {
        (2 * index + 1) * remote / (2 * count)
    } else {
        (2 * index * (remote - 1) + count - 1) / (2 * (count - 1))
    };
    (pixel as f64 / (remote - 1) as f64) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(width: u32, height: u32) -> MonitorInfo {
        MonitorInfo {
            id: 7,
            name: String::new(),
            width,
            height,
            origin_x: -1920,
            origin_y: -200,
            dpi_scale_percent: 150,
            is_primary: false,
            is_virtual: false,
        }
    }

    fn region(image: [i32; 4], clip: [i32; 4]) -> Region {
        Region {
            monitor_id: 7,
            image,
            clip,
        }
    }

    fn moved(x: (u32, u32), y: (u32, u32)) -> Option<InputEvent> {
        let ratio = |(n, d): (u32, u32)| (f64::from(n) / f64::from(d)) as f32;
        Some(InputEvent::MouseMove {
            monitor_id: 7,
            norm_x: ratio(x),
            norm_y: ratio(y),
        })
    }

    #[test]
    fn motion_needs_the_point_in_both_the_picture_and_the_pane() {
        // Letterboxed above and below, cut off by the pane on the left and right.
        let r = region([100, 50, 300, 150], [150, 0, 250, 200]);
        let m = monitor(100, 100);
        for (x, y) in [(150, 50), (249, 149)] {
            assert!(r.motion(x, y, &m).is_some(), "inside at {x},{y}");
        }
        for (x, y) in [(149, 50), (250, 50), (150, 49), (150, 150)] {
            assert_eq!(r.motion(x, y, &m), None, "outside at {x},{y}");
        }
        let empty = region([10, 10, 10, 10], [0, 0, 20, 20]);
        assert_eq!(empty.motion(10, 10, &m), None);
    }

    #[test]
    fn motion_on_a_reduced_picture_reaches_both_remote_edges() {
        let r = region([0, 0, 100, 100], [0, 0, 100, 100]);
        let m = monitor(1920, 1080);
        assert_eq!(r.motion(0, 0, &m), moved((0, 1919), (0, 1079)));
        assert_eq!(r.motion(99, 99, &m), moved((1919, 1919), (1079, 1079)));
        // 50 * 1919 / 99 = 969.19 and 50 * 1079 / 99 = 544.95
        assert_eq!(r.motion(50, 50, &m), moved((969, 1919), (545, 1079)));
    }

    #[test]
    fn motion_on_an_enlarged_picture_points_at_the_pixel_under_it() {
        let r = region([0, 0, 200, 100], [0, 0, 200, 100]);
        let m = monitor(100, 100);
        assert_eq!(r.motion(0, 0, &m), moved((0, 99), (0, 99)));
        assert_eq!(r.motion(3, 3, &m), moved((1, 99), (3, 99)));
        assert_eq!(r.motion(199, 99, &m), moved((99, 99), (99, 99)));
    }

    #[test]
    fn motion_keeps_mixed_scale_pixels_when_scrolling_to_the_bottom() {
        let m = monitor(3, 8);
        let clip = [0, 0, 4, 3];
        let r = region([-1, -1, 4, 4], clip);
        // The five columns show 0, 0, 1, 2, 2; the five rows show 0, 2, 4, 5, 7.
        assert_eq!(r.motion(1, 1, &m), moved((1, 2), (4, 7)));
        assert_eq!(r.motion(2, 2, &m), moved((2, 2), (5, 7)));
        assert_eq!(r.motion(3, 3, &m), None);

        let scrolled = region([-1, -2, 4, 3], clip);
        assert_eq!(scrolled.motion(3, 2, &m), moved((2, 2), (7, 7)));
    }

    #[test]
    fn motion_counts_from_a_picture_scrolled_to_a_negative_origin() {
        let r = region([-500, -300, 1420, 780], [0, 0, 800, 600]);
        let m = monitor(1920, 1080);
        assert_eq!(r.motion(0, 0, &m), moved((500, 1919), (300, 1079)));
        assert_eq!(r.motion(799, 599, &m), moved((1299, 1919), (899, 1079)));
        assert_eq!(r.motion(-1, 0, &m), None);
    }

    #[test]
    fn motion_handles_extreme_and_degenerate_sizes() {
        let all = [i32::MIN, i32::MIN, i32::MAX, i32::MAX];
        let r = region(all, all);
        let huge = monitor(u32::MAX, u32::MAX);
        let last = i32::MAX - 1;
        assert_eq!(r.motion(i32::MIN, i32::MIN, &huge), moved((0, 1), (0, 1)));
        assert_eq!(r.motion(last, last, &huge), moved((1, 1), (1, 1)));
        let r = region([0, 0, 4, 1], [0, 0, 4, 1]);
        assert_eq!(r.motion(1, 0, &monitor(1, 1)), moved((1, 4), (0, 1)));
    }

    #[test]
    fn motion_rejects_the_size_of_another_monitor() {
        let r = region([0, 0, 10, 10], [0, 0, 10, 10]);
        let mut other = monitor(10, 10);
        other.id = 8;
        assert_eq!(r.motion(0, 0, &other), None);
    }

    #[test]
    fn hit_test_rejects_a_missing_source_window() {
        assert_eq!(hit_test(0, 0, 0), None);
    }
}
