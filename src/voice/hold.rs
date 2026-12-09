//! Telling a held Space from typed spaces, with no key-release events.
//!
//! agtx does not negotiate the Kitty keyboard protocol, and tmux would strip
//! release events anyway, so a held key is visible only as its autorepeat:
//!
//! ```text
//! press … OS repeat delay (~250-600 ms) … repeat repeat repeat (~25-50 ms apart) … silence
//! ```
//!
//! Every Space is typed the moment it arrives, so typing never lags. Once
//! [`HOLD_PRESSES`] arrive each within [`HOLD_MAX_GAP`] of the last, the run is
//! a hold: the spaces it already typed are taken back and recording starts.
//! Recording ends when no Space has arrived for [`RELEASE_GAP`] — the repeat
//! stream stopping is the only sign of a release a terminal gives.

use std::time::{Duration, Instant};

/// Fast presses in a row that make a hold. Three, so a quick double space
/// never starts a recording.
pub const HOLD_PRESSES: usize = 3;

/// The widest gap between two presses that still counts as autorepeat. Repeat
/// rates are 25-50 ms; human double-taps are rarely under 120 ms.
pub const HOLD_MAX_GAP: Duration = Duration::from_millis(120);

/// How long a run of spaces may pause and still be one run. It has to span the
/// OS's initial repeat delay, so the space the first press typed is taken back
/// along with the repeats.
pub const STREAK_MAX_GAP: Duration = Duration::from_millis(800);

/// Silence after which a held Space counts as released. Several repeat
/// intervals, so a late repeat does not end a recording.
pub const RELEASE_GAP: Duration = Duration::from_millis(300);

/// What the caller should do with one Space press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldEvent {
    /// Type the space as usual.
    Typed,
    /// A hold: delete the `remove_spaces` spaces this run typed, do not type
    /// this one, and start recording.
    Start { remove_spaces: usize },
    /// Recording already; the press is the held key repeating. Drop it.
    Swallow,
}

#[derive(Debug, Default, Clone)]
pub struct HoldDetector {
    /// Spaces typed in the current run, the ones a `Start` takes back.
    typed: usize,
    /// Consecutive presses each within `HOLD_MAX_GAP` of the last.
    fast: usize,
    last: Option<Instant>,
    recording: bool,
}

impl HoldDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_space(&mut self, now: Instant) -> HoldEvent {
        let gap = self.last.map(|last| now.saturating_duration_since(last));
        self.last = Some(now);

        if self.recording {
            return HoldEvent::Swallow;
        }

        match gap {
            Some(gap) if gap <= HOLD_MAX_GAP => self.fast += 1,
            _ => self.fast = 1,
        }
        if !matches!(gap, Some(gap) if gap <= STREAK_MAX_GAP) {
            self.typed = 0;
        }

        if self.fast >= HOLD_PRESSES {
            self.recording = true;
            let remove_spaces = self.typed;
            self.typed = 0;
            self.fast = 0;
            HoldEvent::Start { remove_spaces }
        } else {
            self.typed += 1;
            HoldEvent::Typed
        }
    }

    /// Any key other than Space: whatever run there was is over.
    pub fn on_other_key(&mut self) {
        if !self.recording {
            self.reset();
        }
    }

    /// Whether a recording that a hold started should end now.
    pub fn released(&self, now: Instant) -> bool {
        self.recording
            && self
                .last
                .is_some_and(|last| now.saturating_duration_since(last) > RELEASE_GAP)
    }

    pub fn is_recording(&self) -> bool {
        self.recording
    }

    /// Forget everything: the recording ended, was cancelled, or never was.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
#[path = "hold_tests.rs"]
mod tests;
