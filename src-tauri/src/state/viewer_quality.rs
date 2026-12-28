use super::{
    ControlCommand, DesktopKind, QualityProfile, Session, ViewerMetricsDto, WireMessage,
    IDLE_QUEUE, R,
};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const RTT_TTL: Duration = Duration::from_secs(6);
const SLEEP_DELAY: Duration = Duration::from_secs(3);
const DOWN: [u32; 3] = [100, 170, 260];
const UP: [u32; 3] = [65, 120, 190];

const VIDEO_WINDOW: Duration = Duration::from_secs(2);
const VIDEO_MIN_SPAN: Duration = Duration::from_millis(500);
const VIDEO_STEP: Duration = Duration::from_millis(100);

#[derive(Clone, Copy)]
struct VideoTotals {
    at: Instant,
    frames: u64,
    bytes: u64,
}

// Each queue owns its own rolling counters. Keep one baseline per 100 ms
// at most, regardless of frame rate, and always include the latest picture.
#[derive(Default)]
pub(super) struct VideoRate {
    scope: (u64, u64, u64),
    latest: Option<VideoTotals>,
    anchors: [Option<VideoTotals>; 21],
    newest: usize,
}

impl VideoRate {
    pub(super) fn observe(&mut self, scope: (u64, u64, u64), at: Instant, bytes: usize) {
        let Some(mut total) = self.latest.filter(|last| {
            self.scope == scope
                && at
                    .checked_duration_since(last.at)
                    .is_some_and(|d| d < VIDEO_WINDOW)
        }) else {
            // The first arrival establishes time zero. Its transfer began
            // outside the measured interval, so exclude it from both sums.
            let start = VideoTotals {
                at,
                frames: 0,
                bytes: 0,
            };
            *self = Self {
                scope,
                latest: Some(start),
                ..Self::default()
            };
            self.anchors[0] = Some(start);
            return;
        };
        total.at = at;
        total.frames = total.frames.wrapping_add(1);
        total.bytes = total.bytes.wrapping_add(bytes as u64);
        self.latest = Some(total);
        if self.anchors[self.newest].is_some_and(|a| at.duration_since(a.at) >= VIDEO_STEP) {
            self.newest = (self.newest + 1) % self.anchors.len();
            self.anchors[self.newest] = Some(total);
        }
    }

    fn read(&self, scope: (u64, u64, u64), now: Instant) -> Option<(u32, u64)> {
        let end = self.latest?;
        if self.scope != scope || now.checked_duration_since(end.at)? >= VIDEO_WINDOW {
            return None;
        }
        let start = self
            .anchors
            .iter()
            .flatten()
            .filter(|a| end.at.duration_since(a.at) <= VIDEO_WINDOW)
            .min_by_key(|a| a.at)?;
        let span = end.at.duration_since(start.at);
        if span < VIDEO_MIN_SPAN {
            return None;
        }
        let ns = span.as_nanos();
        let per_second = |units: u128| (units * 1_000_000_000 + ns / 2) / ns;
        let frames = end.frames.wrapping_sub(start.frames) as u128;
        let bytes = end.bytes.wrapping_sub(start.bytes) as u128;
        Some((
            per_second(frames * 10).min(u32::MAX as u128) as u32,
            per_second(bytes * 8).min(u64::MAX as u128) as u64,
        ))
    }
}

#[derive(Default)]
struct Adaptive {
    level: usize,
    high: u8,
    low: u8,
}

impl Adaptive {
    fn clear_streak(&mut self) {
        self.high = 0;
        self.low = 0;
    }

    fn observe(&mut self, ms: u32) {
        if self.level < DOWN.len() && ms >= DOWN[self.level] {
            self.low = 0;
            self.high += 1;
            if self.high == 3 {
                self.level += 1;
                self.clear_streak();
            }
        } else if self.level > 0 && ms <= UP[self.level - 1] {
            self.high = 0;
            self.low += 1;
            if self.low == 4 {
                self.level -= 1;
                self.clear_streak();
            }
        } else {
            self.clear_streak();
        }
    }

    fn rate(&self, profile: QualityProfile, fps: u8) -> (QualityProfile, u8) {
        if profile != QualityProfile::Auto {
            return (profile, fps);
        }
        match self.level {
            0 => (profile, fps),
            1 => (QualityProfile::Balanced, fps.min(45)),
            2 => (QualityProfile::LowBandwidth, fps.min(30)),
            _ => (QualityProfile::LowBandwidth, fps.min(20)),
        }
    }
}

#[derive(Default)]
pub(super) struct ViewerQuality {
    video_generation: u64,
    minimized: HashSet<String>,
    all_since: Option<Instant>,
    savings_disabled: bool,
    rtt: Option<(Instant, u32)>,
    adaptive: Adaptive,
    sent: Option<(QualityProfile, u8)>,
    saving: bool,
    replay: bool,
    refresh: bool,
    restored_epoch: Option<u64>,
}

impl ViewerQuality {
    pub(super) fn asleep(&self) -> bool {
        self.saving
    }

    fn due(&self, now: Instant) -> bool {
        !self.savings_disabled
            && self
                .all_since
                .is_some_and(|start| now.saturating_duration_since(start) >= SLEEP_DELAY)
    }

    fn fresh_rtt(&self, now: Instant) -> Option<u32> {
        let (at, ms) = self.rtt?;
        (now.checked_duration_since(at)? < RTT_TTL).then_some(ms)
    }
}

impl Session {
    pub(super) fn reset_video_rates(&mut self) {
        let generation = &mut self.viewer_quality.video_generation;
        *generation = generation.wrapping_add(1);
    }

    fn current_monitor(&self, id: u32) -> bool {
        self.info.open_monitor_ids.contains(&id)
            && self.subscribed.contains(&id)
            && self.info.monitors.iter().any(|m| m.id == id)
    }

    pub(super) fn monitor_minimized(&self, id: u32) -> bool {
        !self.viewer_quality.minimized.is_empty()
            && self
                .owner(id)
                .is_some_and(|label| self.viewer_quality.minimized.contains(label))
    }

    pub(super) fn video_rate_scope(&self, id: u32) -> Option<(u64, u64, u64)> {
        let owner = self.owner(id)?;
        (self.viewer_media_ready()
            && self.info.display_state == "ready"
            && (self.info.active_desktop == DesktopKind::Default
                || (self.info.active_desktop == DesktopKind::Winlogon && self.winlogon_control))
            && self.current_monitor(id)
            && !self.viewer_quality.minimized.contains(owner))
        .then_some((
            self.display_epoch,
            self.desktop_generation,
            self.viewer_quality.video_generation,
        ))
    }

    pub(crate) fn viewer_metrics(&self, mid: Option<u32>, now: Instant) -> ViewerMetricsDto {
        let quality = &self.viewer_quality;
        let (queue, video) = mid
            .filter(|&id| self.current_monitor(id))
            .and_then(|id| {
                let stream = self.streams.get(&id)?.lock().ok()?;
                let video = self
                    .video_rate_scope(id)
                    .and_then(|scope| stream.video_rate.read(scope, now));
                // The consumer can pop a frame after the caller sampled its clock.
                let queue = stream
                    .last_pop
                    .filter(|last| now.saturating_duration_since(last.into_std()) <= IDLE_QUEUE)
                    .and(stream.percentiles_us);
                Some((queue, video))
            })
            .unwrap_or_default();
        let (effective_quality, effective_fps) = self.effective_rate();
        ViewerMetricsDto {
            rtt_ms: quality.fresh_rtt(now),
            video_fps_tenths: video.map(|v| v.0),
            video_bits_per_second: video.map(|v| v.1),
            queue_p50_us: queue.map(|q| q.0),
            queue_p95_us: queue.map(|q| q.1),
            effective_quality,
            effective_fps,
            power_saving: quality.saving,
        }
    }

    pub(crate) fn observe_viewer_rtt(&mut self, now: Instant, ms: u32) {
        if self.info.state != "connected" || ms == 0 {
            return;
        }
        let q = &mut self.viewer_quality;
        if q.rtt.is_some_and(|(last, _)| now < last) {
            return;
        }
        if q.fresh_rtt(now).is_none() {
            q.adaptive.clear_streak();
        }
        q.rtt = Some((now, ms));
        if self.info.quality == QualityProfile::Auto {
            q.adaptive.observe(ms);
            self.sync_viewer_quality(now);
        }
    }

    pub(crate) fn reset_viewer_link(&mut self) {
        self.reset_video_rates();
        let q = &mut self.viewer_quality;
        q.rtt = None;
        q.adaptive = Adaptive::default();
        q.sent = None;
        q.saving = false;
        q.refresh = false;
        q.replay = false;
        q.restored_epoch = None;
    }

    pub(crate) fn configure_viewer_savings(&mut self, enabled: bool) {
        self.viewer_quality.savings_disabled = !enabled;
        self.sync_viewer_quality(Instant::now());
    }

    pub(crate) fn window_minimized(&mut self, label: &str, minimized: bool) {
        self.window_minimized_at(label, minimized, Instant::now());
    }

    pub(crate) fn window_minimized_at(&mut self, label: &str, minimized: bool, now: Instant) {
        if !self.window_monitors.contains_key(label) {
            return;
        }
        let set = &mut self.viewer_quality.minimized;
        if minimized {
            if set.contains(label) {
                return;
            }
            set.insert(label.to_owned());
        } else if !set.remove(label) {
            return;
        }
        for mid in &self.window_monitors[label] {
            if let Some(Ok(mut queue)) = self.streams.get(mid).map(|q| q.lock()) {
                if minimized {
                    queue.video_rate = VideoRate::default();
                    // The renderer also frees the last displayed baseline,
                    // even if it had already consumed the entire queue.
                    queue.discard();
                } else {
                    // The first restored keyframe can arrive before the first poll.
                    queue.last_polled = tokio::time::Instant::now();
                }
            }
        }
        self.visibility_changed(now);
        if !minimized {
            self.retry_stream_keyframes(super::pressure());
        }
    }

    // Called just before install_windows, which prunes and evaluates this set.
    pub(crate) fn replace_viewer_visibility(&mut self, from: &str, to: &str) {
        let set = &mut self.viewer_quality.minimized;
        if set.remove(from) {
            set.insert(to.to_owned());
        } else {
            set.remove(to);
        }
    }

    pub(crate) fn windows_changed(&mut self) {
        self.viewer_quality
            .minimized
            .retain(|label| self.window_monitors.contains_key(label));
        self.visibility_changed(Instant::now());
    }

    fn visibility_changed(&mut self, now: Instant) {
        let q = &mut self.viewer_quality;
        // Missing observations (including windows under construction) count as visible.
        if !self.window_monitors.is_empty()
            && self.window_monitors.keys().all(|l| q.minimized.contains(l))
        {
            q.all_since.get_or_insert(now);
        } else {
            q.all_since = None;
        }
        self.sync_viewer_quality(now);
    }

    fn effective_rate(&self) -> (QualityProfile, u8) {
        self.viewer_quality
            .sent
            .unwrap_or((self.info.quality, self.info.target_fps))
    }

    // Only the user command path changes the selection. Commit the filter reset
    // after the bounded send so a rejected command leaves Auto intact.
    pub(super) fn send_quality(&mut self, profile: QualityProfile, fps: u8) -> R<()> {
        let saving = self.viewer_quality.due(Instant::now());
        self.enqueue_rate(profile, if saving { 1 } else { fps }, saving)?;
        self.viewer_quality.adaptive = Adaptive::default();
        Ok(())
    }

    fn desired_rate(&self, now: Instant) -> (QualityProfile, u8, bool) {
        let q = &self.viewer_quality;
        let saving = q.due(now);
        let (profile, fps) = q.adaptive.rate(self.info.quality, self.info.target_fps);
        (profile, if saving { 1 } else { fps }, saving)
    }

    pub(crate) fn replay_quality(&mut self, permit: super::mpsc::OwnedPermit<WireMessage>) {
        let (profile, target_fps, saving) = self.desired_rate(Instant::now());
        permit.send(WireMessage::SessionControl(ControlCommand::SetQuality {
            profile,
            target_fps,
        }));
        self.record_rate(profile, target_fps, saving);
    }

    fn enqueue_rate(&mut self, profile: QualityProfile, target_fps: u8, saving: bool) -> R<()> {
        self.send(WireMessage::SessionControl(ControlCommand::SetQuality {
            profile,
            target_fps,
        }))?;
        self.record_rate(profile, target_fps, saving);
        Ok(())
    }

    fn record_rate(&mut self, profile: QualityProfile, target_fps: u8, saving: bool) {
        let q = &mut self.viewer_quality;
        q.sent = Some((profile, target_fps));
        q.refresh |= q.saving && !saving;
        q.saving = saving;
        q.replay = false;
    }

    pub(crate) fn resume_quality(&mut self, restored_subscription: bool) {
        if restored_subscription {
            let q = &mut self.viewer_quality;
            // A privacy-only reconnect can advance the epoch without a barrier.
            // Subscription success permits media only, never input or an ACK.
            q.restored_epoch = Some(self.display_epoch);
            q.refresh = true;
            q.replay = true;
        }
        self.sync_viewer_quality(Instant::now());
    }

    pub(super) fn viewer_media_ready(&self) -> bool {
        self.info.state == "connected"
            && !self.info.privacy_paused
            && !self.desktop_held.get()
            && !self.restore_subscription
            && (self.display_acked_epoch >= self.display_epoch
                || self.viewer_quality.restored_epoch == Some(self.display_epoch)
                || !crate::viewer::tells_desktop(self))
    }

    fn sync_viewer_quality(&mut self, now: Instant) {
        if self.window_monitors.is_empty() || !self.viewer_media_ready() {
            return;
        }
        let q = &self.viewer_quality;
        let (profile, fps, saving) = self.desired_rate(now);
        if (q.replay || saving != q.saving || (profile, fps) != self.effective_rate())
            && self.enqueue_rate(profile, fps, saving).is_err()
        {
            return;
        }
        if !saving
            && self.viewer_quality.refresh
            && self
                .send(WireMessage::SessionControl(ControlCommand::RequestKeyframe))
                .is_ok()
        {
            self.viewer_quality.refresh = false;
            // One global request also covers queues waiting for a new base.
            let sent = tokio::time::Instant::now();
            for &mid in &self.subscribed {
                if self
                    .streams
                    .get(&mid)
                    .is_some_and(|queue| queue.lock().is_ok_and(|s| s.waiting.is_some()))
                {
                    self.last_request.insert(mid, sent);
                }
            }
        }
    }

    pub fn retry_keyframe(&mut self) {
        self.retry_keyframe_at(Instant::now());
    }

    pub(crate) fn retry_keyframe_at(&mut self, now: Instant) {
        self.sync_viewer_quality(now);
        self.retry_stream_keyframes(super::pressure());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_video_rate_interval_and_clock_boundaries() {
        let mut rate = VideoRate::default();
        let scope = (1, 2, 3);
        let start = Instant::now();
        let tick = Duration::from_micros(1);
        let end = start + Duration::from_millis(500);
        assert_eq!(rate.read(scope, start), None);
        rate.observe(scope, start, 9000);
        rate.observe(scope, start, 100);
        assert_eq!(rate.read(scope, start), None);
        rate.observe(scope, end - tick, 200);
        assert_eq!(rate.read(scope, end - tick), None);
        rate.observe(scope, end, 300);
        assert_eq!(rate.read(scope, end), Some((60, 9600)));
        assert_eq!(rate.read(scope, end - tick), None);
        assert_eq!(rate.read((2, 2, 3), end), None);
        rate.observe(scope, start, 500);
        assert_eq!(rate.read(scope, end), None);
    }

    #[test]
    fn viewer_video_rate_rolls_at_high_fps_and_restarts_at_one_fps() {
        let mut rate = VideoRate::default();
        let scope = (1, 2, 3);
        let start = Instant::now();
        for i in 0..=800 {
            let at = start + Duration::from_millis(i * 5);
            rate.observe(scope, at, if i <= 400 { 8000 } else { 250 });
        }
        let end = start + Duration::from_secs(4);
        assert_eq!(rate.read(scope, end), Some((2000, 400_000)));
        let idle = end + Duration::from_secs(2);
        let before = idle - Duration::from_micros(1);
        assert_eq!(rate.read(scope, before), Some((2000, 400_000)));
        assert_eq!(rate.read(scope, idle), None);
        rate.observe(scope, idle, 9000);
        assert_eq!(rate.read(scope, idle), None);
        for i in 1..=4 {
            let at = idle + Duration::from_secs(i);
            rate.observe(scope, at, 125);
            assert_eq!(rate.read(scope, at), Some((10, 1000)));
        }
    }

    #[test]
    fn viewer_metrics_keeps_a_concurrent_pop_until_idle() {
        let mut s = crate::transport::test_session();
        let mid = s.info.active_monitor_id;
        s.info.open_monitor_ids = vec![mid];
        let now = Instant::now();
        let last = now + Duration::from_micros(3);
        {
            let mut stream = s.streams.entry(mid).or_default().lock().unwrap();
            stream.last_pop = Some(last.into());
            stream.percentiles_us = Some((12, 34));
        }
        let metrics = s.viewer_metrics(Some(mid), now);
        assert_eq!(metrics.queue_p50_us, Some(12));
        assert_eq!(metrics.queue_p95_us, Some(34));
        let expired = s.viewer_metrics(Some(mid), last + IDLE_QUEUE + Duration::from_micros(1));
        assert_eq!(expired.queue_p50_us, None);
        assert_eq!(expired.queue_p95_us, None);
    }
}
