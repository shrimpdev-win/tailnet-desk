use crate::{
    display::{Output, OutputIds},
    dxgi::OutputCapture,
    CaptureError, MonitorInfo, RawFrame,
};
use std::collections::HashMap;
use tailnet_desk_protocol::{DesktopKind, MAX_ACTIVE_MONITORS};

/// One registry per host session, with independent duplication and history per output.
/// Poll with timeout zero when multiplexing several outputs on a single thread.
pub struct MultiMonitorCaptureManager {
    ids: OutputIds,
    active: Vec<(u32, OutputCapture)>,
    view_only: bool,
    allow_secure_desktop: bool,
    expected_desktop: Option<DesktopKind>,
}

impl MultiMonitorCaptureManager {
    pub fn new() -> Result<Self, CaptureError> {
        Ok(Self {
            ids: OutputIds::default(),
            active: Vec::new(),
            view_only: true,
            allow_secure_desktop: false,
            expected_desktop: None,
        })
    }

    /// Enable or disable capture on the Winlogon secure desktop (reserved for `LocalSystem`
    /// host workers). Rechecks the current desktop immediately and suspends active outputs if
    /// the current desktop is not permitted under the new policy.
    pub fn set_allow_secure_desktop(&mut self, allow: bool) {
        self.allow_secure_desktop = allow;
        for (_, capture) in &mut self.active {
            capture.set_allow_secure_desktop(allow);
        }
        if crate::sync_thread_to_input_desktop(allow).is_err() {
            self.suspend();
        }
    }

    /// Bind capture and cached snapshots to the desktop announced for this session epoch.
    pub fn set_expected_desktop(&mut self, expected: DesktopKind) {
        if self.expected_desktop != Some(expected) {
            self.suspend();
            self.expected_desktop = Some(expected);
        }
    }

    fn suspend(&mut self) {
        for (_, capture) in &mut self.active {
            capture.suspend();
        }
    }

    fn on_desktop<T>(
        &mut self,
        operation: impl FnOnce(&mut Self, DesktopKind) -> Result<T, CaptureError>,
    ) -> Result<T, CaptureError> {
        let allow = self.allow_secure_desktop;
        let result = guard_desktop(
            self.expected_desktop,
            || crate::sync_thread_to_input_desktop(allow),
            |desktop| operation(self, desktop),
        );
        if matches!(result, Err(CaptureError::DesktopSwitchAccessLost)) {
            // All outputs belong to the same desktop, including idle monitors.
            self.suspend();
        }
        result
    }

    fn refresh(&mut self) -> Result<Vec<Output>, CaptureError> {
        let outputs = self.ids.outputs()?;
        // Only a successful enumeration retires IDs. A failed selection must
        // still release outputs that physically disappeared during the request.
        self.active.retain(|(id, _)| self.ids.contains(*id));
        for (id, capture) in &mut self.active {
            if let Some(output) = outputs.iter().find(|o| o.info.id == *id) {
                if !capture.matches(&output.info) {
                    capture.close();
                }
            }
        }
        Ok(outputs)
    }

    pub fn list_monitors(&mut self) -> Result<Vec<MonitorInfo>, CaptureError> {
        self.refresh_monitors()
    }

    /// A successful empty snapshot retires all detached outputs, including cached pixels.
    pub fn refresh_monitors(&mut self) -> Result<Vec<MonitorInfo>, CaptureError> {
        self.on_desktop(|manager, _| Ok(manager.refresh()?.into_iter().map(|o| o.info).collect()))
    }

    /// Preserve the request order (first output is primary) and all retained sessions.
    pub fn set_active_monitors(&mut self, ids: &[u32]) -> Result<Vec<u32>, CaptureError> {
        if !(1..=MAX_ACTIVE_MONITORS).contains(&ids.len())
            || ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id))
        {
            return Err(CaptureError::Backend("invalid monitor selection".into()));
        }
        self.on_desktop(|manager, desktop| manager.select_outputs(ids, desktop))
    }

    fn select_outputs(
        &mut self,
        ids: &[u32],
        desktop: DesktopKind,
    ) -> Result<Vec<u32>, CaptureError> {
        let outputs: HashMap<_, _> = self
            .refresh()?
            .into_iter()
            .map(|o| (o.info.id, o))
            .collect();
        if outputs.is_empty() {
            return Err(CaptureError::NoActiveOutputs);
        }
        let allow = self.allow_secure_desktop;
        // Reopen changed outputs without losing their sequence numbers or
        // invalidating the recovery handles of the retained subscriptions.
        for (id, capture) in &mut self.active {
            capture.set_allow_secure_desktop(allow);
            if let Some(o) = outputs.get(id) {
                if ids.contains(id)
                    && (!capture.matches(&o.info)
                        || (desktop == DesktopKind::Default && capture.needs_dxgi_resume()))
                {
                    capture.reopen(o.clone())?;
                }
            }
        }
        replace_outputs(&mut self.active, ids, outputs, |output| {
            OutputCapture::open_with_policy(output, allow)
        })?;
        Ok(self.active_monitor_ids())
    }

    pub fn active_monitor_ids(&self) -> Vec<u32> {
        self.active.iter().map(|(id, _)| *id).collect()
    }

    /// Read on both live and cached frame paths, including after recovery.
    pub fn set_view_only(&mut self, view_only: bool) {
        self.view_only = view_only;
    }

    fn output(&mut self, id: u32) -> Result<&mut OutputCapture, CaptureError> {
        self.active
            .iter_mut()
            .find(|(key, _)| *key == id)
            .map(|(_, capture)| capture)
            .ok_or(CaptureError::MonitorNotFound(id))
    }

    pub fn capture_monitor(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
    ) -> Result<Option<RawFrame>, CaptureError> {
        self.on_desktop(|manager, desktop| {
            let needs_reopen = {
                let output = manager.output(monitor_id)?;
                output.suspended()
                    || (desktop == DesktopKind::Default && output.needs_dxgi_resume())
            };
            if needs_reopen {
                manager.reopen_monitor(monitor_id)?;
            }
            let capture_cursor = manager.view_only;
            manager
                .output(monitor_id)?
                .capture(monitor_id, timeout_ms, capture_cursor)
        })
    }

    pub fn capture_next(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
    ) -> Result<Option<RawFrame>, CaptureError> {
        self.capture_monitor(monitor_id, timeout_ms)
    }

    /// Return a full keyframe even before DXGI publishes its first present.
    pub fn snapshot_or_gdi_frame(&mut self, monitor_id: u32) -> Result<RawFrame, CaptureError> {
        self.on_desktop(|manager, desktop| {
            let output = manager.output(monitor_id)?;
            if output.suspended() || (desktop == DesktopKind::Default && output.needs_dxgi_resume())
            {
                manager.reopen_monitor(monitor_id)?;
            }
            let cursor = manager.view_only;
            manager
                .output(monitor_id)?
                .force_snapshot(monitor_id, cursor)
        })
    }

    pub fn snapshot_cached_frame(&mut self, monitor_id: u32) -> Option<RawFrame> {
        self.on_desktop(|manager, desktop| {
            if desktop != DesktopKind::Default {
                return Ok(None);
            }
            let capture_cursor = manager.view_only;
            Ok(manager
                .output(monitor_id)?
                .snapshot(monitor_id, capture_cursor))
        })
        .ok()
        .flatten()
    }

    pub fn recover_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        self.on_desktop(|manager, _| {
            manager.output(monitor_id)?.close();
            manager.reopen_monitor(monitor_id)
        })
    }

    fn reopen_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        let output = self
            .refresh()?
            .into_iter()
            .find(|o| o.info.id == monitor_id)
            .ok_or(CaptureError::MonitorNotFound(monitor_id))?;
        self.output(monitor_id)?.reopen(output)
    }
}

fn guard_desktop<T>(
    expected: Option<DesktopKind>,
    mut observe: impl FnMut() -> Result<DesktopKind, CaptureError>,
    operation: impl FnOnce(DesktopKind) -> Result<T, CaptureError>,
) -> Result<T, CaptureError> {
    let desktop = observe()?;
    if expected.is_some_and(|kind| kind != desktop) {
        return Err(CaptureError::DesktopSwitchAccessLost);
    }
    let result = operation(desktop);
    if observe()? != desktop {
        return Err(CaptureError::DesktopSwitchAccessLost);
    }
    result
}

fn replace_outputs<T, O>(
    active: &mut Vec<(u32, T)>,
    ids: &[u32],
    mut available: HashMap<u32, O>,
    mut open: impl FnMut(O) -> Result<T, CaptureError>,
) -> Result<(), CaptureError> {
    // Validate the entire request before opening devices. On any failure only
    // the staged devices drop, without touching existing duplication objects.
    if let Some(&id) = ids.iter().find(|id| !available.contains_key(id)) {
        return Err(CaptureError::MonitorNotFound(id));
    }
    let mut staged = Vec::new();
    for &id in ids {
        if !active.iter().any(|(key, _)| *key == id) {
            let output = available
                .remove(&id)
                .ok_or(CaptureError::MonitorNotFound(id))?;
            staged.push((id, open(output)?));
        }
    }
    active.retain(|(id, _)| ids.contains(id));
    active.extend(staged);
    active.sort_unstable_by_key(|(id, _)| ids.iter().position(|key| key == id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn session_desktop_must_match_before_and_after_capture() {
        use DesktopKind::{Default, Winlogon};
        for (expected, other) in [(Default, Winlogon), (Winlogon, Default)] {
            let denied = guard_desktop::<()>(
                Some(expected),
                || Ok(other),
                |_| panic!("capture must not start on another desktop"),
            );
            assert!(matches!(denied, Err(CaptureError::DesktopSwitchAccessLost)));
            let mut observations = [expected, other].into_iter();
            let switched = guard_desktop(
                Some(expected),
                || Ok(observations.next().unwrap()),
                |_| Ok(42),
            );
            assert!(matches!(
                switched,
                Err(CaptureError::DesktopSwitchAccessLost)
            ));
            assert_eq!(
                guard_desktop(Some(expected), || Ok(expected), Ok).unwrap(),
                expected
            );
        }
    }

    #[test]
    #[ignore = "requires the active console and reads keyframes into memory only"]
    fn console_initial_keyframes() {
        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        manager.set_allow_secure_desktop(true);
        let list = manager.list_monitors().unwrap();
        assert_eq!(list, manager.refresh_monitors().unwrap());
        let monitor = list.iter().find(|m| m.is_primary).unwrap();
        manager.set_active_monitors(&[monitor.id]).unwrap();
        manager.set_view_only(false);
        for sequence in 1..=2 {
            let frame = manager.snapshot_or_gdi_frame(monitor.id).unwrap();
            assert_eq!(frame.sequence, sequence);
            assert_eq!(frame.monitor_id, monitor.id);
            assert_eq!((frame.width, frame.height), (monitor.width, monitor.height));
            assert_eq!(
                frame.bgra.len(),
                (monitor.width * monitor.height * 4) as usize
            );
            assert!(frame.cursor.is_none());
        }
    }

    #[test]
    fn losing_one_output_suspends_idle_siblings_and_preserves_subscriptions() {
        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        assert!(!manager.allow_secure_desktop);
        manager.active = vec![(7, OutputCapture::default()), (4, OutputCapture::default())];
        let lost = manager.on_desktop::<()>(|_, _| Err(CaptureError::DesktopSwitchAccessLost));
        assert!(matches!(lost, Err(CaptureError::DesktopSwitchAccessLost)));
        assert_eq!(manager.active_monitor_ids(), [7, 4]);
        for allow in [true, false] {
            manager.set_allow_secure_desktop(allow);
            assert_eq!(manager.allow_secure_desktop, allow);
            for id in [7, 4] {
                let output = manager.output(id).unwrap();
                assert_eq!(output.allow_secure_desktop(), allow);
                assert!(output.suspended());
                assert!(manager.snapshot_cached_frame(id).is_none());
            }
        }
    }

    #[test]
    fn invalid_selections_and_inactive_ids_never_touch_dxgi() {
        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        for ids in [&[][..], &[1, 1], &[1, 2, 3, 4, 5]] {
            assert!(manager.set_active_monitors(ids).is_err());
        }
        assert!(manager.active_monitor_ids().is_empty());
        assert!(manager.capture_next(9, 0).is_err());
        assert!(manager.snapshot_cached_frame(9).is_none());
        assert!(manager.snapshot_or_gdi_frame(9).is_err());
        assert!(manager.recover_monitor(9).is_err());
        assert!(crate::DxgiFrameSource::new()
            .unwrap()
            .snapshot_cached_frame()
            .is_none());
    }

    #[test]
    fn replacement_validates_then_stages_and_reuses_existing_outputs() {
        let available = || (1..=5).map(|id| (id, id)).collect();
        let old = Rc::new(1);
        let staged = Rc::new(2);
        let mut active = vec![(1, old.clone())];
        let missing = replace_outputs(&mut active, &[2, 9], available(), |_| {
            panic!("opened too early")
        });
        assert!(matches!(missing, Err(CaptureError::MonitorNotFound(9))));
        let failed = replace_outputs(&mut active, &[2, 3], available(), |id| match id {
            2 => Ok(staged.clone()),
            _ => Err(CaptureError::AccessLost),
        });
        assert!(failed.is_err());
        assert_eq!(Rc::strong_count(&staged), 1);
        assert_eq!(active.len(), 1);
        assert!(Rc::ptr_eq(&active[0].1, &old));
        replace_outputs(&mut active, &[4, 1, 3, 2], available(), |id| {
            assert_ne!(id, 1);
            Ok(Rc::new(id))
        })
        .unwrap();
        assert_eq!(
            active.iter().map(|(_, s)| **s).collect::<Vec<_>>(),
            [4, 1, 3, 2]
        );
        replace_outputs(&mut active, &[2, 4], available(), |_| panic!("reopened")).unwrap();
        assert_eq!(Rc::strong_count(&old), 1);
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].0, 2);
    }
}
