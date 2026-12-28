//! Which screen the input of a viewer goes to, and whether its picture still moves there. Both
//! hosts use this, so that neither lets a key through where nobody sees what it does.
use tailnet_desk_protocol::InputEvent;

/// A move can be refused or dropped, and then the pointer stays where it was. So the screen
/// that it was sent to never takes the place of the one that it is on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Pointed {
    /// The screen of the last move that arrived.
    on: Option<u32>,
    /// The screen of the last move to one that is shown, whether it arrived or not.
    to: Option<u32>,
}

impl Pointed {
    /// For every event, before anything can drop it.
    pub fn asked(&mut self, event: &InputEvent, active_ids: &[u32]) {
        if let InputEvent::MouseMove { monitor_id, .. } = event {
            // One that is not shown is always dropped, so the pointer stays where it is.
            if active_ids.contains(monitor_id) {
                self.to = Some(*monitor_id);
            }
        }
    }

    /// The last move that was asked for has been carried out.
    pub fn arrived(&mut self) {
        self.on = self.to;
    }

    /// `hides` tells it for one screen, or for a viewer that has not pointed at any yet.
    pub fn hidden(&self, hides: impl Fn(Option<u32>) -> bool) -> bool {
        hides(self.on) || hides(self.to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_screen_is_only_left_by_a_move_that_arrives() {
        let to = |monitor_id| InputEvent::MouseMove {
            monitor_id,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let shown = [1, 2];
        let hides_first = |on: Option<u32>| on == Some(1);
        let mut pointed = Pointed::default();
        assert!(!pointed.hidden(hides_first));
        // Already on the way there.
        pointed.asked(&to(1), &shown);
        assert!(pointed.hidden(hides_first));
        pointed.arrived();
        for screen in [2, 3] {
            pointed.asked(&to(screen), &shown);
            assert!(pointed.hidden(hides_first));
        }
        pointed.arrived();
        assert!(!pointed.hidden(hides_first));
    }
}
