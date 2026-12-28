//! Keys and buttons that Windows did not let go of at the end of a session.
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use tailnet_desk_input::PendingReleaseQueue;

/// The same times as in the service.
static AFTER_SESSION: Drainer = Drainer::new(Duration::from_millis(500), Duration::from_secs(600));

/// Call when the last injector of a session is gone. From then on nobody else tries again.
pub(super) fn after_session() {
    AFTER_SESSION.ask(PendingReleaseQueue::for_process(), retry);
}

/// Call after the sessions have ended, right before the process does. What is left in the queue
/// is lost with it.
pub(crate) fn before_exit() {
    let queue = PendingReleaseQueue::for_process();
    if !last_tries(queue, Duration::from_millis(1500), retry) {
        tracing::warn!("a key or button of a session may still be down");
    }
}

fn retry(queue: &PendingReleaseQueue) {
    let _ = queue.retry_on_default_desktop();
    tailnet_desk_input::let_go_of_unheard_keys();
}

fn all_released(queue: &PendingReleaseQueue) -> bool {
    queue.is_empty() && !tailnet_desk_input::has_unheard_keys()
}

/// Everything here that takes the lock of the queue can wait for Windows, so it runs on the
/// blocking pool. False also if it panicked or did not run: Windows can refuse a new thread,
/// and tokio panics then. The next try may find one.
async fn on_pool(step: impl FnOnce() -> bool + Send + 'static) -> bool {
    match catch_unwind(AssertUnwindSafe(|| {
        tauri::async_runtime::spawn_blocking(step)
    })) {
        Ok(step) => step.await.unwrap_or(false),
        Err(_) => false,
    }
}

/// Whether nothing is left. Returns at the limit even if a try still waits for Windows.
fn last_tries(
    queue: PendingReleaseQueue,
    limit: Duration,
    retry: impl Fn(&PendingReleaseQueue) + Send + Sync + 'static,
) -> bool {
    let end = Instant::now() + limit;
    let retry = Arc::new(retry);
    let (done, finished) = mpsc::channel();
    tauri::async_runtime::spawn(async move {
        while Instant::now() < end {
            let (queue, retry) = (queue.clone(), retry.clone());
            let step = move || {
                if !all_released(&queue) {
                    retry(&queue);
                }
                all_released(&queue)
            };
            if on_pool(step).await {
                let _ = done.send(());
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    finished.recv_timeout(limit).is_ok()
}

/// Tries again in one task until nothing is left, but not for ever.
struct Drainer {
    pause: Duration,
    limit: Duration,
    /// When the task gives up. `None` if there is none.
    until: Mutex<Option<Instant>>,
}

impl Drainer {
    const fn new(pause: Duration, limit: Duration) -> Self {
        Self {
            pause,
            limit,
            until: Mutex::new(None),
        }
    }

    fn until(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.until.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ask(
        &'static self,
        queue: PendingReleaseQueue,
        retry: impl Fn(&PendingReleaseQueue) + Send + Sync + 'static,
    ) {
        // The task ends under this lock too, so it either sees this request or is gone.
        let mut until = self.until();
        if all_released(&queue) || until.replace(Instant::now() + self.limit).is_some() {
            return;
        }
        let retry = Arc::new(retry);
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(self.pause).await;
                let (queue, retry) = (queue.clone(), retry.clone());
                let step = move || {
                    let _ = catch_unwind(AssertUnwindSafe(|| retry(&queue)));
                    self.ends(&queue)
                };
                if on_pool(step).await {
                    return;
                }
            }
        });
    }

    fn ends(&self, queue: &PendingReleaseQueue) -> bool {
        let mut until = self.until();
        let ends = all_released(queue) || until.is_none_or(|until| Instant::now() >= until);
        if ends {
            *until = None;
        }
        ends
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        thread,
    };
    use tailnet_desk_input::ModifierTracker;

    const PAUSE: Duration = Duration::from_millis(5);

    fn drainer(limit: Duration) -> &'static Drainer {
        Box::leak(Box::new(Drainer::new(PAUSE, limit)))
    }

    fn refuse(queue: &PendingReleaseQueue) {
        let mut held = ModifierTracker::new();
        held.record_key(0x1d, false, true);
        assert_eq!(held.drain_into_queue(queue), 1);
    }

    fn eventually(what: &str, so: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !so() {
            assert!(Instant::now() < end, "never: {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Counts the tries and the requests that led to them. Windows accepts one once it is told to.
    #[derive(Default)]
    struct Windows {
        accepts: AtomicBool,
        tries: AtomicUsize,
        asked: AtomicUsize,
        tasks: Mutex<BTreeSet<usize>>,
    }

    impl Windows {
        fn ask(self: &Arc<Self>, drainer: &'static Drainer, queue: &PendingReleaseQueue) {
            let windows = self.clone();
            let own = self.asked.fetch_add(1, SeqCst);
            drainer.ask(queue.clone(), move |queue| {
                windows.tasks.lock().unwrap().insert(own);
                windows.tries.fetch_add(1, SeqCst);
                if windows.accepts.load(SeqCst) {
                    // Empties it like an accepted release, but without any native input.
                    queue.set_desktop_epoch(rand::random::<u64>() | 1);
                }
            });
        }

        fn tried(&self, more: usize) {
            let goal = self.tries.load(SeqCst) + more;
            eventually("tries again", || self.tries.load(SeqCst) >= goal);
        }

        fn tasks(&self) -> usize {
            self.tasks.lock().unwrap().len()
        }
    }

    #[test]
    fn what_is_left_after_a_session_is_let_go_without_a_new_one() {
        let drainer = drainer(Duration::from_secs(600));
        let (queue, windows) = (PendingReleaseQueue::new(), Arc::<Windows>::default());
        // Nothing is left, so nobody has to try.
        windows.ask(drainer, &queue);
        assert!(drainer.until().is_none());
        refuse(&queue);
        windows.ask(drainer, &queue);
        windows.tried(3);
        // Another session ended meanwhile.
        windows.ask(drainer, &queue);
        windows.tried(3);
        assert_eq!((windows.tasks(), queue.len()), (1, 1));
        windows.accepts.store(true, SeqCst);
        eventually("let go", || queue.is_empty());
        eventually("the task ends", || drainer.until().is_none());
        // The next time it starts again.
        refuse(&queue);
        windows.ask(drainer, &queue);
        eventually("let go", || queue.is_empty());
        eventually("the task ends", || drainer.until().is_none());
        assert_eq!(windows.tasks(), 2);
    }

    #[test]
    fn the_app_waits_a_moment_for_the_last_release_before_it_ends() {
        let queue = PendingReleaseQueue::new();
        let tries = Arc::new(AtomicUsize::new(0));
        // Accepts the release at this try.
        let quit = |accepts: usize, limit| {
            tries.store(0, SeqCst);
            let (start, tries) = (Instant::now(), tries.clone());
            let done = last_tries(queue.clone(), limit, move |queue| {
                if tries.fetch_add(1, SeqCst) + 1 == accepts {
                    queue.set_desktop_epoch(rand::random::<u64>() | 1);
                }
            });
            (done, start.elapsed())
        };
        let long = Duration::from_secs(600);
        assert!(quit(1, long).0);
        assert_eq!(tries.load(SeqCst), 0, "nothing is left to do");
        refuse(&queue);
        assert!(quit(3, long).0);
        assert_eq!((tries.load(SeqCst), queue.len()), (3, 0));
        // Windows does not take it, and the app ends all the same.
        refuse(&queue);
        let short = Duration::from_millis(500);
        let (done, took) = quit(usize::MAX, short);
        assert!(!done && took >= Duration::from_millis(400));
        assert!(tries.load(SeqCst) >= 2 && queue.len() == 1);
    }

    /// Opened at the end of a test, also of one that failed. Until then a try waits, as it does
    /// for a call of Windows that does not return.
    struct Gate(Arc<AtomicBool>);

    impl Gate {
        fn wait(&self) -> impl Fn(&PendingReleaseQueue) + Send + Sync + 'static {
            let open = self.0.clone();
            move |_| eventually("the gate opens", || open.load(SeqCst))
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }

    #[test]
    fn a_try_that_does_not_return_does_not_hold_the_end_of_the_app() {
        let gate = Gate(Arc::default());
        let queue = PendingReleaseQueue::new();
        refuse(&queue);
        let start = Instant::now();
        assert!(!last_tries(queue, Duration::from_millis(100), gate.wait()));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn tries_that_do_not_return_leave_the_runtime_to_the_sessions() {
        let gate = Gate(Arc::default());
        let waiting = Arc::new(AtomicUsize::new(0));
        // One for each thread that the sessions run on.
        let threads = thread::available_parallelism().unwrap().get();
        for _ in 0..threads {
            let queue = PendingReleaseQueue::new();
            refuse(&queue);
            let (wait, waiting) = (gate.wait(), waiting.clone());
            drainer(Duration::from_secs(600)).ask(queue, move |queue| {
                waiting.fetch_add(1, SeqCst);
                wait(queue);
                queue.set_desktop_epoch(rand::random::<u64>() | 1);
            });
        }
        eventually("all of them wait", || waiting.load(SeqCst) == threads);
        let (tell, told) = mpsc::channel();
        tauri::async_runtime::spawn(async move { tell.send(()) });
        assert!(told.recv_timeout(Duration::from_secs(10)).is_ok());
    }

    #[test]
    fn trying_ends_after_a_while_and_a_new_session_starts_it_again() {
        let drainer = drainer(Duration::from_millis(40));
        let (queue, windows) = (PendingReleaseQueue::new(), Arc::<Windows>::default());
        refuse(&queue);
        for tasks in 1..=2 {
            windows.ask(drainer, &queue);
            eventually("it gives up", || drainer.until().is_none());
            assert_eq!((windows.tasks(), queue.len()), (tasks, 1));
        }
    }

    /// A session ends just when the task is about to end too.
    #[test]
    fn no_request_is_lost_while_the_task_ends() {
        let drainer = drainer(Duration::from_secs(600));
        let (queue, windows) = (PendingReleaseQueue::new(), Arc::<Windows>::default());
        windows.accepts.store(true, SeqCst);
        for _ in 0..100 {
            refuse(&queue);
            windows.ask(drainer, &queue);
            eventually("let go", || queue.is_empty());
        }
        eventually("the task ends", || drainer.until().is_none());
    }
}
