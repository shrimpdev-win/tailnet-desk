//! Orders injected key presses after clipboard payloads that arrived before them.
//!
//! A session reader hands each complete payload to another thread, which decodes it
//! and publishes it to the Win32 clipboard. Without this barrier the paste chord that
//! follows on the same stream is injected first and pastes the previous content. The
//! same happens if the payload never gets there, so then the paste must not happen.
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tailnet_desk_input::clipboard_sequence;
use tailnet_desk_protocol::{InputEvent, FRAME_HEADER_LEN};
use tokio::{sync::watch, time::Instant};

/// Longest time one payload may hold back the key presses behind it.
pub const COMMIT_WAIT: Duration = Duration::from_millis(600);

#[derive(Default)]
struct State {
    pending: usize,
    admitted: Option<Instant>,
    begun: u64,
    // The newest payload that has finished.
    finished: u64,
    // Set if that one was not written: the clipboard sequence at that moment, or after
    // an older payload that was written later.
    lost: Option<u32>,
}

impl State {
    fn finish(&mut self, number: u64, written: bool, sequence: impl FnOnce() -> u32) {
        self.pending -= 1;
        // A full queue refuses a payload while older ones still wait in it.
        if number > self.finished {
            self.finished = number;
            self.lost = (!written).then(sequence);
        } else if written && self.lost.is_some() {
            self.lost = Some(sequence());
        }
    }
}

/// Payloads a session reader has admitted but the clipboard thread has not finished.
#[derive(Clone)]
pub struct PendingCommits(Arc<watch::Sender<State>>);

impl Default for PendingCommits {
    fn default() -> Self {
        Self(Arc::new(watch::channel(State::default()).0))
    }
}

impl PendingCommits {
    /// Call on the reader, before dispatch. The guard must travel with the payload so
    /// that every exit (commit, rejection, full queue, panic) releases the waiters.
    pub fn begin(&self) -> PendingCommit {
        let mut number = 0;
        self.0.send_modify(|state| {
            state.pending += 1;
            state.admitted = Some(Instant::now());
            state.begun += 1;
            number = state.begun;
        });
        PendingCommit {
            state: self.0.clone(),
            number: Some(number),
            written: false,
        }
    }

    /// Holds back the key presses for something that is no content of the viewer, such as the
    /// path of a file. If it is written, the clipboard changes like by a copy on this PC. If
    /// not, all stays as it is: what was lost before is still lost.
    pub fn begin_local(&self) -> PendingCommit {
        self.0.send_modify(|state| {
            state.pending += 1;
            state.admitted = Some(Instant::now());
        });
        PendingCommit {
            state: self.0.clone(),
            number: None,
            written: false,
        }
    }

    /// Whether a paste would bring something older than what the viewer sent last. Pass
    /// `clipboard_sequence`: whatever was copied here since may be pasted. It is asked while
    /// no payload can finish. Otherwise an older one could be written right after that, and
    /// its new number would look like such a copy.
    pub fn would_paste_old(&self, sequence: impl FnOnce() -> u32) -> bool {
        let state = self.0.borrow();
        state.pending > 0 || state.lost == Some(sequence())
    }

    pub fn is_idle(&self) -> bool {
        self.0.borrow().pending == 0
    }

    /// Returns immediately when nothing is pending. The limit runs from the latest
    /// admission, so a stuck clipboard delays typing once instead of on every key.
    pub async fn wait(&self, limit: Duration) -> bool {
        let deadline = {
            let state = self.0.borrow();
            match state.admitted {
                Some(admitted) if state.pending > 0 => admitted + limit,
                _ => return true,
            }
        };
        let mut changes = self.0.subscribe();
        let done = tokio::time::timeout_at(deadline, changes.wait_for(|s| s.pending == 0)).await;
        matches!(done, Ok(Ok(_)))
    }
}

/// Dropping this marks the payload as finished, and as lost unless it was `written`.
pub struct PendingCommit {
    state: Arc<watch::Sender<State>>,
    number: Option<u64>,
    written: bool,
}

impl PendingCommit {
    pub fn written(&mut self) {
        self.written = true;
    }
}

impl Drop for PendingCommit {
    fn drop(&mut self) {
        self.state.send_modify(|state| match self.number {
            Some(number) => state.finish(number, self.written, clipboard_sequence),
            None => state.pending -= 1,
        });
    }
}

/// Whether the viewer sends nothing more of the image that `frame` belongs to. It ignores a
/// refusal that comes before that.
pub fn ends_image(frame: &[u8]) -> bool {
    // Magic, sequence, width, height, total, offset and digest, then the data.
    let number = |at: usize| {
        let bytes = frame.get(FRAME_HEADER_LEN + at..)?.first_chunk::<4>()?;
        usize::try_from(u32::from_be_bytes(*bytes)).ok()
    };
    let (Some(total), Some(offset)) = (number(20), number(24)) else {
        return true;
    };
    offset.saturating_add(frame.len().saturating_sub(FRAME_HEADER_LEN + 60)) >= total
}

/// Only presses can start a paste. Releases, motion and text must never wait.
pub fn may_paste(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::Key { pressed: true, .. } | InputEvent::KeyChord { .. }
    )
}

/// Tells the presses that paste (Ctrl+V, Shift+Insert) from others. When in doubt it is a
/// paste: that only matters while content is lost, and then a dropped press does no harm.
///
/// A key that makes a paste counts if the viewer holds it or if it is down here. The viewer
/// holds more than what is down: its press can fail, or everything is let go here because of a
/// pause. Somebody at this PC may then press the same key. A key that prevents a paste counts
/// only if it is really down here.
#[derive(Clone, Default)]
pub struct PasteKeys(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    by_viewer: Modifiers,
    here: Modifiers,
}

impl PasteKeys {
    fn lock(&self) -> MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Call for each event that the viewer sent, in order, whatever becomes of it.
    pub fn asked(&self, event: &InputEvent) {
        self.lock().by_viewer.follow(event);
    }

    /// Call after each attempt to inject. A release that failed is made up for later. A chord
    /// leaves nothing down.
    pub fn tried(&self, event: &InputEvent, arrived: bool) {
        if arrived || !matches!(event, InputEvent::Key { pressed: true, .. }) {
            self.lock().here.follow(event);
        }
    }

    /// Everything was let go here. The viewer can still hold it.
    pub fn released(&self) {
        self.lock().here = Modifiers::default();
    }

    /// Call right before the event goes to whoever injects it.
    pub fn pastes(&self, event: &InputEvent) -> bool {
        match event {
            InputEvent::Key {
                scancode,
                pressed: true,
                ..
            } => {
                let held = self.lock();
                pastes(
                    *scancode,
                    |key| held.by_viewer.down(key) || held.here.down(key),
                    |key| held.here.down(key),
                )
            }
            // It goes out only if nothing else is held, and what is held now can be let go
            // before that. So only its own keys count.
            InputEvent::KeyChord { steps } => {
                let mut own = Modifiers::default();
                steps.iter().any(|step| {
                    own.key(step.scancode, step.extended, step.pressed);
                    let down = |key| own.down(key);
                    step.pressed && pastes(step.scancode, down, down)
                })
            }
            _ => false,
        }
    }
}

fn pastes(
    scancode: u16,
    makes: impl Fn(Modifier) -> bool,
    prevents: impl Fn(Modifier) -> bool,
) -> bool {
    use Modifier::{Alt, Ctrl, Shift, Win};
    let shortcut = match scancode {
        0x2f => makes(Ctrl),
        // Shift turns the numpad key into Insert as well.
        0x52 => makes(Shift) && !prevents(Ctrl),
        _ => false,
    };
    shortcut && !prevents(Alt) && !prevents(Win)
}

#[derive(Clone, Copy)]
enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Win,
}

/// Left and right of each modifier.
#[derive(Default)]
struct Modifiers([[bool; 2]; 4]);

impl Modifiers {
    fn down(&self, key: Modifier) -> bool {
        self.0[key as usize].contains(&true)
    }

    fn follow(&mut self, event: &InputEvent) {
        match event {
            InputEvent::Key {
                scancode,
                extended,
                pressed,
                ..
            } => self.key(*scancode, *extended, *pressed),
            InputEvent::ReleaseAllKeys => *self = Self::default(),
            _ => {}
        }
    }

    fn key(&mut self, scancode: u16, extended: bool, pressed: bool) {
        let (key, side) = match scancode {
            0x1d => (Modifier::Ctrl, extended.into()),
            0x2a => (Modifier::Shift, 0),
            0x36 => (Modifier::Shift, 1),
            0x38 => (Modifier::Alt, extended.into()),
            0x5b if extended => (Modifier::Win, 0),
            0x5c if extended => (Modifier::Win, 1),
            _ => return,
        };
        self.0[key as usize][side] = pressed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_payload_blocks_the_paste_until_something_newer_is_there() {
        let commits = PendingCommits::default();
        let now = clipboard_sequence();
        assert!(!commits.would_paste_old(|| now));

        let mut commit = commits.begin();
        assert!(commits.would_paste_old(|| now), "still on its way");
        commit.written();
        drop(commit);
        assert!(!commits.would_paste_old(|| now));

        drop(commits.begin());
        let lost = commits.0.borrow().lost.unwrap();
        assert!(commits.would_paste_old(|| lost));
        assert!(
            !commits.would_paste_old(|| lost.wrapping_add(1)),
            "a copy on this PC"
        );

        let mut next = commits.begin();
        next.written();
        drop(next);
        assert!(!commits.would_paste_old(|| lost));
    }

    #[test]
    fn no_payload_finishes_while_the_sequence_is_read() {
        let commits = PendingCommits::default();
        drop(commits.begin());
        let lost = commits.0.borrow().lost.unwrap();
        let mut other = None;
        assert!(commits.would_paste_old(|| {
            let commits = commits.clone();
            let (started, waiting) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                started.send(()).unwrap();
                let mut older = commits.begin();
                older.written();
            });
            waiting.recv().unwrap();
            std::thread::sleep(Duration::from_millis(100));
            assert!(!thread.is_finished(), "it did not wait");
            other = Some(thread);
            lost
        }));
        other.unwrap().join().unwrap();
        assert!(!commits.would_paste_old(|| lost), "it is written now");
    }

    #[test]
    fn an_older_payload_written_after_the_newest_was_lost_stays_blocked() {
        let commits = PendingCommits::default();
        let finish = |number, written, sequence| {
            commits
                .0
                .send_modify(|state| state.finish(number, written, || sequence));
        };
        let begin = || {
            commits.0.send_modify(|state| {
                state.pending += 1;
                state.begun += 1;
            })
        };
        for _ in 0..3 {
            begin();
        }
        // The queue was full for the newest one, and an older one still got through.
        finish(3, false, 10);
        finish(1, true, 11);
        finish(2, false, 12);
        assert!(commits.would_paste_old(|| 11), "the older content");
        assert!(!commits.would_paste_old(|| 12), "a copy on this PC");

        begin();
        finish(4, true, 13);
        assert!(!commits.would_paste_old(|| 13));
    }

    #[test]
    fn only_paste_shortcuts_count_as_pasting() {
        use tailnet_desk_protocol::KeyChordStep;
        const CTRL: (u16, bool) = (0x1d, false);
        const RIGHT_CTRL: (u16, bool) = (0x1d, true);
        const SHIFT: (u16, bool) = (0x2a, false);
        const ALT_GR: (u16, bool) = (0x38, true);
        const WIN: (u16, bool) = (0x5b, true);
        const V: (u16, bool) = (0x2f, false);
        const INSERT: (u16, bool) = (0x52, true);
        for (keys, expected) in [
            (&[CTRL, V][..], true),
            (&[RIGHT_CTRL, V], true),
            (&[CTRL, SHIFT, V], true),
            (&[SHIFT, INSERT], true),
            (&[V], false),
            (&[SHIFT, V], false),
            (&[CTRL, INSERT], false),
            (&[CTRL, ALT_GR, V], false),
            (&[WIN, V], false),
            (&[CTRL, (0x2e, false)], false),
        ] {
            let paste = PasteKeys::default();
            let key = |&(scancode, extended): &(u16, bool), pressed| InputEvent::Key {
                scancode,
                extended,
                pressed,
                virtual_key: None,
            };
            let (last, modifiers) = keys.split_last().unwrap();
            for modifier in modifiers {
                assert!(!paste.pastes(&key(modifier, true)));
                paste.tried(&key(modifier, true), true);
            }
            assert_eq!(paste.pastes(&key(last, true)), expected, "{keys:x?}");
            assert!(!paste.pastes(&key(last, false)));
            for modifier in modifiers {
                paste.tried(&key(modifier, false), true);
            }
            assert!(!paste.pastes(&key(last, true)), "all modifiers are up");

            let down = keys.iter().map(|key| (key, true));
            let up = keys.iter().rev().map(|key| (key, false));
            let steps = down
                .chain(up)
                .map(|(&(scancode, extended), pressed)| KeyChordStep {
                    scancode,
                    extended,
                    pressed,
                    virtual_key: None,
                })
                .collect();
            let chord = InputEvent::KeyChord { steps };
            assert_eq!(paste.pastes(&chord), expected, "{keys:x?}");
        }
    }

    /// The press of a modifier: only the viewer holds it, it is down only here, or both.
    #[test]
    fn a_paste_needs_a_key_of_either_side_and_only_a_key_that_is_down_here_prevents_it() {
        use tailnet_desk_protocol::KeyChordStep;
        const CTRL: (u16, bool) = (0x1d, false);
        const SHIFT: (u16, bool) = (0x2a, false);
        const ALT: (u16, bool) = (0x38, false);
        const WIN: (u16, bool) = (0x5b, true);
        let key = |(scancode, extended): (u16, bool), pressed| InputEvent::Key {
            scancode,
            extended,
            pressed,
            virtual_key: None,
        };
        let (v, insert) = (key((0x2f, false), true), key((0x52, true), true));
        let hold = |by_viewer: &[(u16, bool)], here: &[(u16, bool)]| {
            let paste = PasteKeys::default();
            for modifier in by_viewer {
                paste.asked(&key(*modifier, true));
                paste.tried(&key(*modifier, true), false);
            }
            for modifier in here {
                paste.tried(&key(*modifier, true), true);
            }
            paste
        };
        for (by_viewer, here, press, expected) in [
            (&[CTRL][..], &[][..], &v, true),
            (&[], &[CTRL], &v, true),
            (&[SHIFT], &[], &insert, true),
            (&[], &[SHIFT], &insert, true),
            (&[CTRL, ALT], &[CTRL], &v, true),
            (&[CTRL, WIN], &[CTRL], &v, true),
            (&[CTRL, SHIFT], &[SHIFT], &insert, true),
            (&[CTRL], &[ALT], &v, false),
            (&[CTRL], &[WIN], &v, false),
            (&[SHIFT], &[CTRL], &insert, false),
            (&[], &[], &v, false),
        ] {
            let paste = hold(by_viewer, here);
            assert_eq!(
                paste.pastes(press),
                expected,
                "{by_viewer:x?} {here:x?} {press:?}"
            );
        }

        // Everything is let go here, and then by the viewer.
        let paste = hold(&[CTRL, ALT], &[CTRL, ALT]);
        assert!(!paste.pastes(&v));
        paste.released();
        assert!(paste.pastes(&v));
        paste.asked(&InputEvent::ReleaseAllKeys);
        assert!(!paste.pastes(&v));
        let paste = hold(&[CTRL], &[CTRL]);
        paste.asked(&key(CTRL, false));
        assert!(paste.pastes(&v), "it is still down here");
        paste.tried(&key(CTRL, false), false);
        assert!(!paste.pastes(&v), "a release is made up for");
        let paste = hold(&[], &[CTRL]);
        paste.tried(&InputEvent::ReleaseAllKeys, false);
        assert!(!paste.pastes(&v));

        // A chord counts with its own keys, whatever is held.
        let step = |(scancode, extended), pressed| KeyChordStep {
            scancode,
            extended,
            pressed,
            virtual_key: None,
        };
        let chord = |modifier| InputEvent::KeyChord {
            steps: vec![
                step(modifier, true),
                step((0x2f, false), true),
                step((0x2f, false), false),
                step(modifier, false),
            ],
        };
        for held in [ALT, WIN, CTRL] {
            let paste = hold(&[held], &[held]);
            assert!(paste.pastes(&chord(CTRL)), "{held:x?}");
            assert!(!paste.pastes(&chord(SHIFT)), "{held:x?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_is_free_and_waiters_resume_only_after_the_last_commit() {
        let commits = PendingCommits::default();
        let start = Instant::now();
        assert!(commits.wait(COMMIT_WAIT).await);
        assert_eq!(start.elapsed(), Duration::ZERO);

        let (text, image) = (commits.begin(), commits.begin());
        let finish = async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(text);
            tokio::time::sleep(Duration::from_millis(80)).await;
            drop(image);
        };
        let (committed, ()) = tokio::join!(commits.wait(COMMIT_WAIT), finish);
        assert!(committed);
        assert_eq!(start.elapsed(), Duration::from_millis(120));
        assert!(commits.is_idle());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_commit_delays_input_once_and_a_new_payload_rearms_the_wait() {
        let commits = PendingCommits::default();
        let _stuck = commits.begin();
        let start = Instant::now();
        assert!(!commits.wait(COMMIT_WAIT).await);
        assert_eq!(start.elapsed(), COMMIT_WAIT);
        for _ in 0..10 {
            assert!(!commits.wait(COMMIT_WAIT).await);
        }
        assert_eq!(
            start.elapsed(),
            COMMIT_WAIT,
            "later keys must not wait again"
        );
        let _next = commits.begin();
        assert!(!commits.wait(COMMIT_WAIT).await);
        assert_eq!(start.elapsed(), COMMIT_WAIT * 2);
    }

    #[tokio::test]
    async fn a_panicking_worker_releases_its_waiters() {
        let commits = PendingCommits::default();
        let guard = commits.begin();
        let worker = std::thread::spawn(move || {
            let _guard = guard;
            panic!("expected: simulated clipboard worker failure");
        });
        assert!(commits.wait(Duration::from_secs(5)).await);
        assert!(worker.join().is_err());
    }

    #[test]
    fn only_key_presses_wait() {
        let key = |pressed| InputEvent::Key {
            scancode: 0x2f,
            extended: false,
            pressed,
            virtual_key: None,
        };
        assert!(may_paste(&key(true)));
        assert!(may_paste(&InputEvent::KeyChord { steps: vec![] }));
        assert!(!may_paste(&key(false)));
        assert!(!may_paste(&InputEvent::ReleaseAllKeys));
        assert!(!may_paste(&InputEvent::MouseMove {
            monitor_id: 0,
            norm_x: 0.0,
            norm_y: 0.0,
        }));
    }
}
