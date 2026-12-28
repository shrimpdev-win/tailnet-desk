//! Persistent crash-loop circuit breaker for GPU Zero-Copy / MFT encoders.
//!
//! If a GPU driver or Media Foundation transform hard-crashes `--host-worker`
//! (access violation, TDR hang, or abrupt termination) before producing a
//! verified healthy frame, the on-disk marker retains an `in_flight` record.
//! On subsequent restarts, consecutive crashes reaching `failure_threshold`
//! (default: 2) automatically disable GPU/HEVC paths so the host boots cleanly
//! into the safe CPU H.264 / DirtyRect fallback without locking out an
//! unattended machine.
//!
//! Security boundary:
//! - The marker never lives in `%TEMP%` (world-influenced locations). Without
//!   `LOCALAPPDATA` the breaker runs purely in memory.
//! - [`CrashCircuitBreaker::open_in_dir`] refuses directories or marker files
//!   that are reparse points (symlinks / junctions / mount points), never opens
//!   an existing reparse marker, and replaces the marker atomically via a
//!   same-directory temporary file + rename.
//! - Only a lingering `in_flight` record counts as a crash. Normal (non-panic)
//!   guard drops and [`CrashCircuitBreaker::mark_clean_shutdown`] clear it.

use crate::CaptureError;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use windows::{
    core::Interface,
    Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    },
};

const STATE_VERSION: u32 = 1;
const DEFAULT_FAILURE_THRESHOLD: u32 = 2;
const MAX_MARKER_BYTES: u64 = 64 * 1024;

/// `FILE_ATTRIBUTE_REPARSE_POINT` (symlinks, junctions, mount points, cloud placeholders).
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
/// `FILE_FLAG_OPEN_REPARSE_POINT`: open the reparse point itself, never its target.
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Process role owning a marker file. Each role uses a distinct file so the
/// LocalSystem service worker and the interactive in-app host never share or
/// clobber each other's crash history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BreakerRole {
    /// `--host-worker` spawned by the Windows service.
    ServiceWorker,
    /// Host embedded in the interactive Tauri application.
    InAppHost,
}

impl BreakerRole {
    pub const fn marker_file_name(self) -> &'static str {
        match self {
            Self::ServiceWorker => "gpu_breaker_service.json",
            Self::InAppHost => "gpu_breaker_inapp.json",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerConfig {
    /// Consecutive crashes or unrecovered GPU/MFT failures required to trip.
    pub failure_threshold: u32,
    /// Optional cooldown after which a single half-open probe is permitted.
    /// `None` keeps GPU/HEVC disabled until manually reset or the environment
    /// fingerprint (app/driver version) changes.
    pub cooldown_secs: Option<u64>,
    /// Optional app + GPU driver version string. When it changes relative to
    /// the stored state, a previously tripped breaker resets automatically.
    pub environment_fingerprint: Option<String>,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: DEFAULT_FAILURE_THRESHOLD,
            cooldown_secs: None,
            environment_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InFlightAttempt {
    pub codec: String,
    pub adapter_luid: u64,
    pub pid: u32,
    pub started_at_unix_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerState {
    pub version: u32,
    pub in_flight: Option<InFlightAttempt>,
    pub consecutive_failures: u32,
    /// The part of `consecutive_failures` caused by HEVC. Only a working HEVC
    /// stream clears it. Absent in markers of older versions.
    #[serde(default)]
    pub hevc_failures: u32,
    /// GPU H.264 has worked and did not trip since: failures of HEVC do not disable it.
    #[serde(default)]
    pub h264_healthy: bool,
    pub gpu_disabled: bool,
    pub hevc_disabled: bool,
    pub tripped_at_unix_secs: Option<u64>,
    pub last_failure_unix_secs: Option<u64>,
    pub last_codec: Option<String>,
    pub last_adapter_luid: Option<u64>,
    pub trip_reason: Option<String>,
    pub environment_fingerprint: Option<String>,
}

impl Default for CircuitBreakerState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            in_flight: None,
            consecutive_failures: 0,
            hevc_failures: 0,
            h264_healthy: false,
            gpu_disabled: false,
            hevc_disabled: false,
            tripped_at_unix_secs: None,
            last_failure_unix_secs: None,
            last_codec: None,
            last_adapter_luid: None,
            trip_reason: None,
            environment_fingerprint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CircuitBreakerStatus {
    pub gpu_allowed: bool,
    pub hevc_allowed: bool,
    pub tripped: bool,
    pub consecutive_failures: u32,
    pub failure_threshold: u32,
    pub trip_reason: Option<String>,
}

/// Lightweight read-only view for diagnostics and UI surfaces. Unlike
/// [`CircuitBreakerState`] it never exposes crash details or adapter LUIDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakerStatusSnapshot {
    /// GPU Zero-Copy paths are currently allowed (including a half-open probe).
    pub gpu_allowed: bool,
    pub consecutive_failures: u32,
    /// Consecutive failures required to trip ([`CircuitBreakerConfig::failure_threshold`]).
    pub max_failures: u32,
    /// This breaker was opened on a tripped marker and reset because the
    /// supplied environment fingerprint (app / GPU driver) differs from the
    /// stored one. Cleared again if the new environment trips the breaker.
    pub auto_recovered: bool,
    pub environment_fingerprint: Option<String>,
}

struct Inner {
    path: PathBuf,
    config: CircuitBreakerConfig,
    state: CircuitBreakerState,
    active_attempts: u32,
    persist_enabled: bool,
    closed: bool,
    auto_recovered: bool,
}

impl Inner {
    /// `false` when the state should be on disk and is not.
    fn persist(&self, what: &str) -> bool {
        if !self.persist_enabled {
            return true;
        }
        if let Err(err) = persist_state(&self.path, &self.state) {
            tracing::warn!(%err, path = %self.path.display(), "Failed to persist {what}");
            return false;
        }
        true
    }
}

/// Thread-safe, disk-backed crash-loop circuit breaker for GPU/HEVC MFT paths.
#[derive(Clone)]
pub struct CrashCircuitBreaker {
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for CrashCircuitBreaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = self.status();
        f.debug_struct("CrashCircuitBreaker")
            .field("gpu_allowed", &status.gpu_allowed)
            .field("hevc_allowed", &status.hevc_allowed)
            .field("consecutive_failures", &status.consecutive_failures)
            .field("trip_reason", &status.trip_reason)
            .finish()
    }
}

/// Prefix of [`CircuitBreakerState::trip_reason`] when the previous process
/// died inside a GPU/MFT call, as opposed to a driver that returned an error.
const CRASH_REASON: &str = "unclean exit during GPU";

impl CrashCircuitBreaker {
    /// Returns `%LOCALAPPDATA%\TailnetDesk`, or `None` when `LOCALAPPDATA` is
    /// unset/relative. There is intentionally NO `%TEMP%` / `ProgramData`
    /// fallback: callers must run the breaker in memory instead.
    pub fn default_marker_dir() -> Option<PathBuf> {
        marker_dir_from_env(std::env::var_os("LOCALAPPDATA"))
    }

    /// Opens the role-specific marker under [`Self::default_marker_dir`]. Falls
    /// back to an in-memory breaker (never a temp directory) when the directory
    /// is unavailable or rejected by the reparse-point security checks.
    pub fn open_default(role: BreakerRole, config: CircuitBreakerConfig) -> Self {
        let Some(dir) = Self::default_marker_dir() else {
            tracing::warn!("LOCALAPPDATA unavailable; GPU circuit breaker runs in memory only");
            return Self::in_memory(config);
        };
        match Self::open_in_dir_with_config(&dir, role, config.clone()) {
            Ok(breaker) => breaker,
            Err(err) => {
                tracing::warn!(%err, dir = %dir.display(), "GPU circuit breaker marker rejected; running in memory only");
                Self::in_memory(config)
            }
        }
    }

    /// Creates an in-memory breaker (no disk I/O) useful for unit tests or stateless probes.
    pub fn in_memory(config: CircuitBreakerConfig) -> Self {
        let state = CircuitBreakerState {
            environment_fingerprint: config.environment_fingerprint.clone(),
            ..Default::default()
        };
        Self {
            inner: Arc::new(Mutex::new(Inner {
                path: PathBuf::new(),
                config: normalize_config(config),
                state,
                active_attempts: 0,
                persist_enabled: false,
                closed: false,
                auto_recovered: false,
            })),
        }
    }

    /// Reads the environment fingerprint persisted for `role` inside `dir`
    /// without opening the breaker, so nothing is reset, crash-accounted or
    /// written. `None` when the marker is absent, unreadable, refused by the
    /// reparse-point checks, or carries no fingerprint.
    ///
    /// Callers use it to keep the stored fingerprint when the current
    /// environment cannot be identified, so an unidentifiable GPU is never
    /// mistaken for a changed one.
    pub fn stored_environment_fingerprint(dir: &Path, role: BreakerRole) -> Option<String> {
        // `ensure_safe_dir` would create a missing directory; a peek must not.
        fs::symlink_metadata(dir).ok()?;
        ensure_safe_dir(dir).ok()?;
        load_state(&dir.join(role.marker_file_name()))
            .ok()??
            .environment_fingerprint
    }

    /// Opens (creating if needed) the role-specific marker inside `dir` with
    /// default settings. See [`Self::open_in_dir_with_config`].
    pub fn open_in_dir(dir: &Path, role: BreakerRole) -> Result<Self, CaptureError> {
        Self::open_in_dir_with_config(dir, role, CircuitBreakerConfig::default())
    }

    /// Opens (creating if needed) `dir/<role marker>`.
    ///
    /// Returns an error when `dir` or an existing marker file is a reparse
    /// point (symlink / junction / mount point) or not of the expected kind.
    pub fn open_in_dir_with_config(
        dir: &Path,
        role: BreakerRole,
        config: CircuitBreakerConfig,
    ) -> Result<Self, CaptureError> {
        Self::open_in_dir_at(dir, role, config, unix_now)
    }

    fn open_in_dir_at(
        dir: &Path,
        role: BreakerRole,
        config: CircuitBreakerConfig,
        now: impl FnOnce() -> u64,
    ) -> Result<Self, CaptureError> {
        ensure_safe_dir(dir)?;
        let path = dir.join(role.marker_file_name());
        let state = load_state(&path)?.unwrap_or_default();
        Ok(Self::from_loaded(path, config, state, now()))
    }

    fn from_loaded(
        path: PathBuf,
        config: CircuitBreakerConfig,
        mut state: CircuitBreakerState,
        now: u64,
    ) -> Self {
        let mut config = normalize_config(config);
        let mut dirty = false;
        let mut auto_recovered = false;

        // A version that could not be read is no evidence of another driver.
        if let (Some(expected), Some(stored)) = (
            &config.environment_fingerprint,
            &state.environment_fingerprint,
        ) {
            if only_driver_version_unread(expected, stored) {
                config.environment_fingerprint = Some(stored.clone());
            }
        }

        // Reset a previously tripped breaker if the app or GPU driver changed.
        if let Some(expected) = &config.environment_fingerprint {
            if state.environment_fingerprint.as_deref() != Some(expected.as_str()) {
                // Older service versions wrote permanent trips with no
                // fingerprint. Retire those once on the first versioned open.
                if state.environment_fingerprint.is_some()
                    || state.gpu_disabled
                    || state.hevc_disabled
                {
                    auto_recovered = state.gpu_disabled || state.hevc_disabled;
                    tracing::info!(
                        old = ?state.environment_fingerprint,
                        new = %expected,
                        auto_recovered,
                        "GPU circuit breaker environment fingerprint changed; resetting state"
                    );
                    state = CircuitBreakerState::default();
                }
                state.environment_fingerprint = Some(expected.clone());
                dirty = true;
            }
        }

        // A lingering in_flight marker means the prior process died abruptly inside GPU/MFT code.
        if let Some(crashed) = state.in_flight.take() {
            let reason = format!(
                "{CRASH_REASON} {} session on adapter LUID 0x{:016x} (pid {})",
                crashed.codec, crashed.adapter_luid, crashed.pid
            );
            tracing::warn!(
                codec = %crashed.codec,
                luid = format_args!("0x{:016x}", crashed.adapter_luid),
                pid = crashed.pid,
                failures = state.consecutive_failures + 1,
                threshold = config.failure_threshold,
                "Detected prior GPU/MFT crash from circuit breaker marker"
            );
            record_failure(&mut state, &config, &crashed.codec, now, reason);
            state.last_codec = Some(crashed.codec);
            state.last_adapter_luid = Some(crashed.adapter_luid);
            dirty = true;
        }

        let inner = Inner {
            path,
            config,
            state,
            active_attempts: 0,
            persist_enabled: true,
            closed: false,
            auto_recovered,
        };
        if dirty {
            inner.persist("circuit breaker startup state");
        }
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns whether GPU Zero-Copy paths are currently allowed.
    pub fn allow_gpu(&self) -> bool {
        self.allow_gpu_at(unix_now())
    }

    /// Returns whether GPU HEVC encoding is currently allowed.
    pub fn allow_hevc(&self) -> bool {
        self.allow_hevc_at(unix_now())
    }

    /// Whether the last trip came from a process crash inside the driver.
    /// Such a driver must only be retested by an explicit new attempt (a new
    /// connection), never by a background retry that could end a live session.
    pub fn tripped_by_crash(&self) -> bool {
        crash_tripped(&self.lock().state)
    }

    /// Whether GPU HEVC works now or can come back by itself: a trip caused by
    /// ordinary driver errors heals after its cooldown. `false` for a crash
    /// trip still cooling down and for a breaker that never retries.
    pub fn hevc_recoverable(&self) -> bool {
        self.hevc_recoverable_at(unix_now())
    }

    fn hevc_recoverable_at(&self, now: u64) -> bool {
        if self.allow_hevc_at(now) && self.allow_gpu_at(now) {
            return true;
        }
        let guard = self.lock();
        guard.config.cooldown_secs.is_some() && !crash_tripped(&guard.state)
    }

    fn allow_gpu_at(&self, now: u64) -> bool {
        let guard = self.lock();
        is_allowed(
            guard.state.gpu_disabled,
            guard.state.tripped_at_unix_secs,
            guard.config.cooldown_secs,
            now,
        )
    }

    fn allow_hevc_at(&self, now: u64) -> bool {
        let guard = self.lock();
        is_allowed(
            guard.state.gpu_disabled || guard.state.hevc_disabled,
            guard.state.tripped_at_unix_secs,
            guard.config.cooldown_secs,
            now,
        )
    }

    /// Returns a snapshot of the current circuit breaker status.
    pub fn status(&self) -> CircuitBreakerStatus {
        self.status_at(unix_now())
    }

    fn status_at(&self, now: u64) -> CircuitBreakerStatus {
        let guard = self.lock();
        let gpu_allowed = is_allowed(
            guard.state.gpu_disabled,
            guard.state.tripped_at_unix_secs,
            guard.config.cooldown_secs,
            now,
        );
        let hevc_allowed = is_allowed(
            guard.state.gpu_disabled || guard.state.hevc_disabled,
            guard.state.tripped_at_unix_secs,
            guard.config.cooldown_secs,
            now,
        );
        CircuitBreakerStatus {
            gpu_allowed,
            hevc_allowed,
            tripped: !gpu_allowed || !hevc_allowed,
            consecutive_failures: guard.state.consecutive_failures,
            failure_threshold: guard.config.failure_threshold,
            trip_reason: guard.state.trip_reason.clone(),
        }
    }

    /// Returns the lightweight read-only [`BreakerStatusSnapshot`].
    pub fn status_snapshot(&self) -> BreakerStatusSnapshot {
        self.status_snapshot_at(unix_now())
    }

    fn status_snapshot_at(&self, now: u64) -> BreakerStatusSnapshot {
        let guard = self.lock();
        BreakerStatusSnapshot {
            gpu_allowed: is_allowed(
                guard.state.gpu_disabled,
                guard.state.tripped_at_unix_secs,
                guard.config.cooldown_secs,
                now,
            ),
            consecutive_failures: guard.state.consecutive_failures,
            max_failures: guard.config.failure_threshold,
            auto_recovered: guard.auto_recovered,
            environment_fingerprint: guard.state.environment_fingerprint.clone(),
        }
    }

    /// Persists an `in_flight` marker BEFORE calling into GPU/MFT drivers.
    ///
    /// Returns `None` when the circuit breaker is currently tripped, or when the
    /// marker cannot be written: a crash would then go unnoticed. That is no
    /// failure of the driver, so the next attempt is free to try again.
    /// Call [`AttemptGuard::mark_healthy`] once the encoder produces a verified
    /// IDR frame, [`AttemptGuard::disarm`] on clean cancellation, or
    /// [`AttemptGuard::mark_failed`] on fatal GPU/MFT error.
    pub fn begin_gpu_attempt(&self, codec: &str, adapter_luid: u64) -> Option<AttemptGuard> {
        self.begin_gpu_attempt_at(codec, adapter_luid, unix_now())
    }

    fn begin_gpu_attempt_at(
        &self,
        codec: &str,
        adapter_luid: u64,
        now: u64,
    ) -> Option<AttemptGuard> {
        let mut guard = self.lock();
        if guard.closed {
            return None;
        }
        let disabled = guard.state.gpu_disabled || (is_hevc(codec) && guard.state.hevc_disabled);
        // After cooldown only one transform may test a previously tripped
        // driver. Normal multi-monitor startup remains concurrent.
        if disabled && guard.active_attempts != 0 {
            return None;
        }
        if !is_allowed(
            disabled,
            guard.state.tripped_at_unix_secs,
            guard.config.cooldown_secs,
            now,
        ) {
            return None;
        }
        let previous = guard.state.clone();
        guard.state.in_flight = Some(InFlightAttempt {
            codec: codec.to_string(),
            adapter_luid,
            pid: std::process::id(),
            started_at_unix_secs: now,
        });
        guard.state.last_codec = Some(codec.to_string());
        guard.state.last_adapter_luid = Some(adapter_luid);
        if !guard.persist("GPU attempt marker") {
            guard.state = previous;
            return None;
        }
        guard.active_attempts = guard.active_attempts.saturating_add(1);
        Some(AttemptGuard {
            breaker: self.clone(),
            codec: codec.to_string(),
            adapter_luid,
            resolved: false,
        })
    }

    /// Records a fatal GPU/MFT failure outside an active [`AttemptGuard`].
    pub fn record_failure(&self, codec: &str, adapter_luid: u64, reason: impl Into<String>) {
        self.record_failure_at(codec, adapter_luid, reason.into(), unix_now());
    }

    fn record_failure_at(&self, codec: &str, adapter_luid: u64, reason: String, now: u64) {
        let mut guard = self.lock();
        if guard.closed {
            return;
        }
        guard.active_attempts = guard.active_attempts.saturating_sub(1);
        if guard.active_attempts == 0 {
            guard.state.in_flight = None;
        }
        guard.state.last_codec = Some(codec.to_string());
        guard.state.last_adapter_luid = Some(adapter_luid);
        let config = guard.config.clone();
        record_failure(&mut guard.state, &config, codec, now, reason);
        if guard.state.gpu_disabled || guard.state.hevc_disabled {
            // The new environment tripped as well: it is no longer "recovered".
            guard.auto_recovered = false;
        }
        guard.persist("circuit breaker failure");
    }

    /// Marks the active GPU/MFT session healthy, clearing consecutive failures.
    /// When multiple concurrent attempts exist (e.g., multi-monitor startup),
    /// the on-disk `in_flight` marker remains armed until the last guard resolves.
    pub fn record_healthy(&self) {
        self.record_healthy_codec(None);
    }

    /// Clears the failures of `codec` only, or of both with `None`.
    fn record_healthy_codec(&self, codec: Option<&str>) {
        let mut guard = self.lock();
        if guard.closed {
            return;
        }
        guard.active_attempts = guard.active_attempts.saturating_sub(1);
        if guard.active_attempts == 0 {
            guard.state.in_flight = None;
        }
        let threshold = guard.config.failure_threshold;
        let state = &mut guard.state;
        let hevc = state.hevc_failures;
        match codec {
            Some(codec) if is_hevc(codec) => {
                state.consecutive_failures = state.consecutive_failures.saturating_sub(hevc);
                state.hevc_failures = 0;
            }
            Some(_) => {
                state.consecutive_failures = hevc;
                state.h264_healthy = true;
            }
            None => {
                state.consecutive_failures = 0;
                state.hevc_failures = 0;
            }
        }
        // H.264 works again, but HEVC still has to prove itself after its cooldown.
        state.gpu_disabled = false;
        state.hevc_disabled &= state.hevc_failures >= threshold;
        if !state.hevc_disabled {
            state.tripped_at_unix_secs = None;
            state.trip_reason = None;
        }
        guard.persist("healthy circuit breaker state");
    }

    /// Clears all failure counters and re-enables GPU/HEVC paths.
    pub fn reset(&self) {
        let mut guard = self.lock();
        if guard.closed {
            return;
        }
        // A manual retry can race an in-progress initialization on another
        // monitor. Never erase that guard or lose its crash protection.
        guard.state = CircuitBreakerState {
            environment_fingerprint: guard.config.environment_fingerprint.clone(),
            in_flight: guard.state.in_flight.take(),
            ..CircuitBreakerState::default()
        };
        guard.persist("reset circuit breaker state");
    }

    /// Call on a graceful process shutdown (service stop, app exit). Removes any
    /// residual `in_flight` record so the next start does not misclassify a
    /// clean exit as a GPU/MFT crash. Failure counters are preserved. All
    /// clones stop accepting attempts or writing late results to this marker.
    pub fn mark_clean_shutdown(&self) {
        let mut guard = self.lock();
        guard.closed = true;
        guard.active_attempts = 0;
        if guard.state.in_flight.take().is_some() {
            guard.persist("clean shutdown marker");
        }
    }

    fn clear_in_flight(&self) {
        let mut guard = self.lock();
        guard.active_attempts = guard.active_attempts.saturating_sub(1);
        if guard.active_attempts == 0 && guard.state.in_flight.take().is_some() {
            guard.persist("disarmed circuit breaker marker");
        }
    }

    /// Returns a clone of the persisted state struct (primarily for diagnostics/tests).
    pub fn state_snapshot(&self) -> CircuitBreakerState {
        self.lock().state.clone()
    }

    /// Whether this breaker writes its state to disk.
    pub fn is_persistent(&self) -> bool {
        self.lock().persist_enabled
    }
}

/// RAII guard for a single GPU/MFT initialization or first-IDR attempt.
///
/// - If the process hard-crashes before this guard is resolved, `in_flight`
///   stays persisted on disk and is counted on the next worker boot.
/// - If a Rust panic unwinds through the guard, `Drop` records a failure.
/// - A normal (non-panicking) drop without resolution is a clean cancellation
///   and only clears `in_flight`.
pub struct AttemptGuard {
    breaker: CrashCircuitBreaker,
    codec: String,
    adapter_luid: u64,
    resolved: bool,
}

impl AttemptGuard {
    /// Marks the GPU/MFT attempt healthy (e.g. verified first IDR produced) and
    /// clears the earlier failures of its codec.
    pub fn mark_healthy(mut self) {
        self.resolved = true;
        self.breaker.record_healthy_codec(Some(&self.codec));
    }

    /// Cleanly cancels the attempt (e.g. normal shutdown before first frame)
    /// without counting a crash.
    pub fn disarm(mut self) {
        self.resolved = true;
        self.breaker.clear_in_flight();
    }

    /// Records an explicit failure for this attempt.
    pub fn mark_failed(mut self, reason: impl Into<String>) {
        self.resolved = true;
        self.breaker
            .record_failure(&self.codec, self.adapter_luid, reason);
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if self.resolved {
            return;
        }
        self.resolved = true;
        if std::thread::panicking() {
            self.breaker.record_failure(
                &self.codec,
                self.adapter_luid,
                format!("unhandled unwind during GPU {} attempt", self.codec),
            );
        } else {
            self.breaker.clear_in_flight();
        }
    }
}

/// Upper bound on enumerated adapters so a misbehaving driver can never spin.
const MAX_PROBED_ADAPTERS: u32 = 16;
/// Microsoft Basic Render Driver (WARP), reported when no real GPU driver is loaded.
const BASIC_RENDER_ADAPTER: (u32, u32) = (0x1414, 0x008c);

/// Identifies the primary hardware display adapter and its driver as
/// `vvvv:dddd:ssssssss:rr;drv=a.b.c.d` (PCI vendor / device / subsystem /
/// revision and user-mode driver version), for use inside
/// [`CircuitBreakerConfig::environment_fingerprint`].
///
/// This is a read-only DXGI enumeration: no D3D device is created and no
/// vendor encoder is loaded, so it is safe to run before the breaker decides
/// whether GPU paths may start. Returns `None` and never panics when DXGI is
/// unavailable or only software adapters exist (headless / Session 0 hosts,
/// or a GPU driver that has just crashed back to the basic display driver).
pub fn primary_adapter_fingerprint() -> Option<String> {
    // SAFETY: IDXGIFactory1 supplies its own IID and windows-rs owns the returned COM reference.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for index in 0..MAX_PROBED_ADAPTERS {
        // SAFETY: Valid factory and index. Enumeration ends at DXGI_ERROR_NOT_FOUND
        // and any other failure is treated the same way: nothing identified.
        let adapter = unsafe { factory.EnumAdapters1(index) }.ok()?;
        // SAFETY: The adapter reference stays alive for both read-only queries.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
            || (desc.VendorId, desc.DeviceId) == BASIC_RENDER_ADAPTER
        {
            continue;
        }
        // SAFETY: Read-only query; no device is instantiated. Asking for
        // `IDXGIDevice` support yields the user-mode driver version, the same
        // value Windows reports as the adapter's `DriverVersion`.
        let driver = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok();
        return Some(format_adapter_fingerprint(
            desc.VendorId,
            desc.DeviceId,
            desc.SubSysId,
            desc.Revision,
            driver,
        ));
    }
    None
}

const UNKNOWN_DRIVER: &str = "unknown";

/// Whether `expected` is `stored` without the driver version: same app, same GPU.
fn only_driver_version_unread(expected: &str, stored: &str) -> bool {
    expected
        .strip_suffix(UNKNOWN_DRIVER)
        .is_some_and(|known| known.ends_with(";drv=") && stored.starts_with(known))
}

fn format_adapter_fingerprint(
    vendor: u32,
    device: u32,
    subsystem: u32,
    revision: u32,
    driver_version: Option<i64>,
) -> String {
    let driver = driver_version.map_or_else(
        || UNKNOWN_DRIVER.to_owned(),
        |version| {
            let part = |shift: u32| (version >> shift) & 0xffff;
            format!("{}.{}.{}.{}", part(48), part(32), part(16), part(0))
        },
    );
    format!("{vendor:04x}:{device:04x}:{subsystem:08x}:{revision:02x};drv={driver}")
}

fn crash_tripped(state: &CircuitBreakerState) -> bool {
    (state.gpu_disabled || state.hevc_disabled)
        && state
            .trip_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(CRASH_REASON))
}

fn normalize_config(mut config: CircuitBreakerConfig) -> CircuitBreakerConfig {
    if config.failure_threshold == 0 {
        config.failure_threshold = 1;
    }
    config
}

fn is_allowed(
    disabled: bool,
    tripped_at: Option<u64>,
    cooldown_secs: Option<u64>,
    now: u64,
) -> bool {
    if !disabled {
        return true;
    }
    match (tripped_at, cooldown_secs) {
        (Some(tripped), Some(cooldown)) => now.saturating_sub(tripped) >= cooldown,
        _ => false,
    }
}

fn is_hevc(codec: &str) -> bool {
    codec.eq_ignore_ascii_case("hevc") || codec.eq_ignore_ascii_case("h265")
}

fn record_failure(
    state: &mut CircuitBreakerState,
    config: &CircuitBreakerConfig,
    codec: &str,
    now: u64,
    reason: String,
) {
    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    let hevc = is_hevc(codec);
    if hevc {
        state.hevc_failures = state.hevc_failures.saturating_add(1);
    }
    state.last_failure_unix_secs = Some(now);
    // Each codec trips on its own failures. A single one of each proves nothing.
    let hevc_tripped = state.hevc_failures >= config.failure_threshold;
    let others = state
        .consecutive_failures
        .saturating_sub(state.hevc_failures);
    if others >= config.failure_threshold {
        state.h264_healthy = false;
    }
    let gpu_disabled = others >= config.failure_threshold || (hevc_tripped && !state.h264_healthy);
    if gpu_disabled || (hevc && hevc_tripped) {
        state.gpu_disabled = gpu_disabled;
        state.hevc_disabled = true;
        state.tripped_at_unix_secs = Some(now);
        state.trip_reason = Some(reason);
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

fn marker_dir_from_env(local_app_data: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let base = PathBuf::from(local_app_data?);
    base.is_absolute().then(|| base.join("TailnetDesk"))
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn refused(path: &Path, what: &str) -> CaptureError {
    CaptureError::Backend(format!(
        "refusing GPU circuit breaker {what} at {}",
        path.display()
    ))
}

/// Verifies no existing non-root component of `dir` is a reparse point,
/// creates `dir` if missing, and verifies `dir` itself is a real directory.
fn ensure_safe_dir(dir: &Path) -> Result<(), CaptureError> {
    if dir.as_os_str().is_empty() {
        return Err(refused(dir, "empty directory path"));
    }
    // Reject any existing ancestor that is a symlink/junction BEFORE creating
    // subdirectories so `create_dir_all` can never traverse a reparse point.
    for ancestor in dir.ancestors() {
        if ancestor.as_os_str().is_empty() || ancestor.parent().is_none() {
            continue;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if is_reparse(&meta) => {
                return Err(refused(
                    ancestor,
                    "directory that is a reparse point (symlink/junction)",
                ));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(refused(ancestor, "directory path that is not a directory"));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CaptureError::Backend(format!(
                    "stat {}: {err}",
                    ancestor.display()
                )));
            }
        }
    }
    if fs::symlink_metadata(dir).is_err() {
        fs::create_dir_all(dir)
            .map_err(|e| CaptureError::Backend(format!("create {}: {e}", dir.display())))?;
    }
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| CaptureError::Backend(format!("stat {}: {e}", dir.display())))?;
    if is_reparse(&meta) {
        return Err(refused(
            dir,
            "directory that is a reparse point (symlink/junction)",
        ));
    }
    if !meta.is_dir() {
        return Err(refused(dir, "directory path that is not a directory"));
    }
    Ok(())
}

/// Reads the marker without ever following a reparse point. `Ok(None)` when absent.
fn read_marker(path: &Path) -> Result<Option<Vec<u8>>, CaptureError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_reparse(&meta) => {
            return Err(refused(
                path,
                "marker that is a reparse point (symlink/junction)",
            ))
        }
        Ok(meta) if !meta.is_file() => return Err(refused(path, "marker that is not a file")),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CaptureError::Backend(format!(
                "stat {}: {err}",
                path.display()
            )))
        }
    }
    // Re-validate on the opened handle so a swap between stat and open is still caught.
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CaptureError::Backend(format!(
                "open {}: {err}",
                path.display()
            )))
        }
    };
    let meta = file
        .metadata()
        .map_err(|e| CaptureError::Backend(format!("stat {}: {e}", path.display())))?;
    if is_reparse(&meta) || !meta.is_file() {
        return Err(refused(
            path,
            "marker that is a reparse point (symlink/junction)",
        ));
    }
    if meta.len() > MAX_MARKER_BYTES {
        return Err(refused(path, "oversized marker"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    Read::take(&mut file, MAX_MARKER_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| CaptureError::Backend(format!("read {}: {e}", path.display())))?;
    Ok(Some(bytes))
}

/// `Err` only for security refusals / unreadable markers. Corrupt or
/// unsupported-schema content is treated as a fresh state.
fn load_state(path: &Path) -> Result<Option<CircuitBreakerState>, CaptureError> {
    let bytes = match read_marker(path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "Unable to read GPU circuit breaker marker");
            return Err(err);
        }
    };
    Ok(
        match serde_json::from_slice::<CircuitBreakerState>(&bytes) {
            Ok(state) if state.version == STATE_VERSION => Some(state),
            Ok(other) => {
                tracing::warn!(
                    version = other.version,
                    path = %path.display(),
                    "Ignoring GPU circuit breaker marker with unsupported schema version"
                );
                None
            }
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "Ignoring corrupted GPU circuit breaker marker");
                None
            }
        },
    )
}

/// Atomically replaces `path` via a fresh same-directory temp file + rename.
/// Never writes through an existing reparse point and never falls back to an
/// in-place (link-following) write.
fn persist_state(path: &Path, state: &CircuitBreakerState) -> std::io::Result<()> {
    let refuse = |what: &str| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing {what} at {}", path.display()),
        )
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| refuse("marker without parent directory"))?;
    ensure_safe_dir(dir).map_err(|e| std::io::Error::other(e.to_string()))?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if is_reparse(&meta) || !meta.is_file() {
            return Err(refuse("reparse-point or non-file marker"));
        }
    }
    let payload = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| refuse("marker without a name"))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = dir.join(format!(
        ".{file_name}.{}.{nanos}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    // `create_new` refuses any pre-planted file or link with the same name.
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()
    })();
    if let Err(err) = written {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tailnet_desk_cb_test_{name}_{}_{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn temp_marker(name: &str) -> (PathBuf, Cleanup) {
        let dir = temp_dir(name);
        (dir.join(ROLE.marker_file_name()), Cleanup(dir))
    }

    const ROLE: BreakerRole = BreakerRole::ServiceWorker;

    /// Opens a marker of [`temp_marker`] the way the service does.
    fn open(path: &Path) -> CrashCircuitBreaker {
        open_with(path, CircuitBreakerConfig::default())
    }

    fn open_with(path: &Path, config: CircuitBreakerConfig) -> CrashCircuitBreaker {
        open_at(path, config, unix_now())
    }

    fn open_at(path: &Path, config: CircuitBreakerConfig, now: u64) -> CrashCircuitBreaker {
        CrashCircuitBreaker::open_in_dir_at(path.parent().unwrap(), ROLE, config, || now).unwrap()
    }

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Creates a directory junction (no admin/developer-mode privilege needed).
    fn make_junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn two_simulated_hard_crashes_trip_breaker_and_force_cpu_fallback() {
        let (path, _cleanup) = temp_marker("hard_crash");

        // Boot 1: allowed, start GPU HEVC attempt, then hard-crash (forget guard so Drop never runs).
        let cb1 = open(&path);
        assert!(cb1.is_persistent());
        assert!(cb1.allow_gpu());
        assert!(cb1.allow_hevc());
        let guard1 = cb1.begin_gpu_attempt("hevc", 0x10d85).unwrap();
        std::mem::forget(guard1);

        // Boot 2: detects crash #1 (1 < 2 -> still allowed to retry once).
        let cb2 = open(&path);
        assert_eq!(cb2.status().consecutive_failures, 1);
        assert!(cb2.allow_gpu());
        assert!(cb2.allow_hevc());
        let guard2 = cb2.begin_gpu_attempt("hevc", 0x10d85).unwrap();
        std::mem::forget(guard2);

        // Boot 3: detects crash #2 (2 >= 2 -> TRIPPED!). GPU/HEVC disabled.
        let cb3 = open(&path);
        let status = cb3.status();
        assert_eq!(status.consecutive_failures, 2);
        assert!(status.tripped);
        assert!(!cb3.allow_gpu());
        assert!(!cb3.allow_hevc());
        assert!(cb3.begin_gpu_attempt("hevc", 0x10d85).is_none());
        assert!(cb3.begin_gpu_attempt("h264", 0x10d85).is_none());
        assert!(status.trip_reason.unwrap().contains("hevc"));

        // Boot 4: stays disabled across restarts until reset.
        let cb4 = open(&path);
        assert!(!cb4.allow_gpu());
        assert!(!cb4.allow_hevc());

        cb4.reset();
        assert!(cb4.allow_gpu());
        assert!(cb4.allow_hevc());
        assert_eq!(cb4.status().consecutive_failures, 0);
    }

    #[test]
    fn healthy_completion_resets_single_crash_and_disarm_does_not_penalize() {
        let (path, _cleanup) = temp_marker("healthy_reset");

        let cb1 = open(&path);
        let g1 = cb1.begin_gpu_attempt("hevc", 0x10d85).unwrap();
        std::mem::forget(g1);

        let cb2 = open(&path);
        assert_eq!(cb2.status().consecutive_failures, 1);
        let g2 = cb2.begin_gpu_attempt("hevc", 0x10d85).unwrap();
        g2.disarm();
        assert_eq!(cb2.status().consecutive_failures, 1);
        assert!(cb2.state_snapshot().in_flight.is_none());

        let g3 = cb2.begin_gpu_attempt("hevc", 0x10d85).unwrap();
        g3.mark_healthy();
        assert_eq!(cb2.status().consecutive_failures, 0);
        assert!(cb2.allow_gpu());

        let cb3 = open(&path);
        assert_eq!(cb3.status().consecutive_failures, 0);
        assert!(cb3.allow_gpu());
    }

    #[test]
    fn normal_drop_clears_in_flight_but_panic_unwind_and_explicit_failure_count() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        {
            let _cancelled = cb.begin_gpu_attempt("h264", 0x1234).unwrap();
            assert!(cb.state_snapshot().in_flight.is_some());
        }
        // Normal (non-panicking) drop is a clean cancellation, not a crash.
        assert_eq!(cb.status().consecutive_failures, 0);
        assert!(cb.state_snapshot().in_flight.is_none());

        let cb_panic = cb.clone();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = cb_panic.begin_gpu_attempt("h264", 0x1234).unwrap();
            panic!("simulated GPU driver panic");
        }));
        assert!(unwound.is_err());
        assert_eq!(cb.status().consecutive_failures, 1);
        assert!(cb.allow_gpu());

        let g2 = cb.begin_gpu_attempt("h264", 0x1234).unwrap();
        g2.mark_failed("MFT_E_HARDWARE_FAILED");
        assert_eq!(cb.status().consecutive_failures, 2);
        assert!(!cb.allow_gpu());
        assert!(!cb.allow_hevc());
    }

    #[test]
    fn clean_shutdown_removes_residual_in_flight_so_restart_is_not_a_crash() {
        let dir = temp_dir("clean_shutdown");
        let _cleanup = Cleanup(dir.clone());

        let cb1 = CrashCircuitBreaker::open_in_dir(&dir, BreakerRole::ServiceWorker).unwrap();
        let guard = cb1.begin_gpu_attempt("hevc", 7).unwrap();
        // Guard leaked (e.g. owned by a thread that never finished) but the
        // process shuts down gracefully.
        std::mem::forget(guard);
        assert!(cb1.state_snapshot().in_flight.is_some());
        cb1.mark_clean_shutdown();
        assert!(cb1.state_snapshot().in_flight.is_none());

        let cb2 = CrashCircuitBreaker::open_in_dir(&dir, BreakerRole::ServiceWorker).unwrap();
        assert_eq!(cb2.status().consecutive_failures, 0);
        assert!(cb2.allow_gpu());

        // Without mark_clean_shutdown, a residual in_flight still counts as a crash.
        std::mem::forget(cb2.begin_gpu_attempt("hevc", 7).unwrap());
        let cb3 = CrashCircuitBreaker::open_in_dir(&dir, BreakerRole::ServiceWorker).unwrap();
        assert_eq!(cb3.status().consecutive_failures, 1);
    }

    #[test]
    fn clean_shutdown_blocks_late_probes_and_writes_from_cloned_guards() {
        let (path, _cleanup) = temp_marker("shutdown_race");
        let cb = open(&path);
        let probe = cb.clone();
        let late_success = probe.begin_gpu_attempt("hevc", 7).unwrap();
        let late_failure = probe.begin_gpu_attempt("h264", 7).unwrap();
        cb.mark_clean_shutdown();
        assert!(probe.begin_gpu_attempt("hevc", 7).is_none());

        let restarted = open(&path);
        assert_eq!(restarted.status().consecutive_failures, 0);
        let active = restarted.begin_gpu_attempt("hevc", 8).unwrap();
        late_success.mark_healthy();
        late_failure.mark_failed("shutdown interrupted initialization");
        cb.mark_clean_shutdown();
        assert_eq!(
            load_state(&path).unwrap().unwrap(),
            restarted.state_snapshot()
        );
        active.mark_healthy();
    }

    #[test]
    fn manual_reset_preserves_in_progress_attempts() {
        let cb = CrashCircuitBreaker::in_memory(CircuitBreakerConfig::default());
        cb.record_failure("hevc", 7, "first failure");
        let probe = cb.begin_gpu_attempt("hevc", 7).unwrap();
        cb.reset();
        assert_eq!(cb.status().consecutive_failures, 0);
        assert!(cb.state_snapshot().in_flight.is_some());
        probe.mark_healthy();
        assert!(cb.state_snapshot().in_flight.is_none());
    }

    #[test]
    fn roles_use_distinct_marker_files() {
        let dir = temp_dir("roles");
        let _cleanup = Cleanup(dir.clone());
        assert_ne!(
            BreakerRole::ServiceWorker.marker_file_name(),
            BreakerRole::InAppHost.marker_file_name()
        );
        let svc = CrashCircuitBreaker::open_in_dir(&dir, BreakerRole::ServiceWorker).unwrap();
        std::mem::forget(svc.begin_gpu_attempt("hevc", 1).unwrap());
        assert!(dir.join("gpu_breaker_service.json").is_file());

        let inapp = CrashCircuitBreaker::open_in_dir(&dir, BreakerRole::InAppHost).unwrap();
        assert_eq!(inapp.status().consecutive_failures, 0);
        let svc2 = CrashCircuitBreaker::open_in_dir(&dir, BreakerRole::ServiceWorker).unwrap();
        assert_eq!(svc2.status().consecutive_failures, 1);
        // Atomic replace leaves no temp files behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn open_in_dir_rejects_junction_directory_and_reparse_marker() {
        let root = temp_dir("reparse");
        let _cleanup = Cleanup(root.clone());
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();

        let junction = root.join("junction_dir");
        assert!(make_junction(&junction, &real), "mklink /J must succeed");
        let err = CrashCircuitBreaker::open_in_dir(&junction, BreakerRole::ServiceWorker)
            .expect_err("junction directory must be refused");
        assert!(err.to_string().contains("reparse"), "{err}");
        assert!(!real.join("gpu_breaker_service.json").exists());

        // Non-existent child under a junction ancestor must also be refused before create_dir_all.
        let nested = junction.join("nested_child");
        let err = CrashCircuitBreaker::open_in_dir(&nested, BreakerRole::ServiceWorker)
            .expect_err("child under junction ancestor must be refused");
        assert!(err.to_string().contains("reparse"), "{err}");
        assert!(!real.join("nested_child").exists());

        // Marker path itself is a junction (reparse point) -> refused, never opened.
        let safe = root.join("safe");
        fs::create_dir_all(&safe).unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        assert!(make_junction(
            &safe.join("gpu_breaker_inapp.json"),
            &elsewhere
        ));
        let err = CrashCircuitBreaker::open_in_dir(&safe, BreakerRole::InAppHost)
            .expect_err("reparse marker must be refused");
        assert!(err.to_string().contains("reparse"), "{err}");
        // The other role in the same (safe) dir still works.
        assert!(CrashCircuitBreaker::open_in_dir(&safe, BreakerRole::ServiceWorker).is_ok());

        // File symlink marker (only when the OS grants symlink privilege).
        let target = root.join("target.json");
        fs::write(&target, b"{}").unwrap();
        let link = safe.join("gpu_breaker_service.json");
        let _ = fs::remove_file(&link);
        if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
            assert!(CrashCircuitBreaker::open_in_dir(&safe, BreakerRole::ServiceWorker).is_err());
            assert_eq!(fs::read(&target).unwrap(), b"{}");
        }
    }

    #[test]
    fn default_marker_dir_never_uses_temp() {
        assert_eq!(marker_dir_from_env(None), None);
        assert_eq!(marker_dir_from_env(Some("relative\\path".into())), None);
        assert_eq!(
            marker_dir_from_env(Some("C:\\Users\\alice\\AppData\\Local".into())),
            Some(PathBuf::from(
                "C:\\Users\\alice\\AppData\\Local\\TailnetDesk"
            ))
        );
        if let Some(dir) = CrashCircuitBreaker::default_marker_dir() {
            assert!(dir.is_absolute());
            assert!(dir.ends_with("TailnetDesk"));
            assert!(!dir.starts_with(std::env::temp_dir()));
        }
    }

    #[test]
    fn cooldown_allows_half_open_probe_and_environment_change_resets_breaker() {
        let (path, _cleanup) = temp_marker("cooldown_env");

        let cfg = CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown_secs: Some(300),
            environment_fingerprint: Some("app=1.2.0;drv=32.0.1".into()),
        };
        let cb = open_at(&path, cfg.clone(), 1000);
        cb.record_failure_at("hevc", 1, "crash 1".into(), 1001);
        cb.record_failure_at("hevc", 1, "crash 2".into(), 1002);
        assert!(!cb.allow_gpu_at(1002));
        assert!(!cb.allow_gpu_at(1301));
        // Cooldown expired at 1302 -> half-open allows probe.
        assert!(cb.allow_gpu_at(1302));
        assert!(cb.allow_hevc_at(1302));
        let probe = cb.begin_gpu_attempt_at("hevc", 1, 1302).unwrap();
        assert!(cb.begin_gpu_attempt_at("hevc", 2, 1302).is_none());
        probe.mark_healthy();
        assert!(cb.allow_gpu_at(1303));
        assert_eq!(cb.status_at(1303).consecutive_failures, 0);

        // Re-trip and verify driver upgrade fingerprint resets sticky trip.
        cb.record_failure_at("hevc", 1, "crash A".into(), 2000);
        cb.record_failure_at("hevc", 1, "crash B".into(), 2001);
        assert!(!cb.allow_gpu_at(2005));

        let upgraded = CircuitBreakerConfig {
            environment_fingerprint: Some("app=1.2.0;drv=32.0.2".into()),
            ..cfg
        };
        let cb_new = open_at(&path, upgraded, 2006);
        assert!(cb_new.allow_gpu_at(2006));
        assert!(cb_new.allow_hevc_at(2006));
        assert_eq!(cb_new.status_at(2006).consecutive_failures, 0);
    }

    #[test]
    fn a_working_h264_encoder_does_not_hide_hevc_crashes() {
        let (path, _cleanup) = temp_marker("per_codec");
        let cfg = CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown_secs: Some(300),
            environment_fingerprint: None,
        };
        let open = |now| open_at(&path, cfg.clone(), now);
        // HEVC crashes in each process, but GPU H.264 worked before that.
        for now in [1000, 1010] {
            let running = open(now);
            running
                .begin_gpu_attempt_at("h264", 1, now)
                .unwrap()
                .mark_healthy();
            std::mem::forget(running.begin_gpu_attempt_at("hevc", 1, now).unwrap());
        }
        let tripped = open(1020);
        assert_eq!(tripped.status_at(1020).consecutive_failures, 2);
        assert!(!tripped.allow_hevc_at(1021));
        assert!(tripped.begin_gpu_attempt_at("hevc", 1, 1021).is_none());

        // The H.264 encoder that works stays in use and does not lift the trip.
        let h264 = tripped.begin_gpu_attempt_at("h264", 1, 1021).unwrap();
        h264.mark_healthy();
        assert!(!tripped.allow_hevc_at(1021));
        assert!(tripped.tripped_by_crash());
        // HEVC gets a single try after the cooldown.
        let hevc = tripped.begin_gpu_attempt_at("hevc", 1, 1320).unwrap();
        std::mem::forget(hevc);
        let again = open(1330);
        assert!(!again.allow_hevc_at(1331));

        // A real HEVC picture clears the record.
        let hevc = again.begin_gpu_attempt_at("hevc", 1, 1700).unwrap();
        hevc.mark_healthy();
        assert_eq!(again.status_at(1700).consecutive_failures, 0);
        assert!(again.allow_hevc_at(1700) && !again.tripped_by_crash());

        // HEVC does not clear H.264 failures either.
        again.record_failure_at("h264", 1, "error".into(), 1701);
        let hevc = again.begin_gpu_attempt_at("hevc", 1, 1702).unwrap();
        hevc.mark_healthy();
        assert_eq!(again.status_at(1702).consecutive_failures, 1);
        again.record_failure_at("h264", 1, "error".into(), 1703);
        assert!(!again.allow_gpu_at(1704));
    }

    #[test]
    fn one_failure_of_each_codec_does_not_trip_the_breaker() {
        let cfg = CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown_secs: Some(300),
            environment_fingerprint: None,
        };
        for first in ["hevc", "h264"] {
            let breaker = CrashCircuitBreaker::in_memory(cfg.clone());
            let fail = |codec, now| breaker.record_failure_at(codec, 1, "error".into(), now);
            let h264 = breaker.begin_gpu_attempt_at("h264", 1, 1000).unwrap();
            h264.mark_healthy();
            let second = if first == "hevc" { "h264" } else { "hevc" };
            fail(first, 1000);
            fail(second, 1001);
            assert!(breaker.allow_gpu_at(1002) && breaker.allow_hevc_at(1002));
            // The next failure stops only its own codec if that is HEVC.
            fail(second, 1003);
            assert!(!breaker.allow_hevc_at(1004));
            assert_eq!(breaker.allow_gpu_at(1004), second == "hevc");
        }
    }

    #[test]
    fn a_marker_without_hevc_failures_is_still_read() {
        let (path, _cleanup) = temp_marker("old_marker");
        open(&path).record_failure("h264", 1, "error");
        let mut old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for field in ["hevcFailures", "h264Healthy"] {
            old.as_object_mut().unwrap().remove(field).unwrap();
        }
        fs::write(&path, old.to_string()).unwrap();
        let reopened = open(&path);
        assert_eq!(reopened.status().consecutive_failures, 1);
    }

    #[test]
    fn driver_errors_are_recoverable_but_crashes_and_permanent_trips_are_not() {
        let cfg = CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown_secs: Some(300),
            environment_fingerprint: None,
        };
        let errors = CrashCircuitBreaker::in_memory(cfg.clone());
        assert!(errors.hevc_recoverable_at(1000));
        errors.record_failure_at("h264", 1, "0x80070057".into(), 1000);
        errors.record_failure_at("h264", 1, "0x80070057".into(), 1000);
        assert!(!errors.allow_hevc_at(1001));
        assert!(!errors.tripped_by_crash());
        assert!(errors.hevc_recoverable_at(1001));

        // Two abrupt exits inside the driver, each found by the next process.
        let (path, _cleanup) = temp_marker("crash_trip");
        for now in [1000, 1010] {
            let running = open_at(&path, cfg.clone(), now);
            std::mem::forget(running.begin_gpu_attempt_at("hevc", 1, now).unwrap());
        }
        let crashed = open_at(&path, cfg.clone(), 1020);
        assert!(crashed.tripped_by_crash());
        assert!(!crashed.hevc_recoverable_at(1021));
        // The reason survives a further restart, and the cooldown still allows
        // one explicit retest.
        let reopened = open_at(&path, cfg, 1400);
        assert!(reopened.tripped_by_crash());
        assert!(reopened.hevc_recoverable_at(1400));

        let permanent = CrashCircuitBreaker::in_memory(CircuitBreakerConfig {
            failure_threshold: 1,
            cooldown_secs: None,
            environment_fingerprint: None,
        });
        permanent.record_failure_at("gpu", 0, "store unavailable".into(), 1000);
        assert!(!permanent.hevc_recoverable_at(9_000_000));
    }

    #[test]
    fn corrupt_marker_file_does_not_panic_and_fails_cleanly() {
        let (path, _cleanup) = temp_marker("corrupt");
        fs::write(&path, b"{truncated json...").unwrap();
        let cb = open(&path);
        assert!(cb.allow_gpu());
        assert_eq!(cb.status().consecutive_failures, 0);
    }

    #[test]
    fn concurrent_guards_keep_in_flight_armed_until_all_resolve() {
        let (path, _cleanup) = temp_marker("concurrent_guards");

        let cb1 = open(&path);
        let g_mon0 = cb1.begin_gpu_attempt("hevc", 0x10d85).unwrap();
        let g_mon1 = cb1.begin_gpu_attempt("hevc", 0x10d85).unwrap();

        // Monitor 0 succeeds while Monitor 1 is still initializing GPU MFT.
        g_mon0.mark_healthy();
        assert!(
            cb1.state_snapshot().in_flight.is_some(),
            "in_flight marker must remain armed while another guard is active"
        );
        // Simulate hard crash inside Monitor 1 before it resolves.
        std::mem::forget(g_mon1);

        let cb2 = open(&path);
        assert_eq!(cb2.status().consecutive_failures, 1);
    }

    #[test]
    fn an_attempt_without_a_marker_on_disk_is_refused_until_it_can_be_written() {
        let (path, _cleanup) = temp_marker("unwritable");
        let cb = open(&path);
        // A folder in place of the marker makes every write fail.
        fs::create_dir(&path).unwrap();
        assert!(cb.begin_gpu_attempt("h264", 1).is_none());
        assert!(cb.begin_gpu_attempt("hevc", 1).is_none());
        assert_eq!(cb.state_snapshot(), CircuitBreakerState::default());
        assert!(cb.allow_gpu() && cb.allow_hevc());

        fs::remove_dir(&path).unwrap();
        let attempt = cb.begin_gpu_attempt("hevc", 1).unwrap();
        assert!(load_state(&path).unwrap().unwrap().in_flight.is_some());
        attempt.mark_healthy();
        assert!(load_state(&path).unwrap().unwrap().in_flight.is_none());
    }

    fn fingerprint_config(fingerprint: &str) -> CircuitBreakerConfig {
        CircuitBreakerConfig {
            failure_threshold: 2,
            cooldown_secs: None,
            environment_fingerprint: Some(fingerprint.into()),
        }
    }

    #[test]
    fn tripped_breaker_stays_tripped_on_same_fingerprint_and_auto_recovers_on_change() {
        let (path, _cleanup) = temp_marker("auto_heal");
        let old_env = "app=1.2.0;gpu=10de:2684:16f310de:a1;drv=32.0.15.6094";
        let new_env = "app=1.2.0;gpu=10de:2684:16f310de:a1;drv=32.0.15.7283";

        let cb = open_with(&path, fingerprint_config(old_env));
        cb.record_failure("hevc", 1, "crash 1");
        cb.record_failure("hevc", 1, "crash 2");
        let tripped = cb.status_snapshot();
        assert!(!tripped.gpu_allowed);
        assert_eq!((tripped.consecutive_failures, tripped.max_failures), (2, 2));
        assert!(!tripped.auto_recovered);
        assert_eq!(tripped.environment_fingerprint.as_deref(), Some(old_env));

        // Same app + driver: the 2/2 trip survives every restart.
        for _ in 0..2 {
            let same = open_with(&path, fingerprint_config(old_env));
            assert_eq!(same.status_snapshot(), tripped);
            assert!(!same.allow_gpu());
            assert!(!same.allow_hevc());
            assert!(same.begin_gpu_attempt("h264", 1).is_none());
        }

        // GPU driver upgrade: the breaker heals itself and says so.
        let healed = open_with(&path, fingerprint_config(new_env));
        let snapshot = healed.status_snapshot();
        assert!(snapshot.auto_recovered);
        assert!(snapshot.gpu_allowed);
        assert_eq!(
            (snapshot.consecutive_failures, snapshot.max_failures),
            (0, 2)
        );
        assert_eq!(snapshot.environment_fingerprint.as_deref(), Some(new_env));
        assert!(healed.allow_hevc());
        assert!(healed.state_snapshot().trip_reason.is_none());

        // The recovery is reported once: the next start in the same (new)
        // environment is an ordinary healthy open.
        let reopened = open_with(&path, fingerprint_config(new_env));
        assert!(!reopened.status_snapshot().auto_recovered);
        assert!(reopened.allow_gpu());

        // A single failure keeps the recovery; tripping again withdraws it.
        healed.record_failure("hevc", 1, "new driver crash 1");
        assert!(healed.status_snapshot().auto_recovered);
        healed.record_failure("hevc", 1, "new driver crash 2");
        let retripped = healed.status_snapshot();
        assert!(!retripped.gpu_allowed);
        assert!(!retripped.auto_recovered);
        assert_eq!(retripped.consecutive_failures, 2);
    }

    #[test]
    fn an_unreadable_driver_version_keeps_the_trip_and_the_stored_fingerprint() {
        let (path, _cleanup) = temp_marker("driver_unread");
        let gpu = "gpu=10de:2684:16f310de:a1";
        let env = format!("app=1.2.0;{gpu};drv=32.0.15.6094");
        let open = |env: &str| open_with(&path, fingerprint_config(env));
        let cb = open(&env);
        cb.record_failure("hevc", 1, "crash 1");
        cb.record_failure("hevc", 1, "crash 2");
        let tripped = cb.status_snapshot();

        let unread = open(&format!("app=1.2.0;{gpu};drv=unknown"));
        assert_eq!(unread.status_snapshot(), tripped);
        assert!(!unread.allow_gpu());
        // The version is readable again: still nothing has changed.
        assert_eq!(open(&env).status_snapshot(), tripped);

        // Another app version or GPU is a change, with or without the driver.
        for other in [
            "app=1.2.1;gpu=10de:2684:16f310de:a1;drv=unknown",
            "app=1.2.0;gpu=1002:2684:16f310de:a1;drv=unknown",
        ] {
            assert!(!only_driver_version_unread(other, &env), "{other}");
        }
        assert!(open(&format!("app=1.2.1;{gpu};drv=unknown")).allow_gpu());
    }

    #[test]
    fn auto_recovery_covers_legacy_trips_but_not_untripped_or_unfingerprinted_opens() {
        // A permanent trip written before fingerprints existed heals once.
        let (path, _cleanup) = temp_marker("auto_heal_legacy");
        let legacy = open(&path);
        legacy.record_failure("hevc", 1, "crash 1");
        legacy.record_failure("hevc", 1, "crash 2");
        assert!(legacy.state_snapshot().environment_fingerprint.is_none());
        // Opening without a fingerprint never resets anything.
        let still = open(&path);
        assert!(!still.allow_gpu());
        assert!(!still.status_snapshot().auto_recovered);
        let healed = open_with(&path, fingerprint_config("env-a"));
        assert!(healed.status_snapshot().auto_recovered);
        assert!(healed.allow_gpu());

        // One failure below the threshold is cleared by an environment change,
        // but nothing was tripped so there is no recovery to report.
        healed.record_failure("hevc", 1, "single crash");
        assert_eq!(healed.status_snapshot().consecutive_failures, 1);
        let changed = open_with(&path, fingerprint_config("env-b"));
        let snapshot = changed.status_snapshot();
        assert!(!snapshot.auto_recovered);
        assert!(snapshot.gpu_allowed);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert_eq!(snapshot.environment_fingerprint.as_deref(), Some("env-b"));

        // One counted crash plus a second one still in flight would trip on the
        // next start, but a crash of the old environment is not held against
        // the new one.
        std::mem::forget(changed.begin_gpu_attempt("hevc", 1).unwrap());
        let once = open_with(&path, fingerprint_config("env-b"));
        assert_eq!(once.status_snapshot().consecutive_failures, 1);
        std::mem::forget(once.begin_gpu_attempt("hevc", 1).unwrap());
        let moved = open_with(&path, fingerprint_config("env-c"));
        let snapshot = moved.status_snapshot();
        assert!(snapshot.gpu_allowed);
        assert!(!snapshot.auto_recovered);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert!(moved.state_snapshot().in_flight.is_none());
    }

    #[test]
    fn status_snapshot_reports_half_open_cooldown_and_serializes_camel_case() {
        let cfg = CircuitBreakerConfig {
            cooldown_secs: Some(300),
            ..fingerprint_config("env-a")
        };
        let cb = CrashCircuitBreaker::in_memory(cfg);
        cb.record_failure_at("hevc", 1, "crash 1".into(), 1000);
        cb.record_failure_at("hevc", 1, "crash 2".into(), 1001);
        assert!(!cb.status_snapshot_at(1300).gpu_allowed);
        assert!(cb.status_snapshot_at(1301).gpu_allowed);

        let snapshot = cb.status_snapshot_at(1300);
        let wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "gpuAllowed": false,
                "consecutiveFailures": 2,
                "maxFailures": 2,
                "autoRecovered": false,
                "environmentFingerprint": "env-a",
            })
        );
        assert_eq!(
            serde_json::from_value::<BreakerStatusSnapshot>(wire).unwrap(),
            snapshot
        );
    }

    #[test]
    fn stored_fingerprint_peek_is_read_only_and_refuses_unsafe_locations() {
        let root = temp_dir("peek");
        let _cleanup = Cleanup(root.clone());
        let role = BreakerRole::ServiceWorker;

        // Absent directory or marker: nothing stored and nothing created.
        let missing = root.join("missing");
        assert_eq!(
            CrashCircuitBreaker::stored_environment_fingerprint(&missing, role),
            None
        );
        assert!(!missing.exists());
        let dir = root.join("store");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            CrashCircuitBreaker::stored_environment_fingerprint(&dir, role),
            None
        );
        assert!(!dir.join(role.marker_file_name()).exists());

        // A marker without fingerprint (legacy) reports none.
        let legacy = CrashCircuitBreaker::open_in_dir(&dir, role).unwrap();
        legacy.record_failure("hevc", 1, "crash");
        assert_eq!(
            CrashCircuitBreaker::stored_environment_fingerprint(&dir, role),
            None
        );

        // Peeking a tripped marker with a lingering in-flight attempt changes nothing.
        let cb =
            CrashCircuitBreaker::open_in_dir_with_config(&dir, role, fingerprint_config("env-a"))
                .unwrap();
        std::mem::forget(cb.begin_gpu_attempt("hevc", 1).unwrap());
        std::mem::forget(cb.begin_gpu_attempt("hevc", 1).unwrap());
        cb.record_failure("hevc", 1, "crash 2");
        assert!(!cb.allow_gpu());
        assert!(cb.state_snapshot().in_flight.is_some());
        let marker = dir.join(role.marker_file_name());
        let before = fs::read(&marker).unwrap();
        for _ in 0..2 {
            assert_eq!(
                CrashCircuitBreaker::stored_environment_fingerprint(&dir, role).as_deref(),
                Some("env-a")
            );
        }
        assert_eq!(fs::read(&marker).unwrap(), before);
        // Roles stay isolated.
        assert_eq!(
            CrashCircuitBreaker::stored_environment_fingerprint(&dir, BreakerRole::InAppHost),
            None
        );

        // Corrupt content and reparse-point directories yield nothing.
        fs::write(&marker, b"{truncated json...").unwrap();
        assert_eq!(
            CrashCircuitBreaker::stored_environment_fingerprint(&dir, role),
            None
        );
        fs::write(&marker, &before).unwrap();
        let junction = root.join("junction");
        assert!(make_junction(&junction, &dir), "mklink /J must succeed");
        assert_eq!(
            CrashCircuitBreaker::stored_environment_fingerprint(&junction, role),
            None
        );
    }

    #[test]
    fn adapter_fingerprint_is_well_formed_stable_and_never_panics() {
        assert_eq!(
            format_adapter_fingerprint(
                0x10de,
                0x2684,
                0x16f3_10de,
                0xa1,
                Some((32 << 48) | (15 << 16) | 6094)
            ),
            "10de:2684:16f310de:a1;drv=32.0.15.6094"
        );
        assert_eq!(
            format_adapter_fingerprint(0x8086, 0x9a49, 0, 1, None),
            "8086:9a49:00000000:01;drv=unknown"
        );
        // A different driver build must yield a different fingerprint.
        assert_ne!(
            format_adapter_fingerprint(0x10de, 0x2684, 0, 0, Some(1)),
            format_adapter_fingerprint(0x10de, 0x2684, 0, 0, Some(2))
        );

        // The live probe may legitimately find nothing (headless CI, Session 0)
        // but must be deterministic and never report the software rasterizer.
        let probed = primary_adapter_fingerprint();
        assert_eq!(probed, primary_adapter_fingerprint());
        if let Some(fingerprint) = probed {
            let (ids, driver) = fingerprint.split_once(";drv=").unwrap();
            let parts: Vec<_> = ids.split(':').collect();
            assert_eq!(parts.len(), 4, "{fingerprint}");
            assert!(parts
                .iter()
                .all(|part| u32::from_str_radix(part, 16).is_ok()));
            assert!(!ids.starts_with("1414:008c"), "{fingerprint}");
            assert!(
                driver == "unknown"
                    || (driver.split('.').count() == 4
                        && driver.split('.').all(|n| n.parse::<u16>().is_ok())),
                "{fingerprint}"
            );
        }
    }
}
