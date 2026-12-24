//! Whether the app starts again once this game has ended.

use std::path::{Path, PathBuf};

/// The only way to a restart, because one ends an online match for everyone
/// in it.
pub(super) struct Restart {
    in_match: bool,
    requested: bool,
    /// A vetted ROM dropped on the running game; the restart boots it.
    next_rom: Option<PathBuf>,
}

impl Restart {
    pub(super) fn new(in_match: bool) -> Self {
        Self {
            in_match,
            requested: false,
            next_rom: None,
        }
    }

    /// Start again, with `next_rom` or the same game. In a match nothing
    /// changes and the player is told why.
    pub(super) fn request(&mut self, next_rom: Option<PathBuf>) -> Result<(), &'static str> {
        if self.in_match {
            return Err("Leave the match first.");
        }
        (self.requested, self.next_rom) = (true, next_rom);
        Ok(())
    }

    /// The game goes on after all.
    pub(super) fn cancel(&mut self) {
        (self.requested, self.next_rom) = (false, None);
    }

    pub(super) fn requested(&self) -> bool {
        self.requested
    }

    pub(super) fn next_rom(&self) -> Option<&Path> {
        self.next_rom.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_goes_on_whoever_asks_for_a_restart() {
        for next_rom in [None, Some(PathBuf::from("dropped.z64"))] {
            let mut restart = Restart::new(true);
            assert!(restart.request(next_rom.clone()).is_err());
            assert!(!restart.requested());
            assert_eq!(restart.next_rom(), None);

            let mut restart = Restart::new(false);
            assert_eq!(restart.request(next_rom.clone()), Ok(()));
            assert!(restart.requested());
            assert_eq!(restart.next_rom(), next_rom.as_deref());

            restart.cancel();
            assert!(!restart.requested());
            assert_eq!(restart.next_rom(), None);
        }
    }
}
