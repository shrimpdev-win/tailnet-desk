//! CPU scheduling class of the host worker.
//!
//! The worker captures, encodes and sends the desktop while the user's own work
//! (compilers, test runs) competes for the same cores. At the default class a
//! saturated PC freezes the stream although the connection is healthy.
use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS};

/// Schedules this process ahead of ordinary programs, as the compositor is.
///
/// The class also covers the threads Media Foundation and the GPU driver create.
/// Windows does not pass `HIGH` on to child processes. Failure is harmless.
pub(super) fn raise() {
    if let Err(error) = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) } {
        tracing::warn!("host worker keeps the default CPU priority: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        os::windows::process::CommandExt,
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };
    use tailnet_desk_capture::{MfH264Encoder, RawFrame, VideoEncoder};
    use tokio::io::AsyncWriteExt;
    use windows::Win32::System::Threading::{
        GetCurrentThread, GetPriorityClass, SetThreadPriority, CREATE_NO_WINDOW,
        NORMAL_PRIORITY_CLASS, PROCESS_CREATION_FLAGS, THREAD_PRIORITY_TIME_CRITICAL,
    };

    const LOAD_SECS: &str = "TAILNET_DESK_TEST_LOAD_SECS";
    const PHASE: Duration = Duration::from_secs(5);
    const TICK: Duration = Duration::from_millis(16);

    struct RestoreClass(u32);

    impl RestoreClass {
        fn new() -> Self {
            Self(unsafe { GetPriorityClass(GetCurrentProcess()) })
        }
    }

    impl Drop for RestoreClass {
        fn drop(&mut self) {
            let _ =
                unsafe { SetPriorityClass(GetCurrentProcess(), PROCESS_CREATION_FLAGS(self.0)) };
        }
    }

    #[test]
    fn worker_runs_above_ordinary_programs() {
        let _restore = RestoreClass::new();
        raise();
        let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
        assert_eq!(class, HIGH_PRIORITY_CLASS.0);
    }

    /// Child half of the comparison below: keeps every core busy, then exits by itself.
    #[test]
    #[ignore = "CPU load generator, started by streaming_latency_under_cpu_load"]
    fn cpu_load() {
        let Some(secs) = std::env::var(LOAD_SECS).ok().and_then(|v| v.parse().ok()) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(secs);
        let cores = thread::available_parallelism().map_or(8, usize::from);
        thread::scope(|scope| {
            for _ in 0..cores * 2 {
                scope.spawn(|| {
                    while Instant::now() < end {
                        std::hint::black_box((0..10_000u64).fold(0, |a, b| a ^ b.wrapping_mul(31)));
                    }
                });
            }
        });
    }

    struct Load(Child);

    impl Load {
        fn start(secs: u64) -> Self {
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact"])
                .arg("host_worker::priority::tests::cpu_load")
                .env(LOAD_SECS, secs.to_string())
                .creation_flags((NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW).0)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            Self(child)
        }
    }

    impl Drop for Load {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Runs the worker's shape (paced thread, blocking encode, async socket write)
    /// and returns sorted tick-to-sent delays, skipped ticks and encoder failures.
    fn stream(
        runtime: &tokio::runtime::Runtime,
        encoder: &mut Option<MfH264Encoder>,
    ) -> (Vec<Duration>, usize, usize) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // The viewer is another PC, so the drain must never be the bottleneck.
        let drain = thread::spawn(move || {
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = vec![0; 1 << 20];
            while socket.read(&mut buffer).is_ok_and(|n| n > 0) {}
        });

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(Instant, RawFrame)>(1);
        let capture = thread::spawn(move || {
            let (width, height) = (1920u32, 1080u32);
            let (start, mut skipped, mut sequence) = (Instant::now(), 0, 0u64);
            let mut due = start;
            while start.elapsed() < PHASE {
                let mut bgra = vec![90u8; (width * height * 4) as usize];
                let row = (sequence as usize * 8 % height as usize) * width as usize * 4;
                bgra[row..row + width as usize * 4].fill(220);
                sequence += 1;
                let frame = RawFrame {
                    sequence,
                    monitor_id: 0,
                    width,
                    height,
                    stride: width * 4,
                    timestamp_ms: sequence * 16,
                    bgra,
                    dirty_rects: Vec::new(),
                    cursor: None,
                    cursor_rect: None,
                };
                skipped += usize::from(tx.try_send((due, frame)).is_err());
                due += TICK;
                // Ticks the thread was too late for are skipped frames as well.
                while due < Instant::now() {
                    due += TICK;
                    skipped += 1;
                }
                thread::sleep(due.saturating_duration_since(Instant::now()));
            }
            skipped
        });

        let (mut delays, failed) = runtime.block_on(async {
            let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
            let mut delays = Vec::new();
            let mut failed = 0;
            while let Some((due, frame)) = rx.recv().await {
                let mut current = encoder.take().unwrap();
                let (next, encoded) = tokio::task::spawn_blocking(move || {
                    let encoded = current.encode(&frame, false);
                    (current, encoded)
                })
                .await
                .unwrap();
                *encoder = Some(next);
                match encoded {
                    Ok(encoded) => socket.write_all(&encoded.payload).await.unwrap(),
                    // The encoder gave no answer in time: the viewer sees a freeze.
                    Err(_) => {
                        failed += 1;
                        *encoder = Some(MfH264Encoder::new().unwrap());
                    }
                }
                delays.push(due.elapsed());
            }
            (delays, failed)
        });
        let skipped = capture.join().unwrap();
        drain.join().unwrap();
        delays.sort_unstable();
        (delays, skipped, failed)
    }

    #[test]
    #[ignore = "saturates every core for about 30 seconds and needs an H.264 encoder"]
    fn streaming_latency_under_cpu_load() {
        let _restore = RestoreClass::new();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(4)
            .build()
            .unwrap();
        let mut p95 = [Vec::new(), Vec::new()];
        // Warm up without load, so only a running stream is compared.
        let mut encoder = Some(MfH264Encoder::new().unwrap());
        let (delays, skipped, failed) = stream(&runtime, &mut encoder);
        println!(
            "idle   sent={} skipped={skipped} failed={failed} p50={:?} max={:?}",
            delays.len(),
            delays[delays.len() / 2],
            delays[delays.len() - 1],
        );
        let _load = Load::start(60);
        thread::sleep(Duration::from_secs(1));
        // Alternate so background activity affects both classes alike.
        for round in 0..4 {
            let high = round % 2 == 1;
            if high {
                raise();
            } else {
                unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) }.unwrap();
            }
            let (delays, skipped, failed) = stream(&runtime, &mut encoder);
            let at = |percent: usize| delays[(delays.len() - 1) * percent / 100];
            println!(
                "{} sent={} skipped={skipped} failed={failed} p50={:?} p95={:?} p99={:?} max={:?}",
                if high { "high  " } else { "normal" },
                delays.len(),
                at(50),
                at(95),
                at(99),
                at(100),
            );
            p95[usize::from(high)].push(at(95));
        }
        assert!(p95[1].iter().max() < p95[0].iter().min(), "{p95:?}");
    }
}
