//! What a player who leaves has been told about saves that would be lost.
//!
//! The game ends without a save only if the player read about exactly that and
//! asked again. The window knows what was on screen, and the emulation thread
//! what is at stake, so each request to leave carries what the player had read
//! when they made it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::save_states::Warning;

pub type Warnings = BTreeMap<Warning, Cow<'static, str>>;

/// How long a warning is on screen before the player can have read it. Longer
/// than a double click, which is one request.
pub const READING_TIME: Duration = Duration::from_secs(1);

/// The warnings a player had read when they asked to leave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read(Warnings);

impl Read {
    #[cfg(test)]
    pub fn all_of(board: &crate::save_states::SaveStateBoard) -> Self {
        Self(board.snapshot().warnings)
    }

    pub fn has(&self, cause: Warning, text: &str) -> bool {
        self.0.get(&cause).is_some_and(|read| read == text)
    }
}

/// The warnings on screen, and since when.
#[derive(Debug, Default)]
pub struct OnScreen {
    shown: BTreeMap<Warning, (Cow<'static, str>, Instant)>,
    covered: bool,
}

impl OnScreen {
    /// The window is minimized or behind others, or it is so no longer. What it
    /// showed has to be on screen for the whole time again. Returns whether
    /// that takes a warning away.
    pub fn cover(&mut self, covered: bool) -> bool {
        self.covered = covered;
        covered && !std::mem::take(&mut self.shown).is_empty()
    }

    /// The window now shows `warnings` and no others.
    pub fn show(&mut self, warnings: &Warnings, now: Instant) {
        if self.covered {
            return;
        }
        self.shown
            .retain(|cause, (text, _)| warnings.get(cause) == Some(text));
        for (cause, text) in warnings {
            self.shown
                .entry(*cause)
                .or_insert_with(|| (text.clone(), now));
        }
    }

    pub fn read(&self, now: Instant) -> Read {
        let read = self
            .shown
            .iter()
            .filter(|(_, (_, since))| now.saturating_duration_since(*since) >= READING_TIME);
        Read(
            read.map(|(cause, (text, _))| (*cause, text.clone()))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_warning_counts_as_read_once_it_was_up_long_enough_to_the_word() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let warnings = |texts: &[(Warning, &'static str)]| -> Warnings {
            texts
                .iter()
                .map(|(cause, text)| (*cause, Cow::from(*text)))
                .collect()
        };
        let (pak, cartridge) = (Warning::PakRescued, Warning::CartridgeNotSaving);
        let mut screen = OnScreen::default();
        screen.show(&warnings(&[(pak, "a copy")]), at(0));
        assert!(!screen.read(at(500)).has(pak, "a copy"), "a double click");
        // Shown again with every picture.
        screen.show(
            &warnings(&[(pak, "a copy"), (cartridge, "in memory")]),
            at(900),
        );
        let read = screen.read(at(1_000));
        assert!(read.has(pak, "a copy"));
        assert!(!read.has(cartridge, "in memory"), "just appeared");
        assert!(!read.has(pak, "no copy"), "another matter");
        assert!(screen.read(at(1_900)).has(cartridge, "in memory"));

        screen.show(&warnings(&[(pak, "no copy")]), at(2_000));
        let read = screen.read(at(2_500));
        assert!(!read.has(pak, "a copy") && !read.has(pak, "no copy"));
        assert!(!read.has(cartridge, "in memory"), "no longer there");
        assert!(screen.read(at(3_000)).has(pak, "no copy"));

        // The settings cover it, and it starts over after them.
        screen.show(&Warnings::new(), at(4_000));
        screen.show(&warnings(&[(pak, "no copy")]), at(5_000));
        assert_eq!(screen.read(at(5_999)), Read::default());
    }

    #[test]
    fn time_behind_another_window_does_not_count() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let cause = Warning::CartridgeNotSaving;
        let warnings = Warnings::from([(cause, Cow::from("in memory"))]);
        let mut screen = OnScreen::default();
        assert!(!screen.cover(true), "nothing was up");
        assert!(!screen.cover(false));
        screen.show(&warnings, at(0));
        assert!(screen.cover(true), "it has to be drawn again");
        assert!(!screen.read(at(2_000)).has(cause, "in memory"));
        // A picture that was already on its way.
        screen.show(&warnings, at(2_000));
        assert!(!screen.cover(false));
        assert!(!screen.read(at(4_000)).has(cause, "in memory"));
        screen.show(&warnings, at(4_000));
        assert!(!screen.read(at(4_999)).has(cause, "in memory"));
        assert!(screen.read(at(5_000)).has(cause, "in memory"));
    }
}
