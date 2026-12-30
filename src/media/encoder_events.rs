//! Bookkeeping for an asynchronous Media Foundation encoder.
//!
//! Such an encoder sends a "need input" event for each frame it is ready to take
//! and a "have output" event for each packet it has finished. One event is
//! permission for exactly one call, so an event that was read but not used yet
//! has to be remembered: the encoder will not send it again.

const NEED_INPUT: u32 = 601;
const HAVE_OUTPUT: u32 = 602;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderEvent {
    NeedInput,
    HaveOutput,
    Other,
}

impl EncoderEvent {
    /// From a `MediaEventType`.
    pub fn from_media_event(kind: u32) -> Self {
        match kind {
            NEED_INPUT => Self::NeedInput,
            HAVE_OUTPUT => Self::HaveOutput,
            _ => Self::Other,
        }
    }
}

/// What to do with a frame that is waiting for the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    Submit,
    Collect,
    Wait,
}

/// The permissions received and not used yet.
#[derive(Debug, Default)]
pub struct EventLedger {
    input: u32,
    output: u32,
}

impl EventLedger {
    pub fn record(&mut self, event: EncoderEvent) {
        match event {
            EncoderEvent::NeedInput => self.input += 1,
            EncoderEvent::HaveOutput => self.output += 1,
            EncoderEvent::Other => {}
        }
    }

    /// Uses up one permission to submit a frame. `false` if there is none.
    pub fn take_input(&mut self) -> bool {
        take(&mut self.input)
    }

    /// Same for collecting a finished packet.
    pub fn take_output(&mut self) -> bool {
        take(&mut self.output)
    }

    /// Submit when allowed; otherwise collect finished packets, because some
    /// encoders only ask for more input once their output is gone; otherwise wait.
    pub fn next_step(&self) -> Next {
        if self.input > 0 {
            Next::Submit
        } else if self.output > 0 {
            Next::Collect
        } else {
            Next::Wait
        }
    }
}

fn take(permissions: &mut u32) -> bool {
    let any = *permissions > 0;
    if any {
        *permissions -= 1;
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_need_input_read_while_collecting_output_is_still_good() {
        let mut ledger = EventLedger::default();
        ledger.record(EncoderEvent::NeedInput);
        ledger.record(EncoderEvent::HaveOutput);
        assert!(ledger.take_output());
        // Nothing further ever arrives.
        assert_eq!(ledger.next_step(), Next::Submit);
    }

    #[test]
    fn a_finished_packet_alone_does_not_let_a_frame_in() {
        let mut ledger = EventLedger::default();
        ledger.record(EncoderEvent::HaveOutput);
        assert_eq!(ledger.next_step(), Next::Collect);
        assert!(ledger.take_output());
        assert_eq!(ledger.next_step(), Next::Wait);
        assert!(!ledger.take_input());
    }

    #[test]
    fn permissions_add_up_and_are_used_one_at_a_time() {
        let mut ledger = EventLedger::default();
        ledger.record(EncoderEvent::NeedInput);
        ledger.record(EncoderEvent::NeedInput);
        ledger.record(EncoderEvent::HaveOutput);
        ledger.record(EncoderEvent::HaveOutput);
        assert!(ledger.take_input());
        assert!(ledger.take_input());
        assert!(!ledger.take_input());
        assert!(ledger.take_output());
        assert!(ledger.take_output());
        assert!(!ledger.take_output());
    }

    #[test]
    fn other_events_change_nothing() {
        let mut ledger = EventLedger::default();
        ledger.record(EncoderEvent::Other);
        assert_eq!(ledger.next_step(), Next::Wait);
        assert!(!ledger.take_input());
        assert!(!ledger.take_output());
    }

    #[test]
    fn media_event_numbers_are_recognised() {
        assert_eq!(EncoderEvent::from_media_event(601), EncoderEvent::NeedInput);
        assert_eq!(
            EncoderEvent::from_media_event(602),
            EncoderEvent::HaveOutput
        );
        for kind in [0, 600, 603] {
            assert_eq!(EncoderEvent::from_media_event(kind), EncoderEvent::Other);
        }
    }
}
