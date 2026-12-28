//! Viewer-side video codec wiring for `videoHevc` sessions.
//!
//! - `VideoCodecFeedback` reports are downgrade requests and are never lost: when
//!   the outbound limiter refuses one, the newest report per monitor is kept and
//!   re-sent once `outbound_retry_after` has elapsed (or a send failed).
//! - `SetVideoCodec` and `VideoCodecFeedback` are media-only messages. They are
//!   accepted on view-only, privacy-paused and desktop-held sessions, but never
//!   change `view_only`, input ownership or any other permission.
//! - The applied preference and the HEVC lock-out are kept in
//!   [`SessionInfoDto`] so they survive `SessionResume` and reach every window.
use super::{AppState, Session, SessionInfoDto, R};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{
    is_valid_feedback_codec, preference_permits_hevc, CodecFailReason, ControlCommand,
    PreferenceOutcome, VideoCodec, VideoCodecFeedbackLimiter, VideoCodecPreference, WireMessage,
    EXT_VIDEO_HEVC, MAX_CODEC_REPROMOTIONS_PER_SESSION,
};

const RETRY_LIMIT: &str = "[td:codec.retryLimit] HEVC retry limit reached";
const COOLDOWN: &str = "[td:codec.cooldown] Wait before switching back to HEVC";
const NOT_NEGOTIATED: &str = "Host does not advertise videoHevc";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingReport {
    failed_codec: VideoCodec,
    reason: CodecFailReason,
    last_good_seq: u64,
}

impl PendingReport {
    fn message(self, monitor_id: u32) -> WireMessage {
        WireMessage::VideoCodecFeedback {
            monitor_id,
            failed_codec: self.failed_codec,
            reason: self.reason,
            last_good_seq: self.last_good_seq,
        }
    }

    fn from_message(message: &WireMessage) -> Option<(u32, Self)> {
        match *message {
            WireMessage::VideoCodecFeedback {
                monitor_id,
                failed_codec,
                reason,
                last_good_seq,
            } => Some((
                monitor_id,
                Self {
                    failed_codec,
                    reason,
                    last_good_seq,
                },
            )),
            _ => None,
        }
    }
}

/// Outbound coalescing for `VideoCodecFeedback` that never drops a downgrade.
#[derive(Debug, Default)]
pub(crate) struct CodecFeedbackOutbox {
    limiter: VideoCodecFeedbackLimiter,
    pending: BTreeMap<u32, PendingReport>,
    last_hevc_reason: Option<CodecFailReason>,
    /// The viewer failed to decode HEVC, and the host was not told since to change the whole
    /// session. A report speaks for one monitor only, and the viewer shows no HEVC on any.
    codec_owed: bool,
}

impl CodecFeedbackOutbox {
    /// Records the newest report for `monitor_id`. Returns the message to send
    /// now, or `None` when the limiter deferred it (kept for [`Self::poll`]).
    pub(crate) fn report(
        &mut self,
        now: Instant,
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
        last_good_seq: u64,
    ) -> Option<WireMessage> {
        self.pending.insert(
            monitor_id,
            PendingReport {
                failed_codec,
                reason,
                last_good_seq,
            },
        );
        self.release(now, monitor_id)
    }

    fn release(&mut self, now: Instant, monitor_id: u32) -> Option<WireMessage> {
        if !self.pending.contains_key(&monitor_id)
            || !self.limiter.allow_outbound_at(now, monitor_id)
        {
            return None;
        }
        self.pending
            .remove(&monitor_id)
            .map(|report| report.message(monitor_id))
    }

    /// Releases every retained report whose per-monitor window has elapsed.
    pub(crate) fn poll(&mut self, now: Instant) -> Vec<WireMessage> {
        let due: Vec<u32> = self.pending.keys().copied().collect();
        due.into_iter()
            .filter_map(|monitor_id| self.release(now, monitor_id))
            .collect()
    }

    /// Puts back a released report whose send failed, unless a newer report
    /// for the same monitor arrived meanwhile.
    pub(crate) fn requeue(&mut self, message: &WireMessage) {
        if let Some((monitor_id, report)) = PendingReport::from_message(message) {
            self.pending.entry(monitor_id).or_insert(report);
        }
    }

    /// Time until the earliest retained report may be sent.
    pub(crate) fn retry_after(&self, now: Instant) -> Option<Duration> {
        self.pending
            .keys()
            .map(|id| {
                self.limiter
                    .outbound_retry_after(now, *id)
                    .unwrap_or(Duration::ZERO)
            })
            .min()
    }

    /// A manual retry must follow every HEVC downgrade on this transport.
    fn hevc_retry_after(&self, now: Instant) -> Option<Duration> {
        self.pending
            .iter()
            .filter(|(_, report)| report.failed_codec == VideoCodec::HevcAnnexB)
            .map(|(id, _)| {
                self.limiter
                    .outbound_retry_after(now, *id)
                    .unwrap_or_default()
            })
            .max()
    }

    /// A `SetVideoCodec` is on its way to the host.
    pub(crate) fn codec_sent(&mut self) {
        self.codec_owed = false;
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn clear(&mut self) {
        self.pending.clear();
        self.codec_owed = false;
        // Resume replays H.264. A new host process may know nothing about
        // the failure. Keep its reason, never the old monitor ID or sequence.
        let mut state = self.limiter.resume_state();
        state.viewer_retry_pending = false;
        self.limiter = VideoCodecFeedbackLimiter::from_resume_state(state, Instant::now());
    }
}

/// Codec state to install after a successful `SessionResume`, plus the
/// command that replays it to the host.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResumedCodec {
    pub preference: VideoCodecPreference,
    pub hevc_locked: bool,
    pub replay: Option<WireMessage>,
}

/// If `videoHevc` survives the resume, the preference (or the lock as
/// `SetVideoCodec(H264)`) is replayed. If it shrank away, the session is pinned
/// to H.264. Sessions that never negotiated HEVC are left untouched.
pub(crate) fn resumed_codec(old: &SessionInfoDto, hevc_kept: bool) -> ResumedCodec {
    let had_hevc = crate::transport::hevc_negotiated(&old.capabilities);
    if hevc_kept {
        let preference = if old.hevc_locked {
            VideoCodecPreference::H264
        } else {
            old.video_codec_preference
        };
        return ResumedCodec {
            preference: old.video_codec_preference,
            hevc_locked: old.hevc_locked,
            replay: Some(WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference,
            })),
        };
    }
    if had_hevc {
        return ResumedCodec {
            preference: VideoCodecPreference::H264,
            hevc_locked: true,
            replay: None,
        };
    }
    ResumedCodec {
        preference: old.video_codec_preference,
        hevc_locked: old.hevc_locked,
        replay: None,
    }
}

impl Session {
    pub(crate) fn hevc_negotiated(&self) -> bool {
        self.info.capabilities.iter().any(|c| c == EXT_VIDEO_HEVC)
    }

    fn codec_ready(&self) -> R<()> {
        if self.info.is_host || self.info.state != "connected" {
            return Err("Session unavailable".into());
        }
        if !self.hevc_negotiated() {
            return Err(NOT_NEGOTIATED.into());
        }
        Ok(())
    }

    fn send_codec(&mut self, message: WireMessage) -> bool {
        match self.send(message.clone()) {
            Ok(()) => true,
            Err(_) => {
                self.codec_feedback.requeue(&message);
                false
            }
        }
    }

    /// Reports a decoder failure. Returns `true` when sent immediately and
    /// `false` when retained for retry. HEVC failures latch the session lock.
    pub(crate) fn report_codec_fallback(
        &mut self,
        now: Instant,
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
        last_good_seq: u64,
    ) -> R<bool> {
        self.codec_ready()?;
        if !is_valid_feedback_codec(failed_codec, true) {
            return Err("Invalid codec feedback".into());
        }
        if !self.info.monitors.iter().any(|m| m.id == monitor_id) {
            return Err("Unknown monitor".into());
        }
        if failed_codec == VideoCodec::HevcAnnexB {
            self.info.hevc_locked = true;
            self.codec_feedback.last_hevc_reason = Some(reason);
            self.codec_feedback.limiter.note_viewer_hevc_failure();
            // From here on, and not only when sending it fails: the page asks for H.264 at the
            // same time, and that can come first.
            if self.info.video_codec_preference != VideoCodecPreference::H264 {
                self.codec_feedback.codec_owed = true;
            }
        }
        Ok(
            match self
                .codec_feedback
                .report(now, monitor_id, failed_codec, reason, last_good_seq)
            {
                Some(message) => self.send_codec(message),
                None => false,
            },
        )
    }

    /// Re-sends retained downgrade reports whose outbound window elapsed.
    pub(crate) fn flush_codec_feedback(&mut self, now: Instant) {
        if self.codec_ready().is_ok() && self.flush_reports(now) && self.codec_feedback.codec_owed {
            let _ = self.apply_video_codec(VideoCodecPreference::H264);
        }
    }

    /// Returns `false` if one could not be sent.
    fn flush_reports(&mut self, now: Instant) -> bool {
        let mut delivering = true;
        for message in self.codec_feedback.poll(now) {
            if delivering {
                delivering = self.send_codec(message);
            } else {
                self.codec_feedback.requeue(&message);
            }
        }
        delivering
    }

    /// Only an explicit request can clear a viewer fallback. SessionResume
    /// replays H.264 directly and never calls this method.
    pub(crate) fn apply_video_codec(&mut self, preference: VideoCodecPreference) -> R<()> {
        self.codec_ready()?;
        let now = Instant::now();
        let retry = self.info.hevc_locked && preference_permits_hevc(preference);
        if retry {
            if self.codec_feedback.limiter.repromotions() >= MAX_CODEC_REPROMOTIONS_PER_SESSION {
                return Err(RETRY_LIMIT.into());
            }
            // Re-establish the viewer fallback context on a replaced socket
            // before upgrading, including after a fresh remembered-device login.
            let policy = self.codec_feedback.limiter.resume_state();
            if let Some(reason) = self
                .codec_feedback
                .last_hevc_reason
                .filter(|_| !policy.viewer_retry_pending)
            {
                self.report_codec_fallback(
                    now,
                    self.info.active_monitor_id,
                    VideoCodec::HevcAnnexB,
                    reason,
                    0,
                )?;
            }
            self.flush_reports(now);
            if self.codec_feedback.hevc_retry_after(now).is_some() {
                return Err("Session busy".into());
            }
        }
        // There is no wire acknowledgement. Mirror the host limit and commit
        // the local preference and retry budget only once the send succeeds.
        let mut limiter = self.codec_feedback.limiter.clone();
        if retry {
            limiter.note_viewer_hevc_failure();
        }
        if limiter.apply_preference_at(now, preference) == PreferenceOutcome::Refused {
            let exhausted = limiter.repromotions() >= MAX_CODEC_REPROMOTIONS_PER_SESSION;
            return Err(if exhausted { RETRY_LIMIT } else { COOLDOWN }.into());
        }
        self.send(WireMessage::SessionControl(ControlCommand::SetVideoCodec {
            preference,
        }))?;
        self.codec_feedback.codec_sent();
        self.codec_feedback.limiter = limiter;
        self.info.video_codec_preference = preference;
        if retry {
            self.info.hevc_locked = false;
            self.codec_feedback.last_hevc_reason = None;
        }
        Ok(())
    }
}

impl AppState {
    /// Wait at most one per-monitor feedback interval, without holding the
    /// session lock. Recheck the session and sender before committing.
    pub(crate) async fn set_video_codec_explicit(
        &self,
        id: &str,
        preference: VideoCodecPreference,
    ) -> R<SessionInfoDto> {
        let delay = {
            let state = self.lock()?;
            let session = state.viewer(id)?;
            if session.info.hevc_locked && preference_permits_hevc(preference) {
                session.codec_feedback.hevc_retry_after(Instant::now())
            } else {
                None
            }
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        self.set_video_codec(id, preference)
    }

    pub(crate) fn set_video_codec(
        &self,
        id: &str,
        preference: VideoCodecPreference,
    ) -> R<SessionInfoDto> {
        let mut state = self.lock()?;
        let session = state.session(id)?;
        session.apply_video_codec(preference)?;
        Ok(session.info.clone())
    }

    pub(crate) fn report_video_codec_fallback(
        &self,
        id: &str,
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
        last_good_seq: u64,
    ) -> R<(bool, SessionInfoDto)> {
        let mut state = self.lock()?;
        let session = state.session(id)?;
        let sent = session.report_codec_fallback(
            Instant::now(),
            monitor_id,
            failed_codec,
            reason,
            last_good_seq,
        )?;
        Ok((sent, session.info.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tailnet_desk_protocol::{EXT_DESKTOP_STATE, FEEDBACK_MIN_INTERVAL_PER_MONITOR};
    use tokio::sync::mpsc;

    fn hevc_session(view_only: bool) -> (Session, mpsc::Receiver<WireMessage>) {
        let mut session = crate::transport::test_session();
        session.info.capabilities.push(EXT_VIDEO_HEVC.into());
        session.info.view_only = view_only;
        let (tx, rx) = mpsc::channel(16);
        session.sender = Some(tx);
        (session, rx)
    }

    fn drain(rx: &mut mpsc::Receiver<WireMessage>) -> Vec<WireMessage> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn feedback(monitor_id: u32, codec: VideoCodec, seq: u64) -> WireMessage {
        WireMessage::VideoCodecFeedback {
            monitor_id,
            failed_codec: codec,
            reason: CodecFailReason::DecodeError,
            last_good_seq: seq,
        }
    }

    #[test]
    fn outbox_defers_instead_of_dropping_and_releases_newest_after_window() {
        let mut outbox = CodecFeedbackOutbox::default();
        let t0 = Instant::now();
        let hevc = VideoCodec::HevcAnnexB;
        let fail = CodecFailReason::DecodeError;
        assert_eq!(
            outbox.report(t0, 0, hevc, fail, 1),
            Some(feedback(0, hevc, 1))
        );
        // Inside the window: retained, not lost; the newest report wins.
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(outbox.report(t1, 0, hevc, fail, 2), None);
        assert_eq!(outbox.report(t1, 0, VideoCodec::H264AnnexB, fail, 3), None);
        // Another monitor is independent.
        assert_eq!(
            outbox.report(t1, 1, hevc, fail, 9),
            Some(feedback(1, hevc, 9))
        );
        assert_eq!(outbox.pending_len(), 1);
        assert_eq!(
            outbox.retry_after(t1),
            Some(FEEDBACK_MIN_INTERVAL_PER_MONITOR - Duration::from_millis(100))
        );
        assert!(outbox.poll(t0 + Duration::from_millis(500)).is_empty());
        assert_eq!(
            outbox.poll(t0 + FEEDBACK_MIN_INTERVAL_PER_MONITOR),
            vec![feedback(0, VideoCodec::H264AnnexB, 3)]
        );
        assert_eq!(outbox.pending_len(), 0);
        assert_eq!(outbox.retry_after(t1), None);
        // A failed send is requeued, but never overwrites a newer report.
        outbox.requeue(&feedback(4, hevc, 5));
        outbox.requeue(&feedback(4, hevc, 1));
        assert_eq!(outbox.pending_len(), 1);
        assert_eq!(outbox.poll(t1), vec![feedback(4, hevc, 5)]);
    }

    #[test]
    fn session_retries_deferred_and_busy_downgrades_until_delivered() {
        let (mut s, mut rx) = hevc_session(false);
        let t0 = Instant::now();
        let mid = s.info.active_monitor_id;
        let hevc = VideoCodec::HevcAnnexB;
        let fail = CodecFailReason::DecodeError;
        assert!(s.report_codec_fallback(t0, mid, hevc, fail, 7).unwrap());
        assert!(s.info.hevc_locked);
        assert!(!s.report_codec_fallback(t0, mid, hevc, fail, 8).unwrap());
        s.apply_video_codec(VideoCodecPreference::H264).unwrap();
        let h264 = set(VideoCodecPreference::H264);
        assert_eq!(drain(&mut rx), vec![feedback(mid, hevc, 7), h264]);
        s.flush_codec_feedback(t0 + Duration::from_millis(400));
        assert!(drain(&mut rx).is_empty());
        // A full queue at retry time keeps the report for the next tick.
        let (tx, mut busy) = mpsc::channel(1);
        tx.try_send(WireMessage::Pong { timestamp_ms: 0 }).unwrap();
        s.sender = Some(tx);
        let t1 = t0 + FEEDBACK_MIN_INTERVAL_PER_MONITOR;
        s.flush_codec_feedback(t1);
        assert_eq!(s.codec_feedback.pending_len(), 1);
        busy.try_recv().unwrap();
        s.flush_codec_feedback(t1 + FEEDBACK_MIN_INTERVAL_PER_MONITOR);
        assert_eq!(busy.try_recv().unwrap(), feedback(mid, hevc, 8));
        assert_eq!(s.codec_feedback.pending_len(), 0);
        // Reconnecting clears per-monitor reports; the lock itself persists.
        s.report_codec_fallback(t1, mid, hevc, fail, 9).unwrap();
        s.suspend_viewer(1);
        assert_eq!(s.codec_feedback.pending_len(), 0);
        assert!(s.info.hevc_locked);
    }

    /// Monitor 1 cannot decode HEVC while the queue is full. The host heard only of that
    /// monitor and went on with HEVC on the other one, whose pictures the viewer drops.
    #[test]
    fn a_change_to_h264_that_was_lost_follows_the_report() {
        use VideoCodecPreference::{Auto, H264};
        let hevc = VideoCodec::HevcAnnexB;
        let fail = |s: &mut Session, now| {
            let mid = s.info.active_monitor_id;
            let reason = CodecFailReason::DecodeError;
            s.report_codec_fallback(now, mid, hevc, reason, 7).unwrap()
        };
        let busy = || {
            let (mut s, _) = hevc_session(false);
            let (tx, rx) = mpsc::channel(4);
            for _ in 0..4 {
                tx.try_send(WireMessage::Pong { timestamp_ms: 0 }).unwrap();
            }
            s.sender = Some(tx);
            (s, rx)
        };
        let now = Instant::now();
        let later = now + FEEDBACK_MIN_INTERVAL_PER_MONITOR;

        let (mut s, mut rx) = busy();
        let mid = s.info.active_monitor_id;
        assert!(!fail(&mut s, now));
        assert!(s.apply_video_codec(H264).is_err());
        s.flush_codec_feedback(later);
        assert_eq!(s.info.video_codec_preference, Auto);
        drain(&mut rx);
        s.flush_codec_feedback(later + FEEDBACK_MIN_INTERVAL_PER_MONITOR);
        assert_eq!(drain(&mut rx), [feedback(mid, hevc, 7), set(H264)]);
        assert_eq!(s.info.video_codec_preference, H264);
        assert!(s.info.hevc_locked);
        s.flush_codec_feedback(later + FEEDBACK_MIN_INTERVAL_PER_MONITOR * 2);
        assert_eq!(drain(&mut rx), []);

        // Without a failure the user hears of it and can choose again.
        let (mut s, mut rx) = busy();
        assert!(s.apply_video_codec(H264).is_err());
        drain(&mut rx);
        s.flush_codec_feedback(later);
        assert_eq!(drain(&mut rx), []);

        // A resume replays the lock itself.
        let (mut s, mut rx) = busy();
        fail(&mut s, now);
        assert!(s.apply_video_codec(H264).is_err());
        s.codec_feedback.clear();
        drain(&mut rx);
        s.flush_codec_feedback(later);
        assert_eq!(drain(&mut rx), []);
    }

    /// The page reports the failure and asks for H.264 at the same time.
    #[test]
    fn the_whole_session_changes_once_after_a_failure_in_every_order() {
        use VideoCodecPreference::{Hevc, H264};
        let hevc = VideoCodec::HevcAnnexB;
        let started = Instant::now() - FEEDBACK_MIN_INTERVAL_PER_MONITOR;
        let later = started + FEEDBACK_MIN_INTERVAL_PER_MONITOR * 4;
        // `room` for so many messages.
        let session = |room: usize| {
            let (mut s, _) = hevc_session(false);
            let (tx, rx) = mpsc::channel(4);
            for _ in room..4 {
                tx.try_send(WireMessage::Pong { timestamp_ms: 0 }).unwrap();
            }
            s.sender = Some(tx);
            (s, rx)
        };
        let report = |s: &mut Session| {
            let mid = s.info.active_monitor_id;
            let reason = CodecFailReason::DecodeError;
            s.report_codec_fallback(started, mid, hevc, reason, 7)
                .unwrap()
        };
        let pong = |m: &WireMessage| matches!(m, WireMessage::Pong { .. });
        let sent = |rx: &mut _| -> Vec<_> { drain(rx).into_iter().filter(|m| !pong(m)).collect() };
        for room in 0..=4 {
            for report_first in [true, false] {
                let (mut s, mut rx) = session(room);
                let failed = feedback(s.info.active_monitor_id, hevc, 7);
                if report_first {
                    report(&mut s);
                }
                let _ = s.apply_video_codec(H264);
                if !report_first {
                    report(&mut s);
                }
                let mut all = sent(&mut rx);
                for i in 0..3 {
                    s.flush_codec_feedback(later + FEEDBACK_MIN_INTERVAL_PER_MONITOR * i);
                    all.extend(sent(&mut rx));
                }
                let count = |m: &WireMessage| all.iter().filter(|sent| *sent == m).count();
                let what = format!("{room} {report_first} {all:?}");
                assert_eq!((count(&failed), count(&set(H264))), (1, 1), "{what}");
                assert_eq!(all.len(), 2, "{what}");
                assert_eq!(s.info.video_codec_preference, H264);
            }
        }

        // The report was sent and the change was not, and then the user's HEVC was not either.
        let (mut s, mut rx) = session(1);
        assert!(report(&mut s));
        assert!(s.apply_video_codec(H264).is_err());
        assert!(s.apply_video_codec(Hevc).is_err());
        assert_eq!(sent(&mut rx).len(), 1);
        s.flush_codec_feedback(later);
        assert_eq!(sent(&mut rx), [set(H264)]);

        // The user's HEVC takes its place, with the report before it.
        let (mut s, mut rx) = session(0);
        assert!(!report(&mut s));
        assert!(s.apply_video_codec(H264).is_err());
        sent(&mut rx);
        s.apply_video_codec(Hevc).unwrap();
        s.flush_codec_feedback(later);
        let failed = feedback(s.info.active_monitor_id, hevc, 7);
        assert_eq!(sent(&mut rx), [failed, set(Hevc)]);

        // Nobody asks for H.264, as with a page that is closed too early.
        let (mut s, mut rx) = session(4);
        assert!(report(&mut s));
        s.flush_codec_feedback(later);
        assert_eq!(sent(&mut rx)[1..], [set(H264)]);
    }

    #[test]
    fn codec_messages_require_videohevc_and_valid_input() {
        let mut s = crate::transport::test_session();
        let (tx, mut rx) = mpsc::channel(4);
        s.sender = Some(tx);
        let now = Instant::now();
        let mid = s.info.active_monitor_id;
        for result in [
            s.apply_video_codec(VideoCodecPreference::H264),
            s.report_codec_fallback(
                now,
                mid,
                VideoCodec::HevcAnnexB,
                CodecFailReason::Timeout,
                1,
            )
            .map(|_| ()),
        ] {
            assert_eq!(result.unwrap_err(), NOT_NEGOTIATED);
        }
        s.flush_codec_feedback(now);
        assert!(drain(&mut rx).is_empty());
        let (mut s, mut rx) = hevc_session(false);
        for codec in [VideoCodec::DirtyRectBgraRaw, VideoCodec::DirtyRectBgraZlib] {
            assert!(s
                .report_codec_fallback(now, mid, codec, CodecFailReason::Timeout, 1)
                .is_err());
        }
        assert!(s
            .report_codec_fallback(now, 99, VideoCodec::H264AnnexB, CodecFailReason::Timeout, 1)
            .is_err());
        assert!(drain(&mut rx).is_empty());
        assert!(!s.info.hevc_locked);
    }

    #[test]
    fn manual_retry_unlocks_only_after_a_successful_send_and_respects_the_budget() {
        use VideoCodecPreference::{Auto, Hevc, H264};
        let (mut s, mut rx) = hevc_session(true);
        let mid = s.info.active_monitor_id;
        let t = Instant::now();
        for (i, preference) in [Auto, Hevc, Auto, Hevc].into_iter().enumerate() {
            let now = t + FEEDBACK_MIN_INTERVAL_PER_MONITOR * i as u32;
            let codec = VideoCodec::HevcAnnexB;
            let reason = CodecFailReason::DecodeError;
            assert!(s.report_codec_fallback(now, mid, codec, reason, 1).unwrap());
            s.apply_video_codec(H264).unwrap();
            assert!(s.info.hevc_locked);
            assert_eq!(rx.try_recv().unwrap(), feedback(mid, codec, 1));
            assert_eq!(rx.try_recv().unwrap(), set(H264));
            if i == MAX_CODEC_REPROMOTIONS_PER_SESSION as usize {
                assert_eq!(s.apply_video_codec(preference).unwrap_err(), RETRY_LIMIT);
                assert!(s.info.hevc_locked);
                assert_eq!(s.info.video_codec_preference, H264);
                assert!(drain(&mut rx).is_empty());
                break;
            }
            let sender = s.sender.take();
            assert!(s.apply_video_codec(preference).is_err());
            assert!(s.info.hevc_locked);
            assert_eq!(s.info.video_codec_preference, H264);
            assert_eq!(s.codec_feedback.limiter.repromotions(), i as u32);
            s.sender = sender;
            s.apply_video_codec(preference).unwrap();
            assert!(!s.info.hevc_locked);
            assert_eq!(s.info.video_codec_preference, preference);
            assert!(s.info.view_only && !s.allows_input());
            assert_eq!(drain(&mut rx), vec![set(preference)]);
        }
    }

    fn set(preference: VideoCodecPreference) -> WireMessage {
        WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference })
    }

    #[test]
    fn a_normal_h264_selection_keeps_the_repromotion_cooldown() {
        let (mut s, mut rx) = hevc_session(false);
        s.apply_video_codec(VideoCodecPreference::H264).unwrap();
        for preference in [VideoCodecPreference::Auto, VideoCodecPreference::Hevc] {
            assert_eq!(s.apply_video_codec(preference).unwrap_err(), COOLDOWN);
        }
        assert_eq!(s.info.video_codec_preference, VideoCodecPreference::H264);
        assert_eq!(drain(&mut rx), vec![set(VideoCodecPreference::H264)]);
    }

    #[tokio::test]
    async fn manual_retry_waits_for_the_last_deferred_downgrade_then_unlocks() {
        use VideoCodecPreference::{Auto, Hevc, H264};
        let state = AppState::default();
        let (mut s, mut rx) = hevc_session(false);
        let t = Instant::now();
        let mid = s.info.active_monitor_id;
        let hevc = VideoCodec::HevcAnnexB;
        let fail = CodecFailReason::DecodeError;
        assert!(s.report_codec_fallback(t, mid, hevc, fail, 1).unwrap());
        s.apply_video_codec(H264).unwrap();
        s.apply_video_codec(Auto).unwrap();
        assert!(!s.report_codec_fallback(t, mid, hevc, fail, 2).unwrap());
        s.apply_video_codec(H264).unwrap();
        assert_eq!(s.codec_feedback.pending_len(), 1);
        state.lock().unwrap().viewers.insert("viewer".into(), s);
        let info = tokio::time::timeout(
            Duration::from_secs(3),
            state.set_video_codec_explicit("viewer", Hevc),
        )
        .await
        .expect("manual retry must not hang")
        .unwrap();
        assert!(!info.hevc_locked);
        assert_eq!(info.video_codec_preference, Hevc);
        assert_eq!(
            drain(&mut rx),
            vec![
                feedback(mid, hevc, 1),
                set(H264),
                set(Auto),
                set(H264),
                feedback(mid, hevc, 2),
                set(Hevc),
            ]
        );
        let mut inner = state.lock().unwrap();
        let s = inner.session("viewer").unwrap();
        s.flush_codec_feedback(t + Duration::from_secs(10));
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn retry_after_a_replaced_socket_replays_the_failure_with_a_fresh_monitor() {
        let (mut s, _) = hevc_session(false);
        let old = s.info.active_monitor_id;
        s.report_codec_fallback(
            Instant::now(),
            old,
            VideoCodec::HevcAnnexB,
            CodecFailReason::Unsupported,
            99,
        )
        .unwrap();
        s.suspend_viewer(1);
        let replay = resumed_codec(&s.info, true);
        assert_eq!(replay.replay, Some(set(VideoCodecPreference::H264)));
        let (tx, mut rx) = mpsc::channel(8);
        s.sender = Some(tx);
        s.info.active_monitor_id = old + 100;
        s.info.monitors[0].id = old + 100;
        s.info.state = "connected".into();
        assert!(s.info.hevc_locked);
        s.apply_video_codec(VideoCodecPreference::Hevc).unwrap();
        assert!(!s.info.hevc_locked);
        assert_eq!(
            drain(&mut rx),
            vec![
                feedback_with(old + 100, CodecFailReason::Unsupported, 0),
                set(VideoCodecPreference::Hevc),
            ]
        );
    }

    #[test]
    fn view_only_paused_and_held_sessions_send_codec_messages_without_gaining_input() {
        let state = AppState::default();
        let (mut s, mut rx) = hevc_session(true);
        s.info.privacy_paused = true;
        s.desktop_held.set(true);
        s.remember.view_only = true;
        state.lock().unwrap().viewers.insert("viewer".into(), s);

        let info = state
            .control(
                "viewer",
                ControlCommand::SetVideoCodec {
                    preference: VideoCodecPreference::H264,
                },
            )
            .unwrap();
        assert_eq!(info.video_codec_preference, VideoCodecPreference::H264);
        let mid = info.active_monitor_id;
        let (sent, info) = state
            .report_video_codec_fallback(
                "viewer",
                mid,
                VideoCodec::HevcAnnexB,
                CodecFailReason::Unsupported,
                3,
            )
            .unwrap();
        assert!(sent && info.hevc_locked);

        // No permission moved: still view-only, paused, held, and input is refused.
        assert!(info.view_only && info.privacy_paused);
        {
            let mut inner = state.lock().unwrap();
            let s = inner.session("viewer").unwrap();
            assert!(s.desktop_held.get() && !s.allows_input());
        }
        assert!(state
            .control("viewer", ControlCommand::SetViewOnly { view_only: false })
            .is_err());
        assert!(state
            .control("viewer", ControlCommand::RequestKeyframe)
            .is_err());
        assert_eq!(
            drain(&mut rx),
            vec![
                WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                    preference: VideoCodecPreference::H264
                }),
                feedback_with(mid, CodecFailReason::Unsupported, 3),
            ]
        );
        let s = state.lock().unwrap();
        assert!(s.viewer("viewer").unwrap().info.view_only);
    }

    fn feedback_with(monitor_id: u32, reason: CodecFailReason, seq: u64) -> WireMessage {
        WireMessage::VideoCodecFeedback {
            monitor_id,
            failed_codec: VideoCodec::HevcAnnexB,
            reason,
            last_good_seq: seq,
        }
    }

    #[test]
    fn resume_replays_preference_or_lock_and_pins_h264_when_hevc_shrinks() {
        let mut old = crate::transport::test_session().info;
        old.capabilities.push(EXT_VIDEO_HEVC.into());
        let set = |preference| {
            Some(WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                preference,
            }))
        };
        old.video_codec_preference = VideoCodecPreference::Hevc;
        let kept = resumed_codec(&old, true);
        assert_eq!(kept.replay, set(VideoCodecPreference::Hevc));
        assert_eq!(kept.preference, VideoCodecPreference::Hevc);
        assert!(!kept.hevc_locked);
        old.hevc_locked = true;
        let locked = resumed_codec(&old, true);
        assert_eq!(locked.replay, set(VideoCodecPreference::H264));
        assert!(locked.hevc_locked);
        assert_eq!(locked.preference, VideoCodecPreference::Hevc);
        old.hevc_locked = false;
        let shrunk = resumed_codec(&old, false);
        assert_eq!(
            shrunk,
            ResumedCodec {
                preference: VideoCodecPreference::H264,
                hevc_locked: true,
                replay: None
            }
        );
        // v1.1 sessions never negotiated HEVC: nothing changes, nothing is sent.
        let mut legacy = crate::transport::test_session().info;
        assert!(legacy.capabilities.iter().any(|c| c == EXT_DESKTOP_STATE));
        legacy.video_codec_preference = VideoCodecPreference::Auto;
        assert_eq!(
            resumed_codec(&legacy, false),
            ResumedCodec {
                preference: VideoCodecPreference::Auto,
                hevc_locked: false,
                replay: None
            }
        );
    }
}
