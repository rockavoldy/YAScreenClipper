//! The bitrate between the user changing it and it being applied.

use std::time::Duration;

use crate::ui::settings::{parse_bitrate, BITRATE_MAX, BITRATE_MIN};

/// How long a bitrate must stay unchanged before it is applied. Each new one
/// restarts the encoder, which empties the buffer.
pub const SETTLE: Duration = Duration::from_millis(600);

/// A bitrate the user is still typing or stepping to.
#[derive(Debug, Default)]
pub struct BitrateEdit {
    pending: Option<u32>,
}

impl BitrateEdit {
    /// The field now reads `text`. Returns whether there is something to apply
    /// once it settles. Text that is not a valid bitrate, or is the applied
    /// one, cancels what was pending.
    pub fn typed(&mut self, text: &str, applied: u32) -> bool {
        self.pending = parse_bitrate(text).filter(|&value| value != applied);
        self.pending.is_some()
    }

    /// One click on − or +, counted from what the field shows. Returns the
    /// value to show.
    pub fn stepped(&mut self, delta: i32, applied: u32) -> u32 {
        let next = self
            .pending
            .unwrap_or(applied)
            .saturating_add_signed(delta)
            .clamp(BITRATE_MIN, BITRATE_MAX);
        self.pending = (next != applied).then_some(next);
        next
    }

    /// The edit is over. Returns the bitrate to apply, once.
    pub fn settle(&mut self) -> Option<u32> {
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::BitrateEdit;

    #[test]
    fn typing_a_number_settles_on_the_whole_of_it_once() {
        let mut edit = BitrateEdit::default();
        assert!(!edit.typed("3", 12_000));
        assert!(!edit.typed("30", 12_000));
        assert!(!edit.typed("300", 12_000));
        assert!(edit.typed("3000", 12_000));
        assert!(edit.typed("30000", 12_000));
        assert_eq!(edit.settle(), Some(30_000));
        assert_eq!(edit.settle(), None);
    }

    #[test]
    fn a_run_of_steps_settles_once_on_their_sum() {
        let mut edit = BitrateEdit::default();
        for expected in [13_000, 14_000, 15_000, 16_000, 17_000] {
            assert_eq!(edit.stepped(1_000, 12_000), expected);
        }
        assert_eq!(edit.settle(), Some(17_000));
        assert_eq!(edit.settle(), None);
    }

    #[test]
    fn stepping_up_and_back_down_applies_nothing() {
        let mut edit = BitrateEdit::default();
        edit.stepped(1_000, 12_000);
        assert_eq!(edit.stepped(-1_000, 12_000), 12_000);
        assert_eq!(edit.settle(), None);
    }

    #[test]
    fn steps_stop_at_the_ends_of_the_range() {
        let mut edit = BitrateEdit::default();
        assert_eq!(edit.stepped(1_000, 30_000), 30_000);
        assert_eq!(edit.stepped(-1_000, 3_000), 3_000);
        assert_eq!(edit.settle(), None);
    }

    #[test]
    fn a_step_counts_from_what_was_typed() {
        let mut edit = BitrateEdit::default();
        edit.typed("20000", 12_000);
        assert_eq!(edit.stepped(1_000, 12_000), 21_000);
        assert_eq!(edit.settle(), Some(21_000));
    }

    #[test]
    fn text_that_stops_being_a_bitrate_cancels_what_was_pending() {
        let mut edit = BitrateEdit::default();
        assert!(edit.typed("3000", 12_000));
        assert!(!edit.typed("300", 12_000));
        assert_eq!(edit.settle(), None);
    }

    #[test]
    fn typing_the_applied_bitrate_again_cancels_what_was_pending() {
        let mut edit = BitrateEdit::default();
        assert!(edit.typed("20000", 12_000));
        assert!(!edit.typed("12000", 12_000));
        assert_eq!(edit.settle(), None);
    }
}
