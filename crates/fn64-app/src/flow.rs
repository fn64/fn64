//! The gamepad-navigable app-flow state machine.
//!
//! One flow drives every host: a standalone build starts in [`AppStage::Running`]
//! and its session ending exits the process; a library build starts in
//! [`AppStage::Library`], and every session ending returns to the library.
//! The host translates each [`AppTransition`] into its own session lifecycle
//! (boot a session, tear one down cleanly with the Stage 8a in-process
//! teardown, exit). The flow holds no session state beyond the running index,
//! so a Title A -> Library -> Title B switch cannot carry leaked state across.

use crate::library::{LaunchPlan, TitleRegistry};

/// Which screen the app is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStage {
    /// The Library UI is showing (a library build at startup, or after a
    /// session ended).
    Library,
    /// A title session is running.
    Running {
        /// The registry index of the running title.
        index: usize,
    },
    /// The app is quitting.
    Quit,
}

/// What the host must do in response to a flow transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppTransition {
    /// Boot the registry entry at this index in a fresh session.
    Boot {
        /// The registry index to boot.
        index: usize,
    },
    /// Tear the running session down cleanly, then show the library.
    TeardownAndShowLibrary,
    /// Show the library; no session is running.
    ShowLibrary,
    /// Exit the process.
    Exit,
}

/// The app-flow state machine over one [`TitleRegistry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppFlow {
    stage: AppStage,
    title_count: usize,
}

impl AppFlow {
    /// Resolve the initial stage from the registry's [`LaunchPlan`], returning
    /// the flow and the transition the host must perform first.
    ///
    /// Traps loudly on an empty registry: a content-free build must report its
    /// intake contract instead of opening the app flow with nothing to launch.
    pub fn start<H>(registry: &TitleRegistry<H>) -> (Self, AppTransition) {
        match registry.launch_plan() {
            LaunchPlan::Empty => panic!(
                "fn64-app: AppFlow::start requires at least one registered title; \
                 a content-free build must report its intake contract instead"
            ),
            LaunchPlan::Direct { index } => {
                let flow = Self {
                    stage: AppStage::Running { index },
                    title_count: registry.len(),
                };
                (flow, AppTransition::Boot { index })
            }
            LaunchPlan::Library => {
                let flow = Self {
                    stage: AppStage::Library,
                    title_count: registry.len(),
                };
                (flow, AppTransition::ShowLibrary)
            }
        }
    }

    pub fn stage(&self) -> AppStage {
        self.stage
    }

    /// Number of titles the flow was started over; `launch` validates against
    /// this count so an unregistered index traps instead of launching nothing.
    pub fn title_count(&self) -> usize {
        self.title_count
    }

    /// Library stage: launch the focused title. Traps loudly when called from
    /// any other stage or with an unregistered index.
    pub fn launch(&mut self, index: usize) -> AppTransition {
        assert!(
            matches!(self.stage, AppStage::Library),
            "fn64-app: AppFlow::launch is a Library-stage transition, current stage {:?}",
            self.stage
        );
        assert!(
            index < self.title_count,
            "fn64-app: AppFlow::launch index {index} is not a registered title ({} registered)",
            self.title_count
        );
        self.stage = AppStage::Running { index };
        AppTransition::Boot { index }
    }

    /// Running stage: open the library from a live session. The host must tear
    /// the session down (Stage 8a in-process teardown) before showing the
    /// library. Traps loudly from any other stage: a standalone single-title
    /// build launches directly into its title and has no library to open.
    pub fn open_library(&mut self) -> AppTransition {
        assert!(
            matches!(self.stage, AppStage::Running { .. }),
            "fn64-app: AppFlow::open_library is a Running-stage transition, current stage {:?}",
            self.stage
        );
        assert!(
            self.title_count > 1,
            "fn64-app: AppFlow::open_library requires a multi-title library build; \
             a standalone build with {} title has no library",
            self.title_count
        );
        self.stage = AppStage::Library;
        AppTransition::TeardownAndShowLibrary
    }

    /// Running stage: the session ended on its own (guest exit or quit). A
    /// library build returns to the library; a standalone build exits the
    /// process. Traps loudly from any other stage.
    pub fn session_ended(&mut self) -> AppTransition {
        assert!(
            matches!(self.stage, AppStage::Running { .. }),
            "fn64-app: AppFlow::session_ended is a Running-stage transition, current stage {:?}",
            self.stage
        );
        if self.title_count > 1 {
            self.stage = AppStage::Library;
            AppTransition::ShowLibrary
        } else {
            self.stage = AppStage::Quit;
            AppTransition::Exit
        }
    }

    /// Any stage: quit. Idempotent from [`AppStage::Quit`].
    pub fn quit(&mut self) -> AppTransition {
        self.stage = AppStage::Quit;
        AppTransition::Exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LibraryTitle, RegistryEntry};

    fn registry(titles: usize) -> TitleRegistry<()> {
        let entries = (0..titles)
            .map(|i| {
                RegistryEntry::new(
                    LibraryTitle::new(format!("id-{i}"), format!("Title {i}"), None),
                    (),
                )
            })
            .collect();
        TitleRegistry::new(entries)
    }

    #[test]
    fn flow_standalone_boots_directly_and_a_finished_session_exits() {
        let reg = registry(1);
        let (mut flow, transition) = AppFlow::start(&reg);
        assert_eq!(flow.stage(), AppStage::Running { index: 0 });
        assert_eq!(transition, AppTransition::Boot { index: 0 });

        // A standalone build has no library to open.
        let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut copy = flow;
            copy.open_library();
        }));
        assert!(opened.is_err(), "standalone open_library must trap");

        assert_eq!(flow.session_ended(), AppTransition::Exit);
        assert_eq!(flow.stage(), AppStage::Quit);
    }

    #[test]
    fn flow_library_build_switches_title_a_to_library_to_title_b() {
        let reg = registry(2);
        let (mut flow, transition) = AppFlow::start(&reg);
        assert_eq!(flow.stage(), AppStage::Library);
        assert_eq!(transition, AppTransition::ShowLibrary);

        // Launch Title A, then open the library from the live session.
        assert_eq!(flow.launch(0), AppTransition::Boot { index: 0 });
        assert_eq!(flow.stage(), AppStage::Running { index: 0 });
        assert_eq!(
            flow.open_library(),
            AppTransition::TeardownAndShowLibrary
        );
        assert_eq!(flow.stage(), AppStage::Library);

        // A guest-ended session returns to the library, never exits.
        assert_eq!(flow.launch(1), AppTransition::Boot { index: 1 });
        assert_eq!(flow.session_ended(), AppTransition::ShowLibrary);
        assert_eq!(flow.stage(), AppStage::Library);
        assert_eq!(flow.title_count(), 2);
    }

    #[test]
    fn flow_traps_loudly_on_empty_registry_wrong_stage_and_bad_index() {
        let empty = TitleRegistry::<()>::new(vec![]);
        let started = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            AppFlow::start(&empty);
        }));
        assert!(started.is_err(), "empty-registry start must trap");

        let reg = registry(2);
        let (mut flow, _) = AppFlow::start(&reg);

        let wrong_stage = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut copy = flow;
            copy.session_ended();
        }));
        assert!(wrong_stage.is_err(), "session_ended from Library must trap");

        let bad_index = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut copy = flow;
            copy.launch(2);
        }));
        assert!(bad_index.is_err(), "unregistered launch index must trap");

        assert_eq!(flow.quit(), AppTransition::Exit);
        assert_eq!(flow.stage(), AppStage::Quit);
        // Quit is idempotent from Quit.
        assert_eq!(flow.quit(), AppTransition::Exit);
    }
}