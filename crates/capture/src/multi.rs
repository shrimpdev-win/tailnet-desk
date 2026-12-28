use crate::{
    cursor_baked::{CursorBakedDetector, CursorBakedSample, Win32CursorSample},
    display::{Output, OutputIds},
    dxgi::{layout_changed, CursorBakedObservation, OutputCapture},
    gpu::{GpuCapturedFrame, GpuDevice},
    CaptureError, MonitorInfo, RawFrame,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{DesktopKind, RemoteCursorShape, MAX_ACTIVE_MONITORS};

const BAKED_HANDOFF_WINDOW: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerOwnershipAction {
    None,
    /// `monitor_id` is now the authoritative visible owner: hide stale overlays on sibling outputs.
    ClearSiblings,
    /// Another monitor already owns a newer visible pointer: hide `monitor_id`'s own stale overlay.
    ClearSelf,
}

#[derive(Default)]
struct PointerOwnerTracker {
    owner: Option<(u32, i64)>,
}

impl PointerOwnerTracker {
    /// Tracks which monitor reported the latest visible DXGI pointer timestamp.
    fn observe(
        &mut self,
        monitor_id: u32,
        update_time: i64,
        visible: bool,
    ) -> PointerOwnershipAction {
        if update_time == 0 {
            return PointerOwnershipAction::None;
        }
        if visible {
            match self.owner {
                Some((prev_id, prev_ts)) if prev_id == monitor_id => {
                    if update_time >= prev_ts {
                        self.owner = Some((monitor_id, update_time));
                    }
                    PointerOwnershipAction::None
                }
                Some((_, prev_ts)) if update_time <= prev_ts => PointerOwnershipAction::ClearSelf,
                _ => {
                    self.owner = Some((monitor_id, update_time));
                    PointerOwnershipAction::ClearSiblings
                }
            }
        } else {
            if self
                .owner
                .is_some_and(|(prev_id, prev_ts)| prev_id == monitor_id && update_time >= prev_ts)
            {
                self.owner = None;
            }
            PointerOwnershipAction::None
        }
    }

    /// When a monitor other than `monitor_id` last showed the pointer.
    fn rival(&self, monitor_id: u32) -> Option<i64> {
        self.owner
            .filter(|(id, _)| *id != monitor_id)
            .map(|(_, shown_at)| shown_at)
    }

    fn reset(&mut self) {
        self.owner = None;
    }

    fn remove_monitor(&mut self, monitor_id: u32) {
        if self.owner.is_some_and(|(id, _)| id == monitor_id) {
            self.owner = None;
        }
    }
}

/// Cursor state sampled independently of video frame delivery.
pub trait CaptureSource {
    fn cursor_baked(&self, monitor_id: u32) -> bool;

    fn cursor_shape(&self, _monitor_id: u32) -> RemoteCursorShape {
        RemoteCursorShape::Default
    }

    /// Publish only transitions. Leave failed sends pending for the next poll.
    /// An empty active list resets all previously published monitors.
    fn publish_cursor_changes(
        &self,
        active: &[u32],
        published: &mut HashMap<u32, (bool, RemoteCursorShape)>,
        mut send: impl FnMut(u32, bool, RemoteCursorShape) -> bool,
    ) {
        let reset = (false, RemoteCursorShape::Default);
        published.retain(|&id, _| active.contains(&id) || !send(id, reset.0, reset.1));
        for &id in active {
            let next = (self.cursor_baked(id), self.cursor_shape(id));
            let prev = published.get(&id).copied().unwrap_or(reset);
            if next != prev && send(id, next.0, next.1) {
                if next == reset {
                    published.remove(&id);
                } else {
                    published.insert(id, next);
                }
            }
        }
    }
}

impl CaptureSource for MultiMonitorCaptureManager {
    fn cursor_baked(&self, monitor_id: u32) -> bool {
        self.cursor_baked(monitor_id)
    }

    fn cursor_shape(&self, monitor_id: u32) -> RemoteCursorShape {
        self.cursor_shape(monitor_id)
    }
}

/// One registry per host session, with independent duplication and history per output.
/// Poll with timeout zero when multiplexing several outputs on a single thread.
pub struct MultiMonitorCaptureManager {
    ids: OutputIds,
    active: Vec<(u32, OutputCapture)>,
    view_only: bool,
    allow_secure_desktop: bool,
    expected_desktop: Option<DesktopKind>,
    epoch: u64,
    pointer_owner: PointerOwnerTracker,
    cursor_baked: HashMap<u32, CursorBakedDetector>,
    cursor_shape: HashMap<u32, RemoteCursorShape>,
    baked_handoff: Option<(u32, Instant)>,
}

impl MultiMonitorCaptureManager {
    pub fn new() -> Result<Self, CaptureError> {
        Ok(Self {
            ids: OutputIds::default(),
            active: Vec::new(),
            view_only: true,
            allow_secure_desktop: false,
            expected_desktop: None,
            epoch: 0,
            pointer_owner: PointerOwnerTracker::default(),
            cursor_baked: HashMap::new(),
            cursor_shape: HashMap::new(),
            baked_handoff: None,
        })
    }

    fn reset_cursor_baked_all(&mut self) {
        self.cursor_baked.clear();
        self.cursor_shape.clear();
        self.baked_handoff = None;
    }

    fn reset_cursor_baked_monitor(&mut self, monitor_id: u32) {
        self.cursor_baked.remove(&monitor_id);
        self.cursor_shape.remove(&monitor_id);
        if self.baked_handoff.is_some_and(|(id, _)| id == monitor_id) {
            self.baked_handoff = None;
        }
    }

    /// Returns whether the host DXGI surface for `monitor_id` currently bakes the
    /// OS cursor directly into video pixels while in control mode (`!view_only`).
    pub fn cursor_baked(&self, monitor_id: u32) -> bool {
        if self.view_only {
            return false;
        }
        self.cursor_baked
            .get(&monitor_id)
            .is_some_and(CursorBakedDetector::is_baked)
    }

    pub fn cursor_shape(&self, monitor_id: u32) -> RemoteCursorShape {
        self.cursor_shape
            .get(&monitor_id)
            .copied()
            .unwrap_or_default()
    }

    /// Starts media epoch `epoch` on EVERY active output (privacy pause,
    /// desktop switch, lock, Winlogon transition). Cached CPU/GPU desktop
    /// images are discarded so [`Self::snapshot_cached_frame`] returns `None`
    /// and pointer-only updates yield `Ok(None)` until DXGI presents a new
    /// desktop image. GPU frames captured afterwards carry `epoch`; outputs
    /// opened later inherit it.
    pub fn invalidate_epoch(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.pointer_owner.reset();
        self.reset_cursor_baked_all();
        for (_, capture) in &mut self.active {
            capture.invalidate_epoch(epoch);
        }
    }

    /// Media epoch stamped on newly captured GPU frames.
    pub fn epoch(&self) -> u64 {
        self.epoch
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
        self.pointer_owner.reset();
        self.reset_cursor_baked_all();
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
        self.cursor_baked.retain(|id, _| self.ids.contains(*id));
        self.cursor_shape.retain(|id, _| self.ids.contains(*id));
        if self
            .baked_handoff
            .is_some_and(|(id, _)| !self.ids.contains(id))
        {
            self.baked_handoff = None;
        }
        if let Some((owner_id, _)) = self.pointer_owner.owner {
            if !self.ids.contains(owner_id) {
                self.pointer_owner.remove_monitor(owner_id);
            }
        }
        for (id, capture) in &mut self.active {
            if let Some(output) = outputs.iter().find(|o| o.info.id == *id) {
                if !capture.matches(&output.info) {
                    capture.close();
                    self.cursor_baked.remove(id);
                    self.cursor_shape.remove(id);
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

    /// Creates a D3D11 device on the primary output's adapter without opening
    /// a capture. DXGI allows one duplication per output and process, so a
    /// capability probe must not need one while a session is streaming.
    pub fn primary_gpu_device(&mut self) -> Result<crate::GpuDevice, CaptureError> {
        self.on_desktop(|manager, _| {
            let outputs = manager.refresh()?;
            let primary = outputs
                .iter()
                .find(|o| o.info.is_primary)
                .or_else(|| outputs.first())
                .ok_or(CaptureError::NoActiveOutputs)?;
            crate::GpuDevice::create_for_adapter(&primary.adapter)
        })
    }

    /// Preserve the request order (first output is primary) and all retained sessions.
    pub fn set_active_monitors(&mut self, ids: &[u32]) -> Result<Vec<u32>, CaptureError> {
        validate_monitor_selection(ids)?;
        self.on_desktop(|manager, desktop| manager.select_outputs(ids, desktop, None))?;
        Ok(self.active_monitor_ids())
    }

    /// Reopens an existing selection after an interruption. An output that cannot be
    /// opened stays selected but closed, and its ID is returned: the caller retries it
    /// with [`Self::recover_monitor`] while the others go on. Fails if none opens.
    pub fn resume_active_monitors(&mut self, ids: &[u32]) -> Result<Vec<u32>, CaptureError> {
        validate_monitor_selection(ids)?;
        let mut failed = Vec::new();
        self.on_desktop(|manager, desktop| {
            manager.select_outputs(ids, desktop, Some(&mut failed))
        })?;
        Ok(failed)
    }

    fn select_outputs(
        &mut self,
        ids: &[u32],
        desktop: DesktopKind,
        mut failed: Option<&mut Vec<u32>>,
    ) -> Result<(), CaptureError> {
        let outputs: HashMap<_, _> = self
            .refresh()?
            .into_iter()
            .map(|o| (o.info.id, o))
            .collect();
        if outputs.is_empty() {
            return Err(CaptureError::NoActiveOutputs);
        }
        let allow = self.allow_secure_desktop;
        let epoch = self.epoch;
        // Reopen changed outputs without losing their sequence numbers or
        // invalidating the recovery handles of the retained subscriptions.
        for (id, capture) in &mut self.active {
            capture.set_allow_secure_desktop(allow);
            if let Some(o) = outputs.get(id) {
                if ids.contains(id)
                    && (!capture.matches(&o.info)
                        || (desktop == DesktopKind::Default && capture.needs_dxgi_resume()))
                {
                    let result = capture.reopen(o.clone());
                    skip_failed(*id, ids.len(), result, failed.as_deref_mut())?;
                    self.cursor_baked.remove(id);
                    self.cursor_shape.remove(id);
                }
            }
        }
        replace_outputs(&mut self.active, ids, outputs, |output| {
            let id = output.info.id;
            let result = OutputCapture::open_with_policy(output, allow);
            let mut capture =
                skip_failed(id, ids.len(), result, failed.as_deref_mut())?.unwrap_or_default();
            capture.set_allow_secure_desktop(allow);
            capture.invalidate_epoch(epoch);
            Ok(capture)
        })?;
        self.cursor_baked.retain(|id, _| ids.contains(id));
        self.cursor_shape.retain(|id, _| ids.contains(id));
        if self.baked_handoff.is_some_and(|(id, _)| !ids.contains(&id)) {
            self.baked_handoff = None;
        }
        Ok(())
    }

    pub fn active_monitor_ids(&self) -> Vec<u32> {
        self.active.iter().map(|(id, _)| *id).collect()
    }

    /// Read on both live and cached frame paths, including after recovery.
    pub fn set_view_only(&mut self, view_only: bool) {
        self.view_only = view_only;
        if view_only {
            self.reset_cursor_baked_all();
        }
    }

    fn sync_cursor_baked(&mut self, monitor_id: u32) {
        let win32_cursor = if self.view_only {
            None
        } else {
            Win32CursorSample::query_live()
        };
        reconcile_cursor_baked(
            &mut self.cursor_baked,
            &mut self.cursor_shape,
            &mut self.baked_handoff,
            &self.active,
            monitor_id,
            self.view_only,
            win32_cursor,
            Instant::now(),
            OutputCapture::cursor_baked_observation,
        );
    }

    fn output(&mut self, id: u32) -> Result<&mut OutputCapture, CaptureError> {
        self.active
            .iter_mut()
            .find(|(key, _)| *key == id)
            .map(|(_, capture)| capture)
            .ok_or(CaptureError::MonitorNotFound(id))
    }

    fn sync_pointer_owner(&mut self, monitor_id: u32) {
        reconcile_pointer_owner(
            &mut self.pointer_owner,
            &mut self.active,
            monitor_id,
            OutputCapture::last_pointer_update,
            OutputCapture::clear_remote_pointer,
        );
    }

    pub fn capture_monitor(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
    ) -> Result<Option<RawFrame>, CaptureError> {
        self.capture_with(monitor_id, timeout_ms, false)
    }

    /// The whole picture of a monitor, also if nothing changes there. The image that was read
    /// last is sent only if there is no newer one.
    pub fn capture_keyframe(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
    ) -> Result<Option<RawFrame>, CaptureError> {
        match self.capture_with(monitor_id, 0, true) {
            Ok(None) => {}
            Err(CaptureError::OutputBusy) => return Ok(None),
            result => return result,
        }
        match self.snapshot_or_gdi_frame(monitor_id) {
            Ok(frame) => Ok(Some(frame)),
            Err(CaptureError::OutputBusy) => Ok(None),
            Err(CaptureError::MemoryPressure) => Err(CaptureError::MemoryPressure),
            Err(_) => self.capture_monitor(monitor_id, timeout_ms),
        }
    }

    fn capture_with(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
        key: bool,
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
            let rival = manager.pointer_owner.rival(monitor_id);
            let output = manager.output(monitor_id)?;
            output.set_pointer_rival(rival);
            let frame = output.capture(monitor_id, timeout_ms, capture_cursor, key)?;
            manager.sync_pointer_owner(monitor_id);
            manager.sync_cursor_baked(monitor_id);
            Ok(frame)
        })
    }

    pub fn capture_next(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
    ) -> Result<Option<RawFrame>, CaptureError> {
        self.capture_monitor(monitor_id, timeout_ms)
    }

    /// Returns the capture session's [`GpuDevice`] for `monitor_id` (if active on DXGI).
    pub fn gpu_device(&self, monitor_id: u32) -> Option<GpuDevice> {
        self.active
            .iter()
            .find(|(key, _)| *key == monitor_id)
            .and_then(|(_, capture)| capture.gpu_device())
    }

    /// Puts an image of this manager on the GPU that shows its monitor, so that a monitor
    /// without a GPU image has the same encoder as the others. It is the picture that the CPU
    /// would send. `None` leaves it to the CPU.
    pub fn upload(&mut self, image: &RawFrame) -> Option<(GpuCapturedFrame, GpuDevice)> {
        self.output(image.monitor_id).ok()?.upload(image)
    }

    pub fn picture_source(&self, monitor_id: u32) -> crate::PictureSource {
        self.active
            .iter()
            .find(|(key, _)| *key == monitor_id)
            .map(|(_, capture)| capture.picture_source())
            .unwrap_or_default()
    }

    /// Acquires a GPU-resident BGRA texture (with DXGI hardware pointer composited)
    /// for `monitor_id` without a full-frame CPU readback. With `key`, the image that is
    /// still on the screen is sent if there is no newer one. A busy output skips
    /// ordinary frames but returns `OutputBusy` for a key so the caller can keep
    /// the request pending instead of falling through to a CPU readback.
    pub fn capture_monitor_gpu(
        &mut self,
        monitor_id: u32,
        timeout_ms: u32,
        key: bool,
    ) -> Result<Option<GpuCapturedFrame>, CaptureError> {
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
            let rival = manager.pointer_owner.rival(monitor_id);
            let output = manager.output(monitor_id)?;
            output.set_pointer_rival(rival);
            let frame = output.capture_gpu(monitor_id, timeout_ms, capture_cursor, key)?;
            manager.sync_pointer_owner(monitor_id);
            manager.sync_cursor_baked(monitor_id);
            Ok(frame)
        })
    }

    /// Lazily reads back a GPU frame into a CPU [`RawFrame`] when falling down the
    /// video ladder to CPU H.264 / DirtyRect Zlib.
    pub fn readback_gpu_frame(
        &mut self,
        monitor_id: u32,
        frame: &GpuCapturedFrame,
    ) -> Result<RawFrame, CaptureError> {
        self.output(monitor_id)?.readback_gpu_frame(frame)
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
            let frame = manager
                .output(monitor_id)?
                .force_snapshot(monitor_id, cursor)?;
            manager.sync_cursor_baked(monitor_id);
            Ok(frame)
        })
    }

    pub fn snapshot_cached_frame(&mut self, monitor_id: u32) -> Option<RawFrame> {
        self.on_desktop(|manager, desktop| {
            if desktop != DesktopKind::Default {
                return Ok(None);
            }
            let capture_cursor = manager.view_only;
            manager
                .output(monitor_id)?
                .snapshot(monitor_id, capture_cursor)
        })
        .ok()
        .flatten()
    }

    pub fn recover_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        self.on_desktop(|manager, _| {
            manager.pointer_owner.remove_monitor(monitor_id);
            manager.reset_cursor_baked_monitor(monitor_id);
            manager.output(monitor_id)?.close();
            manager.reopen_monitor(monitor_id)
        })
    }

    fn reopen_monitor(&mut self, monitor_id: u32) -> Result<(), CaptureError> {
        let outputs = match self.refresh() {
            Ok(outputs) => outputs,
            Err(error) => {
                return self
                    .output(monitor_id)?
                    .keep_fallback(error, Instant::now())
            }
        };
        let output = outputs
            .into_iter()
            .find(|o| o.info.id == monitor_id)
            .ok_or(CaptureError::MonitorNotFound(monitor_id))?;
        self.output(monitor_id)?.reopen(output)
    }
}

fn reconcile_pointer_owner<T>(
    tracker: &mut PointerOwnerTracker,
    active: &mut [(u32, T)],
    monitor_id: u32,
    mut last_update: impl FnMut(&T) -> Option<(i64, bool)>,
    mut clear_pointer: impl FnMut(&mut T),
) {
    let update = active
        .iter()
        .find(|(id, _)| *id == monitor_id)
        .and_then(|(_, capture)| last_update(capture));
    let Some((ts, visible)) = update else {
        return;
    };
    match tracker.observe(monitor_id, ts, visible) {
        PointerOwnershipAction::None => {}
        PointerOwnershipAction::ClearSiblings => {
            for (id, capture) in active {
                if *id != monitor_id {
                    clear_pointer(capture);
                }
            }
        }
        PointerOwnershipAction::ClearSelf => {
            if let Some((_, capture)) = active.iter_mut().find(|(id, _)| *id == monitor_id) {
                clear_pointer(capture);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reconcile_cursor_baked<T>(
    detectors: &mut HashMap<u32, CursorBakedDetector>,
    shapes: &mut HashMap<u32, RemoteCursorShape>,
    handoff: &mut Option<(u32, Instant)>,
    active: &[(u32, T)],
    polled_id: u32,
    view_only: bool,
    win32_cursor: Option<Win32CursorSample>,
    now: Instant,
    observe_output: impl Fn(&T) -> CursorBakedObservation<'_>,
) {
    if handoff.is_some_and(|(_, at)| now.saturating_duration_since(at) > BAKED_HANDOFF_WINDOW) {
        *handoff = None;
    }

    let cursor_showing = win32_cursor.is_some_and(|c| c.showing);
    if view_only || !cursor_showing {
        shapes.clear();
    } else {
        shapes.remove(&polled_id);
    }
    let sibling_baked_for_polled = detectors
        .iter()
        .any(|(&id, det)| id != polled_id && det.is_baked())
        || handoff.is_some_and(|(id, _)| id != polled_id);

    let mut polled_became_baked = false;
    if let Some((_, output)) = active.iter().find(|(id, _)| *id == polled_id) {
        let obs = observe_output(output);
        let local_cursor = win32_cursor.filter(|c| obs.monitor.is_some_and(|m| c.is_on_monitor(m)));
        let cursor_on_monitor = local_cursor.is_some();
        if let Some(cursor) = local_cursor.filter(|_| !view_only) {
            // The newly observed owner also retires the previous monitor's shape.
            shapes.clear();
            shapes.insert(polled_id, cursor.shape);
        }
        let det = detectors.entry(polled_id).or_default();
        let was_baked = det.is_baked();
        let now_baked = det.observe(CursorBakedSample {
            now,
            view_only,
            dxgi_active: obs.dxgi_active,
            present_count: obs.present_count,
            raw_hw_visible: obs.raw_hw_visible,
            cursor_on_monitor,
            sibling_baked: sibling_baked_for_polled,
        });
        polled_became_baked = now_baked;
        if now_baked {
            *handoff = None;
        } else if was_baked
            && !view_only
            && obs.dxgi_active
            && obs.raw_hw_visible != Some(true)
            && !cursor_on_monitor
            && cursor_showing
        {
            *handoff = Some((polled_id, now));
        } else if view_only || !cursor_showing || obs.raw_hw_visible == Some(true) {
            *handoff = None;
        }
    }

    // Clear any previously-baked sibling immediately if the cursor left it or became hidden.
    let baked_siblings: Vec<u32> = detectors
        .iter()
        .filter(|&(&id, det)| id != polled_id && det.is_baked())
        .map(|(&id, _)| id)
        .collect();
    for sibling_id in baked_siblings {
        let Some((_, output)) = active.iter().find(|(id, _)| *id == sibling_id) else {
            detectors.remove(&sibling_id);
            continue;
        };
        let obs = observe_output(output);
        let cursor_on_monitor = obs
            .monitor
            .is_some_and(|m| win32_cursor.is_some_and(|c| c.is_on_monitor(m)));
        let det = detectors.entry(sibling_id).or_default();
        let now_baked = det.observe(CursorBakedSample {
            now,
            view_only,
            dxgi_active: obs.dxgi_active,
            present_count: obs.present_count,
            raw_hw_visible: obs.raw_hw_visible,
            cursor_on_monitor,
            sibling_baked: false,
        });
        if !now_baked
            && !polled_became_baked
            && !view_only
            && obs.dxgi_active
            && obs.raw_hw_visible != Some(true)
            && !cursor_on_monitor
            && cursor_showing
        {
            *handoff = Some((sibling_id, now));
        }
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

fn validate_monitor_selection(ids: &[u32]) -> Result<(), CaptureError> {
    if !(1..=MAX_ACTIVE_MONITORS).contains(&ids.len())
        || ids.iter().enumerate().any(|(i, id)| ids[..i].contains(id))
    {
        return Err(CaptureError::Backend("invalid monitor selection".into()));
    }
    Ok(())
}

/// Only a failure local to one output can be skipped. A desktop switch, a new layout
/// or a shortage of system memory affects every output.
fn skip_failed<T>(
    id: u32,
    total: usize,
    result: Result<T, CaptureError>,
    failed: Option<&mut Vec<u32>>,
) -> Result<Option<T>, CaptureError> {
    let error = match result {
        Ok(value) => return Ok(Some(value)),
        Err(CaptureError::MemoryPressure) => return Err(CaptureError::MemoryPressure),
        Err(error) => error,
    };
    match failed {
        Some(failed) if failed.len() + 1 < total && !layout_changed(&error) => {
            tracing::warn!(monitor_id = id, %error, "monitor could not be reopened");
            failed.push(id);
            Ok(None)
        }
        _ => Err(error),
    }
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
    fn a_monitor_knows_when_the_pointer_was_last_shown_elsewhere() {
        let mut tracker = PointerOwnerTracker::default();
        assert_eq!(tracker.rival(1), None);
        tracker.observe(2, 200, true);
        assert_eq!(tracker.rival(1), Some(200));
        assert_eq!(tracker.rival(2), None);
        tracker.observe(2, 300, false);
        assert_eq!(tracker.rival(1), None);
    }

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
    #[ignore = "requires the active console and reads keyframes into memory only"]
    fn a_monitor_with_a_broken_pointer_goes_on_with_gdi() {
        let gpu = crate::gpu::device::warp_device_for_tests(true).unwrap();
        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        let list = manager.list_monitors().unwrap();
        let monitor = list.iter().find(|m| m.is_primary).unwrap();
        let broken = crate::dxgi::tests::capture_with_a_broken_pointer(&gpu, Some(monitor.clone()));
        manager.active = vec![(monitor.id, broken)];
        assert!(manager.capture_keyframe(monitor.id, 0).is_err());
        let frame = manager.capture_keyframe(monitor.id, 0).unwrap().unwrap();
        assert_eq!((frame.sequence, frame.width), (1, monitor.width));
        // The next ordinary pictures do not fail either while the keyframe is encoded.
        for sequence in 2..=4 {
            std::thread::sleep(Duration::from_millis(110));
            let frame = manager.capture_next(monitor.id, 0).unwrap().unwrap();
            assert_eq!((frame.sequence, frame.width), (sequence, monitor.width));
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

    #[test]
    fn one_output_that_cannot_reopen_does_not_stop_the_others() {
        let driver = || Err::<Option<u32>, _>(CaptureError::Backend("driver".into()));
        let open = |broken: &[u32], failed: Option<&mut Vec<u32>>| {
            let mut failed = failed;
            let mut active = Vec::new();
            replace_outputs(
                &mut active,
                &[1, 2],
                HashMap::from([(1, 1), (2, 2)]),
                |id| {
                    let result = if broken.contains(&id) {
                        driver()
                    } else {
                        Ok(Some(id))
                    };
                    Ok(skip_failed(id, 2, result, failed.as_deref_mut())?.flatten())
                },
            )?;
            Ok::<_, CaptureError>(active)
        };
        let mut failed = Vec::new();
        let active = open(&[2], Some(&mut failed)).unwrap();
        assert_eq!(active, [(1, Some(1)), (2, None)]);
        assert_eq!(failed, [2]);
        // Nothing to show, or a selection the viewer asked for: report the error.
        assert!(open(&[1, 2], Some(&mut Vec::new())).is_err());
        assert!(open(&[2], None).is_err());

        // These concern the whole desktop, not one output.
        for error in [
            CaptureError::DesktopSwitchAccessLost,
            CaptureError::DisplayModeChanged,
            CaptureError::MemoryPressure,
        ] {
            let mut failed = Vec::new();
            assert!(skip_failed::<()>(1, 2, Err(error), Some(&mut failed)).is_err());
            assert!(failed.is_empty());
        }
    }

    #[test]
    fn invalidate_epoch_propagates_to_all_active_outputs_and_clears_snapshots() {
        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        manager.active = vec![(1, OutputCapture::default()), (2, OutputCapture::default())];
        assert_eq!(manager.epoch(), 0);
        manager.invalidate_epoch(7);
        assert_eq!(manager.epoch(), 7);
        for id in [1, 2] {
            let output = manager.output(id).unwrap();
            assert_eq!(output.epoch(), 7);
            assert!(manager.snapshot_cached_frame(id).is_none());
        }
    }

    #[test]
    fn pointer_owner_tracker_clears_siblings_on_newer_visible_monitor_only() {
        let mut tracker = PointerOwnerTracker::default();
        // Zero timestamps are ignored per DXGI semantics.
        assert_eq!(tracker.observe(0, 0, true), PointerOwnershipAction::None);
        assert_eq!(tracker.owner, None);

        // First visible pointer on monitor 0 claims ownership and clears siblings.
        assert_eq!(
            tracker.observe(0, 100, true),
            PointerOwnershipAction::ClearSiblings
        );
        assert_eq!(tracker.owner, Some((0, 100)));
        // Repeated moves on the same monitor update timestamp without clearing siblings again.
        assert_eq!(tracker.observe(0, 150, true), PointerOwnershipAction::None);
        assert_eq!(tracker.owner, Some((0, 150)));

        // Stale older timestamp from monitor 1 must NOT steal ownership AND must retire itself.
        assert_eq!(
            tracker.observe(1, 120, true),
            PointerOwnershipAction::ClearSelf
        );
        assert_eq!(tracker.owner, Some((0, 150)));

        // Newer visible pointer on monitor 1 transfers ownership and requests sibling clear.
        assert_eq!(
            tracker.observe(1, 200, true),
            PointerOwnershipAction::ClearSiblings
        );
        assert_eq!(tracker.owner, Some((1, 200)));

        // Monitor 0 reporting hidden (older or newer) does not clobber monitor 1's ownership.
        assert_eq!(tracker.observe(0, 210, false), PointerOwnershipAction::None);
        assert_eq!(tracker.owner, Some((1, 200)));

        // Monitor 1 reporting hidden releases ownership.
        assert_eq!(tracker.observe(1, 220, false), PointerOwnershipAction::None);
        assert_eq!(tracker.owner, None);
    }

    #[test]
    fn reverse_order_older_visible_observation_retires_losing_monitor_cursor() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        struct FakeOutput {
            update: Option<(i64, bool)>,
            cleared: usize,
        }

        let clear = |o: &mut FakeOutput| {
            o.cleared += 1;
            if let Some((ts, _)) = o.update {
                o.update = Some((ts, false));
            }
        };

        let mut tracker = PointerOwnerTracker::default();
        let mut active = vec![
            (
                0u32,
                FakeOutput {
                    update: None,
                    cleared: 0,
                },
            ),
            (
                1u32,
                FakeOutput {
                    update: Some((200, true)),
                    cleared: 0,
                },
            ),
        ];

        // 1. Monitor B (1) is observed first at ts=200 and claims ownership.
        reconcile_pointer_owner(&mut tracker, &mut active, 1, |o| o.update, clear);
        assert_eq!(tracker.owner, Some((1, 200)));
        assert_eq!(active[0].1.cleared, 1);
        assert_eq!(active[1].1.cleared, 0);

        // 2. Monitor A (0) subsequently observes an OLDER visible pointer at ts=100.
        //    B (ts=200) must keep ownership, AND A must immediately retire its own stale cursor.
        active[0].1.update = Some((100, true));
        reconcile_pointer_owner(&mut tracker, &mut active, 0, |o| o.update, clear);
        assert_eq!(tracker.owner, Some((1, 200)));
        assert_eq!(
            active[0].1.update,
            Some((100, false)),
            "losing monitor A (ts=100 < B ts=200) must retire its own stale visible cursor"
        );
        assert_eq!(active[0].1.cleared, 2);
        assert_eq!(active[1].1.cleared, 0);
        assert_eq!(active[1].1.update, Some((200, true)));

        // 3. Subsequent poll on retired A (now hidden at ts=100) is a clean no-op.
        reconcile_pointer_owner(&mut tracker, &mut active, 0, |o| o.update, clear);
        assert_eq!(tracker.owner, Some((1, 200)));
        assert_eq!(active[0].1.cleared, 2);
        assert_eq!(active[1].1.cleared, 0);

        // 4. Equal timestamp visible on A also yields ClearSelf without stealing from B.
        active[0].1.update = Some((200, true));
        reconcile_pointer_owner(&mut tracker, &mut active, 0, |o| o.update, clear);
        assert_eq!(tracker.owner, Some((1, 200)));
        assert_eq!(active[0].1.update, Some((200, false)));
        assert_eq!(active[0].1.cleared, 3);
        assert_eq!(active[1].1.cleared, 0);

        // 5. Newer visible pointer on A (ts=300) cleanly transfers ownership and clears B.
        active[0].1.update = Some((300, true));
        reconcile_pointer_owner(&mut tracker, &mut active, 0, |o| o.update, clear);
        assert_eq!(tracker.owner, Some((0, 300)));
        assert_eq!(active[0].1.update, Some((300, true)));
        assert_eq!(active[1].1.update, Some((200, false)));
        assert_eq!(active[1].1.cleared, 1);
    }

    #[test]
    fn reconcile_cursor_baked_handles_cross_monitor_drag_handoff_in_either_poll_order() {
        struct FakeObs {
            monitor: MonitorInfo,
            present_count: u64,
            raw_hw_visible: Option<bool>,
        }
        let mon = |id: u32, origin_x: i32| MonitorInfo {
            id,
            name: format!("M{id}"),
            width: 1920,
            height: 1080,
            is_primary: id == 0,
            origin_x,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_virtual: true,
        };
        fn observe(o: &FakeObs) -> CursorBakedObservation<'_> {
            CursorBakedObservation {
                dxgi_active: true,
                present_count: o.present_count,
                raw_hw_visible: o.raw_hw_visible,
                monitor: Some(&o.monitor),
            }
        }

        for poll_source_first in [false, true] {
            let t0 = Instant::now();
            let mut detectors = HashMap::new();
            let mut handoff = None;
            let mut active = vec![
                (
                    0u32,
                    FakeObs {
                        monitor: mon(0, 0),
                        present_count: 1,
                        raw_hw_visible: Some(true),
                    },
                ),
                (
                    1u32,
                    FakeObs {
                        monitor: mon(1, 1920),
                        present_count: 1,
                        raw_hw_visible: None,
                    },
                ),
            ];
            let mut shapes = HashMap::new();
            let on_a = Some(Win32CursorSample {
                shape: RemoteCursorShape::EwResize,
                showing: true,
                x: 500,
                y: 200,
            });
            let on_b = Some(Win32CursorSample {
                shape: RemoteCursorShape::EwResize,
                showing: true,
                x: 2100,
                y: 200,
            });

            // Hover on A -> not baked.
            reconcile_cursor_baked(
                &mut detectors,
                &mut shapes,
                &mut handoff,
                &active,
                0,
                false,
                on_a,
                t0,
                observe,
            );
            assert!(!detectors[&0].is_baked());
            assert_eq!(shapes.get(&0), Some(&RemoteCursorShape::EwResize));

            // Enter drag on A -> A becomes baked in 0ms.
            active[0].1.raw_hw_visible = Some(false);
            active[0].1.present_count = 2;
            reconcile_cursor_baked(
                &mut detectors,
                &mut shapes,
                &mut handoff,
                &active,
                0,
                false,
                on_a,
                t0 + Duration::from_millis(8),
                observe,
            );
            assert!(detectors[&0].is_baked());

            // Cursor crosses onto B while dragging.
            active[1].1.present_count = 2;
            let t_cross = t0 + Duration::from_millis(16);
            if poll_source_first {
                reconcile_cursor_baked(
                    &mut detectors,
                    &mut shapes,
                    &mut handoff,
                    &active,
                    0,
                    false,
                    on_b,
                    t_cross,
                    observe,
                );
                assert!(!detectors[&0].is_baked());
                reconcile_cursor_baked(
                    &mut detectors,
                    &mut shapes,
                    &mut handoff,
                    &active,
                    1,
                    false,
                    on_b,
                    t_cross + Duration::from_millis(1),
                    observe,
                );
            } else {
                reconcile_cursor_baked(
                    &mut detectors,
                    &mut shapes,
                    &mut handoff,
                    &active,
                    1,
                    false,
                    on_b,
                    t_cross,
                    observe,
                );
            }
            assert!(!shapes.contains_key(&0));
            assert_eq!(shapes.get(&1), Some(&RemoteCursorShape::EwResize));
            assert!(
                !detectors[&0].is_baked(),
                "source monitor A must clear baked immediately after cursor leaves"
            );
            assert!(
                detectors[&1].is_baked(),
                "destination monitor B must inherit baked=true in 0ms (poll_source_first={poll_source_first})"
            );

            // WM_EXITSIZEMOVE on B: PtrVis=true clears baked in 0ms.
            active[1].1.raw_hw_visible = Some(true);
            reconcile_cursor_baked(
                &mut detectors,
                &mut shapes,
                &mut handoff,
                &active,
                1,
                false,
                on_b,
                t_cross + Duration::from_millis(16),
                observe,
            );
            assert!(!detectors[&1].is_baked());
            assert!(handoff.is_none());
        }
    }

    #[test]
    fn manager_invalidate_epoch_and_view_only_clear_underlying_baked_detector_state() {
        struct FakeObs {
            monitor: MonitorInfo,
            present_count: u64,
            raw_hw_visible: Option<bool>,
        }
        fn observe(o: &FakeObs) -> CursorBakedObservation<'_> {
            CursorBakedObservation {
                dxgi_active: true,
                present_count: o.present_count,
                raw_hw_visible: o.raw_hw_visible,
                monitor: Some(&o.monitor),
            }
        }
        let mon0 = MonitorInfo {
            id: 0,
            name: "M0".into(),
            width: 1920,
            height: 1080,
            is_primary: true,
            origin_x: 0,
            origin_y: 0,
            dpi_scale_percent: 100,
            is_virtual: true,
        };
        let on_m0 = Some(Win32CursorSample {
            shape: RemoteCursorShape::EwResize,
            showing: true,
            x: 400,
            y: 300,
        });
        let drive_baked = |manager: &mut MultiMonitorCaptureManager, t: Instant| {
            let mut active = vec![(
                0u32,
                FakeObs {
                    monitor: mon0.clone(),
                    present_count: 1,
                    raw_hw_visible: Some(true),
                },
            )];
            reconcile_cursor_baked(
                &mut manager.cursor_baked,
                &mut manager.cursor_shape,
                &mut manager.baked_handoff,
                &active,
                0,
                manager.view_only,
                on_m0,
                t,
                observe,
            );
            assert!(!manager.cursor_baked(0));
            active[0].1.raw_hw_visible = Some(false);
            active[0].1.present_count = 2;
            reconcile_cursor_baked(
                &mut manager.cursor_baked,
                &mut manager.cursor_shape,
                &mut manager.baked_handoff,
                &active,
                0,
                manager.view_only,
                on_m0,
                t + Duration::from_millis(8),
                observe,
            );
            assert!(
                manager.cursor_baked(0),
                "precondition: synthetic HW->SW drop must establish baked=true on monitor 0"
            );
        };

        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        manager.set_view_only(false);
        let t0 = Instant::now();

        // 1. Establish real baked=true -> invalidate_epoch(42) must clear detector state.
        drive_baked(&mut manager, t0);
        assert_eq!(manager.cursor_shape(0), RemoteCursorShape::EwResize);
        manager.invalidate_epoch(42);
        assert_eq!(manager.cursor_shape(0), RemoteCursorShape::Default);
        assert!(
            !manager.cursor_baked(0),
            "invalidate_epoch must clear previously baked state"
        );
        // Re-observing a single post-epoch present with PtrVis=false must NOT fast-path back
        // to baked=true (proves `was_hw_visible_while_on_monitor` was actually wiped).
        let post_epoch = vec![(
            0u32,
            FakeObs {
                monitor: mon0.clone(),
                present_count: 1,
                raw_hw_visible: Some(false),
            },
        )];
        reconcile_cursor_baked(
            &mut manager.cursor_baked,
            &mut manager.cursor_shape,
            &mut manager.baked_handoff,
            &post_epoch,
            0,
            manager.view_only,
            on_m0,
            t0 + Duration::from_millis(20),
            observe,
        );
        assert!(
            !manager.cursor_baked(0),
            "post-invalidate_epoch detector must not retain stale baked or hw-visible history"
        );

        // 2. Re-establish real baked=true -> set_view_only(true) must clear underlying state,
        //    NOT merely mask cursor_baked() while view_only is true!
        drive_baked(&mut manager, t0 + Duration::from_millis(100));
        manager.set_view_only(true);
        assert_eq!(manager.cursor_shape(0), RemoteCursorShape::Default);
        assert!(!manager.cursor_baked(0));
        // Switching back to control mode (`set_view_only(false)`) MUST remain false!
        manager.set_view_only(false);
        assert!(
            !manager.cursor_baked(0),
            "set_view_only(true) must clear underlying detector state so returning to view_only=false stays false"
        );
        // Single subsequent PtrVis=false sample must also stay false (history wiped).
        reconcile_cursor_baked(
            &mut manager.cursor_baked,
            &mut manager.cursor_shape,
            &mut manager.baked_handoff,
            &post_epoch,
            0,
            manager.view_only,
            on_m0,
            t0 + Duration::from_millis(120),
            observe,
        );
        assert!(!manager.cursor_baked(0));
    }

    #[test]
    fn resume_active_monitors_rejects_empty_duplicate_and_oversized_selection() {
        let mut manager = MultiMonitorCaptureManager::new().unwrap();
        let oversized: Vec<u32> = (0..=MAX_ACTIVE_MONITORS as u32).collect();
        for invalid in [&[][..], &[1, 1][..], &oversized[..]] {
            assert!(matches!(
                manager.resume_active_monitors(invalid),
                Err(CaptureError::Backend(_))
            ));
            assert!(matches!(
                manager.set_active_monitors(invalid),
                Err(CaptureError::Backend(_))
            ));
        }
        assert!(manager.active_monitor_ids().is_empty());
    }
}
