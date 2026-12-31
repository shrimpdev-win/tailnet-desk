//! A process-local view of Windows memory pressure. Availability is advisory:
//! even after a good sample a large capture allocation must be fallible.
use crate::CaptureError;
use std::sync::{
    atomic::{
        AtomicU64,
        Ordering::{Acquire, Relaxed, Release},
    },
    Mutex,
};
use windows::Win32::{
    Foundation::HANDLE,
    System::{
        JobObjects::{
            JobObjectExtendedLimitInformation, QueryInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY,
            JOB_OBJECT_LIMIT_PROCESS_MEMORY,
        },
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX},
        SystemInformation::{GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::GetCurrentProcess,
    },
};

const MIB: u64 = 1 << 20;
const SAMPLE_MS: u64 = 250;
// Keep enough commit for the session, input and recovery rather than one more picture.
const CONTROL_RESERVE: u64 = 96 * MIB;
const CRITICAL_HOLD_MS: u64 = 1_500;
const LOW_HOLD_MS: u64 = 3_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Pressure {
    Normal,
    Low,
    Critical,
}

impl Pressure {
    pub fn is_low(self) -> bool {
        self >= Self::Low
    }

    pub fn is_critical(self) -> bool {
        self == Self::Critical
    }

    pub fn cap_fps(self, requested: u8) -> u8 {
        match self {
            Self::Normal => requested,
            Self::Low => requested.min(10),
            Self::Critical => requested.min(2),
        }
    }
}

fn classify(status: &MEMORYSTATUSEX) -> Pressure {
    // A large paging file can hide exhausted RAM. Conversely, memory can still
    // be resident when Windows has almost no commit left for a new allocation.
    let total = status.ullTotalPageFile;
    // A small process quota need not mean permanent suspension. Keep a hard
    // floor for control traffic and leave room for a full desktop on recovery.
    let stop = (total / 2).clamp(160 * MIB, 256 * MIB);
    let slow = (total / 12)
        .clamp(384 * MIB, 1536 * MIB)
        .min(total - total / 4);
    if status.ullAvailPhys <= 128 * MIB || status.ullAvailPageFile <= stop {
        Pressure::Critical
    } else if status.ullAvailPhys <= (status.ullTotalPhys / 16).clamp(256 * MIB, 1024 * MIB)
        || status.ullAvailPageFile <= slow
    {
        Pressure::Low
    } else {
        Pressure::Normal
    }
}

struct Monitor {
    refresh: Mutex<()>,
    next_sample: AtomicU64,
    available_commit: AtomicU64,
    critical_until: AtomicU64,
    low_until: AtomicU64,
}

impl Monitor {
    const fn new() -> Self {
        Self {
            refresh: Mutex::new(()),
            next_sample: AtomicU64::new(0),
            available_commit: AtomicU64::new(u64::MAX),
            critical_until: AtomicU64::new(0),
            low_until: AtomicU64::new(0),
        }
    }

    fn level(&self, now: u64) -> Pressure {
        if now < self.critical_until.load(Relaxed) {
            Pressure::Critical
        } else if now < self.low_until.load(Relaxed) {
            Pressure::Low
        } else {
            Pressure::Normal
        }
    }

    // Higher pressure takes effect immediately. A healthier sample never
    // cancels another thread's recent allocation failure or restarts a codec early.
    fn hold(&self, now: u64, level: Pressure) {
        if level.is_critical() {
            self.critical_until
                .fetch_max(now + CRITICAL_HOLD_MS, Relaxed);
        }
        if level.is_low() {
            self.low_until.fetch_max(now + LOW_HOLD_MS, Relaxed);
        }
    }

    fn poll(&self, now: u64, read: impl FnOnce() -> Option<MEMORYSTATUSEX>) -> Pressure {
        if now < self.next_sample.load(Acquire) {
            return self.level(now);
        }
        // Serialize only an expired sample. Publish its deadline last so a
        // second capture cannot race ahead with the previous commit budget.
        let _writer = self.refresh.lock().unwrap_or_else(|p| p.into_inner());
        if now >= self.next_sample.load(Relaxed) {
            let sample = read();
            // Don't leave a stale hard limit behind when the query itself fails.
            self.available_commit.store(
                sample.as_ref().map_or(u64::MAX, |s| s.ullAvailPageFile),
                Relaxed,
            );
            if let Some(status) = sample {
                self.hold(now, classify(&status));
            }
            // Recheck headroom before large allocations resume, even if the
            // last sample just before recovery looked healthy or was unavailable.
            let critical_until = self.critical_until.load(Relaxed);
            let mut next = now + SAMPLE_MS;
            if now < critical_until {
                next = next.min(critical_until);
            }
            self.next_sample.store(next, Release);
        }
        self.level(now)
    }

    fn can_grow(&self, bytes: u64) -> bool {
        self.available_commit
            .load(Relaxed)
            .saturating_sub(CONTROL_RESERVE)
            >= bytes
    }
}

static MONITOR: Monitor = Monitor::new();

fn ticks() -> u64 {
    // SAFETY: GetTickCount64 has no arguments and uses a monotonic uptime clock.
    unsafe { GetTickCount64() }
}

fn private_bytes() -> Option<u64> {
    let mut usage = PROCESS_MEMORY_COUNTERS_EX::default();
    // SAFETY: EX starts with PROCESS_MEMORY_COUNTERS and the size selects the
    // extended layout. The current-process pseudohandle does not need closing.
    unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            std::ptr::addr_of_mut!(usage).cast(),
            size_of_val(&usage) as u32,
        )
    }
    .ok()?;
    Some(usage.PrivateUsage as u64)
}

fn process_budget() -> Option<(u64, u64)> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // SAFETY: A null handle queries the caller's own immediate job. Ordinary
    // desktop processes may be outside any job; the system sample still applies.
    unsafe {
        QueryInformationJobObject(
            HANDLE::default(),
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of_mut!(limits).cast(),
            size_of_val(&limits) as u32,
            None,
        )
    }
    .ok()?;
    let flags = limits.BasicLimitInformation.LimitFlags;
    // A shared job's limit gives an upper bound. Never consume the owner's
    // violation notifications to estimate how much sibling processes use.
    let limit = match (
        flags.contains(JOB_OBJECT_LIMIT_PROCESS_MEMORY),
        flags.contains(JOB_OBJECT_LIMIT_JOB_MEMORY),
    ) {
        (true, true) => limits.ProcessMemoryLimit.min(limits.JobMemoryLimit),
        (true, false) => limits.ProcessMemoryLimit,
        (false, true) => limits.JobMemoryLimit,
        (false, false) => return None,
    } as u64;
    Some((limit, limit.saturating_sub(private_bytes()?)))
}

fn read_status() -> Option<MEMORYSTATUSEX> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: The size identifies this structure and Windows only writes during the call.
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    if let Some((limit, remaining)) = process_budget() {
        // The system may have plenty of free memory even when *this* process
        // cannot grow. Never make the system-wide headroom look larger.
        status.ullTotalPageFile = status.ullTotalPageFile.min(limit);
        status.ullAvailPageFile = status.ullAvailPageFile.min(remaining);
    }
    Some(status)
}

/// Shared by all monitors and by the capture, encoding and viewer threads.
pub fn pressure() -> Pressure {
    let now = ticks();
    let before = MONITOR.level(now);
    let level = MONITOR.poll(now, read_status);
    if level > before {
        crate::release_cached_frames();
    }
    level
}

// Recheck after acquiring the pool lock without polling or re-entering it.
pub(super) fn cached_pressure() -> Pressure {
    MONITOR.level(ticks())
}

/// A failed allocation is stronger evidence than a recent healthy OS sample.
pub fn allocation_failed() {
    MONITOR.hold(ticks(), Pressure::Critical);
    crate::release_cached_frames();
}

/// Avoid consuming the last commit headroom with a single picture, whether
/// it lives in a Rust vector or in a Media Foundation sample. Not a guarantee:
/// the OS can still reject the real allocation or another stream can race it.
pub(crate) fn check_allocation(bytes: usize) -> Result<(), CaptureError> {
    if bytes >= MIB as usize && (pressure().is_critical() || !MONITOR.can_grow(bytes as u64)) {
        // A skipped frame is not a new allocation failure. In particular,
        // retries during recovery must not extend the critical interval.
        return Err(CaptureError::MemoryPressure);
    }
    Ok(())
}

/// Reserve before the infallible write. A reallocation can temporarily hold
/// both buffers, so check the size of the new buffer, not just its growth.
pub(crate) fn try_reserve<T>(buf: &mut Vec<T>, additional: usize) -> Result<(), CaptureError> {
    if additional <= buf.capacity() - buf.len() {
        return Ok(());
    }
    let bytes = buf
        .len()
        .checked_add(additional)
        .and_then(|n| n.checked_mul(size_of::<T>()))
        .filter(|&n| n <= isize::MAX as usize)
        .ok_or(CaptureError::MemoryPressure)?;
    check_allocation(bytes)?;
    reserve_after_check(buf, additional)
}

// Windows can change the available quota between preflight and allocation.
fn reserve_after_check<T>(buf: &mut Vec<T>, additional: usize) -> Result<(), CaptureError> {
    buf.try_reserve_exact(additional).map_err(|_| {
        allocation_failed();
        CaptureError::MemoryPressure
    })
}

#[cfg(all(test, windows))]
mod desktop;

#[cfg(test)]
mod tests {
    use super::*;

    fn status(physical_mib: u64, commit_mib: u64) -> MEMORYSTATUSEX {
        MEMORYSTATUSEX {
            ullTotalPhys: 8192 * MIB,
            ullTotalPageFile: 12288 * MIB,
            ullAvailPhys: physical_mib * MIB,
            ullAvailPageFile: commit_mib * MIB,
            ..Default::default()
        }
    }

    #[test]
    fn either_physical_or_commit_exhaustion_sheds_work_without_raising_a_slow_profile() {
        for (physical, commit) in [(128, 8192), (4096, 256)] {
            let p = classify(&status(physical, commit));
            assert_eq!(p, Pressure::Critical);
            assert_eq!(p.cap_fps(60), 2);
            assert_eq!(p.cap_fps(1), 1);
        }
        for (physical, commit) in [(512, 8200), (4000, 1024)] {
            let p = classify(&status(physical, commit));
            assert_eq!(p, Pressure::Low);
            assert_eq!(p.cap_fps(30), 10);
            assert_eq!(p.cap_fps(5), 5);
        }
        assert_eq!(classify(&status(4096, 4096)).cap_fps(120), 120);
    }

    #[test]
    fn a_small_job_can_resume_inside_its_existing_quota() {
        let mut sample = status(2048, 100);
        sample.ullTotalPageFile = 256 * MIB;
        assert_eq!(classify(&sample), Pressure::Critical);
        sample.ullAvailPageFile = 185 * MIB;
        assert_eq!(classify(&sample), Pressure::Low);
        sample.ullAvailPageFile = 220 * MIB;
        assert_eq!(classify(&sample), Pressure::Normal);
    }

    #[test]
    fn transient_and_sustained_pressure_recover_in_stages_without_oscillating() {
        let m = Monitor::new();
        let critical = || Some(status(2048, 100));
        let healthy = || Some(status(2048, 4096));
        assert_eq!(m.poll(0, critical), Pressure::Critical);
        assert!(!m.can_grow(8 * MIB));
        assert!(m.can_grow(4 * MIB));
        assert_eq!(
            m.poll(100, || panic!("duplicate sample")),
            Pressure::Critical
        );
        assert_eq!(m.poll(1250, critical), Pressure::Critical);
        assert_eq!(m.poll(1700, healthy), Pressure::Critical);
        assert!(m.can_grow(32 * MIB));
        assert_eq!(m.poll(2750, healthy), Pressure::Low);
        assert_eq!(m.poll(4250, healthy), Pressure::Normal);
        m.hold(4300, Pressure::Critical);
        assert_eq!(m.poll(4600, healthy), Pressure::Critical);
        assert_eq!(m.poll(7500, healthy), Pressure::Normal);
    }

    #[test]
    fn repeated_failures_require_fresh_headroom_when_large_allocations_resume() {
        for transient in [Some(status(2048, 4096)), None] {
            let m = Monitor::new();
            m.hold(0, Pressure::Critical);
            m.hold(1000, Pressure::Critical);
            let resume = 1000 + CRITICAL_HOLD_MS;
            let healthy = || Some(status(2048, 4096));
            assert_eq!(m.poll(CRITICAL_HOLD_MS, healthy), Pressure::Critical);
            assert_eq!(m.poll(resume - 1, || transient), Pressure::Critical);
            assert_eq!(m.poll(resume, || Some(status(2048, 300))), Pressure::Low);
            assert!(!m.can_grow(256 * MIB));
            assert!(m.can_grow(204 * MIB));
            assert_eq!(m.poll(resume + 1, healthy), Pressure::Low);
            assert!(!m.can_grow(256 * MIB));
            assert_eq!(m.poll(resume + SAMPLE_MS, healthy), Pressure::Low);
            assert!(m.can_grow(256 * MIB));
        }
    }

    #[test]
    fn fresh_headroom_at_recovery_allows_capture_without_an_extra_delay() {
        let m = Monitor::new();
        m.hold(0, Pressure::Critical);
        let tight = || Some(status(2048, 300));
        assert_eq!(m.poll(CRITICAL_HOLD_MS - 1, tight), Pressure::Critical);
        assert!(!m.can_grow(256 * MIB));
        let healthy = || Some(status(2048, 4096));
        assert_eq!(m.poll(CRITICAL_HOLD_MS, healthy), Pressure::Low);
        assert!(m.can_grow(256 * MIB));
    }

    #[test]
    fn an_unreadable_counter_cannot_strand_a_session_below_its_allocation_limit() {
        let m = Monitor::new();
        m.poll(0, || Some(status(100, 1)));
        assert!(!m.can_grow(MIB));
        assert_eq!(m.poll(300, || None), Pressure::Critical);
        assert!(m.can_grow(MIB));
        assert_eq!(m.poll(4000, || None), Pressure::Normal);
        let mut existing = vec![41_u32, 42];
        assert!(matches!(
            try_reserve(&mut existing, usize::MAX),
            Err(CaptureError::MemoryPressure)
        ));
        assert_eq!(existing, [41, 42]);
    }
}
