//! Whether the player may leave this game now, and whether the app starts again
//! once it has ended.

use std::path::{Path, PathBuf};

/// The only way to a restart, because one ends an online match for everyone
/// in it.
pub(super) struct Restart {
    in_match: bool,
    requested: bool,
    /// A vetted ROM dropped on the running game; the restart boots it.
    next_rom: Option<PathBuf>,
    /// The player asked to leave and was kept to read where the unsaved pak is.
    pak_rescue_asked: bool,
}

impl Restart {
    pub(super) fn new(in_match: bool) -> Self {
        Self {
            in_match,
            requested: false,
            next_rom: None,
            pak_rescue_asked: false,
        }
    }

    /// Whether a restart is possible, or what to tell the player.
    pub(super) fn allowed(&self) -> Result<(), &'static str> {
        if self.in_match {
            return Err("Leave the match first.");
        }
        Ok(())
    }

    /// Start again, with `next_rom` or the same game. If that is not
    /// [`Self::allowed`], nothing changes.
    pub(super) fn request(&mut self, next_rom: Option<PathBuf>) -> Result<(), &'static str> {
        self.allowed()?;
        (self.requested, self.next_rom) = (true, next_rom);
        Ok(())
    }

    /// The player wants to leave, to restart or for good. Returns whether the
    /// game ends now. While the Controller Pak cannot be saved, it goes on the
    /// first time, and a requested restart is forgotten.
    pub(super) fn leave(&mut self, pak_unsaved: bool) -> bool {
        if pak_unsaved && !self.pak_rescue_asked {
            self.pak_rescue_asked = true;
            (self.requested, self.next_rom) = (false, None);
            return false;
        }
        true
    }

    /// The Controller Pak saves again: the next trouble keeps the player anew.
    pub(super) fn pak_is_saved(&mut self) {
        self.pak_rescue_asked = false;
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
            assert!(restart.allowed().is_err());
            assert!(restart.request(next_rom.clone()).is_err());
            assert!(!restart.requested());
            assert_eq!(restart.next_rom(), None);

            let mut restart = Restart::new(false);
            assert_eq!(restart.request(next_rom.clone()), Ok(()));
            assert!(restart.requested());
            assert_eq!(restart.next_rom(), next_rom.as_deref());
        }
    }

    #[test]
    fn a_restart_kept_back_for_an_unsaved_pak_does_not_happen_later() {
        let rom = || Some(PathBuf::from("dropped.z64"));
        let mut restart = Restart::new(false);
        restart.request(rom()).unwrap();
        assert!(!restart.leave(true), "the player reads where the pak is");
        assert!(!restart.requested());
        assert_eq!(restart.next_rom(), None);
        // Closing the window then only closes it.
        assert!(restart.leave(true));
        assert!(!restart.requested());

        // Asking for the restart again does restart.
        restart.request(rom()).unwrap();
        assert!(restart.leave(true));
        assert_eq!(
            (restart.requested(), restart.next_rom()),
            (true, rom().as_deref())
        );

        restart.pak_is_saved();
        assert!(!restart.leave(true), "new trouble");
        assert!(restart.leave(false));
    }
}
