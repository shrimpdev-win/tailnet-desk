//! Live window focus verification for Tauri commands.
//!
//! On Windows, single-webview `tauri-runtime-wry` delegates `window.is_focused()`
//! to `tao`'s cached top-level HWND flags, which can drift stale-`false` or
//! stale-`true` when WebView2 child HWNDs take focus or during activation
//! transitions. Querying Win32 `GetForegroundWindow()` directly against the
//! viewer/launcher HWND (`GA_ROOT`/`GA_ROOTOWNER`, visible, non-minimized,
//! enabled) is both immune to stale cache drift and fail-closed on UAC, lock
//! screen, foreign apps, or open modal dialogs.
use tailnet_desk_protocol::InputEvent;
use tauri::WebviewWindow;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ForegroundHandles {
    pub viewer: isize,
    pub foreground: isize,
    pub root: isize,
    pub root_owner: isize,
    pub visible: bool,
    pub enabled: bool,
}

pub(crate) fn foreground_hwnd_matches_window(h: ForegroundHandles) -> bool {
    h.viewer != 0
        && h.foreground != 0
        && h.visible
        && h.enabled
        && (h.foreground == h.viewer || h.root == h.viewer || h.root_owner == h.viewer)
}

pub(crate) fn foreground_is_window(query: impl FnOnce() -> Option<ForegroundHandles>) -> bool {
    query().is_some_and(foreground_hwnd_matches_window)
}

/// Only a standalone `ReleaseAllKeys` cleanup may bypass the focus gate;
/// never allow an attached `follow` action to slip through while unfocused.
pub(crate) fn input_gate(focused: bool, event: &InputEvent, follow: Option<&InputEvent>) -> bool {
    focused || (*event == InputEvent::ReleaseAllKeys && follow.is_none())
}

#[cfg(windows)]
pub(crate) fn query_foreground(viewer: isize) -> ForegroundHandles {
    use windows::Win32::{
        Foundation::HWND,
        UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                GetAncestor, GetForegroundWindow, IsIconic, IsWindowVisible, GA_ROOT, GA_ROOTOWNER,
            },
        },
    };
    if viewer == 0 {
        return ForegroundHandles {
            viewer: 0,
            foreground: 0,
            root: 0,
            root_owner: 0,
            visible: false,
            enabled: false,
        };
    }
    let target = HWND(viewer as *mut std::ffi::c_void);
    // SAFETY: Read-only Win32 identity/visibility queries on borrowed handles.
    // Never sends messages to the UI thread or dereferences handles.
    unsafe {
        let fg = GetForegroundWindow();
        let visible = IsWindowVisible(target).as_bool() && !IsIconic(target).as_bool();
        let enabled = IsWindowEnabled(target).as_bool();
        ForegroundHandles {
            viewer,
            foreground: fg.0 as isize,
            root: GetAncestor(fg, GA_ROOT).0 as isize,
            root_owner: GetAncestor(fg, GA_ROOTOWNER).0 as isize,
            visible,
            enabled,
        }
    }
}

#[cfg(test)]
mod test_focus {
    use std::cell::Cell;

    thread_local! {
        static SIMULATED_FOREGROUND: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Thread-local foreground HWND override for deterministic unit tests.
    pub(crate) struct SimulatedForeground {
        previous: Option<usize>,
    }

    impl SimulatedForeground {
        pub(crate) fn set(hwnd: usize) -> Self {
            let previous = SIMULATED_FOREGROUND.replace(Some(hwnd));
            Self { previous }
        }

        pub(crate) fn update(&self, hwnd: usize) {
            SIMULATED_FOREGROUND.set(Some(hwnd));
        }
    }

    impl Drop for SimulatedForeground {
        fn drop(&mut self) {
            SIMULATED_FOREGROUND.set(self.previous);
        }
    }

    pub(crate) fn current() -> Option<usize> {
        SIMULATED_FOREGROUND.get()
    }
}

#[cfg(test)]
pub(crate) use test_focus::SimulatedForeground;

/// Pure Win32 syscall check on an already-fetched HWND. Safe to call while
/// holding `AppState` because it never round-trips to Tauri's main UI thread.
#[cfg(windows)]
pub(crate) fn hwnd_is_foreground(viewer: usize) -> bool {
    if viewer == 0 {
        return false;
    }
    #[cfg(test)]
    if let Some(fg) = test_focus::current() {
        return fg != 0 && fg == viewer;
    }
    foreground_hwnd_matches_window(query_foreground(viewer as isize))
}

#[cfg(not(windows))]
pub(crate) fn hwnd_is_foreground(viewer: usize) -> bool {
    #[cfg(test)]
    if let Some(fg) = test_focus::current() {
        return viewer != 0 && fg != 0 && fg == viewer;
    }
    let _ = viewer;
    true
}

/// Fetches the window handle (outside any `AppState` lock!) and checks whether
/// the window currently owns live OS foreground focus.
///
/// On Windows, returns `Some(hwnd)` when focused and `None` otherwise; callers
/// may later re-verify `hwnd_is_foreground(hwnd)` inside `AppState::lock()`
/// without risking an AB-BA deadlock against `on_window_event`.
pub(crate) fn window_hwnd_if_focused(window: &WebviewWindow) -> Option<usize> {
    #[cfg(windows)]
    {
        let hwnd = window.hwnd().ok()?.0 as usize;
        hwnd_is_foreground(hwnd).then_some(hwnd)
    }
    #[cfg(not(windows))]
    {
        window.is_focused().unwrap_or(false).then_some(0)
    }
}

/// Live focus gate for Tauri commands. MUST be called outside `AppState::lock()`.
pub(crate) fn window_is_focused(window: &WebviewWindow) -> bool {
    window_hwnd_if_focused(window).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handles(
        viewer: isize,
        foreground: isize,
        root: isize,
        root_owner: isize,
        visible: bool,
        enabled: bool,
    ) -> ForegroundHandles {
        ForegroundHandles {
            viewer,
            foreground,
            root,
            root_owner,
            visible,
            enabled,
        }
    }

    #[test]
    fn foreground_hwnds_require_visible_enabled_viewer_or_owned_ancestor() {
        for (h, expected) in [
            (handles(1, 1, 0, 0, true, true), true),
            (handles(1, 2, 1, 0, true, true), true),
            (handles(1, 3, 3, 1, true, true), true),
            // Foreign foreground window (even if a stale cache would say true)
            (handles(1, 4, 4, 5, true, true), false),
            // Null foreground during UAC / lock screen / activation transition -> fail closed
            (handles(1, 0, 1, 1, true, true), false),
            // Missing viewer HWND -> fail closed
            (handles(0, 1, 0, 0, true, true), false),
            (handles(0, 0, 0, 0, true, true), false),
            // Hidden / minimized viewer -> fail closed
            (handles(1, 1, 1, 1, false, true), false),
            // Disabled viewer (modal Win32 dialog open) -> fail closed
            (handles(1, 3, 3, 1, true, false), false),
            (handles(1, 1, 1, 1, true, false), false),
        ] {
            assert_eq!(foreground_hwnd_matches_window(h), expected, "case {h:?}");
        }
    }

    #[test]
    fn input_gate_blocks_unfocused_events_and_release_with_follow() {
        let motion = InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let press = InputEvent::MouseButton {
            button: tailnet_desk_protocol::MouseButtonKind::Left,
            pressed: true,
            suppress_edge_snap: false,
        };
        assert!(!input_gate(false, &motion, None));
        assert!(!input_gate(false, &press, None));
        assert!(input_gate(false, &InputEvent::ReleaseAllKeys, None));
        assert!(!input_gate(
            false,
            &InputEvent::ReleaseAllKeys,
            Some(&press)
        ));
        assert!(input_gate(true, &motion, None));
        assert!(input_gate(true, &motion, Some(&press)));
        assert!(input_gate(true, &InputEvent::ReleaseAllKeys, None));
    }

    #[cfg(windows)]
    #[test]
    fn foreground_query_fails_closed_without_a_viewer_handle() {
        assert!(!foreground_is_window(|| None));
        assert!(!foreground_is_window(|| Some(query_foreground(0))));
        assert!(!hwnd_is_foreground(0));
    }
}
