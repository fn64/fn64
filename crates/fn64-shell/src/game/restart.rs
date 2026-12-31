//! What the player who leaves this game asked for, and whether the app starts
//! again once it has ended.

use crate::relaunch::VettedRom;

enum AfterLeave {
    Exit,
    Restart(Option<VettedRom>),
    ReturnToLibrary,
}

/// The only way to a restart, because one ends an online match for everyone
/// in it.
pub(super) struct Restart {
    in_match: bool,
    after: AfterLeave,
    /// Why the game was last asked to end. Unanswered so far.
    leaving: Option<&'static str>,
}

impl Restart {
    pub(super) fn new(in_match: bool) -> Self {
        Self {
            in_match,
            after: AfterLeave::Exit,
            leaving: None,
        }
    }

    /// Whether a restart is possible, or what to tell the player.
    pub(super) fn allowed(&self) -> Result<(), &'static str> {
        if self.in_match {
            return Err("Leave the match first.");
        }
        Ok(())
    }

    /// Leave to start again, with `next_rom` or the same game. If that is not
    /// [`Self::allowed`], nothing changes. Returns whether to ask the game: it
    /// may have been asked already.
    pub(super) fn request(
        &mut self,
        why: &'static str,
        next_rom: Option<VettedRom>,
    ) -> Result<bool, &'static str> {
        self.allowed()?;
        self.after = AfterLeave::Restart(next_rom);
        Ok(self.leaving.replace(why).is_none())
    }

    /// Leave and reopen the Library window once the game exits cleanly.
    /// During an online match the parent Home window is already open, so
    /// leaving exits the match runner without spawning a second Home window.
    pub(super) fn return_to_library(&mut self, why: &'static str) -> bool {
        self.after = if self.in_match {
            AfterLeave::Exit
        } else {
            AfterLeave::ReturnToLibrary
        };
        self.leaving.replace(why).is_none()
    }

    /// Leave for good, even if a restart or return-to-library was asked for
    /// just before. Returns whether to ask the game.
    pub(super) fn close(&mut self, why: &'static str) -> bool {
        self.after = AfterLeave::Exit;
        self.leaving.replace(why).is_none()
    }

    /// The game goes on: what the player asked for does not happen later.
    pub(super) fn stays(&mut self) {
        *self = Self::new(self.in_match);
    }

    pub(super) fn leaving(&self) -> Option<&'static str> {
        self.leaving
    }

    pub(super) fn requested(&self) -> bool {
        matches!(self.after, AfterLeave::Restart(_))
    }

    pub(super) fn return_to_library_requested(&self) -> bool {
        matches!(self.after, AfterLeave::ReturnToLibrary)
    }

    pub(super) fn next_rom(&self) -> Option<&VettedRom> {
        match &self.after {
            AfterLeave::Restart(rom) => rom.as_ref(),
            AfterLeave::Exit | AfterLeave::ReturnToLibrary => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_goes_on_whoever_asks_for_a_restart() {
        for next_rom in [
            None,
            Some(VettedRom {
                path: "dropped.z64".into(),
                sha256: "a".repeat(64),
            }),
        ] {
            let mut restart = Restart::new(true);
            assert!(restart.allowed().is_err());
            assert!(restart.request("restart", next_rom.clone()).is_err());
            assert!(!restart.requested());
            assert_eq!((restart.next_rom(), restart.leaving()), (None, None));

            let mut restart = Restart::new(false);
            assert_eq!(restart.request("restart", next_rom.clone()), Ok(true));
            assert!(restart.requested());
            assert_eq!(restart.next_rom(), next_rom.as_ref());
        }
    }

    #[test]
    fn a_restart_the_game_refused_does_not_happen_later() {
        let rom = || {
            Some(VettedRom {
                path: "dropped.z64".into(),
                sha256: "a".repeat(64),
            })
        };
        let mut restart = Restart::new(false);
        assert_eq!(restart.request("restart", rom()), Ok(true));
        restart.stays();
        assert!(!restart.requested());
        assert_eq!((restart.next_rom(), restart.leaving()), (None, None));
        // Closing the window then only closes it.
        assert!(restart.close("close"), "the game is asked anew");
        assert!(!restart.requested());
        restart.stays();
        assert_eq!(restart.request("restart", rom()), Ok(true));
        assert!(restart.requested());
    }

    #[test]
    fn the_game_is_asked_once_and_the_last_wish_counts() {
        let mut restart = Restart::new(false);
        assert_eq!(restart.request("restart", None), Ok(true));
        assert!(!restart.close("close"), "it has not answered yet");
        assert!(!restart.requested());
        assert_eq!(restart.leaving(), Some("close"));
        assert_eq!(restart.request("restart", None), Ok(false));
        assert!(restart.requested());
        assert_eq!(restart.leaving(), Some("restart"));
    }

    #[test]
    fn return_to_library_reopens_home_for_solo_but_not_matches_or_close() {
        let mut solo = Restart::new(false);
        assert!(!solo.return_to_library_requested());
        assert!(solo.return_to_library("return-to-library"));
        assert!(solo.return_to_library_requested());
        assert!(!solo.requested());
        assert_eq!(solo.leaving(), Some("return-to-library"));

        // Refused leave (unsaved warning) clears the return-to-library wish.
        solo.stays();
        assert!(!solo.return_to_library_requested());
        assert_eq!(solo.leaving(), None);

        // Ordinary window close clears any pending return-to-library wish.
        assert!(solo.return_to_library("return-to-library"));
        assert!(solo.return_to_library_requested());
        assert!(!solo.close("window-close"));
        assert!(!solo.return_to_library_requested());
        assert_eq!(solo.leaving(), Some("window-close"));

        // Restart overrides return-to-library.
        assert!(!solo.return_to_library("return-to-library"));
        assert!(solo.return_to_library_requested());
        assert_eq!(solo.request("restart", None), Ok(false));
        assert!(!solo.return_to_library_requested());
        assert!(solo.requested());

        // Online match runners already have Home open in the parent process.
        let mut online = Restart::new(true);
        assert!(online.return_to_library("return-to-library"));
        assert!(!online.return_to_library_requested());
        assert!(!online.requested());
        assert_eq!(online.leaving(), Some("return-to-library"));
    }
}
