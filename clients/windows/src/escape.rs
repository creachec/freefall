//! Double Escape for the one-shot CLI, until it has a general input monitor.
//! Leave the console queue intact, including type-ahead for the shell.

use std::time::{Duration, Instant};
use windows::Win32::System::Console::{
    GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT, PeekConsoleInputW,
    STD_INPUT_HANDLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};

#[derive(Default)]
pub(super) struct Escape {
    seen: usize,
    console_down: bool,
    live_down: bool,
    unmatched: Option<(Source, Instant)>,
}

#[derive(PartialEq)]
enum Source {
    Console,
    Live,
}

impl Escape {
    pub(super) fn poll(&mut self, playing: bool) -> usize {
        // Sample only Escape, and only during playback. Ignore the shared
        // "pressed since last call" bit, which other processes can clear.
        let down = playing && unsafe { GetAsyncKeyState(VK_ESCAPE.0.into()) < 0 };
        let buffered = self.console(playing).unwrap_or_default();
        if !playing {
            // A held key may span a gap between two replies.
            return 0;
        }
        self.combine(buffered, down)
    }

    fn console(&mut self, playing: bool) -> Option<usize> {
        // A pipe or redirected stdin has no console records. Never read it.
        let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.ok()?;
        let mut count = 0;
        unsafe { GetNumberOfConsoleInputEvents(input, &mut count) }.ok()?;
        let count = count as usize;
        // Peek starts at the head. Bound the allocation for large pastes.
        if !playing || count <= self.seen || count > 4096 {
            self.seen = count;
            return None;
        }
        let mut records = vec![INPUT_RECORD::default(); count];
        let mut read = 0;
        unsafe { PeekConsoleInputW(input, &mut records, &mut read) }.ok()?;
        Some(self.new_presses(&records[..read as usize]))
    }

    fn new_presses(&mut self, records: &[INPUT_RECORD]) -> usize {
        let start = self.seen.min(records.len());
        self.seen = records.len();
        self.buffered(&records[start..])
    }

    fn buffered(&mut self, records: &[INPUT_RECORD]) -> usize {
        let mut presses = 0;
        for record in records {
            if record.EventType != KEY_EVENT as u16 {
                continue;
            }
            // The event type above selects the KeyEvent member of the union.
            let key = unsafe { record.Event.KeyEvent };
            if key.wVirtualKeyCode == VK_ESCAPE.0 {
                let pressed = key.bKeyDown.as_bool();
                presses += usize::from(pressed && !self.console_down);
                self.console_down = pressed;
            }
        }
        presses
    }

    fn combine(&mut self, buffered: usize, down: bool) -> usize {
        let live = down && !self.live_down;
        self.live_down = down;
        // Console delivery can lag a complete down/up cycle. Within the kill
        // switch window, count a press seen once by each source only once.
        let source = match (buffered, live) {
            (0, false) => return 0,
            (0, true) => Source::Live,
            (1, false) => Source::Console,
            _ => {
                self.unmatched = None;
                return buffered;
            }
        };
        if let Some((previous, at)) = self.unmatched.take()
            && source != previous
            && at.elapsed() <= Duration::from_secs(1)
        {
            return 0;
        }
        self.unmatched = Some((source, Instant::now()));
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Console::{INPUT_RECORD_0, KEY_EVENT_RECORD};

    impl Escape {
        fn presses(&mut self, records: &[INPUT_RECORD], down: bool) -> usize {
            let buffered = self.buffered(records);
            self.combine(buffered, down)
        }
    }

    fn escape(down: bool) -> INPUT_RECORD {
        key(VK_ESCAPE.0, down)
    }

    fn key(code: u16, down: bool) -> INPUT_RECORD {
        INPUT_RECORD {
            EventType: KEY_EVENT as u16,
            Event: INPUT_RECORD_0 {
                KeyEvent: KEY_EVENT_RECORD {
                    wVirtualKeyCode: code,
                    bKeyDown: down.into(),
                    wRepeatCount: 1,
                    ..Default::default()
                },
            },
        }
    }

    #[test]
    fn peeking_again_preserves_type_ahead_and_skips_old_presses() {
        let mut keys = Escape::default();
        let other = key(0x41, true);
        let records = [other, INPUT_RECORD::default(), escape(true), escape(false)];
        assert_eq!(keys.new_presses(&records[..2]), 0);
        assert_eq!(keys.new_presses(&records), 1);
        assert_eq!(keys.new_presses(&records), 0);
    }

    #[test]
    fn two_short_taps_between_polls_both_count() {
        let mut keys = Escape::default();
        let tap = [escape(true), escape(false)];
        assert_eq!(keys.presses(&[tap, tap].concat(), false), 2);
        assert_eq!(keys.presses(&[], false), 0);
    }

    #[test]
    fn held_keys_repeats_and_both_sources_count_only_once() {
        let mut keys = Escape::default();
        assert_eq!(keys.presses(&[], true), 1);
        assert_eq!(keys.presses(&[escape(true), escape(true)], true), 0);
        assert_eq!(keys.presses(&[escape(false)], false), 0);
        assert_eq!(keys.presses(&[escape(true)], true), 1);
        assert_eq!(keys.presses(&[], true), 0);
        assert_eq!(keys.presses(&[], false), 0);
    }

    #[test]
    fn a_delayed_console_tap_does_not_repeat_a_background_press() {
        let mut keys = Escape::default();
        assert_eq!(keys.presses(&[], true), 1);
        assert_eq!(keys.presses(&[], false), 0);
        assert_eq!(keys.presses(&[escape(true), escape(false)], false), 0);
        assert_eq!(keys.presses(&[escape(true), escape(false)], false), 1);
    }

    #[test]
    fn repeated_down_records_in_separate_batches_are_one_press() {
        let mut keys = Escape::default();
        assert_eq!(keys.presses(&[escape(true)], false), 1);
        assert_eq!(keys.presses(&[], false), 0);
        assert_eq!(keys.presses(&[escape(true), escape(false)], false), 0);
    }
}
