//! What the log says about the shortcut that pauses sharing. Both hosts use it.
use crate::log_file::STATE_CHANGE;

/// Another program can hold the keys, or the session before this one, so it is tried until it
/// works.
#[derive(Default)]
pub struct Registration {
    done: bool,
    error: Option<String>,
}

impl Registration {
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Does nothing once it has worked. The same error is only logged once.
    pub fn attempt(&mut self, register: impl FnOnce() -> Result<(), String>) {
        if self.done {
            return;
        }
        match register() {
            Ok(()) => {
                self.done = true;
                if self.error.take().is_some() {
                    tracing::info!(target: STATE_CHANGE, "the pause shortcut works now");
                }
            }
            Err(error) if self.error.as_ref() != Some(&error) => {
                tracing::warn!(target: STATE_CHANGE, %error,
                    "the pause shortcut does not work yet and is tried again");
                self.error = Some(error);
            }
            Err(_) => {}
        }
    }
}

/// Why a press of the shortcut did nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    OtherDesktop,
    BeforePause,
    TooSoon,
    AskedAlready,
    NoSession,
}

impl Ignored {
    /// Each reason is its own line of code: the log only counts the repeats of a line.
    pub fn log(self) {
        match self {
            Self::OtherDesktop => {
                tracing::warn!("pause shortcut ignored: Windows shows another desktop")
            }
            Self::BeforePause => {
                tracing::warn!("pause shortcut ignored: pressed before the pause began")
            }
            Self::TooSoon => {
                tracing::warn!("pause shortcut ignored: pressed right after the pause began")
            }
            Self::AskedAlready => {
                tracing::warn!("pause shortcut ignored: the service is still asked to resume")
            }
            Self::NoSession => {
                tracing::warn!("pause shortcut ignored: its connection is over")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_file::logged;

    #[test]
    fn a_shortcut_that_another_program_holds_is_logged_and_tried_until_it_works() {
        let mut shortcut = Registration::default();
        let mut tries = 0;
        let lines = logged(|| {
            let held = "already registered (0x80070581)";
            for answer in [Err(held), Err(held), Err("denied"), Ok(()), Err(held)] {
                shortcut.attempt(|| {
                    tries += 1;
                    answer.map_err(str::to_owned)
                });
            }
        });
        assert!(shortcut.is_done());
        assert_eq!(tries, 4, "not again after it worked");
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("error=already registered (0x80070581)"));
        assert!(lines[1].contains("error=denied"));
        assert!(lines[2].contains("works now"));
        // Nothing to say if it works at once.
        assert!(logged(|| Registration::default().attempt(|| Ok(()))).is_empty());
    }
}
