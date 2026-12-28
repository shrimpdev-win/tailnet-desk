//! Restrict only a disposable copy of this test executable, never the test runner
//! or the system. A restarted process cannot satisfy the final assertions.
use super::*;
use crate::{FrameSource, MockFrameSource};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
};

fn limit(job: &OwnedHandle, bytes: u64) {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.ProcessMemoryLimit = usize::try_from(bytes).unwrap();
    // SAFETY: This is an owned handle to our private unnamed job. The buffer
    // corresponds to the information class and lives through the call.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(limits).cast(),
            size_of_val(&limits) as u32,
        )
    }
    .unwrap();
}

fn wait_for(level: Pressure) {
    let deadline = Instant::now() + Duration::from_secs(6);
    while pressure() != level {
        assert!(Instant::now() < deadline, "did not reach {level:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "Windows: assigns an isolated child process to a constrained job"]
fn constrained_capture_survives_windows_job_limit() {
    const CHILD: &str = "TD_CAPTURE_LIMIT_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "memory::desktop::constrained_capture_survives_windows_job_limit",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("recovered 1920x1080"),
            "{}: {stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        print!("{stdout}");
        return;
    }

    // SAFETY: No inherited access and no name. Only this child is assigned,
    // with the owned job handle remaining live for the rest of the test.
    let job = unsafe {
        let job = OwnedHandle::from_raw_handle(CreateJobObjectW(None, None).unwrap().0);
        AssignProcessToJobObject(HANDLE(job.as_raw_handle()), GetCurrentProcess()).unwrap();
        job
    };
    let mut source = MockFrameSource::new(1920, 1080);
    source.select_monitor(0).unwrap();
    // Simulate four outstanding 1080p surfaces, then make all four reusable.
    let frames: [_; 4] = std::array::from_fn(|_| source.capture_frame(0).unwrap().unwrap());
    let first_sequence = frames.last().unwrap().sequence;
    drop(frames);
    let cached: usize = crate::BGRA_POOL
        .lock()
        .unwrap()
        .0
        .iter()
        .map(Vec::capacity)
        .sum();
    assert!(cached >= 4 * 1920 * 1080 * 4);
    let before = private_bytes().unwrap();
    let headroom = 64 * MIB;
    // Shrink the real quota after a healthy preflight. Exercise the same
    // allocator error handler used by capture, not just the early check.
    let eight_k = 7680 * 4320 * 4;
    check_allocation(eight_k).unwrap();
    limit(&job, before + headroom);
    let mut storage = Vec::<u8>::new();
    assert!(matches!(
        reserve_after_check(&mut storage, eight_k),
        Err(CaptureError::MemoryPressure)
    ));
    assert_eq!(storage.capacity(), 0);
    assert_eq!(cached_pressure(), Pressure::Critical);
    assert!(crate::BGRA_POOL.lock().unwrap().0.is_empty());
    assert_eq!(classify(&read_status().unwrap()), Pressure::Critical);
    for _ in 0..4 {
        assert!(matches!(
            source.capture_frame(0),
            Err(CaptureError::MemoryPressure)
        ));
    }
    let tight = private_bytes().unwrap();
    let recovery = Instant::now();
    limit(&job, before + 2048 * MIB);
    wait_for(Pressure::Normal);
    let frame = source.capture_frame(0).unwrap().unwrap();
    assert_eq!(frame.sequence, first_sequence + 1);
    assert_eq!(
        (frame.width, frame.height, frame.bgra.len()),
        (1920, 1080, 1920 * 1080 * 4)
    );
    println!("pid={} headroom=64MiB actual_denial_bytes={eight_k} dropped=4 cache_released={cached} private_before={before} private_tight={tight} recovered 1920x1080 in {}ms", std::process::id(), recovery.elapsed().as_millis());
}
