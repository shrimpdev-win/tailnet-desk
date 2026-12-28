//! The time that a stream has for its pictures.

use std::{
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Stands still while the network is waited for. So it tells a busy PC, whose few pictures
/// may be larger, from a slow network, whose pictures must not be.
#[derive(Clone, Debug)]
pub struct PictureClock(Arc<Mutex<State>>);

/// One timeline per encoder. Only the network clock is shared between monitors.
#[derive(Default)]
pub(crate) struct PictureTime {
    reading: Duration,
    pub(crate) adjusted: Option<Duration>,
}

impl PictureTime {
    pub(crate) fn set(&mut self, time: Duration) {
        self.reading = time;
        self.adjusted = Some(time);
    }

    pub(crate) fn advance(&mut self, reading: Duration, since_idle: Option<Duration>) {
        let Some(previous) = self.adjusted else {
            self.set(reading);
            return;
        };
        // Both intervals already exclude network waits. Consume the full reading
        // so the next picture cannot catch up.
        let step = reading.saturating_sub(self.reading);
        self.reading = self.reading.max(reading);
        self.adjusted = Some(previous + step.min(since_idle.unwrap_or(step)));
    }
}

#[derive(Debug)]
struct State {
    began: Instant,
    stood: Duration,
    /// Since when it stands still, and for how many.
    stands: Option<(Instant, usize)>,
}

impl Default for PictureClock {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(State {
            began: Instant::now(),
            stood: Duration::ZERO,
            stands: None,
        })))
    }
}

impl PictureClock {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn time(&self) -> Duration {
        let state = self.lock();
        state.read(Instant::now())
    }

    /// Stands still until `wait` is done or dropped, also if there are several at once.
    pub async fn stand_still<F: Future>(&self, wait: F) -> F::Output {
        let _still = self.stop();
        wait.await
    }

    fn stop(&self) -> Still<'_> {
        // The time is read under the lock, or `time` could have told a later one by now.
        let mut state = self.lock();
        state.stop(Instant::now());
        Still(self)
    }
}

struct Still<'a>(&'a PictureClock);

impl Drop for Still<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.resume(Instant::now());
    }
}

impl State {
    fn read(&self, now: Instant) -> Duration {
        self.stands
            .map_or(now, |(since, _)| since)
            .saturating_duration_since(self.began)
            .saturating_sub(self.stood)
    }

    fn stop(&mut self, now: Instant) {
        let (_, waits) = self.stands.get_or_insert((now, 0));
        *waits += 1;
    }

    fn resume(&mut self, now: Instant) {
        match &mut self.stands {
            Some((_, waits)) if *waits > 1 => *waits -= 1,
            stands => {
                if let Some((since, _)) = stands.take() {
                    self.stood += now.saturating_duration_since(since);
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn picture_idle_overlapping_waits_after_idle_do_not_leak_into_either_step() {
    let ms = Duration::from_millis;
    let start = Instant::now();
    let mut clock = State {
        began: start,
        stood: Duration::ZERO,
        stands: None,
    };
    let mut time = PictureTime::default();
    time.advance(clock.read(start + ms(100)), None);
    let idle = clock.read(start + ms(5100));
    clock.stop(start + ms(5105));
    clock.stop(start + ms(5300));
    clock.resume(start + ms(5600));
    assert_eq!(clock.read(start + ms(6000)), idle + ms(5));
    clock.resume(start + ms(6105));
    let now = clock.read(start + ms(6120));
    time.advance(now, Some(now.saturating_sub(idle)));
    assert_eq!(time.adjusted, Some(ms(120)));
    time.advance(clock.read(start + ms(6150)), None);
    assert_eq!(time.adjusted, Some(ms(150)));
}

#[cfg(test)]
pub(crate) fn check_idle_timing(
    mut advance: impl FnMut(usize, Duration, Option<Duration>) -> Option<Duration>,
) {
    let ms = Duration::from_millis;
    for monitor in 0..2 {
        assert_eq!(advance(monitor, ms(100), None), Some(ms(100)));
    }
    // Same network clock, but only the first monitor was idle.
    assert_eq!(advance(0, ms(5100), Some(ms(20))), Some(ms(120)));
    assert_eq!(advance(1, ms(5100), None), Some(ms(5100)));
    assert_eq!(advance(0, ms(5130), None), Some(ms(150)));
    // A send wait already excluded all but 5 ms, then the entire step.
    assert_eq!(advance(0, ms(5135), Some(ms(20))), Some(ms(155)));
    assert_eq!(advance(0, ms(5135), Some(ms(10))), Some(ms(155)));
    assert_eq!(advance(0, ms(5435), None), Some(ms(455)));
}

#[cfg(test)]
#[test]
fn the_clock_stands_still_while_the_network_is_waited_for() {
    let clock = PictureClock::default();
    std::thread::sleep(Duration::from_millis(60));
    let before = clock.time();
    assert!(before >= Duration::from_millis(50));
    let sending = clock.stop();
    let still = clock.time();
    std::thread::sleep(Duration::from_millis(100));
    let full = clock.stop();
    drop(sending);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(clock.time(), still);
    drop(full);
    let wall = Instant::now();
    let after = clock.time();
    assert!(after >= still && after - still < Duration::from_millis(150));
    std::thread::sleep(Duration::from_millis(60));
    let more = clock.time() - after;
    assert!(more >= Duration::from_millis(50) && more <= wall.elapsed());
}

#[cfg(test)]
#[test]
fn stand_still_future_is_cancel_safe_and_picture_time_ignores_rollback() {
    use std::task::{Context, Poll, Waker};

    let clock = PictureClock::default();
    let mut cx = Context::from_waker(Waker::noop());

    // Overlapping cancelled futures release their Still guards in any drop order.
    let mut first = Box::pin(clock.stand_still(std::future::pending::<()>()));
    assert!(first.as_mut().poll(&mut cx).is_pending());
    assert_eq!(clock.lock().stands.map(|(_, waits)| waits), Some(1));

    let mut second = Box::pin(clock.stand_still(std::future::pending::<()>()));
    assert!(second.as_mut().poll(&mut cx).is_pending());
    assert_eq!(clock.lock().stands.map(|(_, waits)| waits), Some(2));

    drop(first);
    assert_eq!(clock.lock().stands.map(|(_, waits)| waits), Some(1));
    drop(second);
    assert!(clock.lock().stands.is_none());

    // Ready future completes and resumes the clock cleanly.
    let mut ready = Box::pin(clock.stand_still(std::future::ready(42u32)));
    assert_eq!(ready.as_mut().poll(&mut cx), Poll::Ready(42));
    assert!(clock.lock().stands.is_none());

    // PictureTime never regresses if a reading moves backward.
    let ms = Duration::from_millis;
    let mut time = PictureTime::default();
    time.advance(ms(500), None);
    time.advance(ms(400), None);
    assert_eq!(time.adjusted, Some(ms(500)));
    time.advance(ms(530), None);
    assert_eq!(time.adjusted, Some(ms(530)));
}
