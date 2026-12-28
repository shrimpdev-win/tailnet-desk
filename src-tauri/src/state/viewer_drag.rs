//! The capturing window owns the whole gesture. A sibling contributes only the
//! location of its visible pictures, never a second press or an ownership change.
use super::{InputEvent, PointerMotion, Session, WindowMonitors, R};
use crate::viewer::drag::{Hit, Region};

pub(super) struct Target {
    // An identity for comparison with a live hit, never dereferenced.
    hwnd: isize,
    epoch: u64,
    viewport: [i32; 2],
    regions: Vec<Region>,
}

impl Target {
    // UP drains the motion slot even if no more pointer samples arrive. A
    // withdrawn picture must not leave its last edge there for Windows Snap.
    fn discard_stale_motion(&self, motion: &PointerMotion, next: Option<&Self>) {
        let mut pending = motion.latest.lock().unwrap_or_else(|e| e.into_inner());
        let Some(InputEvent::MouseMove { monitor_id, .. }) = pending.as_ref() else {
            return;
        };
        let Some(old) = self.regions.iter().find(|r| r.monitor_id == *monitor_id) else {
            return;
        };
        if next.is_some_and(|new| {
            new.hwnd == self.hwnd
                && new.epoch == self.epoch
                && new.viewport == self.viewport
                && new.regions.iter().any(|r| {
                    r.monitor_id == *monitor_id && r.image == old.image && r.clip == old.clip
                })
        }) {
            return;
        }
        *pending = None;
    }
}

impl Session {
    pub(crate) fn forget_drag_target(&mut self, label: &str) {
        if let Some(old) = self.drag_targets.remove(label) {
            if self.left_down && self.input_owner.as_deref() != Some(label) {
                old.discard_stale_motion(&self.motion, None);
            }
        }
    }

    pub(super) fn retain_drag_targets(&mut self, windows: &WindowMonitors) {
        self.drag_targets.retain(|label, target| {
            let keep = windows
                .get(label)
                .is_some_and(|ids| self.window_monitors.get(label) == Some(ids));
            if !keep && self.left_down && self.input_owner.as_ref() != Some(label) {
                target.discard_stale_motion(&self.motion, None);
            }
            keep
        });
    }

    pub(crate) fn set_drag_regions(
        &mut self,
        label: &str,
        hwnd: isize,
        epoch: u64,
        viewport: [i32; 2],
        regions: Vec<Region>,
    ) -> R<bool> {
        let ids = self.window_monitors.get(label).ok_or("Wrong viewer")?;
        if epoch != self.display_epoch || hwnd == 0 {
            return Ok(false);
        }
        if regions.is_empty() {
            self.forget_drag_target(label);
            return Ok(true);
        }
        if regions.len() > ids.len() || regions.iter().any(|r| !ids.contains(&r.monitor_id)) {
            return Err("Wrong monitor".into());
        }
        let target = Target {
            hwnd,
            epoch,
            viewport,
            regions,
        };
        if let Some(old) = self.drag_targets.get_mut(label) {
            if self.left_down && self.input_owner.as_deref() != Some(label) {
                old.discard_stale_motion(&self.motion, Some(&target));
            }
            *old = target;
        } else {
            self.drag_targets.insert(label.to_owned(), target);
        }
        Ok(true)
    }

    fn drag_motion(&self, label: &str, hit: Hit) -> Option<InputEvent> {
        let (other, target) = self.drag_targets.iter().find(|(_, t)| t.hwnd == hit.hwnd)?;
        // The fixed stage is measured in physical pixels, even at high DPI.
        // Allow a one-pixel rounding difference, not a layout from before a resize.
        if other == label
            || target.epoch != self.display_epoch
            || target.viewport[0].abs_diff(hit.width) > 1
            || target.viewport[1].abs_diff(hit.height) > 1
        {
            return None;
        }
        target.regions.iter().find_map(|r| {
            if self.owner(r.monitor_id) != Some(other.as_str())
                || !self.subscribed.contains(&r.monitor_id)
            {
                return None;
            }
            let monitor = self.info.monitors.iter().find(|m| m.id == r.monitor_id)?;
            r.motion(hit.x, hit.y, monitor)
        })
    }

    fn owns_drag(&mut self, label: &str) -> R<bool> {
        if !self.left_down || self.input_owner.as_deref() != Some(label) {
            return Ok(false);
        }
        self.ready_for_input(label)
    }

    pub(crate) fn discard_drag_motion(&mut self, label: &str, epoch: u64) -> R<bool> {
        if epoch != self.display_epoch || !self.owns_drag(label)? {
            return Ok(false);
        }
        Ok(self.motion.take().is_some())
    }

    pub(crate) fn move_drag(&mut self, label: &str, hit: Option<Hit>) -> R<bool> {
        if !self.owns_drag(label)? {
            return Ok(false);
        }
        let Some(point) = hit.and_then(|hit| self.drag_motion(label, hit)) else {
            // A gap supersedes the owner's unsent edge. Otherwise the writer
            // or the next UP can replay it after the pointer left the picture.
            self.motion.take();
            return Ok(false);
        };
        // Use the same pending motion slot as local moves, so the source's UP
        // drains the final destination point before releasing the button.
        self.send_input(point)?;
        Ok(true)
    }
}
