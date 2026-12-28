//! Refusals that name no request.
//!
//! The viewer takes such an answer for the request it is waiting for. It forgets its
//! requests when it learns of a pause or of a new layout and may ask again afterwards, so
//! a refusal from before that would hit the next request. Every refusal is therefore
//! marked with what the viewer knew when it asked, and only this file decides whether it
//! is still wanted.
use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};
use tailnet_desk_protocol::{clipboard_answer, WireMessage};

/// A viewer that is told of a new layout waits this long to acknowledge it, and then asks
/// for monitors all the same.
const ACK_WAIT: Duration = Duration::from_secs(2);

/// What the viewer knew when it made a request.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AskedAt {
    /// The layout it knew: the one it had acknowledged, or had been told of long ago.
    pub(super) layout: u64,
    /// How often it had seen a pause end.
    pub(super) pauses: u64,
}

#[derive(Default)]
struct Told {
    layout: u64,
    layout_at: Option<Instant>,
    paused: bool,
    pauses: u64,
}

impl Told {
    fn has_forgotten(&self, asked: AskedAt) -> bool {
        self.paused || asked.pauses < self.pauses || asked.layout < self.layout
    }
}

#[derive(Default)]
struct State {
    told: Told,
    acknowledged: u64,
    /// A viewer waits for one request of a kind at a time, so only the latest answer matters.
    pull: Option<(AskedAt, WireMessage)>,
    upload: Option<(AskedAt, WireMessage)>,
    monitors: Option<(AskedAt, WireMessage)>,
}

/// The send loop takes the refusals from here. It may cause one itself, while the queue it
/// empties is full.
#[derive(Default)]
pub(super) struct Refusals {
    state: Mutex<State>,
    ready: tokio::sync::Notify,
}

impl Refusals {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes everyone else wait.
    #[cfg(test)]
    pub(super) fn busy(&self) -> impl Sized + '_ {
        self.state()
    }

    /// The mark for a request that has just been read.
    pub(super) fn asked_now(&self) -> AskedAt {
        self.asked_at(Instant::now())
    }

    fn asked_at(&self, now: Instant) -> AskedAt {
        let State {
            told, acknowledged, ..
        } = &*self.state();
        // Without an ACK this request may have crossed the notice on its way. After this
        // time it is a new one, and the viewer waits for the answer.
        let known = told
            .layout_at
            .is_some_and(|at| now.saturating_duration_since(at) >= ACK_WAIT);
        AskedAt {
            layout: if known { told.layout } else { *acknowledged },
            pauses: told.pauses,
        }
    }

    /// The viewer knows this layout. That says nothing about whether it may use it.
    pub(super) fn acknowledged(&self, epoch: u64) {
        let mut state = self.state();
        state.acknowledged = state.acknowledged.max(epoch);
    }

    /// Call this right before the notice is written.
    pub(super) fn telling_layout(&self, epoch: u64) {
        let told = &mut self.state().told;
        if epoch > told.layout {
            told.layout = epoch;
            told.layout_at = Some(Instant::now());
        }
    }

    /// Call this right before the notice is written. A pause that ended before the viewer
    /// could be told of it changes nothing: the viewer still waits.
    pub(super) fn telling_pause(&self, paused: bool) {
        let mut state = self.state();
        if state.told.paused && !paused {
            state.told.pauses += 1;
        }
        state.told.paused = paused;
    }

    pub(super) fn wanted(&self, asked: AskedAt) -> bool {
        !self.state().told.has_forgotten(asked)
    }

    fn put(
        &self,
        slot: impl FnOnce(&mut State) -> &mut Option<(AskedAt, WireMessage)>,
        asked: AskedAt,
        answer: WireMessage,
    ) {
        let mut state = self.state();
        let slot = slot(&mut state);
        if slot.as_ref().is_none_or(|(waiting, _)| *waiting <= asked) {
            *slot = Some((asked, answer));
        }
        drop(state);
        self.ready.notify_one();
    }

    /// The viewer asked for the clipboard and gets no content.
    pub(super) fn pull(&self, asked: AskedAt, answer: &'static str) {
        self.put(|s| &mut s.pull, asked, clipboard_answer::message(answer));
    }

    /// The viewer sent clipboard content that was not taken. Kept apart from `pull`, which
    /// the viewer waits for.
    pub(super) fn upload(&self, asked: AskedAt, answer: &'static str) {
        self.put(|s| &mut s.upload, asked, clipboard_answer::message(answer));
    }

    pub(super) fn monitors(&self, asked: AskedAt, answer: WireMessage) {
        self.put(|s| &mut s.monitors, asked, answer);
    }

    pub(super) fn take(&self) -> Option<WireMessage> {
        let mut state = self.state();
        let State {
            told,
            pull,
            upload,
            monitors,
            ..
        } = &mut *state;
        for slot in [pull, upload, monitors] {
            if let Some((asked, answer)) = slot.take() {
                if !told.has_forgotten(asked) {
                    return Some(answer);
                }
            }
        }
        None
    }

    pub(super) async fn next(&self) -> WireMessage {
        loop {
            if let Some(answer) = self.take() {
                return answer;
            }
            self.ready.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipboard_answer::{message, BUSY, NOTHING, REFUSED};

    #[test]
    fn only_the_latest_answer_of_a_kind_waits_and_kinds_do_not_replace_each_other() {
        let refusals = Refusals::default();
        let at = |layout| AskedAt { layout, pauses: 0 };
        refusals.pull(at(2), NOTHING);
        // Older content is dropped late.
        refusals.pull(at(1), REFUSED);
        refusals.upload(at(2), BUSY);
        assert_eq!(refusals.take(), Some(message(NOTHING)));
        assert_eq!(refusals.take(), Some(message(BUSY)));
        assert_eq!(refusals.take(), None);
    }

    #[test]
    fn a_request_long_after_a_layout_notice_is_answered_without_an_ack() {
        let refusals = Refusals::default();
        refusals.acknowledged(1);
        refusals.telling_layout(2);
        let told = Instant::now();
        assert!(!refusals.wanted(refusals.asked_at(told)));
        let late = told + ACK_WAIT;
        assert!(refusals.wanted(refusals.asked_at(late)));
        refusals.telling_layout(2);
        assert!(refusals.wanted(refusals.asked_at(late)), "told again");
        refusals.telling_layout(3);
        assert!(!refusals.wanted(refusals.asked_at(told)));
    }

    #[test]
    fn a_pause_counts_only_if_the_viewer_was_told() {
        let refusals = Refusals::default();
        let before = refusals.asked_now();
        refusals.telling_pause(false);
        assert!(refusals.wanted(before), "nobody told the viewer to forget");
        refusals.telling_pause(true);
        let during = refusals.asked_now();
        assert!(!refusals.wanted(before) && !refusals.wanted(during));
        refusals.telling_pause(false);
        assert!(!refusals.wanted(before) && !refusals.wanted(during));
        assert!(refusals.wanted(refusals.asked_now()));
    }
}
