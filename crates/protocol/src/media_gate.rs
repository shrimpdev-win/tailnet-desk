//! Pure, I/O-free media privacy gate shared by the Windows service host worker
//! (`crates/service`) and the in-app fallback host (`src-tauri/src/host`).
//!
//! Security invariants:
//! - Default-constructed gates are fail-closed (`authenticated = false`,
//!   `desktop = DesktopKind::Unknown`).
//! - Both the 32-bit `epoch` (upper 32 bits) and all policy flags (lower 32
//!   bits) are packed into a single [`AtomicU64`], so every snapshot, epoch
//!   check, and state transition is linearizable in one atomic operation with
//!   zero torn-state window.
//! - Every privacy/desktop/session state transition monotonically advances the
//!   32-bit `epoch` without ever wrapping or reusing an epoch; reaching
//!   `u32::MAX` atomically and permanently closes the gate.

use crate::DesktopKind;
use std::sync::atomic::{AtomicU64, Ordering};

const DESKTOP_MASK: u32 = 0b11;
const FLAG_AUTHENTICATED: u32 = 1 << 2;
const FLAG_PRIVACY_PAUSED: u32 = 1 << 3;
const FLAG_ALLOW_UAC: u32 = 1 << 4;
const FLAG_CLOSED: u32 = 1 << 5;
const FLAG_EPOCH_EXHAUSTED: u32 = 1 << 6;

const fn pack(epoch: u32, flags: u32) -> u64 {
    ((epoch as u64) << 32) | (flags as u64)
}

const fn unpack(raw: u64) -> (u32, u32) {
    ((raw >> 32) as u32, raw as u32)
}

const fn encode_desktop(desktop: DesktopKind) -> u32 {
    match desktop {
        DesktopKind::Default => 0,
        DesktopKind::Winlogon => 1,
        DesktopKind::ScreenSaver => 2,
        DesktopKind::Unknown => 3,
    }
}

const fn decode_desktop(flags: u32) -> DesktopKind {
    match flags & DESKTOP_MASK {
        0 => DesktopKind::Default,
        1 => DesktopKind::Winlogon,
        2 => DesktopKind::ScreenSaver,
        _ => DesktopKind::Unknown,
    }
}

/// Consistent point-in-time snapshot of a [`MediaGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaGateSnapshot {
    pub epoch: u32,
    pub desktop: DesktopKind,
    pub authenticated: bool,
    pub privacy_paused: bool,
    pub allow_uac: bool,
    pub closed: bool,
    pub epoch_exhausted: bool,
}

impl MediaGateSnapshot {
    pub fn allow_video(&self) -> bool {
        if self.closed || self.epoch_exhausted || self.privacy_paused || !self.authenticated {
            return false;
        }
        match self.desktop {
            DesktopKind::Default => true,
            DesktopKind::Winlogon => self.allow_uac,
            DesktopKind::ScreenSaver | DesktopKind::Unknown => false,
        }
    }
}

/// Wait-free hot-path media gate with monotonic 32-bit epoch and policy flags
/// atomically packed into a single `AtomicU64`.
pub struct MediaGate {
    /// Upper 32 bits: monotonic `epoch` (`>= 1`). Lower 32 bits: policy flags.
    state: AtomicU64,
}

impl Default for MediaGate {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for MediaGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snap = self.snapshot();
        f.debug_struct("MediaGate")
            .field("epoch", &snap.epoch)
            .field("desktop", &snap.desktop)
            .field("authenticated", &snap.authenticated)
            .field("privacy_paused", &snap.privacy_paused)
            .field("allow_uac", &snap.allow_uac)
            .field("closed", &snap.closed)
            .field("epoch_exhausted", &snap.epoch_exhausted)
            .finish()
    }
}

impl MediaGate {
    /// Creates a new fail-closed gate starting at `epoch = 1`.
    pub fn new() -> Self {
        Self {
            state: AtomicU64::new(pack(1, encode_desktop(DesktopKind::Unknown))),
        }
    }

    #[cfg(test)]
    fn with_starting_epoch(epoch: u32) -> Self {
        Self {
            state: AtomicU64::new(pack(epoch.max(1), encode_desktop(DesktopKind::Unknown))),
        }
    }

    fn load_parts(&self) -> (u32, u32) {
        unpack(self.state.load(Ordering::SeqCst))
    }

    /// Current monotonic epoch (`>= 1`).
    pub fn epoch(&self) -> u32 {
        self.load_parts().0
    }

    pub fn desktop(&self) -> DesktopKind {
        decode_desktop(self.load_parts().1)
    }

    pub fn is_authenticated(&self) -> bool {
        self.load_parts().1 & FLAG_AUTHENTICATED != 0
    }

    pub fn is_privacy_paused(&self) -> bool {
        self.load_parts().1 & FLAG_PRIVACY_PAUSED != 0
    }

    pub fn allow_uac(&self) -> bool {
        self.load_parts().1 & FLAG_ALLOW_UAC != 0
    }

    pub fn is_closed(&self) -> bool {
        self.load_parts().1 & (FLAG_CLOSED | FLAG_EPOCH_EXHAUSTED) != 0
    }

    pub fn is_epoch_exhausted(&self) -> bool {
        self.load_parts().1 & FLAG_EPOCH_EXHAUSTED != 0
    }

    /// Returns a linearizable single-load snapshot of the gate state and epoch.
    pub fn snapshot(&self) -> MediaGateSnapshot {
        let (epoch, flags) = self.load_parts();
        MediaGateSnapshot {
            epoch,
            desktop: decode_desktop(flags),
            authenticated: flags & FLAG_AUTHENTICATED != 0,
            privacy_paused: flags & FLAG_PRIVACY_PAUSED != 0,
            allow_uac: flags & FLAG_ALLOW_UAC != 0,
            closed: flags & FLAG_CLOSED != 0,
            epoch_exhausted: flags & FLAG_EPOCH_EXHAUSTED != 0,
        }
    }

    /// Returns `true` iff video capture/encode/send is currently permitted.
    pub fn allow_video(&self) -> bool {
        self.snapshot().allow_video()
    }

    /// Atomically verifies in a single load that video is permitted AND
    /// `epoch` still matches the active epoch.
    pub fn allow_video_for_epoch(&self, epoch: u32) -> bool {
        let now = self.snapshot();
        epoch != 0 && now.epoch == epoch && now.allow_video()
    }

    /// Atomically returns the current epoch iff video is currently permitted.
    pub fn video_epoch_if_allowed(&self) -> Option<u32> {
        let now = self.snapshot();
        now.allow_video().then_some(now.epoch)
    }

    fn cas_update(&self, mut f: impl FnMut(u64) -> Option<u64>) -> u32 {
        let mut cur = self.state.load(Ordering::SeqCst);
        loop {
            let Some(next) = f(cur) else {
                return unpack(cur).0;
            };
            match self
                .state
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return unpack(next).0,
                Err(observed) => cur = observed,
            }
        }
    }

    fn transition(&self, transform: impl Fn(u32) -> u32, force_bump: bool) -> u32 {
        self.cas_update(|raw| {
            let (epoch, old_flags) = unpack(raw);
            if old_flags & FLAG_EPOCH_EXHAUSTED != 0 {
                let next_flags = transform(old_flags) | FLAG_CLOSED | FLAG_EPOCH_EXHAUSTED;
                return (next_flags != old_flags).then_some(pack(epoch, next_flags));
            }
            let next_flags = transform(old_flags);
            if !force_bump && next_flags == old_flags {
                return None;
            }
            match epoch.checked_add(1) {
                Some(next_epoch) => Some(pack(next_epoch, next_flags)),
                None => {
                    // Epoch space exhausted: atomically keep `u32::MAX` and
                    // permanently latch closed + exhausted in the same CAS
                    // so allowing flags can never be observed transiently.
                    Some(pack(epoch, next_flags | FLAG_CLOSED | FLAG_EPOCH_EXHAUSTED))
                }
            }
        })
    }

    fn update_flag_bit(&self, bit: u32, enabled: bool) -> u32 {
        self.transition(|old| if enabled { old | bit } else { old & !bit }, false)
    }

    pub fn set_authenticated(&self, authenticated: bool) -> u32 {
        self.update_flag_bit(FLAG_AUTHENTICATED, authenticated)
    }

    pub fn set_desktop(&self, desktop: DesktopKind) -> u32 {
        let encoded = encode_desktop(desktop);
        self.transition(|old| (old & !DESKTOP_MASK) | encoded, false)
    }

    pub fn set_privacy_paused(&self, paused: bool) -> u32 {
        self.update_flag_bit(FLAG_PRIVACY_PAUSED, paused)
    }

    pub fn set_allow_uac(&self, allow_uac: bool) -> u32 {
        self.update_flag_bit(FLAG_ALLOW_UAC, allow_uac)
    }

    /// Unconditionally advances the epoch without changing policy flags.
    pub fn bump_epoch(&self) -> u32 {
        self.transition(|old| old, true)
    }

    /// Atomically closes the gate and advances the epoch in a single CAS so every
    /// in-flight frame from prior epochs is invalidated immediately.
    pub fn bump_epoch_and_close(&self) -> u32 {
        self.transition(|old| old | FLAG_CLOSED, true)
    }

    /// Atomically clears the closed latch and advances to a fresh epoch (unless
    /// the epoch counter is exhausted). Policy flags (`authenticated`,
    /// `desktop`, `privacy_paused`, `allow_uac`) still govern `allow_video()`.
    pub fn reopen(&self) -> u32 {
        self.cas_update(|raw| {
            let (epoch, old_flags) = unpack(raw);
            if old_flags & FLAG_EPOCH_EXHAUSTED != 0 {
                return None;
            }
            match epoch.checked_add(1) {
                Some(next_epoch) => Some(pack(next_epoch, old_flags & !FLAG_CLOSED)),
                None => Some(pack(epoch, old_flags | FLAG_CLOSED | FLAG_EPOCH_EXHAUSTED)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicU32},
        Arc,
    };
    use std::thread;

    fn open_gate() -> MediaGate {
        let gate = MediaGate::new();
        gate.set_authenticated(true);
        gate.set_desktop(DesktopKind::Default);
        gate
    }

    #[test]
    fn default_gate_is_fail_closed() {
        let gate = MediaGate::new();
        assert_eq!(gate.epoch(), 1);
        assert_eq!(gate.desktop(), DesktopKind::Unknown);
        assert!(!gate.is_authenticated());
        assert!(!gate.is_privacy_paused());
        assert!(!gate.allow_uac());
        assert!(!gate.is_closed());
        assert!(!gate.allow_video());
        assert_eq!(gate.video_epoch_if_allowed(), None);
        assert!(!gate.allow_video_for_epoch(0));
        assert!(!gate.allow_video_for_epoch(1));
    }

    #[test]
    fn each_desktop_has_its_own_rule() {
        let gate = open_gate();
        for allow_uac in [false, true] {
            gate.set_allow_uac(allow_uac);
            for (desktop, allowed) in [
                (DesktopKind::Default, true),
                (DesktopKind::Winlogon, allow_uac),
                (DesktopKind::ScreenSaver, false),
                (DesktopKind::Unknown, false),
            ] {
                let before = gate.epoch();
                let now = gate.set_desktop(desktop);
                assert!(now > before || desktop == DesktopKind::Default);
                assert_eq!(gate.allow_video(), allowed, "{desktop:?}, {allow_uac}");
                assert_eq!(gate.allow_video_for_epoch(now), allowed);
                assert_eq!(gate.video_epoch_if_allowed(), allowed.then_some(now));
                assert!(now == before || !gate.allow_video_for_epoch(before));
            }
        }
    }

    #[test]
    fn every_gate_condition_is_required() {
        let gate = open_gate();
        assert!(gate.allow_video());

        let ep_open = gate.epoch();
        let ep_paused = gate.set_privacy_paused(true);
        assert!(ep_paused > ep_open);
        assert!(!gate.allow_video());
        assert!(!gate.allow_video_for_epoch(ep_open));
        assert!(!gate.allow_video_for_epoch(ep_paused));
        let ep_resumed = gate.set_privacy_paused(false);
        assert!(ep_resumed > ep_paused);
        assert!(!gate.allow_video_for_epoch(ep_open));
        assert!(!gate.allow_video_for_epoch(ep_paused));
        assert!(gate.allow_video_for_epoch(ep_resumed));

        gate.set_authenticated(false);
        assert!(!gate.allow_video());
    }

    #[test]
    fn bump_epoch_and_close_invalidates_all_prior_epochs_and_reopen_uses_fresh_epoch() {
        let gate = open_gate();
        let ep_open = gate.video_epoch_if_allowed().unwrap();

        let ep_closed = gate.bump_epoch_and_close();
        assert!(ep_closed > ep_open);
        assert!(gate.is_closed());
        assert!(!gate.allow_video());
        assert!(!gate.allow_video_for_epoch(ep_open));
        assert!(!gate.allow_video_for_epoch(ep_closed));

        // Idempotent setters do not spuriously reopen a closed gate.
        let ep_same = gate.set_authenticated(true);
        assert_eq!(ep_same, ep_closed);
        assert!(gate.is_closed());
        assert!(!gate.allow_video());

        let ep_reopened = gate.reopen();
        assert!(ep_reopened > ep_closed);
        assert!(!gate.is_closed());
        assert!(gate.allow_video_for_epoch(ep_reopened));
        assert!(!gate.allow_video_for_epoch(ep_open));
        assert!(!gate.allow_video_for_epoch(ep_closed));
    }

    #[test]
    fn epoch_exhaustion_permanently_closes_atomically_without_wrapping() {
        let gate = MediaGate::with_starting_epoch(u32::MAX - 1);
        gate.set_authenticated(true); // bumps to u32::MAX
        assert_eq!(gate.epoch(), u32::MAX);
        assert!(!gate.is_epoch_exhausted());
        assert!(!gate.allow_video());

        // Attempting to transition into an allowing state at u32::MAX must
        // exhaust and permanently close in the same atomic step.
        let stuck = gate.set_desktop(DesktopKind::Default);
        assert_eq!(stuck, u32::MAX);
        assert!(gate.is_epoch_exhausted());
        assert!(gate.is_closed());
        assert!(!gate.allow_video());
        assert!(!gate.allow_video_for_epoch(u32::MAX));

        // Reopen cannot bypass exhaustion.
        assert_eq!(gate.reopen(), u32::MAX);
        assert!(gate.is_closed());
        assert!(!gate.allow_video());
    }

    #[test]
    fn concurrent_transitions_never_expose_torn_state_or_allow_closed_epochs() {
        let gate = Arc::new(open_gate());
        let done = Arc::new(AtomicBool::new(false));
        let last_closed_epoch = Arc::new(AtomicU32::new(0));
        let last_winlogon_epoch = Arc::new(AtomicU32::new(0));

        let mut readers = Vec::new();
        for _ in 0..4 {
            let gate = Arc::clone(&gate);
            let done = Arc::clone(&done);
            let last_closed = Arc::clone(&last_closed_epoch);
            let last_winlogon = Arc::clone(&last_winlogon_epoch);
            readers.push(thread::spawn(move || {
                let mut max_seen_epoch = 0u32;
                while !done.load(Ordering::Relaxed) {
                    let snap = gate.snapshot();
                    assert!(
                        snap.epoch >= max_seen_epoch,
                        "epoch regressed: {} < {}",
                        snap.epoch,
                        max_seen_epoch
                    );
                    max_seen_epoch = snap.epoch;

                    if snap.privacy_paused || snap.closed || snap.epoch_exhausted {
                        assert!(!snap.allow_video());
                    }

                    let closed_ep = last_closed.load(Ordering::Acquire);
                    if closed_ep != 0 {
                        assert!(
                            !gate.allow_video_for_epoch(closed_ep),
                            "closed/paused epoch {closed_ep} transiently allowed video"
                        );
                    }

                    let winlogon_ep = last_winlogon.load(Ordering::Acquire);
                    if winlogon_ep != 0 {
                        assert!(
                            !gate.allow_video_for_epoch(winlogon_ep),
                            "Winlogon epoch {winlogon_ep} transiently allowed video"
                        );
                    }
                }
            }));
        }

        for i in 0..5_000u32 {
            let ep_paused = gate.set_privacy_paused(true);
            last_closed_epoch.store(ep_paused, Ordering::Release);
            let _ep_resumed = gate.set_privacy_paused(false);

            let allow_uac = i % 2 == 0;
            gate.set_allow_uac(allow_uac);
            let ep_winlogon = gate.set_desktop(DesktopKind::Winlogon);
            if !allow_uac {
                last_winlogon_epoch.store(ep_winlogon, Ordering::Release);
            }
            let _ep_default = gate.set_desktop(DesktopKind::Default);

            let ep_closed = gate.bump_epoch_and_close();
            last_closed_epoch.store(ep_closed, Ordering::Release);
            let _ep_reopened = gate.reopen();
        }

        done.store(true, Ordering::Release);
        for handle in readers {
            handle.join().unwrap();
        }
    }
}
