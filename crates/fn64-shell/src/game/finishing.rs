//! After the player closes a game, its native build goes on without a window.
//!
//! Many games are started from scripts that never open the home window, so this
//! may be the only time a build can run without a game beside it.

use std::path::Path;
use std::time::Instant;

use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand as _;
use winit::window::WindowId;

use crate::aot_manager::{AotManager, Shelved, PLAY_POLL};
use crate::aot_policy::{Play, Source};
use crate::cli::Knobs;
use crate::emulation_session::SessionEvent;

struct Finishing(AotManager);

/// Build `rom`, and return when that is done, cancelled, failed or has to give
/// way to another game. The event loop keeps running, so Quit still works.
pub(super) fn run(event_loop: &mut EventLoop<SessionEvent>, knobs: &Knobs, rom: &Path) {
    println!("[fn64-shell] finishing this game's native version; quit fn64 to stop");
    let mut finishing = Finishing(AotManager::new(
        &knobs.profile_paths(),
        knobs.config_file(),
        knobs.native.beside_game,
        Play::Closed,
        || {},
    ));
    finishing.0.shelve(vec![Shelved {
        path: rom.to_path_buf(),
        source: Source::Played,
    }]);
    if let Err(error) = event_loop.run_app_on_demand(&mut finishing) {
        eprintln!("[fn64-shell] cannot finish the native version: {error}");
    }
}

impl ApplicationHandler<SessionEvent> for Finishing {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::ActiveEventLoopExtMacOS as _;
            // Gives the focus back; the Dock icon stays, and says why.
            _event_loop.hide_application();
            crate::app_identity::set_dock_badge("Building");
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.0.working() {
            event_loop.exit();
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + PLAY_POLL));
    }

    /// Also how Quit in the Dock and the menu ends it.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.0.shutdown();
    }
}
