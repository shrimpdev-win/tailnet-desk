use std::time::{Duration, Instant};
use tailnet_desk_protocol::{MonitorInfo, RemoteCursorShape};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, LoadCursorW, CURSORINFO, CURSOR_SHOWING, HCURSOR, IDC_APPSTARTING, IDC_CROSS,
    IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE,
    IDC_SIZEWE, IDC_WAIT,
};

/// Map shared Win32 cursors to viewer shapes. Custom cursors use the default arrow.
pub fn classify_hcursor(hcursor: HCURSOR) -> RemoteCursorShape {
    use RemoteCursorShape as Shape;
    if hcursor == HCURSOR::default() {
        return Shape::Default;
    }
    // Resolve shared handles once per capture thread, outside the per-poll hot path.
    thread_local! {
        static CURSORS: [(Option<HCURSOR>, Shape); 12] = [
            (IDC_IBEAM, Shape::Text),
            (IDC_HAND, Shape::Pointer),
            (IDC_SIZEWE, Shape::EwResize),
            (IDC_SIZENS, Shape::NsResize),
            (IDC_SIZENWSE, Shape::NwseResize),
            (IDC_SIZENESW, Shape::NeswResize),
            (IDC_SIZEALL, Shape::Move),
            (IDC_WAIT, Shape::Wait),
            (IDC_APPSTARTING, Shape::Progress),
            (IDC_NO, Shape::NotAllowed),
            (IDC_CROSS, Shape::Crosshair),
            (IDC_HELP, Shape::Help),
        ].map(|(id, shape)| {
            // SAFETY: Predefined system resources with a null instance are shared by Windows.
            (unsafe { LoadCursorW(None, id) }.ok(), shape)
        });
    }
    CURSORS.with(|cursors| {
        cursors
            .iter()
            .find_map(|&(handle, shape)| (handle == Some(hcursor)).then_some(shape))
            .unwrap_or_default()
    })
}

/// Minimum desktop presents and continuous duration required before promoting a
/// steady-state software cursor (never reported visible on DXGI's hardware
/// cursor plane) to `baked_in_video = true`.
pub const STEADY_SW_CURSOR_MIN_PRESENTS: u32 = 2;
pub const STEADY_SW_CURSOR_MIN_DURATION: Duration = Duration::from_millis(50);

/// Snapshot of the host OS cursor reported by Win32 `GetCursorInfo()` in
/// physical virtual-desktop coordinates matching `MonitorInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Win32CursorSample {
    pub showing: bool,
    pub shape: RemoteCursorShape,
    pub x: i32,
    pub y: i32,
}

impl Win32CursorSample {
    /// Queries the live Windows cursor under Per-Monitor-V2 physical DPI so
    /// coordinates match `MonitorInfo::{origin_x, origin_y, width, height}`.
    pub fn query_live() -> Option<Self> {
        let _dpi = crate::display::physical_dpi().ok();
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cbSize` is initialized to the exact size of `CURSORINFO`.
        unsafe { GetCursorInfo(&mut info) }.ok()?;
        let showing = (info.flags.0 & CURSOR_SHOWING.0) != 0;
        Some(Self {
            showing,
            shape: if showing {
                classify_hcursor(info.hCursor)
            } else {
                RemoteCursorShape::Default
            },
            x: info.ptScreenPos.x,
            y: info.ptScreenPos.y,
        })
    }

    pub fn is_on_monitor(self, monitor: &MonitorInfo) -> bool {
        if !self.showing {
            return false;
        }
        let x = i64::from(self.x);
        let y = i64::from(self.y);
        let left = i64::from(monitor.origin_x);
        let top = i64::from(monitor.origin_y);
        let right = left.saturating_add(i64::from(monitor.width));
        let bottom = top.saturating_add(i64::from(monitor.height));
        x >= left && x < right && y >= top && y < bottom
    }
}

/// Inputs sampled on a single capture poll for one monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorBakedSample {
    pub now: Instant,
    pub view_only: bool,
    pub dxgi_active: bool,
    pub present_count: u64,
    pub raw_hw_visible: Option<bool>,
    pub cursor_on_monitor: bool,
    pub sibling_baked: bool,
}

/// Pure, fail-open per-monitor detector that determines whether Windows DWM or
/// a virtual display driver has disabled the hardware cursor overlay and baked
/// the OS cursor directly into the DXGI desktop surface.
#[derive(Debug, Default, Clone)]
pub struct CursorBakedDetector {
    baked: bool,
    was_hw_visible_while_on_monitor: bool,
    last_present_count: u64,
    candidate_since: Option<Instant>,
    candidate_presents: u32,
}

impl CursorBakedDetector {
    pub fn is_baked(&self) -> bool {
        self.baked
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn observe(&mut self, sample: CursorBakedSample) -> bool {
        // Fail-open conditions: clear baked state and hardware-seen history in 0ms.
        // Clearing `was_hw_visible_while_on_monitor` when `!cursor_on_monitor` guarantees
        // returning A -> B -> A later does not false-trigger the HW->SW drop fast-path
        // on A's stale `raw_hw_visible == Some(false)` from when the cursor left A.
        if sample.view_only
            || !sample.dxgi_active
            || sample.present_count == 0
            || !sample.cursor_on_monitor
        {
            self.baked = false;
            self.was_hw_visible_while_on_monitor = false;
            self.candidate_since = None;
            self.candidate_presents = 0;
            self.last_present_count = sample.present_count;
            return false;
        }

        // Hardware cursor plane explicitly visible on this monitor: 0ms fail-open clear
        // (covers WM_EXITSIZEMOVE Frame #49 where Present=0, LastMouseUpdateTime!=0, PtrVis=true).
        if sample.raw_hw_visible == Some(true) {
            self.baked = false;
            self.was_hw_visible_while_on_monitor = true;
            self.candidate_since = None;
            self.candidate_presents = 0;
            self.last_present_count = sample.present_count;
            return false;
        }

        let present_advanced = sample.present_count > self.last_present_count;
        self.last_present_count = sample.present_count;

        // Fast-path (0ms): DWM dropped the hardware cursor plane while the Win32 cursor
        // remained showing on this monitor (WM_ENTERSIZEMOVE), OR cursor crossed from a
        // sibling monitor that was already in baked-cursor mode (cross-monitor window drag).
        let hw_dropped_on_monitor =
            self.was_hw_visible_while_on_monitor && sample.raw_hw_visible == Some(false);
        if hw_dropped_on_monitor || sample.sibling_baked {
            self.baked = true;
            self.candidate_since = None;
            self.candidate_presents = 0;
            return true;
        }

        if self.baked {
            return true;
        }

        // Steady-state software cursor path (e.g. <HardwareCursor>false</HardwareCursor>,
        // Windows Pointer Trails, Magnifier): require >= 2 desktop presents AND >= 50ms
        // continuous evidence so a single startup or cross-monitor transition frame never
        // causes a false positive.
        let since = *self.candidate_since.get_or_insert(sample.now);
        if present_advanced {
            self.candidate_presents = self.candidate_presents.saturating_add(1);
        }
        if self.candidate_presents >= STEADY_SW_CURSOR_MIN_PRESENTS
            && sample.now.saturating_duration_since(since) >= STEADY_SW_CURSOR_MIN_DURATION
        {
            self.baked = true;
            self.candidate_since = None;
            self.candidate_presents = 0;
        }
        self.baked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_hcursor_maps_live_standard_windows_cursors() {
        use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, IDC_UPARROW};
        use RemoteCursorShape::*;
        for (id, expected) in [
            (IDC_ARROW, Default),
            (IDC_UPARROW, Default),
            (IDC_SIZEWE, EwResize),
            (IDC_SIZENS, NsResize),
            (IDC_SIZENWSE, NwseResize),
            (IDC_SIZENESW, NeswResize),
            (IDC_SIZEALL, Move),
            (IDC_IBEAM, Text),
            (IDC_HAND, Pointer),
            (IDC_WAIT, Wait),
            (IDC_APPSTARTING, Progress),
            (IDC_NO, NotAllowed),
            (IDC_CROSS, Crosshair),
            (IDC_HELP, Help),
        ] {
            // SAFETY: All IDs refer to predefined shared Windows cursors.
            let cursor = unsafe { LoadCursorW(None, id) }.unwrap();
            assert_eq!(classify_hcursor(cursor), expected);
        }
        assert_eq!(classify_hcursor(HCURSOR::default()), Default);
    }

    fn sample(now: Instant) -> CursorBakedSample {
        CursorBakedSample {
            now,
            view_only: false,
            dxgi_active: true,
            present_count: 1,
            raw_hw_visible: Some(true),
            cursor_on_monitor: true,
            sibling_baked: false,
        }
    }

    #[test]
    fn hover_enter_sizemove_exit_sizemove_triggers_zero_ms_instant_transitions() {
        let t0 = Instant::now();
        let mut det = CursorBakedDetector::default();

        // Hover: hardware cursor plane is visible -> NOT baked.
        assert!(!det.observe(sample(t0)));

        // WM_ENTERSIZEMOVE: DXGI drops hardware cursor plane while Win32 cursor stays on monitor.
        let mut drag = sample(t0 + Duration::from_millis(8));
        drag.raw_hw_visible = Some(false);
        drag.present_count = 2;
        assert!(
            det.observe(drag),
            "HW->SW drop while cursor stays on monitor must trigger baked=true in 0ms"
        );
        assert!(det.is_baked());

        // WM_EXITSIZEMOVE Frame #49 (Present=0, LastMouseUpdateTime!=0, PtrVis=true):
        // present_count unchanged, raw_hw_visible returns to Some(true) -> 0ms instant clear.
        let mut release = drag;
        release.now = t0 + Duration::from_millis(24);
        release.raw_hw_visible = Some(true);
        assert!(
            !det.observe(release),
            "PtrVis=true on Present=0 must immediately clear baked=false in 0ms"
        );
        assert!(!det.is_baked());
    }

    #[test]
    fn normal_left_click_keeping_hw_cursor_visible_stays_false() {
        let t0 = Instant::now();
        let mut det = CursorBakedDetector::default();
        for i in 0..10 {
            let mut s = sample(t0 + Duration::from_millis(i * 16));
            s.present_count = i + 1;
            s.raw_hw_visible = Some(true);
            assert!(!det.observe(s));
        }
    }

    #[test]
    fn steady_state_software_cursor_requires_two_presents_and_50ms() {
        let t0 = Instant::now();
        let mut det = CursorBakedDetector::default();

        // Present 1 at t=0 -> not yet baked.
        let mut s = sample(t0);
        s.raw_hw_visible = None;
        s.present_count = 1;
        assert!(!det.observe(s));

        // Present 2 at t=16ms (< 50ms) -> not yet baked.
        s.now = t0 + Duration::from_millis(16);
        s.present_count = 2;
        assert!(!det.observe(s));

        // Static screen at t=60ms with only 1 present -> still not baked.
        let mut det_static = CursorBakedDetector::default();
        let mut s_static = sample(t0);
        s_static.raw_hw_visible = None;
        s_static.present_count = 1;
        assert!(!det_static.observe(s_static));
        s_static.now = t0 + Duration::from_millis(80);
        assert!(
            !det_static.observe(s_static),
            "1 present without a second desktop present must not promote steady SW cursor"
        );

        // Present 3 at t=50ms (>= 2 presents && >= 50ms) -> baked=true!
        s.now = t0 + Duration::from_millis(50);
        s.present_count = 3;
        assert!(
            det.observe(s),
            "permanent software cursor must promote to baked=true after >=2 presents and >=50ms"
        );
    }

    #[test]
    fn cross_monitor_return_a_to_b_to_a_has_zero_false_positive_flash() {
        let t0 = Instant::now();
        let mut det_a = CursorBakedDetector::default();

        // 1. Cursor hovering on A with HW plane visible.
        assert!(!det_a.observe(sample(t0)));

        // 2. Cursor moves normally from A -> B: A sees cursor_on_monitor=false and DXGI PtrVis=false.
        let mut left_a = sample(t0 + Duration::from_millis(16));
        left_a.cursor_on_monitor = false;
        left_a.raw_hw_visible = Some(false);
        left_a.present_count = 2;
        assert!(!det_a.observe(left_a));

        // 3. Cursor returns normally B -> A; on poll 1, DXGI on A still has stale raw_hw_visible=Some(false).
        let mut returned_a = sample(t0 + Duration::from_millis(200));
        returned_a.cursor_on_monitor = true;
        returned_a.raw_hw_visible = Some(false);
        returned_a.present_count = 3;
        assert!(
            !det_a.observe(returned_a),
            "returning B->A with stale PtrVis=false must NOT false-positive on fast-path"
        );

        // 4. 16ms later DXGI delivers PtrVis=true on A -> candidate clears cleanly.
        let mut confirmed_a = returned_a;
        confirmed_a.now = t0 + Duration::from_millis(216);
        confirmed_a.raw_hw_visible = Some(true);
        assert!(!det_a.observe(confirmed_a));
    }

    #[test]
    fn cross_monitor_drag_handoff_via_sibling_baked_is_instant() {
        let t0 = Instant::now();
        let mut det_b = CursorBakedDetector::default();

        // Monitor B previously presented desktop frames with no HW cursor yet.
        let mut idle_b = sample(t0);
        idle_b.cursor_on_monitor = false;
        idle_b.raw_hw_visible = None;
        assert!(!det_b.observe(idle_b));

        // User drags a window from A (baked=true) onto B -> sibling_baked=true triggers 0ms handoff!
        let mut enter_b = sample(t0 + Duration::from_millis(16));
        enter_b.cursor_on_monitor = true;
        enter_b.raw_hw_visible = None;
        enter_b.sibling_baked = true;
        enter_b.present_count = 2;
        assert!(
            det_b.observe(enter_b),
            "drag handoff from a baked sibling must mark destination monitor baked=true in 0ms"
        );
    }

    #[test]
    fn fail_open_guards_clear_immediately_on_view_only_gdi_hidden_or_off_monitor() {
        let t0 = Instant::now();
        let setup_baked = || {
            let mut det = CursorBakedDetector::default();
            assert!(!det.observe(sample(t0)));
            let mut drag = sample(t0 + Duration::from_millis(8));
            drag.raw_hw_visible = Some(false);
            drag.present_count = 2;
            assert!(det.observe(drag));
            det
        };

        // ViewOnly -> immediate false.
        let mut det = setup_baked();
        let mut s = sample(t0 + Duration::from_millis(16));
        s.raw_hw_visible = Some(false);
        s.view_only = true;
        assert!(!det.observe(s));

        // GDI fallback (dxgi_active=false) -> immediate false.
        let mut det = setup_baked();
        let mut s = sample(t0 + Duration::from_millis(16));
        s.raw_hw_visible = Some(false);
        s.dxgi_active = false;
        assert!(!det.observe(s));

        // ShowCursor(FALSE) or cursor moved off monitor (cursor_on_monitor=false) -> immediate false.
        let mut det = setup_baked();
        let mut s = sample(t0 + Duration::from_millis(16));
        s.raw_hw_visible = Some(false);
        s.cursor_on_monitor = false;
        assert!(!det.observe(s));

        // Epoch reset (present_count == 0) -> immediate false.
        let mut det = setup_baked();
        let mut s = sample(t0 + Duration::from_millis(16));
        s.raw_hw_visible = Some(false);
        s.present_count = 0;
        assert!(!det.observe(s));
    }

    #[test]
    fn win32_cursor_monitor_bounds_check_handles_negative_origins_and_showing_flag() {
        let mon = MonitorInfo {
            id: 1,
            name: "Left".into(),
            width: 1920,
            height: 1080,
            is_primary: false,
            origin_x: -1920,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_virtual: true,
        };
        assert!(Win32CursorSample {
            shape: RemoteCursorShape::Default,
            showing: true,
            x: -1920,
            y: 0,
        }
        .is_on_monitor(&mon));
        assert!(Win32CursorSample {
            shape: RemoteCursorShape::Default,
            showing: true,
            x: -1,
            y: 1079,
        }
        .is_on_monitor(&mon));
        assert!(!Win32CursorSample {
            shape: RemoteCursorShape::Default,
            showing: true,
            x: 0,
            y: 0,
        }
        .is_on_monitor(&mon));
        assert!(!Win32CursorSample {
            shape: RemoteCursorShape::Default,
            showing: false,
            x: -100,
            y: 100,
        }
        .is_on_monitor(&mon));
    }
}
