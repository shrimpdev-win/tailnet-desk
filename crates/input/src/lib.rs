//! Physical desktop coordinates and session-scoped input injection.
mod clipboard;
mod edge_snap;
mod scope;
mod tracking;
mod win32;
mod window_move;

pub use clipboard::{
    clipboard_digest, clipboard_sequence, ClipboardImageData, ClipboardPayload, ClipboardWrite,
    FileDropRead, StrictFileDropError, Win32ClipboardBridge, MAX_CLIPBOARD_DIB_BYTES,
    MAX_CLIPBOARD_FILE_DROP, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_IMAGE_DIM,
    MAX_CLIPBOARD_IMAGE_PIXELS, MAX_CLIPBOARD_UTF8_BYTES, MAX_HDROP_BYTES,
};
pub use scope::{
    attach_thread_to_default_desktop, is_foreground_elevated, release_thread_desktop, ReleaseScope,
};
use serde::{Deserialize, Serialize};
use tailnet_desk_protocol::{InputEvent, MonitorInfo, MouseButtonKind};
pub use tracking::{ModifierTracker, PendingReleaseQueue};
pub use win32::{
    has_unheard_keys, keep_display_awake, let_go_of_unheard_keys, wake_console_display,
};
pub use window_move::{WindowMoveError, WindowTarget};

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("monitor not found: {0}")]
    MonitorNotFound(u32),
    #[error("invalid virtual desktop bounds")]
    InvalidBounds,
    #[error("win32 input error: {0}")]
    Win32(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("clipboard busy")]
    ClipboardBusy,
    #[error("insufficient memory for clipboard data")]
    ClipboardMemory,
}

impl InputError {
    fn send_access_denied(&self) -> bool {
        // The Win32 sender embeds std::io::Error in its diagnostic. Match the
        // OS rendering in the current locale, never a desktop or scope failure.
        use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
        matches!(self, Self::Win32(message)
            if message.starts_with("SendInput inserted ")
            && message.ends_with(&std::io::Error::from_raw_os_error(ERROR_ACCESS_DENIED.0 as i32).to_string()))
    }

    /// Only a contended OpenClipboard that exhausted its retry budget.
    pub fn is_busy_error(&self) -> bool {
        matches!(self, Self::ClipboardBusy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

impl VirtualDesktopBounds {
    pub fn from_monitors(monitors: &[MonitorInfo]) -> Result<Self, InputError> {
        let first = monitors.first().ok_or(InputError::InvalidBounds)?;
        let (mut left, mut top) = (first.origin_x, first.origin_y);
        let (mut right, mut bottom) = (i64::from(left), i64::from(top));
        for m in monitors {
            if m.width == 0 || m.height == 0 {
                return Err(InputError::InvalidBounds);
            }
            left = left.min(m.origin_x);
            top = top.min(m.origin_y);
            right = right.max(i64::from(m.origin_x) + i64::from(m.width));
            bottom = bottom.max(i64::from(m.origin_y) + i64::from(m.height));
        }
        Ok(Self {
            left,
            top,
            width: u32::try_from(right - i64::from(left)).map_err(|_| InputError::InvalidBounds)?,
            height: u32::try_from(bottom - i64::from(top))
                .map_err(|_| InputError::InvalidBounds)?,
        })
    }
}

// DXGI supplies physical pixels. Applying the display scale here would double-scale the pointer.
fn map_axis(origin: i32, size: u32, start: i32, length: u32, norm: f32) -> Result<i32, InputError> {
    let offset = i64::from(origin) - i64::from(start);
    if !norm.is_finite() || size == 0 || offset < 0 || offset + i64::from(size) > i64::from(length)
    {
        return Err(InputError::InvalidBounds);
    }
    if length == 1 {
        return Ok(0);
    }
    let pixel = offset as f64 + (f64::from(norm.clamp(0.0, 1.0)) * f64::from(size - 1)).round();
    let absolute = (pixel * 65535.0 / f64::from(length - 1)).round();
    // SendInput truncates absolute * length / 65536. On a 16-bit desktop the
    // endpoint ratio is inside the target pixel, but rounding can land one
    // unit below its start, even on the first pixel across a monitor seam.
    let undershot = length <= 65536 && absolute * f64::from(length) < pixel * 65536.0;
    Ok(absolute as i32 + i32::from(undershot))
}

pub fn map_monitor_norm_to_absolute(
    monitor: &MonitorInfo,
    bounds: &VirtualDesktopBounds,
    norm_x: f32,
    norm_y: f32,
) -> Result<(i32, i32), InputError> {
    Ok((
        map_axis(
            monitor.origin_x,
            monitor.width,
            bounds.left,
            bounds.width,
            norm_x,
        )?,
        map_axis(
            monitor.origin_y,
            monitor.height,
            bounds.top,
            bounds.height,
            norm_y,
        )?,
    ))
}

pub trait InputInjector: Send {
    fn inject(
        &mut self,
        event: &InputEvent,
        monitors: &[MonitorInfo],
        bounds: &VirtualDesktopBounds,
    ) -> Result<(), InputError>;
    fn release_all_stuck_keys(&mut self) -> Result<usize, InputError>;
    /// For the release of one key or button that could not be injected. Lets go of nothing
    /// else, unless the injector cannot tell them apart.
    fn let_go(&mut self, _release: &InputEvent) -> Result<usize, InputError> {
        self.release_all_stuck_keys()
    }
}

/// `bounds` must be those of the list, `desktop` those that the absolute position refers to.
fn position(
    event: &InputEvent,
    monitors: &[MonitorInfo],
    bounds: &VirtualDesktopBounds,
    desktop: &VirtualDesktopBounds,
) -> Result<Option<(i32, i32)>, InputError> {
    if let InputEvent::MouseMove {
        monitor_id,
        norm_x,
        norm_y,
    } = *event
    {
        let monitor = monitors
            .iter()
            .find(|m| m.id == monitor_id)
            .ok_or(InputError::MonitorNotFound(monitor_id))?;
        if VirtualDesktopBounds::from_monitors(monitors)? != *bounds
            || monitors.iter().filter(|m| m.id == monitor_id).count() != 1
        {
            return Err(InputError::InvalidBounds);
        }
        return map_monitor_norm_to_absolute(monitor, desktop, norm_x, norm_y).map(Some);
    }
    Ok(None)
}

pub struct Win32InputInjector {
    tracker: ModifierTracker,
    queue: PendingReleaseQueue,
    send: win32::Sender,
    chord_clear: fn(&[(tracking::Held, bool)]) -> bool,
    allow_secure_desktop: bool,
}

impl Default for Win32InputInjector {
    fn default() -> Self {
        Self::with_release_queue(PendingReleaseQueue::for_process())
    }
}

impl Win32InputInjector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a queue clone in the session owner until the input desktop is available again.
    pub fn with_release_queue(queue: PendingReleaseQueue) -> Self {
        Self::with_secure_desktop(queue, false)
    }

    /// Create an injector with an explicit secure-desktop (`Winlogon`) policy.
    ///
    /// - `false` (default): restricts all input and retries to the active console's `Default` desktop.
    /// - `true` (for the `LocalSystem` service host worker): synchronizes the thread to the active
    ///   console's `Default` or `Winlogon` desktop before `SendInput`, while still rejecting
    ///   `ScreenSaver`, unknown desktops, and inactive sessions.
    pub fn with_secure_desktop(queue: PendingReleaseQueue, allow_secure_desktop: bool) -> Self {
        queue.set_secure_desktop(allow_secure_desktop);
        Self {
            tracker: queue.tracker(),
            queue,
            send: win32::send_input,
            chord_clear: win32::chord_clear,
            allow_secure_desktop,
        }
    }

    /// Change the policy without sending anything. Inputs that are still held can from then
    /// on only be released where the new policy allows it.
    pub fn set_secure_desktop(&mut self, allow_secure_desktop: bool) {
        self.queue.set_secure_desktop(allow_secure_desktop);
        self.allow_secure_desktop = allow_secure_desktop;
    }

    pub fn pending_release_queue(&self) -> PendingReleaseQueue {
        self.queue.clone()
    }

    pub fn drain_into_queue(&mut self) -> usize {
        self.tracker.drain_into_queue(&self.queue)
    }

    pub fn retry_pending(&self) -> Result<usize, InputError> {
        self.queue.retry_for_tracker(&self.tracker, self.send)
    }
}

impl InputInjector for Win32InputInjector {
    fn inject(
        &mut self,
        event: &InputEvent,
        monitors: &[MonitorInfo],
        bounds: &VirtualDesktopBounds,
    ) -> Result<(), InputError> {
        if matches!(event, InputEvent::ReleaseAllKeys) {
            return self.release_all_stuck_keys().map(|_| ());
        }
        self.queue.prepare_input(&mut self.tracker)?;
        if let InputEvent::KeyChord { steps } = event {
            let changes = tracking::chord_changes(steps)?;
            if !self.queue.is_empty() {
                self.retry_pending()?;
                return Err(InputError::Win32("Previous input cleanup pending".into()));
            }
            if self.tracker.has_pressed_inputs() || !(self.chord_clear)(&changes) {
                return Err(InputError::Win32("Input already held".into()));
            }
            let result = win32::submit_chord(
                &changes,
                &mut self.tracker,
                &self.queue,
                self.send,
                self.allow_secure_desktop,
            );
            if result.is_err() {
                // Recovery retries only outstanding UPs. Always return the original failure.
                let _ = self.retry_pending();
            }
            return result;
        }
        let mut point = position(event, monitors, bounds, bounds)?;
        self.tracker.validate(event)?;
        let release = matches!(
            event,
            InputEvent::Key { pressed: false, .. }
                | InputEvent::MouseButton { pressed: false, .. }
                | InputEvent::UnicodeChar { pressed: false, .. }
        );
        // Never let a delayed UP cancel a fresh press of the same key.
        let queued_up = self.queue.already_queued_up(event);
        let recovery = match self.retry_pending() {
            Ok(_) => false,
            Err(_)
                if !queued_up
                    && matches!(
                        event,
                        InputEvent::MouseMove { .. } | InputEvent::MouseButton { .. }
                    )
                    && self.queue.allows_pointer_recovery() =>
            {
                true
            }
            Err(error) => {
                // Preserve unrelated releases during a desktop transition.
                if release {
                    self.tracker.defer_failed(event, &self.queue, &error);
                }
                return Err(error);
            }
        };
        if queued_up {
            return Ok(());
        }
        let _dpi =
            if point.is_some() || matches!(event, InputEvent::MouseButton { pressed: true, .. }) {
                if VirtualDesktopBounds::from_monitors(monitors)? != *bounds {
                    return Err(InputError::InvalidBounds);
                }
                let (dpi, desktop) = win32::validate_desktop(monitors)?;
                point = position(event, monitors, bounds, &desktop)?;
                Some(dpi)
            } else {
                None
            };
        self.tracker.recorded_down = false;
        self.queue
            .run_input(&mut self.tracker, recovery.then_some(event), |tracker| {
                win32::submit_with_policy(
                    event,
                    point,
                    tracker,
                    self.send,
                    self.allow_secure_desktop,
                )
            })
            .inspect_err(|error| {
                if release || self.tracker.recorded_down {
                    self.tracker.defer_failed(event, &self.queue, error);
                }
            })?;
        // A successful click may already have restored an ordinary foreground.
        if recovery && !self.queue.allows_pointer_recovery() {
            let _ = self.retry_pending();
        }
        Ok(())
    }

    fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
        // Keep docking suspended through the final UP, even when cleanup is deferred.
        let _drag = std::mem::take(&mut self.tracker.edge_snap);
        self.drain_into_queue();
        self.retry_pending()
    }

    /// Only if the key or button is down because of this injector. If Windows refuses, it
    /// stays in the queue.
    fn let_go(&mut self, release: &InputEvent) -> Result<usize, InputError> {
        let error = InputError::Win32("not injected".into());
        self.tracker.defer_failed(release, &self.queue, &error);
        self.retry_pending()
    }
}

impl Drop for Win32InputInjector {
    fn drop(&mut self) {
        if let Err(error) = self.release_all_stuck_keys() {
            tracing::warn!(%error, "Unable to release all session inputs");
        }
    }
}

#[derive(Default)]
pub struct MockInputInjector {
    pub events: Vec<InputEvent>,
    tracker: ModifierTracker,
    pub last_absolute_position: Option<(i32, i32)>,
    next_chord_limit: Option<usize>,
}

impl MockInputInjector {
    pub fn new() -> Self {
        Self::default()
    }
    /// Limit the next valid batch to its first `sent` native records.
    pub fn simulate_chord_insertion(&mut self, sent: usize) {
        self.next_chord_limit = Some(sent);
    }
}

impl InputInjector for MockInputInjector {
    fn inject(
        &mut self,
        event: &InputEvent,
        monitors: &[MonitorInfo],
        bounds: &VirtualDesktopBounds,
    ) -> Result<(), InputError> {
        if matches!(event, InputEvent::ReleaseAllKeys) {
            return self.release_all_stuck_keys().map(|_| ());
        }
        if let InputEvent::KeyChord { steps } = event {
            let changes = tracking::chord_changes(steps)?;
            self.tracker.prepare_chord(changes.len())?;
            let sent = self
                .next_chord_limit
                .take()
                .unwrap_or(changes.len())
                .min(changes.len());
            let mut releases = Vec::with_capacity(changes.len() / 2);
            self.tracker
                .record_chord_prefix(&changes[..sent], &mut releases);
            if sent == changes.len() {
                self.events.push(event.clone());
                return Ok(());
            }
            self.events.extend(
                changes[..sent]
                    .iter()
                    .map(|&(key, pressed)| key.event(pressed)),
            );
            self.events
                .extend(releases.into_iter().map(|key| key.event(false)));
            return Err(InputError::Win32("Incomplete key chord".into()));
        }
        if let Some(point) = position(event, monitors, bounds, bounds)? {
            self.last_absolute_position = Some(point);
        }
        self.tracker.validate(event)?;
        let changes = self.tracker.changes(event);
        for &(key, pressed) in &changes {
            self.tracker.record(key, pressed);
        }
        if let InputEvent::Key {
            virtual_key: Some(0x13 | 0x15 | 0x19),
            ..
        } = event
        {
            for (key, pressed) in changes {
                self.events.push(key.event(pressed));
            }
        } else {
            self.events.push(event.clone());
        }
        Ok(())
    }
    fn release_all_stuck_keys(&mut self) -> Result<usize, InputError> {
        let releases = self.tracker.drain_release_events();
        let count = releases.len();
        self.events.extend(releases);
        Ok(count)
    }
}

pub trait ClipboardBridge: Send + Sync {
    fn read_text(&self) -> Result<Option<String>, InputError>;
    fn write_text(&self, text: &str) -> Result<(), InputError>;
}

#[cfg(test)]
mod tests;
