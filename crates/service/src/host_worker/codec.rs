//! Plan A video codec negotiation state for `--host-worker` sessions.
//!
//! - `host_hevc_advertisable(allow_hevc)` gates `EXT_VIDEO_HEVC` advertisement
//!   on the runtime host configuration (`HostConfig::options.allow_hevc`,
//!   default `false`) and on a GPU probe that has not ruled HEVC out. The
//!   probe retries in the background; until it succeeds a session that
//!   negotiated `videoHevc` is served by the plain H.264 encoder.
//! - [`CodecControl`] owns the per-session `VideoCodecFeedbackLimiter`, applies
//!   viewer `VideoCodecFeedback` / `SetVideoCodec` (downgrades are never lost)
//!   and publishes the `CodecSessionState` inherited across `SessionResume`.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, LazyLock, Mutex, OnceLock, TryLockError,
    },
    time::{Duration, Instant},
};
use tailnet_desk_capture::{
    probe_gpu_capabilities, CaptureError, CrashCircuitBreaker, GpuProbeReport, HevcVendorPolicy,
    MultiMonitorCaptureManager,
};
use tailnet_desk_protocol::{
    CodecFailReason, CodecSessionState, ControlCommand, DesktopKind, FeedbackDecision,
    PreferenceOutcome, ServiceHostOptions, VideoCodec, VideoCodecFeedbackLimiter,
    VideoCodecPreference, WireMessage,
};

// ---------------------------------------------------------------------------
// Host HEVC advertisement (runtime kill switch + retried GPU probe)
// ---------------------------------------------------------------------------

/// Pace of the background probe while the answer is still open.
#[derive(Clone, Copy)]
struct ProbeTiming {
    /// Re-check while the probe cannot run yet (lock screen, breaker cooldown).
    poll: Duration,
    /// Delay after the first failed probe; doubles up to `max`.
    first: Duration,
    max: Duration,
}

/// Re-check while the probe of a replaced slot still occupies the driver.
const BUSY_POLL: Duration = Duration::from_secs(1);

const PROBE_TIMING: ProbeTiming = ProbeTiming {
    poll: Duration::from_secs(5),
    first: Duration::from_secs(5),
    max: Duration::from_secs(120),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeOutcome {
    /// The encoder produced a real HEVC IDR.
    Verified,
    /// Clean enumeration without a hardware HEVC encoder.
    NoEncoder,
    /// No eligible GPU right now (software adapter, unsupported vendor). A
    /// crashed driver looks like this too, so it is checked again.
    Unsupported,
    /// The GPU is there but the driver or desktop refused this attempt.
    Failed,
}

#[derive(Default)]
struct ProbeControl {
    running: bool,
    stop: bool,
    kick: bool,
}

#[derive(Default)]
struct ProbeSlot {
    decided: OnceLock<bool>,
    unsupported: AtomicBool,
    control: Mutex<ProbeControl>,
    wake: Condvar,
}

impl ProbeSlot {
    fn control(&self) -> std::sync::MutexGuard<'_, ProbeControl> {
        self.control.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn record(&self, outcome: ProbeOutcome) {
        match outcome {
            ProbeOutcome::Verified => {
                let _ = self.decided.set(true);
            }
            ProbeOutcome::NoEncoder => {
                let _ = self.decided.set(false);
            }
            ProbeOutcome::Unsupported | ProbeOutcome::Failed => self
                .unsupported
                .store(outcome == ProbeOutcome::Unsupported, Ordering::Release),
        }
    }

    /// An open answer counts as capable: `videoHevc` cannot be added to a
    /// running session, while a session that has it stays on H.264 until the
    /// encoder is verified (see [`CodecControl::gpu_path_open`]).
    fn may_offer(&self) -> bool {
        match self.decided.get() {
            Some(&verified) => verified,
            None => !self.unsupported.load(Ordering::Acquire),
        }
    }

    fn stop(&self) {
        self.control().stop = true;
        self.wake.notify_all();
    }

    /// Sleeps until the next attempt. `Some(true)` means a new connection
    /// asked for one now; `None` ends the loop.
    fn wait(&self, delay: Duration) -> Option<bool> {
        let (mut control, _) = self
            .wake
            .wait_timeout_while(self.control(), delay, |c| !c.stop && !c.kick)
            .unwrap_or_else(|p| p.into_inner());
        if control.stop {
            control.running = false;
            return None;
        }
        Some(std::mem::take(&mut control.kick))
    }
}

static HOST_HEVC: LazyLock<Mutex<Arc<ProbeSlot>>> = LazyLock::new(Default::default);
static HOST_HEVC_PROBE: Mutex<()> = Mutex::new(());

fn probe_slot() -> Arc<ProbeSlot> {
    HOST_HEVC.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

pub(super) fn reset_host_hevc_probe() {
    // Never block a settings change on an MFT call. A concurrent probe can
    // finish only in its old slot and cannot poison the next handshake.
    let old = std::mem::take(&mut *HOST_HEVC.lock().unwrap_or_else(|p| p.into_inner()));
    old.stop();
}

/// Ends background retries after `allow_hevc` was turned off. A finished
/// answer is kept; the next opt-in or connection starts the loop again.
pub(super) fn stop_host_hevc_probe() {
    probe_slot().stop();
}

// Both GPU tiers must use the same vendor policy. HEVC still requires the
// host opt-in, a verified IDR and negotiation, even on a permitted vendor.
pub(super) const HOST_GPU_POLICY: HevcVendorPolicy = HevcVendorPolicy::AllowProbedVendors;

fn combine_hevc_gate(allow_hevc: bool, gpu_hevc: bool) -> bool {
    allow_hevc && gpu_hevc
}

/// Runtime gate for advertising `EXT_VIDEO_HEVC` from this worker process:
/// `allow_hevc` is enabled and the GPU probe has not ruled HEVC out. HEVC
/// frames additionally need a verified encoder ([`host_hevc_verified`]).
pub fn host_hevc_advertisable(allow_hevc: bool) -> bool {
    combine_hevc_gate(allow_hevc, probe_slot().may_offer())
}

/// Whether this worker's GPU has produced a real HEVC IDR.
fn host_hevc_verified() -> bool {
    probe_slot().decided.get() == Some(&true)
}

/// Pure policy check combining the runtime `ServiceHostOptions::allow_hevc`
/// kill switch (default `false`) with a GPU HEVC capability result.
pub fn host_hevc_effective(options: &ServiceHostOptions, gpu_hevc: bool) -> bool {
    combine_hevc_gate(options.allow_hevc, gpu_hevc)
}

/// Probes the GPU that drives the current primary monitor.
fn probe_default_primary_hevc(breaker: &CrashCircuitBreaker) -> ProbeOutcome {
    let device = MultiMonitorCaptureManager::new().and_then(|mut source| {
        source.set_allow_secure_desktop(false);
        source.set_expected_desktop(DesktopKind::Default);
        source.primary_gpu_device()
    });
    probe_selected_gpu(device, |dev, policy| {
        if !dev.video_supported() || !dev.multithread_protected() {
            return None;
        }
        let report = probe_gpu_capabilities(dev, policy, breaker);
        dev.check_device_removed().ok()?;
        (crate::console_desktop() == DesktopKind::Default).then_some(report)
    })
}

fn probe_selected_gpu<D>(
    device: Result<D, CaptureError>,
    probe: impl FnOnce(&D, HevcVendorPolicy) -> Option<GpuProbeReport>,
) -> ProbeOutcome {
    let device = match device {
        Ok(device) => device,
        Err(CaptureError::UnsupportedDxgi(_)) => return ProbeOutcome::Unsupported,
        // An unavailable monitor or desktop says nothing about the GPU.
        Err(err) => {
            tracing::info!(%err, "GPU HEVC probe has no device yet");
            return ProbeOutcome::Failed;
        }
    };
    let Some(report) = probe(&device, HOST_GPU_POLICY) else {
        return ProbeOutcome::Failed;
    };
    tracing::info!(
        adapter = %report.adapter_name,
        vendor = ?report.vendor,
        gpu_h264 = report.gpu_h264_verified,
        gpu_hevc = report.gpu_hevc_verified,
        advertise_hevc = report.advertise_hevc,
        reason = ?report.reason,
        "host worker GPU HEVC capability probe completed"
    );
    // Only a verified HEVC IDR or a clean negative enumeration is final. MF
    // startup, device and session failures can recover on a later attempt.
    if !HOST_GPU_POLICY.allows_vendor(report.vendor) {
        ProbeOutcome::Unsupported
    } else if report.no_hevc_encoder {
        ProbeOutcome::NoEncoder
    } else if report.gpu_hevc_verified
        && report.advertise_hevc
        && report.first_hevc_idr_bytes.is_some_and(|n| n > 0)
    {
        ProbeOutcome::Verified
    } else {
        ProbeOutcome::Failed
    }
}

/// A background retry must not touch a driver whose last trip was a crash: it
/// could take a live session down. Only a new connection (`requested`) may.
fn probe_may_run(breaker: &CrashCircuitBreaker, requested: bool) -> bool {
    breaker.allow_gpu() && breaker.allow_hevc() && (requested || !breaker.tripped_by_crash())
}

/// Keeps probing in the background until this worker knows whether its GPU can
/// encode HEVC. Runs on a dedicated OS thread so `SetThreadDesktop` never leaks
/// onto the Tokio blocking pool. If the loop is already running, asks it to try
/// again now. Never blocks the caller.
pub(super) fn start_host_hevc_probe(breaker: &CrashCircuitBreaker) {
    if !breaker.hevc_recoverable() {
        return;
    }
    let gate = breaker.clone();
    let breaker = breaker.clone();
    start_probe_in(
        probe_slot(),
        &HOST_HEVC_PROBE,
        PROBE_TIMING,
        move |requested| {
            crate::console_desktop() == DesktopKind::Default && probe_may_run(&gate, requested)
        },
        move || probe_default_primary_hevc(&breaker),
    );
}

/// Returns `true` when a new background probe thread was spawned.
fn start_probe_in(
    slot: Arc<ProbeSlot>,
    lock: &'static Mutex<()>,
    timing: ProbeTiming,
    ready: impl Fn(bool) -> bool + Send + 'static,
    mut probe: impl FnMut() -> ProbeOutcome + Send + 'static,
) -> bool {
    if slot.decided.get().is_some() {
        return false;
    }
    {
        let mut control = slot.control();
        control.stop = false;
        if control.running {
            control.kick = true;
            slot.wake.notify_all();
            return false;
        }
        control.running = true;
        control.kick = false;
    }
    let thread_slot = Arc::clone(&slot);
    let spawned = std::thread::Builder::new()
        .name("svc-hevc-probe".into())
        .spawn(move || {
            struct PanicGuard<'a>(&'a ProbeSlot);
            impl Drop for PanicGuard<'_> {
                fn drop(&mut self) {
                    if std::thread::panicking() {
                        self.0.control().running = false;
                    }
                }
            }
            let slot = &*thread_slot;
            let _panic = PanicGuard(slot);
            let mut requested = true;
            let mut backoff = timing.first;
            loop {
                let mut delay = timing.poll;
                let mut busy = false;
                if ready(requested) {
                    // Never block on a probe that hangs in the driver: this
                    // thread must still end when its slot is replaced.
                    let serial = match lock.try_lock() {
                        Ok(serial) => Some(serial),
                        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
                        Err(TryLockError::WouldBlock) => None,
                    };
                    if serial.is_some() {
                        slot.record(probe());
                        if slot.decided.get().is_some() {
                            slot.control().running = false;
                            return;
                        }
                        delay = backoff;
                        backoff = (backoff * 2).min(timing.max);
                    } else {
                        busy = true;
                        delay = timing.poll.min(BUSY_POLL);
                    }
                }
                match slot.wait(delay) {
                    None => return,
                    Some(kicked) => {
                        requested = kicked || (busy && requested);
                        if kicked {
                            backoff = timing.first;
                        }
                    }
                }
            }
        });
    if spawned.is_err() {
        slot.control().running = false;
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Per-session codec control
// ---------------------------------------------------------------------------

/// Codec negotiation state shared with the `SessionResume` ticket.
pub(super) type SharedCodecState = Arc<Mutex<CodecSessionState>>;

pub(super) const FAILED_HEVC: u8 = 1;
pub(super) const FAILED_H264: u8 = 2;
/// Mirrors the limiter's forged-monitor bound.
const MAX_PENDING_MONITORS: usize = 64;

fn failure_bit(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::HevcAnnexB => FAILED_HEVC,
        VideoCodec::H264AnnexB => FAILED_H264,
        VideoCodec::DirtyRectBgraRaw | VideoCodec::DirtyRectBgraZlib => 0,
    }
}

#[derive(Default)]
struct CodecInner {
    limiter: VideoCodecFeedbackLimiter,
    /// Pending per-monitor viewer decode failures (bitmask of `FAILED_*`).
    monitor_failures: HashMap<u32, u8>,
}

/// Result of routing an inbound `WireMessage` through [`CodecControl`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CodecMessageOutcome {
    /// Not a codec feedback/preference message; caller should continue dispatch.
    NotCodecMessage,
    /// Consumed (ignored on unnegotiated session, deferred, rejected, or refused).
    HandledNoChange,
    /// Consumed and updated codec policy; caller should trigger a keyframe.
    HandledRequestKeyframe,
}
/// Encoder-facing view of the session codec policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CodecView {
    /// HEVC may be emitted (negotiated, preference permits, not locked out).
    pub(super) hevc: bool,
    /// Bumped on every applied HEVC re-promotion; encoders clear their
    /// per-monitor lock-outs when it changes.
    pub(super) promotion: u64,
}

pub(super) struct CodecControl {
    hevc_negotiated: bool,
    inner: Mutex<CodecInner>,
    resume: SharedCodecState,
    deferred: tokio::sync::Notify,
    /// Host-side encoder verification; the wire capability alone never
    /// authorizes the GPU path.
    host_verified: fn() -> bool,
    gpu_open: AtomicBool,
}

impl CodecControl {
    /// `resumed` restores the anti-flapping state of the previous transport.
    /// When `videoHevc` was dropped on resume the session is pinned to H.264.
    pub(super) fn new(
        hevc_negotiated: bool,
        resumed: Option<CodecSessionState>,
        now: Instant,
    ) -> Self {
        let limiter = match resumed {
            Some(state) => VideoCodecFeedbackLimiter::from_resume_state(state, now),
            None => VideoCodecFeedbackLimiter::new(),
        };
        let resume = Arc::new(Mutex::new(limiter.resume_state()));
        Self {
            hevc_negotiated,
            inner: Mutex::new(CodecInner {
                limiter,
                monitor_failures: HashMap::new(),
            }),
            resume,
            deferred: tokio::sync::Notify::new(),
            host_verified: host_hevc_verified,
            gpu_open: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(super) fn with_host_verified(mut self, verified: fn() -> bool) -> Self {
        self.host_verified = verified;
        self
    }

    /// Whether capture and encoding use the GPU ladder. `false` keeps the
    /// session on the plain H.264 encoder while the host GPU is unverified.
    /// Stays open once opened, so capture and encoder cannot disagree about a
    /// frame; the ladder has its own fallbacks after that.
    pub(super) fn gpu_path_open(&self, breaker: &CrashCircuitBreaker) -> bool {
        if !self.hevc_negotiated {
            return false;
        }
        if self.gpu_open.load(Ordering::Acquire) {
            return true;
        }
        let open = (self.host_verified)() && breaker.allow_gpu();
        if open {
            tracing::info!("GPU HEVC encoder verified; session leaves plain H.264");
            self.gpu_open.store(true, Ordering::Release);
        }
        open
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CodecInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn sync_resume(&self, inner: &CodecInner) {
        *self.resume.lock().unwrap_or_else(|p| p.into_inner()) = inner.limiter.resume_state();
    }

    pub(super) fn hevc_negotiated(&self) -> bool {
        self.hevc_negotiated
    }

    /// `true` iff this session may emit HEVC right now.
    #[cfg(test)]
    pub(super) fn hevc_allowed(&self) -> bool {
        self.view().hevc
    }

    pub(super) fn view(&self) -> CodecView {
        let policy = self.lock().limiter.resume_state();
        CodecView {
            hevc: self.hevc_negotiated && policy.hevc_allowed(),
            promotion: u64::from(policy.repromotions),
        }
    }

    /// Shared handle stored in the `SessionResume` ticket.
    pub(super) fn resume_handle(&self) -> SharedCodecState {
        self.resume.clone()
    }

    #[cfg(test)]
    pub(super) fn resume_state(&self) -> CodecSessionState {
        self.lock().limiter.resume_state()
    }

    /// Takes the pending viewer decode failures for `monitor_id`.
    pub(super) fn take_monitor_failures(&self, monitor_id: u32) -> u8 {
        self.lock()
            .monitor_failures
            .remove(&monitor_id)
            .unwrap_or_default()
    }

    fn apply_locked(
        inner: &mut CodecInner,
        monitor_id: u32,
        failed_codec: VideoCodec,
        decision: FeedbackDecision,
    ) {
        if !matches!(
            decision,
            FeedbackDecision::AcceptMonitor | FeedbackDecision::DowngradeSession
        ) {
            return;
        }
        let bit = failure_bit(failed_codec);
        if bit != 0
            && (inner.monitor_failures.contains_key(&monitor_id)
                || inner.monitor_failures.len() < MAX_PENDING_MONITORS)
        {
            *inner.monitor_failures.entry(monitor_id).or_default() |= bit;
        }
        if decision == FeedbackDecision::DowngradeSession {
            // Session-wide H.264: survives SessionResume via `hevc_locked_out`.
            inner.limiter.lock_out_session_hevc();
        }
    }

    /// Viewer `VideoCodecFeedback`. Reports inside the per-monitor window are
    /// deferred and released by [`Self::run_deferred`], never dropped.
    pub(super) fn on_feedback(
        &self,
        now: Instant,
        monitor_id: u32,
        failed_codec: VideoCodec,
        reason: CodecFailReason,
    ) -> FeedbackDecision {
        if !self.hevc_negotiated {
            return FeedbackDecision::Rejected;
        }
        let mut inner = self.lock();
        let decision = inner
            .limiter
            .record_inbound_at(now, true, monitor_id, failed_codec, reason);
        Self::apply_locked(&mut inner, monitor_id, failed_codec, decision);
        self.sync_resume(&inner);
        drop(inner);
        if decision == FeedbackDecision::Deferred {
            self.deferred.notify_one();
        }
        decision
    }

    /// Releases deferred feedback whose interval elapsed (same escalation rules).
    pub(super) fn poll_deferred(&self, now: Instant) -> usize {
        let mut inner = self.lock();
        let released = inner.limiter.poll_deferred_at(now);
        for item in &released {
            Self::apply_locked(
                &mut inner,
                item.monitor_id,
                item.failed_codec,
                item.decision,
            );
        }
        self.sync_resume(&inner);
        released.len()
    }

    pub(super) fn next_deferred_due(&self) -> Option<Instant> {
        self.lock().limiter.next_deferred_due()
    }

    /// Compare the whole state: an explicit retry can keep the same preference
    /// while resetting decoder failures. Ordinary duplicates do not force IDRs.
    fn apply_preference(
        &self,
        now: Instant,
        preference: VideoCodecPreference,
    ) -> Option<(PreferenceOutcome, bool)> {
        if !self.hevc_negotiated {
            return None;
        }
        let mut inner = self.lock();
        let prev = inner.limiter.resume_state();
        let outcome = inner.limiter.apply_preference_at(now, preference);
        let next = inner.limiter.resume_state();
        if next.repromotions != prev.repromotions {
            // The encoder may not have consumed the previous failure yet.
            inner.monitor_failures.retain(|_, bits| {
                *bits &= !FAILED_HEVC;
                *bits != 0
            });
        }
        let changed = prev != next;
        if changed {
            self.sync_resume(&inner);
        }
        Some((outcome, changed))
    }

    #[cfg(test)]
    pub(super) fn on_preference(
        &self,
        now: Instant,
        preference: VideoCodecPreference,
    ) -> Option<PreferenceOutcome> {
        self.apply_preference(now, preference)
            .map(|(outcome, _)| outcome)
    }

    /// Host-side `HevcSessionBudget` escalation (2 monitors exhausted in 10 s).
    pub(super) fn downgrade_session(&self) {
        let mut inner = self.lock();
        if !inner.limiter.is_session_hevc_locked_out() {
            inner.limiter.lock_out_session_hevc();
            self.sync_resume(&inner);
        }
    }

    /// Handles a codec control message. Never touches input, view-only, or
    /// display authority, so it is safe on view-only, paused, or held sessions.
    /// Unnegotiated sessions ignore the message and keep the connection.
    pub(super) fn handle_message(
        &self,
        message: &WireMessage,
        now: Instant,
    ) -> CodecMessageOutcome {
        match message {
            WireMessage::VideoCodecFeedback {
                monitor_id,
                failed_codec,
                reason,
                last_good_seq,
            } => {
                if !self.hevc_negotiated {
                    tracing::debug!("ignoring VideoCodecFeedback on a session without videoHevc");
                    return CodecMessageOutcome::HandledNoChange;
                }
                let decision = self.on_feedback(now, *monitor_id, *failed_codec, *reason);
                tracing::info!(
                    monitor_id,
                    ?failed_codec,
                    ?reason,
                    last_good_seq,
                    ?decision,
                    "viewer video codec feedback"
                );
                if matches!(
                    decision,
                    FeedbackDecision::AcceptMonitor | FeedbackDecision::DowngradeSession
                ) {
                    CodecMessageOutcome::HandledRequestKeyframe
                } else {
                    CodecMessageOutcome::HandledNoChange
                }
            }
            WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference }) => {
                match self.apply_preference(now, *preference) {
                    Some((outcome, changed)) => {
                        tracing::info!(
                            ?preference,
                            ?outcome,
                            changed,
                            "viewer video codec preference"
                        );
                        if outcome == PreferenceOutcome::Applied && changed {
                            CodecMessageOutcome::HandledRequestKeyframe
                        } else {
                            CodecMessageOutcome::HandledNoChange
                        }
                    }
                    None => {
                        tracing::debug!("ignoring SetVideoCodec on a session without videoHevc");
                        CodecMessageOutcome::HandledNoChange
                    }
                }
            }
            _ => CodecMessageOutcome::NotCodecMessage,
        }
    }

    #[cfg(test)]
    pub(super) async fn run_deferred(&self) {
        loop {
            match self.next_deferred_due() {
                Some(due) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(due)) => {
                            self.poll_deferred(Instant::now());
                        }
                        _ = self.deferred.notified() => {}
                    }
                }
                None => self.deferred.notified().await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tailnet_desk_capture::{AdapterLuid, GpuVendor};
    use tailnet_desk_protocol::{CodecFailReason::*, VideoCodec::*};

    fn verified_report(vendor: GpuVendor) -> GpuProbeReport {
        GpuProbeReport {
            adapter_luid: AdapterLuid::new(0, 1),
            vendor,
            adapter_name: "test".into(),
            gpu_h264_verified: true,
            gpu_hevc_verified: true,
            no_hevc_encoder: false,
            advertise_hevc: true,
            first_h264_idr_bytes: Some(128),
            first_hevc_idr_bytes: Some(128),
            reason: None,
        }
    }

    const FAST: ProbeTiming = ProbeTiming {
        poll: Duration::from_millis(5),
        first: Duration::from_millis(5),
        max: Duration::from_millis(10),
    };
    /// Long enough that only a kick can cause a second attempt.
    const SLOW: ProbeTiming = ProbeTiming {
        poll: Duration::from_secs(600),
        first: Duration::from_secs(600),
        max: Duration::from_secs(600),
    };

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn hevc_probe_separates_final_answers_from_temporary_failures() {
        for unavailable in [
            CaptureError::DesktopSwitchAccessLost,
            CaptureError::NoActiveOutputs,
            CaptureError::Backend("0x80070057".into()),
        ] {
            assert_eq!(
                probe_selected_gpu(Err::<(), _>(unavailable), |_, _| panic!("no device")),
                ProbeOutcome::Failed
            );
        }
        assert_eq!(
            probe_selected_gpu(
                Err::<(), _>(CaptureError::UnsupportedDxgi("WARP".into())),
                |_, _| panic!("no device")
            ),
            ProbeOutcome::Unsupported
        );
        let good = verified_report(GpuVendor::Nvidia);
        let outcome = |report| probe_selected_gpu(Ok(()), |_, _| report);
        for unavailable in [
            None, // Desktop changed during the probe.
            Some(GpuProbeReport {
                gpu_hevc_verified: false,
                advertise_hevc: false,
                reason: Some("MF startup failed".into()),
                ..good.clone()
            }),
            // An unverified IDR must never authorize HEVC.
            Some(GpuProbeReport {
                first_hevc_idr_bytes: None,
                ..good.clone()
            }),
        ] {
            assert_eq!(outcome(unavailable), ProbeOutcome::Failed);
        }
        assert_eq!(
            outcome(Some(GpuProbeReport {
                gpu_hevc_verified: false,
                advertise_hevc: false,
                no_hevc_encoder: true,
                first_hevc_idr_bytes: None,
                ..good.clone()
            })),
            ProbeOutcome::NoEncoder
        );
        assert_eq!(
            outcome(Some(verified_report(GpuVendor::Other(0x1414)))),
            ProbeOutcome::Unsupported
        );
        assert_eq!(
            probe_selected_gpu(Ok(GpuVendor::Nvidia), |&vendor, policy| {
                assert_eq!(policy, HevcVendorPolicy::AllowProbedVendors);
                Some(verified_report(vendor))
            }),
            ProbeOutcome::Verified
        );
    }

    #[test]
    fn open_probe_still_offers_hevc_but_a_clean_negative_does_not() {
        let slot = ProbeSlot::default();
        assert!(slot.may_offer(), "no answer yet must not cost the session");
        slot.record(ProbeOutcome::Failed);
        assert!(slot.may_offer());
        // Basic display adapter while the driver restarts, then back.
        slot.record(ProbeOutcome::Unsupported);
        assert!(!slot.may_offer());
        slot.record(ProbeOutcome::Failed);
        assert!(slot.may_offer());
        slot.record(ProbeOutcome::NoEncoder);
        assert!(!slot.may_offer());
        slot.record(ProbeOutcome::Verified);
        assert!(!slot.may_offer(), "a final answer never changes in place");
    }

    #[test]
    fn failed_probe_is_retried_in_the_background_until_the_encoder_recovers() {
        static LOCK: Mutex<()> = Mutex::new(());
        let slot = Arc::new(ProbeSlot::default());
        let unlocked = Arc::new(AtomicBool::new(false));
        let gate = unlocked.clone();
        let mut attempts = 0;
        assert!(start_probe_in(
            slot.clone(),
            &LOCK,
            FAST,
            move |_| gate.load(Ordering::Acquire),
            move || {
                attempts += 1;
                match attempts {
                    1 | 2 => ProbeOutcome::Failed,
                    _ => ProbeOutcome::Verified,
                }
            }
        ));
        std::thread::sleep(Duration::from_millis(40));
        assert!(slot.decided.get().is_none(), "lock screen: nothing probed");
        assert!(slot.may_offer());
        unlocked.store(true, Ordering::Release);
        until("recovery", || slot.decided.get() == Some(&true));
        until("loop end", || !slot.control().running);
        assert!(!start_probe_in(
            slot,
            &LOCK,
            FAST,
            |_| true,
            || panic!("already verified")
        ));
    }

    #[test]
    fn new_connection_retries_at_once_and_stopped_probes_end() {
        use std::sync::atomic::AtomicUsize;
        static LOCK: Mutex<()> = Mutex::new(());
        let slot = Arc::new(ProbeSlot::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let start = |spawned| {
            let count = runs.clone();
            assert_eq!(
                start_probe_in(
                    slot.clone(),
                    &LOCK,
                    SLOW,
                    |_| true,
                    move || {
                        count.fetch_add(1, Ordering::AcqRel);
                        ProbeOutcome::Failed
                    }
                ),
                spawned
            );
        };
        start(true);
        until("first attempt", || runs.load(Ordering::Acquire) == 1);
        start(false);
        until("requested attempt", || runs.load(Ordering::Acquire) == 2);
        slot.stop();
        until("loop end", || !slot.control().running);
        // Turning HEVC on again starts a new loop.
        start(true);
        until("restart", || runs.load(Ordering::Acquire) == 3);
        slot.stop();
        until("loop end", || !slot.control().running);
    }

    #[test]
    fn replaced_probes_end_while_an_older_one_hangs_in_the_driver() {
        static LOCK: Mutex<()> = Mutex::new(());
        let hanging = LOCK.lock().unwrap();
        let start = |outcome: fn() -> ProbeOutcome| {
            let slot = Arc::new(ProbeSlot::default());
            assert!(start_probe_in(slot.clone(), &LOCK, FAST, |_| true, outcome));
            slot
        };
        let replaced: Vec<_> = (0..5)
            .map(|_| {
                let slot = start(|| panic!("a replaced probe must not run"));
                slot.stop();
                slot
            })
            .collect();
        until("replaced loops end", || {
            replaced.iter().all(|slot| !slot.control().running)
        });
        let latest = start(|| ProbeOutcome::Verified);
        std::thread::sleep(Duration::from_millis(20));
        assert!(latest.decided.get().is_none());
        drop(hanging);
        until("latest answer", || latest.decided.get() == Some(&true));
    }

    #[test]
    fn background_retry_waits_for_the_cooldown_and_never_retests_a_crashing_driver() {
        use tailnet_desk_capture::{BreakerRole, CircuitBreakerConfig};
        let config = |cooldown| CircuitBreakerConfig {
            failure_threshold: 1,
            cooldown_secs: Some(cooldown),
            environment_fingerprint: None,
        };
        let cooling = CrashCircuitBreaker::in_memory(config(300));
        assert!(probe_may_run(&cooling, false));
        cooling.record_failure("hevc", 1, "0x80070057");
        assert!(!probe_may_run(&cooling, true));
        assert!(cooling.hevc_recoverable(), "still worth negotiating");
        let cooled = CrashCircuitBreaker::in_memory(config(0));
        cooled.record_failure("hevc", 1, "0x80070057");
        assert!(probe_may_run(&cooled, false));

        let dir = std::env::temp_dir().join(format!("tnd-hevc-crash-{}", std::process::id()));
        let open = || {
            CrashCircuitBreaker::open_in_dir_with_config(
                &dir,
                BreakerRole::ServiceWorker,
                config(0),
            )
            .unwrap()
        };
        std::mem::forget(open().begin_gpu_attempt("hevc", 1).unwrap());
        let crashed = open();
        assert!(!probe_may_run(&crashed, false));
        assert!(probe_may_run(&crashed, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_opt_in_invalidates_negative_and_in_flight_probe_results() {
        reset_host_hevc_probe();
        let old = probe_slot();
        old.record(ProbeOutcome::NoEncoder);
        assert!(!host_hevc_advertisable(true));
        reset_host_hevc_probe();
        assert!(old.control().stop, "a replaced loop must end");
        let pending = probe_slot();
        assert!(pending.decided.get().is_none());
        reset_host_hevc_probe();
        let fresh = probe_slot();
        // A late negative result cannot suppress the newly requested probe.
        pending.record(ProbeOutcome::NoEncoder);
        assert!(host_hevc_advertisable(true));
        assert!(!host_hevc_verified());
        fresh.record(ProbeOutcome::Verified);
        assert!(host_hevc_verified());
        assert!(!host_hevc_advertisable(false));
        reset_host_hevc_probe();
    }

    #[test]
    fn gpu_path_opens_mid_session_once_the_host_encoder_is_verified() {
        static VERIFIED: AtomicBool = AtomicBool::new(false);
        let breaker = CrashCircuitBreaker::in_memory(Default::default());
        let control = |hevc| {
            CodecControl::new(hevc, None, Instant::now())
                .with_host_verified(|| VERIFIED.load(Ordering::Acquire))
        };
        let (session, plain) = (control(true), control(false));
        assert!(session.hevc_negotiated());
        assert!(!session.gpu_path_open(&breaker));
        VERIFIED.store(true, Ordering::Release);
        assert!(session.gpu_path_open(&breaker));
        assert!(!plain.gpu_path_open(&breaker));
        VERIFIED.store(false, Ordering::Release);
        assert!(session.gpu_path_open(&breaker), "never flips back");
    }

    #[test]
    fn unnegotiated_sessions_ignore_codec_messages_without_state_changes() {
        let codec = CodecControl::new(false, None, Instant::now());
        let feedback = WireMessage::VideoCodecFeedback {
            monitor_id: 1,
            failed_codec: H264AnnexB,
            reason: DecodeError,
            last_good_seq: 3,
        };
        assert_eq!(
            codec.handle_message(&feedback, Instant::now()),
            CodecMessageOutcome::HandledNoChange
        );
        assert_eq!(
            codec.handle_message(
                &WireMessage::SessionControl(ControlCommand::SetVideoCodec {
                    preference: VideoCodecPreference::H264
                }),
                Instant::now()
            ),
            CodecMessageOutcome::HandledNoChange
        );
        assert_eq!(
            codec.handle_message(&WireMessage::Ping { timestamp_ms: 1 }, Instant::now()),
            CodecMessageOutcome::NotCodecMessage
        );
        assert!(!codec.hevc_allowed());
        assert_eq!(codec.take_monitor_failures(1), 0);
        assert_eq!(codec.resume_state(), CodecSessionState::default());
    }

    #[test]
    fn deferred_downgrades_are_released_not_dropped() {
        let t0 = Instant::now();
        let codec = CodecControl::new(true, None, t0);
        assert!(codec.hevc_allowed());
        assert_eq!(
            codec.on_feedback(t0, 1, HevcAnnexB, DecodeError),
            FeedbackDecision::AcceptMonitor
        );
        assert_eq!(codec.take_monitor_failures(1), FAILED_HEVC);
        assert_eq!(
            codec.on_feedback(t0 + Duration::from_millis(100), 1, H264AnnexB, Timeout),
            FeedbackDecision::Deferred
        );
        assert_eq!(codec.take_monitor_failures(1), 0);
        assert_eq!(codec.next_deferred_due(), Some(t0 + Duration::from_secs(1)));
        assert_eq!(codec.poll_deferred(t0 + Duration::from_millis(500)), 0);
        assert_eq!(codec.poll_deferred(t0 + Duration::from_secs(1)), 1);
        assert_eq!(codec.take_monitor_failures(1), FAILED_H264);
        assert!(codec.next_deferred_due().is_none());
    }

    #[test]
    fn multi_monitor_exhaustion_downgrades_whole_session_and_resume_inherits_it() {
        let t0 = Instant::now();
        let codec = CodecControl::new(true, None, t0);
        let resume = codec.resume_handle();
        codec.on_feedback(t0, 1, HevcAnnexB, ResourceExhausted);
        assert!(codec.hevc_allowed());
        assert_eq!(
            codec.on_feedback(
                t0 + Duration::from_secs(2),
                2,
                HevcAnnexB,
                ResourceExhausted
            ),
            FeedbackDecision::DowngradeSession
        );
        assert!(!codec.hevc_allowed());
        let inherited = *resume.lock().unwrap();
        assert!(inherited.hevc_locked_out);
        let resumed = CodecControl::new(true, Some(inherited), t0 + Duration::from_secs(600));
        assert!(!resumed.hevc_allowed());
        // Even if preference switches to H264 and attempts re-promotion to Hevc,
        // session HEVC lock-out refuses the upgrade and keeps HEVC off.
        assert_eq!(
            resumed.on_preference(t0 + Duration::from_secs(601), VideoCodecPreference::H264),
            Some(PreferenceOutcome::Applied)
        );
        assert_eq!(
            resumed.on_preference(t0 + Duration::from_secs(9999), VideoCodecPreference::Hevc),
            Some(PreferenceOutcome::Refused)
        );
        assert!(!resumed.hevc_allowed());
    }

    #[test]
    fn preference_downgrade_is_immediate_and_repromotion_is_limited() {
        let t0 = Instant::now();
        let codec = CodecControl::new(true, None, t0);
        for i in 0..10 {
            let at = t0 + Duration::from_millis(i);
            assert_eq!(
                codec.on_preference(at, VideoCodecPreference::H264),
                Some(PreferenceOutcome::Applied)
            );
            assert!(!codec.hevc_allowed());
        }
        assert_eq!(
            codec.on_preference(t0 + Duration::from_secs(30), VideoCodecPreference::Auto),
            Some(PreferenceOutcome::Refused)
        );
        assert_eq!(codec.view().promotion, 0);
        assert_eq!(
            codec.on_preference(t0 + Duration::from_secs(61), VideoCodecPreference::Auto),
            Some(PreferenceOutcome::Applied)
        );
        assert_eq!(
            codec.view(),
            CodecView {
                hevc: true,
                promotion: 1
            }
        );
        assert_eq!(codec.resume_handle().lock().unwrap().repromotions, 1);
    }

    #[test]
    fn viewer_retry_clears_only_previous_hevc_failures_and_requests_one_idr() {
        use VideoCodecPreference::{Auto, Hevc, H264};
        let t = Instant::now();
        let codec = CodecControl::new(true, None, t);
        let set = |preference| {
            codec.handle_message(
                &WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference }),
                t,
            )
        };
        codec.on_feedback(t, 1, HevcAnnexB, DecodeError);
        codec.on_feedback(t, 2, H264AnnexB, DecodeError);
        assert_eq!(set(H264), CodecMessageOutcome::HandledRequestKeyframe);
        assert!(!codec.hevc_allowed());
        let saved = *codec.resume_handle().lock().unwrap();
        assert!(saved.viewer_retry_pending);
        assert_eq!(set(Auto), CodecMessageOutcome::HandledRequestKeyframe);
        assert_eq!(codec.take_monitor_failures(1), 0);
        assert_eq!(codec.take_monitor_failures(2), FAILED_H264);
        assert_eq!(set(Auto), CodecMessageOutcome::HandledNoChange);
        assert_eq!(codec.view().promotion, 1);
        assert!(codec.hevc_allowed());

        // Even if the original preference survived a failed H.264 send, a
        // manual retry of the same preference reopens the monitor ladder.
        codec.on_feedback(t, 3, HevcAnnexB, Unsupported);
        assert_eq!(set(Auto), CodecMessageOutcome::HandledRequestKeyframe);
        assert_eq!(codec.view().promotion, 2);
        assert_eq!(codec.take_monitor_failures(3), 0);

        let resumed = CodecControl::new(true, Some(saved), t);
        assert_eq!(
            resumed.on_preference(t, H264),
            Some(PreferenceOutcome::Applied)
        );
        assert!(!resumed.hevc_allowed());
        assert_eq!(
            resumed.on_preference(t, Hevc),
            Some(PreferenceOutcome::Applied)
        );
        assert!(resumed.hevc_allowed());
        assert_eq!(resumed.view().promotion, 1);
    }

    #[test]
    fn viewer_retry_cannot_override_a_runtime_host_veto() {
        let t = Instant::now();
        let codec = CodecControl::new(true, None, t);
        codec.on_feedback(t, 1, HevcAnnexB, DecodeError);
        codec.downgrade_session();
        codec.on_preference(t, VideoCodecPreference::H264);
        for pref in [VideoCodecPreference::Auto, VideoCodecPreference::Hevc] {
            assert_eq!(
                codec.on_preference(t + Duration::from_secs(600), pref),
                Some(PreferenceOutcome::Refused)
            );
            assert!(codec.resume_state().hevc_locked_out);
            assert_eq!(codec.view().promotion, 0);
            assert!(!codec.hevc_allowed());
        }
    }

    #[test]
    fn switching_between_auto_and_hevc_is_refused_while_the_session_is_locked() {
        let t = Instant::now();
        let codec = CodecControl::new(true, None, t);
        codec.downgrade_session();
        let locked = codec.resume_state();
        for preference in [VideoCodecPreference::Hevc, VideoCodecPreference::Auto] {
            assert_eq!(
                codec.handle_message(
                    &WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference }),
                    t
                ),
                CodecMessageOutcome::HandledNoChange
            );
            assert_eq!(
                codec.on_preference(t, preference),
                Some(PreferenceOutcome::Refused)
            );
        }
        assert_eq!(codec.resume_state(), locked);
        assert_eq!(
            codec.on_preference(t, VideoCodecPreference::H264),
            Some(PreferenceOutcome::Applied)
        );
    }

    #[test]
    fn duplicate_set_video_codec_is_idempotent_without_keyframe_spam() {
        let t0 = Instant::now();
        let codec = CodecControl::new(true, None, t0);
        let msg =
            |preference| WireMessage::SessionControl(ControlCommand::SetVideoCodec { preference });

        // Initial preference is Auto: sending duplicate Auto is a no-op.
        assert_eq!(
            codec.handle_message(&msg(VideoCodecPreference::Auto), t0),
            CodecMessageOutcome::HandledNoChange
        );
        // Actual change Auto -> Hevc requests a keyframe once; duplicate Hevc does not.
        assert_eq!(
            codec.handle_message(&msg(VideoCodecPreference::Hevc), t0),
            CodecMessageOutcome::HandledRequestKeyframe
        );
        assert_eq!(
            codec.handle_message(&msg(VideoCodecPreference::Hevc), t0),
            CodecMessageOutcome::HandledNoChange
        );
        // Downgrade Hevc -> H264 requests a keyframe once; repeated H264 (e.g. from a
        // ViewOnly peer) must be idempotent and never spam keyframe requests.
        assert_eq!(
            codec.handle_message(&msg(VideoCodecPreference::H264), t0),
            CodecMessageOutcome::HandledRequestKeyframe
        );
        for i in 1..=20u64 {
            assert_eq!(
                codec.handle_message(
                    &msg(VideoCodecPreference::H264),
                    t0 + Duration::from_millis(i)
                ),
                CodecMessageOutcome::HandledNoChange
            );
        }
        assert!(!codec.hevc_allowed());
        // Refused upgrade inside cooldown is HandledNoChange.
        assert_eq!(
            codec.handle_message(
                &msg(VideoCodecPreference::Auto),
                t0 + Duration::from_secs(30)
            ),
            CodecMessageOutcome::HandledNoChange
        );
        // After cooldown, upgrade applies once and duplicate Auto is HandledNoChange.
        assert_eq!(
            codec.handle_message(
                &msg(VideoCodecPreference::Auto),
                t0 + Duration::from_secs(61)
            ),
            CodecMessageOutcome::HandledRequestKeyframe
        );
        assert_eq!(
            codec.handle_message(
                &msg(VideoCodecPreference::Auto),
                t0 + Duration::from_secs(62)
            ),
            CodecMessageOutcome::HandledNoChange
        );
    }

    #[test]
    fn host_budget_downgrade_pins_h264() {
        let codec = CodecControl::new(true, None, Instant::now());
        codec.downgrade_session();
        assert!(!codec.hevc_allowed());
        assert!(codec.resume_handle().lock().unwrap().hevc_locked_out);
    }

    #[tokio::test]
    async fn deferred_timer_releases_feedback() {
        let t0 = Instant::now();
        let codec = Arc::new(CodecControl::new(true, None, t0));
        codec.on_feedback(Instant::now(), 4, HevcAnnexB, DecodeError);
        codec.take_monitor_failures(4);
        assert_eq!(
            codec.on_feedback(Instant::now(), 4, H264AnnexB, DecodeError),
            FeedbackDecision::Deferred
        );
        let runner = codec.clone();
        let task = tokio::spawn(async move { runner.run_deferred().await });
        let released = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let bits = codec.take_monitor_failures(4);
                if bits != 0 {
                    return bits;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("deferred feedback released");
        assert_eq!(released, FAILED_H264);
        task.abort();
    }

    #[test]
    fn runtime_kill_switch_defaults_off_and_blocks_hevc_even_with_verified_gpu() {
        let default_opts = ServiceHostOptions::default();
        assert!(!default_opts.allow_hevc);
        assert!(!host_hevc_effective(&default_opts, true));
        assert!(!host_hevc_effective(
            &crate::store::default_host_options(),
            true
        ));

        let enabled_opts = ServiceHostOptions {
            allow_hevc: true,
            ..crate::store::default_host_options()
        };
        assert!(host_hevc_effective(&enabled_opts, true));
        assert!(!host_hevc_effective(&enabled_opts, false));

        // host_hevc_advertisable(false) must remain false unconditionally.
        assert!(!host_hevc_advertisable(false));
    }
}
