//! Pure, deterministic rate-limiting and anti-flapping policy for
//! [`crate::WireMessage::VideoCodecFeedback`] and
//! [`crate::ControlCommand::SetVideoCodec`].
//!
//! Policy contract (`PLAN_A_DETAILED_DESIGN.md` §1.3 & §4.2, Wave 2 amendments):
//! - Per-monitor feedback is coalesced within 250 ms and capped at 1 event/sec.
//!   Feedback is always a *downgrade* request, so it is **never dropped**: a
//!   report arriving inside the window is merged into a per-monitor deferred
//!   slot and released by [`VideoCodecFeedbackLimiter::poll_deferred_at`] once
//!   the interval elapses.
//! - Preference downgrades (`Auto|Hevc -> H264`) apply immediately and are never
//!   rate limited. Re-promotion has a 60 s cooldown and a session cap of 3.
//!   An explicit retry after viewer decoder feedback can skip the cooldown,
//!   but never the cap, a host veto or a resource-exhaustion lock.
//! - If `>= 2` distinct monitors report [`CodecFailReason::ResourceExhausted`]
//!   within 10 s, the entire session downgrades to H.264.
//! - [`CodecSessionState`] carries the negotiated preference, HEVC lock-out and
//!   re-promotion count across `SessionResume` so reconnecting can never reset
//!   anti-flapping limits.

use crate::{CodecFailReason, VideoCodec, VideoCodecPreference};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// Minimum coalescing window on the viewer outbound side.
pub const FEEDBACK_COALESCE_WINDOW: Duration = Duration::from_millis(250);
/// Minimum accepted interval between feedback events for the same monitor.
pub const FEEDBACK_MIN_INTERVAL_PER_MONITOR: Duration = Duration::from_secs(1);
/// Cooldown before attempting codec re-promotion after a downgrade.
pub const CODEC_REPROMOTE_COOLDOWN: Duration = Duration::from_secs(60);
/// Maximum codec re-promotions allowed within a single session.
pub const MAX_CODEC_REPROMOTIONS_PER_SESSION: u32 = 3;
/// Window in which distinct monitor resource exhaustions trigger session downgrade.
pub const MULTI_MONITOR_EXHAUSTION_WINDOW: Duration = Duration::from_secs(10);
/// Distinct monitors reporting resource exhaustion needed for session downgrade.
pub const MULTI_MONITOR_EXHAUSTION_THRESHOLD: usize = 2;
/// Hard bound on tracked monitor IDs to prevent memory DoS from forged IDs.
const MAX_TRACKED_MONITORS: usize = 64;

/// Decision returned by [`VideoCodecFeedbackLimiter::record_inbound_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackDecision {
    /// Accepted for the reporting monitor only.
    AcceptMonitor,
    /// Accepted and escalates to a session-wide H.264 downgrade.
    DowngradeSession,
    /// Inside the per-monitor 250 ms / 1 s window: merged into the deferred
    /// slot and released later by [`VideoCodecFeedbackLimiter::poll_deferred_at`].
    Deferred,
    /// Retained for API compatibility; inbound downgrade feedback is never
    /// reported as rate limited (see [`FeedbackDecision::Deferred`]).
    RateLimited,
    /// Rejected due to invalid codec, unnegotiated HEVC, or forged monitor flood.
    Rejected,
}

/// A deferred feedback report released by [`VideoCodecFeedbackLimiter::poll_deferred_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleasedFeedback {
    pub monitor_id: u32,
    pub failed_codec: VideoCodec,
    pub reason: CodecFailReason,
    pub decision: FeedbackDecision,
}

/// Direction of a [`VideoCodecPreference`] change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecPreferenceChange {
    /// HEVC permission unchanged (e.g. `Auto <-> Hevc`, or identical).
    Unchanged,
    /// HEVC permitted before, forbidden after (`Auto|Hevc -> H264`). Never limited.
    Downgrade,
    /// HEVC forbidden before, permitted after (`H264 -> Auto|Hevc`). Limited.
    Upgrade,
}

/// Outcome of [`VideoCodecFeedbackLimiter::apply_preference_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceOutcome {
    /// Preference stored and effective immediately.
    Applied,
    /// Re-promotion refused (cooldown, session cap, or HEVC lock-out). The
    /// stored preference remains the previous effective value.
    Refused,
}

/// Returns `true` iff `preference` permits HEVC.
pub const fn preference_permits_hevc(preference: VideoCodecPreference) -> bool {
    !matches!(preference, VideoCodecPreference::H264)
}

/// Classifies a preference change by its effect on HEVC permission.
pub const fn classify_preference_change(
    previous: VideoCodecPreference,
    next: VideoCodecPreference,
) -> CodecPreferenceChange {
    match (
        preference_permits_hevc(previous),
        preference_permits_hevc(next),
    ) {
        (true, false) => CodecPreferenceChange::Downgrade,
        (false, true) => CodecPreferenceChange::Upgrade,
        _ => CodecPreferenceChange::Unchanged,
    }
}

/// Codec negotiation state inherited across `SessionResume`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodecSessionState {
    pub preference: VideoCodecPreference,
    pub hevc_locked_out: bool,
    /// A viewer failure is recoverable by user choice. A host veto is not.
    pub viewer_retry_pending: bool,
    pub repromotions: u32,
}

impl CodecSessionState {
    /// `true` iff HEVC may be emitted for this session state.
    pub const fn hevc_allowed(&self) -> bool {
        !self.hevc_locked_out && preference_permits_hevc(self.preference)
    }
}

/// Validates whether a [`VideoCodec`] may appear in `VideoCodecFeedback` for a
/// session with the given HEVC negotiation state.
pub fn is_valid_feedback_codec(codec: VideoCodec, hevc_negotiated: bool) -> bool {
    match codec {
        VideoCodec::HevcAnnexB => hevc_negotiated,
        VideoCodec::H264AnnexB => true,
        VideoCodec::DirtyRectBgraRaw | VideoCodec::DirtyRectBgraZlib => false,
    }
}

/// Severity order used when merging deferred reports for the same monitor.
const fn reason_rank(reason: CodecFailReason) -> u8 {
    match reason {
        CodecFailReason::Timeout => 0,
        CodecFailReason::DecodeError => 1,
        CodecFailReason::HardwareUnavailable => 2,
        CodecFailReason::Unsupported => 3,
        CodecFailReason::ResourceExhausted => 4,
    }
}

/// H.264 failures fall further down the ladder than HEVC failures, so they win a merge.
const fn codec_rank(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264AnnexB => 2,
        VideoCodec::HevcAnnexB => 1,
        _ => 0,
    }
}

fn merge_deferred(
    current: (VideoCodec, CodecFailReason),
    next: (VideoCodec, CodecFailReason),
) -> (VideoCodec, CodecFailReason) {
    let codec = if codec_rank(next.0) > codec_rank(current.0) {
        next.0
    } else {
        current.0
    };
    let reason = if reason_rank(next.1) > reason_rank(current.1) {
        next.1
    } else {
        current.1
    };
    (codec, reason)
}

/// Deterministic rate limiter and session downgrade tracker for video codec
/// feedback (both viewer outbound coalescing and host inbound enforcement).
#[derive(Debug, Default, Clone)]
pub struct VideoCodecFeedbackLimiter {
    last_monitor_feedback: HashMap<u32, Instant>,
    deferred: HashMap<u32, (VideoCodec, CodecFailReason)>,
    recent_exhaustions: HashMap<u32, Instant>,
    last_downgrade_or_repromote: Option<Instant>,
    repromotions: u32,
    session_hevc_locked_out: bool,
    viewer_retry_pending: bool,
    preference: VideoCodecPreference,
}

impl VideoCodecFeedbackLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Restores limiter state inherited across `SessionResume`. The re-promotion
    /// cooldown restarts at `now` so reconnecting cannot bypass anti-flapping.
    pub fn from_resume_state(state: CodecSessionState, now: Instant) -> Self {
        Self {
            repromotions: state.repromotions.min(MAX_CODEC_REPROMOTIONS_PER_SESSION),
            session_hevc_locked_out: state.hevc_locked_out,
            viewer_retry_pending: state.viewer_retry_pending,
            preference: state.preference,
            last_downgrade_or_repromote: Some(now),
            ..Self::default()
        }
    }

    /// Snapshot of the state that must survive `SessionResume`.
    pub fn resume_state(&self) -> CodecSessionState {
        CodecSessionState {
            preference: self.preference,
            hevc_locked_out: self.session_hevc_locked_out,
            viewer_retry_pending: self.viewer_retry_pending,
            repromotions: self.repromotions,
        }
    }

    pub fn repromotions(&self) -> u32 {
        self.repromotions
    }

    pub fn preference(&self) -> VideoCodecPreference {
        self.preference
    }

    pub fn is_session_hevc_locked_out(&self) -> bool {
        self.session_hevc_locked_out
    }

    /// Remember a validated viewer-side failure without enabling HEVC. The
    /// viewer also records this locally before sending a manual preference.
    pub fn note_viewer_hevc_failure(&mut self) {
        self.viewer_retry_pending = true;
    }

    /// `true` iff the session may currently emit HEVC (preference and lock-out).
    pub fn hevc_allowed(&self) -> bool {
        self.resume_state().hevc_allowed()
    }

    /// Number of monitors with a deferred (merged) feedback report pending.
    pub fn deferred_len(&self) -> usize {
        self.deferred.len()
    }

    fn within_window(&self, now: Instant, monitor_id: u32) -> Option<Duration> {
        let prev = *self.last_monitor_feedback.get(&monitor_id)?;
        let elapsed = now.saturating_duration_since(prev);
        let window = FEEDBACK_COALESCE_WINDOW.max(FEEDBACK_MIN_INTERVAL_PER_MONITOR);
        (elapsed < window).then(|| window - elapsed)
    }

    /// Viewer-side outbound throttle: coalesces bursts within 250 ms and caps
    /// outbound feedback at 1 per second per monitor. Callers that receive
    /// `false` must keep the report and retry after
    /// [`Self::outbound_retry_after`] (feedback is a downgrade and must not be lost).
    pub fn allow_outbound_at(&mut self, now: Instant, monitor_id: u32) -> bool {
        if self.within_window(now, monitor_id).is_some() {
            return false;
        }
        if !self.ensure_capacity(now, monitor_id) {
            return false;
        }
        self.last_monitor_feedback.insert(monitor_id, now);
        true
    }

    /// Remaining time before outbound feedback for `monitor_id` is permitted.
    pub fn outbound_retry_after(&self, now: Instant, monitor_id: u32) -> Option<Duration> {
        self.within_window(now, monitor_id)
    }

    /// Host-side inbound validation, rate limiting, and multi-monitor
    /// resource-exhaustion escalation. Reports inside the per-monitor window
    /// are merged and deferred, never dropped.
    pub fn record_inbound_at(
        &mut self,
        now: Instant,
        hevc_negotiated: bool,
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
    ) -> FeedbackDecision {
        if !is_valid_feedback_codec(failed_codec, hevc_negotiated) {
            return FeedbackDecision::Rejected;
        }
        if self.within_window(now, monitor_id).is_some() {
            if failed_codec == VideoCodec::HevcAnnexB {
                self.note_viewer_hevc_failure();
            }
            let merged = match self.deferred.get(&monitor_id) {
                Some(&current) => merge_deferred(current, (failed_codec, reason)),
                None => (failed_codec, reason),
            };
            self.deferred.insert(monitor_id, merged);
            return FeedbackDecision::Deferred;
        }
        if !self.ensure_capacity(now, monitor_id) {
            return FeedbackDecision::Rejected;
        }
        self.accept(now, monitor_id, failed_codec, reason)
    }

    fn accept(
        &mut self,
        now: Instant,
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
    ) -> FeedbackDecision {
        self.last_monitor_feedback.insert(monitor_id, now);
        self.last_downgrade_or_repromote = Some(now);
        if failed_codec == VideoCodec::HevcAnnexB {
            self.note_viewer_hevc_failure();
        }

        if reason == CodecFailReason::ResourceExhausted {
            self.recent_exhaustions.retain(|_, ts| {
                now.saturating_duration_since(*ts) < MULTI_MONITOR_EXHAUSTION_WINDOW
            });
            self.recent_exhaustions.insert(monitor_id, now);
            if self.recent_exhaustions.len() >= MULTI_MONITOR_EXHAUSTION_THRESHOLD {
                self.session_hevc_locked_out = true;
                return FeedbackDecision::DowngradeSession;
            }
        }

        FeedbackDecision::AcceptMonitor
    }

    /// Earliest instant at which a deferred report becomes releasable.
    pub fn next_deferred_due(&self) -> Option<Instant> {
        let window = FEEDBACK_COALESCE_WINDOW.max(FEEDBACK_MIN_INTERVAL_PER_MONITOR);
        self.deferred
            .keys()
            .filter_map(|id| self.last_monitor_feedback.get(id).map(|t| *t + window))
            .min()
    }

    /// Releases every deferred report whose per-monitor interval has elapsed,
    /// applying the same acceptance/escalation logic as an on-time report.
    pub fn poll_deferred_at(&mut self, now: Instant) -> Vec<ReleasedFeedback> {
        let mut due: Vec<u32> = self
            .deferred
            .keys()
            .copied()
            .filter(|id| self.within_window(now, *id).is_none())
            .collect();
        due.sort_unstable();
        due.into_iter()
            .filter_map(|monitor_id| {
                let (failed_codec, reason) = self.deferred.remove(&monitor_id)?;
                let decision = self.accept(now, monitor_id, failed_codec, reason);
                Some(ReleasedFeedback {
                    monitor_id,
                    failed_codec,
                    reason,
                    decision,
                })
            })
            .collect()
    }

    /// Hard veto for host settings or session-wide resource exhaustion.
    pub fn lock_out_session_hevc(&mut self) {
        self.session_hevc_locked_out = true;
    }

    /// Returns `true` iff re-promoting to HEVC is allowed at `now`.
    pub fn can_repromote_at(&self, now: Instant) -> bool {
        if self.session_hevc_locked_out || self.repromotions >= MAX_CODEC_REPROMOTIONS_PER_SESSION {
            return false;
        }
        match self.last_downgrade_or_repromote {
            Some(prev) => now.saturating_duration_since(prev) >= CODEC_REPROMOTE_COOLDOWN,
            None => true,
        }
    }

    /// Records a re-promotion attempt if permitted by cooldown and session cap.
    pub fn record_repromotion_at(&mut self, now: Instant) -> bool {
        if !self.can_repromote_at(now) {
            return false;
        }
        self.record_promotion(now);
        true
    }

    fn record_promotion(&mut self, now: Instant) {
        self.repromotions += 1;
        self.last_downgrade_or_repromote = Some(now);
        self.viewer_retry_pending = false;
        // The new user preference supersedes reports about the old decoder.
        // Keep H.264 feedback, resource exhaustion and all per-monitor limits.
        self.deferred.retain(|_, (codec, reason)| {
            *codec != VideoCodec::HevcAnnexB || *reason == CodecFailReason::ResourceExhausted
        });
    }

    /// Applies a viewer `SetVideoCodec` preference. Downgrades are never rate
    /// limited; only upgrades consume the re-promotion budget.
    pub fn apply_preference_at(
        &mut self,
        now: Instant,
        next: VideoCodecPreference,
    ) -> PreferenceOutcome {
        // A failed decoder may have the same preference as the new request.
        // SessionResume replays H.264 while the viewer remains locked.
        if self.viewer_retry_pending && preference_permits_hevc(next) {
            if self.session_hevc_locked_out
                || self.repromotions >= MAX_CODEC_REPROMOTIONS_PER_SESSION
            {
                return PreferenceOutcome::Refused;
            }
            self.record_promotion(now);
            self.preference = next;
            return PreferenceOutcome::Applied;
        }
        match classify_preference_change(self.preference, next) {
            // `Auto <-> Hevc` cannot take effect while the session is locked.
            CodecPreferenceChange::Unchanged
                if self.session_hevc_locked_out && preference_permits_hevc(next) =>
            {
                PreferenceOutcome::Refused
            }
            CodecPreferenceChange::Unchanged => {
                self.preference = next;
                PreferenceOutcome::Applied
            }
            CodecPreferenceChange::Downgrade => {
                self.preference = next;
                self.last_downgrade_or_repromote = Some(now);
                PreferenceOutcome::Applied
            }
            CodecPreferenceChange::Upgrade => {
                if self.record_repromotion_at(now) {
                    self.preference = next;
                    PreferenceOutcome::Applied
                } else {
                    PreferenceOutcome::Refused
                }
            }
        }
    }

    fn ensure_capacity(&mut self, now: Instant, monitor_id: u32) -> bool {
        if self.last_monitor_feedback.contains_key(&monitor_id)
            || self.last_monitor_feedback.len() < MAX_TRACKED_MONITORS
        {
            return true;
        }
        let deferred = &self.deferred;
        self.last_monitor_feedback.retain(|id, ts| {
            deferred.contains_key(id)
                || now.saturating_duration_since(*ts) < CODEC_REPROMOTE_COOLDOWN
        });
        self.last_monitor_feedback.len() < MAX_TRACKED_MONITORS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_enforces_negotiation_defers_and_escalates_multi_monitor_exhaustion() {
        let mut limiter = VideoCodecFeedbackLimiter::new();
        let t0 = Instant::now();

        // Fail-closed: HEVC feedback rejected when HEVC was not negotiated.
        assert_eq!(
            limiter.record_inbound_at(
                t0,
                false,
                1,
                VideoCodec::HevcAnnexB,
                CodecFailReason::DecodeError
            ),
            FeedbackDecision::Rejected
        );
        // Baseline tile codecs cannot be reported as failed video codecs.
        for tile in [VideoCodec::DirtyRectBgraRaw, VideoCodec::DirtyRectBgraZlib] {
            assert_eq!(
                limiter.record_inbound_at(t0, true, 1, tile, CodecFailReason::DecodeError),
                FeedbackDecision::Rejected
            );
        }

        // First accepted feedback on monitor 1.
        assert_eq!(
            limiter.record_inbound_at(
                t0,
                true,
                1,
                VideoCodec::HevcAnnexB,
                CodecFailReason::DecodeError
            ),
            FeedbackDecision::AcceptMonitor
        );
        // Inside 250 ms / 1 s: merged and deferred, never dropped.
        assert_eq!(
            limiter.record_inbound_at(
                t0 + Duration::from_millis(100),
                true,
                1,
                VideoCodec::HevcAnnexB,
                CodecFailReason::Timeout
            ),
            FeedbackDecision::Deferred
        );
        assert_eq!(
            limiter.record_inbound_at(
                t0 + Duration::from_millis(999),
                true,
                1,
                VideoCodec::H264AnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::Deferred
        );
        assert_eq!(limiter.deferred_len(), 1);
        assert_eq!(
            limiter.next_deferred_due(),
            Some(t0 + Duration::from_secs(1))
        );
        // Not yet due.
        assert!(limiter
            .poll_deferred_at(t0 + Duration::from_millis(999))
            .is_empty());
        // Released exactly once, with the most severe merged codec/reason.
        let released = limiter.poll_deferred_at(t0 + Duration::from_secs(1));
        assert_eq!(
            released,
            vec![ReleasedFeedback {
                monitor_id: 1,
                failed_codec: VideoCodec::H264AnnexB,
                reason: CodecFailReason::ResourceExhausted,
                decision: FeedbackDecision::AcceptMonitor,
            }]
        );
        assert_eq!(limiter.deferred_len(), 0);
        assert!(limiter
            .poll_deferred_at(t0 + Duration::from_secs(5))
            .is_empty());

        // Second distinct monitor hitting ResourceExhausted within 10 s downgrades session.
        assert_eq!(
            limiter.record_inbound_at(
                t0 + Duration::from_secs(5),
                true,
                2,
                VideoCodec::HevcAnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::DowngradeSession
        );
        assert!(limiter.is_session_hevc_locked_out());
        assert!(!limiter.hevc_allowed());
        assert!(!limiter.can_repromote_at(t0 + Duration::from_secs(600)));
    }

    #[test]
    fn deferred_exhaustion_still_escalates_session_downgrade() {
        let mut limiter = VideoCodecFeedbackLimiter::new();
        let t0 = Instant::now();
        let hevc = VideoCodec::HevcAnnexB;
        assert_eq!(
            limiter.record_inbound_at(t0, true, 1, hevc, CodecFailReason::DecodeError),
            FeedbackDecision::AcceptMonitor
        );
        assert_eq!(
            limiter.record_inbound_at(
                t0 + Duration::from_millis(10),
                true,
                1,
                hevc,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::Deferred
        );
        assert_eq!(
            limiter.record_inbound_at(
                t0 + Duration::from_millis(20),
                true,
                2,
                hevc,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::AcceptMonitor
        );
        let released = limiter.poll_deferred_at(t0 + Duration::from_secs(2));
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].decision, FeedbackDecision::DowngradeSession);
        assert!(limiter.is_session_hevc_locked_out());
    }

    #[test]
    fn repromotion_enforces_60s_cooldown_and_max_three_per_session() {
        let mut limiter = VideoCodecFeedbackLimiter::new();
        let mut t = Instant::now();

        assert_eq!(
            limiter.record_inbound_at(
                t,
                true,
                1,
                VideoCodec::HevcAnnexB,
                CodecFailReason::DecodeError
            ),
            FeedbackDecision::AcceptMonitor
        );
        assert!(!limiter.can_repromote_at(t + Duration::from_secs(59)));
        assert!(!limiter.record_repromotion_at(t + Duration::from_secs(59)));

        for attempt in 1..=3 {
            t += CODEC_REPROMOTE_COOLDOWN;
            assert!(limiter.can_repromote_at(t));
            assert!(limiter.record_repromotion_at(t));
            assert_eq!(limiter.repromotions(), attempt);
            assert!(!limiter.can_repromote_at(t + Duration::from_secs(10)));
        }

        // 4th attempt is permanently blocked for this session.
        t += CODEC_REPROMOTE_COOLDOWN * 10;
        assert!(!limiter.can_repromote_at(t));
        assert!(!limiter.record_repromotion_at(t));
    }

    #[test]
    fn preference_downgrades_are_never_limited_and_upgrades_consume_budget() {
        use VideoCodecPreference::{Auto, Hevc, H264};
        assert_eq!(
            classify_preference_change(Auto, H264),
            CodecPreferenceChange::Downgrade
        );
        assert_eq!(
            classify_preference_change(H264, Hevc),
            CodecPreferenceChange::Upgrade
        );
        assert_eq!(
            classify_preference_change(Auto, Hevc),
            CodecPreferenceChange::Unchanged
        );

        let mut limiter = VideoCodecFeedbackLimiter::new();
        let t0 = Instant::now();
        // Many rapid downgrades: every single one applies.
        for i in 0..20u64 {
            let at = t0 + Duration::from_millis(i);
            assert_eq!(limiter.apply_preference_at(at, Hevc), {
                if i == 0 {
                    PreferenceOutcome::Applied
                } else {
                    PreferenceOutcome::Refused
                }
            });
            assert_eq!(
                limiter.apply_preference_at(at, H264),
                PreferenceOutcome::Applied
            );
            assert_eq!(limiter.preference(), H264);
        }
        // Upgrade inside the cooldown is refused; preference stays H.264.
        assert_eq!(
            limiter.apply_preference_at(t0 + Duration::from_secs(30), Auto),
            PreferenceOutcome::Refused
        );
        assert!(!limiter.hevc_allowed());
        // After cooldown the upgrade applies and consumes one re-promotion.
        assert_eq!(
            limiter.apply_preference_at(t0 + Duration::from_secs(120), Auto),
            PreferenceOutcome::Applied
        );
        assert_eq!(limiter.repromotions(), 1);
        assert!(limiter.hevc_allowed());
        // Session lock-out refuses all further upgrades but downgrades still apply.
        limiter.lock_out_session_hevc();
        assert_eq!(
            limiter.apply_preference_at(t0 + Duration::from_secs(121), H264),
            PreferenceOutcome::Applied
        );
        assert_eq!(
            limiter.apply_preference_at(t0 + Duration::from_secs(999), Hevc),
            PreferenceOutcome::Refused
        );
    }

    #[test]
    fn viewer_retry_is_explicit_survives_resume_and_uses_the_session_budget() {
        use VideoCodecPreference::{Auto, Hevc, H264};
        let t = Instant::now();
        let mut limiter = VideoCodecFeedbackLimiter::new();
        for (index, preference) in [Auto, Hevc, Auto, Hevc].into_iter().enumerate() {
            assert_eq!(
                limiter.record_inbound_at(
                    t,
                    true,
                    1,
                    VideoCodec::HevcAnnexB,
                    CodecFailReason::DecodeError
                ),
                FeedbackDecision::AcceptMonitor
            );
            assert_eq!(
                limiter.apply_preference_at(t, H264),
                PreferenceOutcome::Applied
            );
            let saved = limiter.resume_state();
            assert!(saved.viewer_retry_pending && !saved.hevc_allowed());
            limiter = VideoCodecFeedbackLimiter::from_resume_state(saved, t);
            assert!(!limiter.can_repromote_at(t));
            assert_eq!(
                limiter.apply_preference_at(t, H264),
                PreferenceOutcome::Applied
            );
            assert_eq!(limiter.resume_state(), saved);
            let outcome = limiter.apply_preference_at(t, preference);
            if index == MAX_CODEC_REPROMOTIONS_PER_SESSION as usize {
                assert_eq!(outcome, PreferenceOutcome::Refused);
                assert_eq!(limiter.resume_state(), saved);
                break;
            }
            assert_eq!(outcome, PreferenceOutcome::Applied);
            assert!(limiter.hevc_allowed());
            assert!(!limiter.resume_state().viewer_retry_pending);
            assert_eq!(
                limiter.apply_preference_at(t, preference),
                PreferenceOutcome::Applied
            );
            assert_eq!(limiter.repromotions(), index as u32 + 1);
        }
    }

    #[test]
    fn manual_retry_supersedes_stale_hevc_but_keeps_limits_and_resource_exhaustion() {
        use VideoCodecPreference::{Hevc, H264};
        let t = Instant::now();
        let mut limiter = VideoCodecFeedbackLimiter::new();
        let hevc = VideoCodec::HevcAnnexB;
        let h264 = VideoCodec::H264AnnexB;
        let fail = CodecFailReason::DecodeError;
        let exhausted = CodecFailReason::ResourceExhausted;
        for id in 1..=3 {
            limiter.record_inbound_at(t, true, id, hevc, fail);
        }
        limiter.record_inbound_at(t, true, 1, hevc, fail);
        limiter.record_inbound_at(t, true, 2, h264, fail);
        limiter.record_inbound_at(t, true, 3, hevc, exhausted);
        assert_eq!(limiter.deferred_len(), 3);
        limiter.apply_preference_at(t, H264);
        assert_eq!(
            limiter.apply_preference_at(t, Hevc),
            PreferenceOutcome::Applied
        );
        assert_eq!(limiter.deferred_len(), 2);
        assert!(!limiter.allow_outbound_at(t, 1));
        let due = t + FEEDBACK_MIN_INTERVAL_PER_MONITOR;
        let released = limiter.poll_deferred_at(due);
        assert_eq!(released.len(), 2);
        assert_eq!(released[0].failed_codec, h264);
        assert_eq!(released[1].reason, exhausted);
        assert_eq!(
            limiter.record_inbound_at(due, true, 4, hevc, exhausted),
            FeedbackDecision::DowngradeSession
        );
        assert_eq!(
            limiter.apply_preference_at(due, Hevc),
            PreferenceOutcome::Refused
        );
        assert!(!limiter.hevc_allowed());
    }

    #[test]
    fn resume_state_round_trips_and_restarts_cooldown() {
        let t0 = Instant::now();
        let mut limiter = VideoCodecFeedbackLimiter::new();
        assert_eq!(
            limiter.apply_preference_at(t0, VideoCodecPreference::H264),
            PreferenceOutcome::Applied
        );
        let state = limiter.resume_state();
        assert_eq!(
            state,
            CodecSessionState {
                preference: VideoCodecPreference::H264,
                hevc_locked_out: false,
                viewer_retry_pending: false,
                repromotions: 0,
            }
        );
        let t1 = t0 + Duration::from_secs(600);
        let mut resumed = VideoCodecFeedbackLimiter::from_resume_state(state, t1);
        assert_eq!(resumed.resume_state(), state);
        // Reconnecting cannot bypass the cooldown.
        assert!(!resumed.can_repromote_at(t1 + Duration::from_secs(1)));
        assert_eq!(
            resumed.apply_preference_at(t1 + Duration::from_secs(1), VideoCodecPreference::Auto),
            PreferenceOutcome::Refused
        );

        let locked = CodecSessionState {
            preference: VideoCodecPreference::Auto,
            hevc_locked_out: true,
            viewer_retry_pending: false,
            repromotions: 99,
        };
        let resumed = VideoCodecFeedbackLimiter::from_resume_state(locked, t1);
        assert!(!resumed.hevc_allowed());
        assert_eq!(resumed.repromotions(), MAX_CODEC_REPROMOTIONS_PER_SESSION);
        assert!(!CodecSessionState::default().hevc_locked_out);
        assert!(CodecSessionState::default().hevc_allowed());
    }

    #[test]
    fn outbound_throttle_reports_retry_and_forged_monitor_flood_cap() {
        let mut limiter = VideoCodecFeedbackLimiter::new();
        let t0 = Instant::now();
        assert!(limiter.allow_outbound_at(t0, 7));
        assert!(!limiter.allow_outbound_at(t0 + Duration::from_millis(200), 7));
        assert_eq!(
            limiter.outbound_retry_after(t0 + Duration::from_millis(200), 7),
            Some(Duration::from_millis(800))
        );
        assert!(!limiter.allow_outbound_at(t0 + Duration::from_millis(999), 7));
        assert!(limiter.allow_outbound_at(t0 + Duration::from_secs(1), 7));
        assert_eq!(
            limiter.outbound_retry_after(t0 + Duration::from_secs(3), 7),
            None
        );

        let mut flood = VideoCodecFeedbackLimiter::new();
        for id in 0..MAX_TRACKED_MONITORS as u32 {
            assert_eq!(
                flood.record_inbound_at(
                    t0,
                    true,
                    id,
                    VideoCodec::H264AnnexB,
                    CodecFailReason::DecodeError
                ),
                FeedbackDecision::AcceptMonitor
            );
        }
        assert_eq!(
            flood.record_inbound_at(
                t0,
                true,
                999,
                VideoCodec::H264AnnexB,
                CodecFailReason::DecodeError
            ),
            FeedbackDecision::Rejected
        );
        // After cooldown elapses, stale entries are pruned and new monitors are accepted.
        assert_eq!(
            flood.record_inbound_at(
                t0 + CODEC_REPROMOTE_COOLDOWN,
                true,
                999,
                VideoCodec::H264AnnexB,
                CodecFailReason::DecodeError
            ),
            FeedbackDecision::AcceptMonitor
        );
    }

    #[test]
    fn multi_monitor_exhaustion_locks_out_hevc_regardless_of_codec_order() {
        let t0 = Instant::now();

        // Monitor 1 exhausts on HEVC, then monitor 2 exhausts on H.264.
        let mut hevc_then_h264 = VideoCodecFeedbackLimiter::new();
        assert_eq!(
            hevc_then_h264.record_inbound_at(
                t0,
                true,
                1,
                VideoCodec::HevcAnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::AcceptMonitor
        );
        assert_eq!(
            hevc_then_h264.record_inbound_at(
                t0 + Duration::from_secs(1),
                true,
                2,
                VideoCodec::H264AnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::DowngradeSession
        );
        assert!(hevc_then_h264.is_session_hevc_locked_out());
        assert!(!hevc_then_h264.hevc_allowed());
        assert!(!hevc_then_h264.can_repromote_at(t0 + Duration::from_secs(600)));

        // Both monitors exhaust on H.264: session downgrade still locks out HEVC.
        let mut h264_both = VideoCodecFeedbackLimiter::new();
        assert_eq!(
            h264_both.record_inbound_at(
                t0,
                true,
                1,
                VideoCodec::H264AnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::AcceptMonitor
        );
        assert_eq!(
            h264_both.record_inbound_at(
                t0 + Duration::from_secs(1),
                true,
                2,
                VideoCodec::H264AnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::DowngradeSession
        );
        assert!(h264_both.is_session_hevc_locked_out());
        assert!(!h264_both.hevc_allowed());
    }

    #[test]
    fn pruning_stale_monitors_keeps_deferred_due_time_and_report() {
        let mut limiter = VideoCodecFeedbackLimiter::new();
        let t0 = Instant::now();
        for id in 0..MAX_TRACKED_MONITORS as u32 {
            assert_eq!(
                limiter.record_inbound_at(
                    t0,
                    true,
                    id,
                    VideoCodec::H264AnnexB,
                    CodecFailReason::DecodeError
                ),
                FeedbackDecision::AcceptMonitor
            );
        }
        assert_eq!(
            limiter.record_inbound_at(
                t0 + Duration::from_millis(100),
                true,
                0,
                VideoCodec::HevcAnnexB,
                CodecFailReason::ResourceExhausted
            ),
            FeedbackDecision::Deferred
        );
        assert_eq!(limiter.deferred_len(), 1);

        // Pruning after cooldown drops idle monitors (1..64) while preserving
        // monitor 0's timestamp so its deferred report remains scheduled.
        let later = t0 + CODEC_REPROMOTE_COOLDOWN;
        assert_eq!(
            limiter.record_inbound_at(
                later,
                true,
                999,
                VideoCodec::H264AnnexB,
                CodecFailReason::DecodeError
            ),
            FeedbackDecision::AcceptMonitor
        );
        assert_eq!(
            limiter.next_deferred_due(),
            Some(t0 + FEEDBACK_MIN_INTERVAL_PER_MONITOR)
        );
        assert_eq!(
            limiter.poll_deferred_at(later),
            vec![ReleasedFeedback {
                monitor_id: 0,
                failed_codec: VideoCodec::HevcAnnexB,
                reason: CodecFailReason::ResourceExhausted,
                decision: FeedbackDecision::AcceptMonitor,
            }]
        );
        assert_eq!(limiter.deferred_len(), 0);
        assert_eq!(limiter.next_deferred_due(), None);
    }
}
