//! Map compiled title manifests to the registry and launch policy in `fn64-app`.
//! The shell currently links zero or one title. Until the desktop library
//! window lands (#439), the interactive path rejects a multi-title plan.
//!
//! The switch test drives the library and two guest-free `fn64-emu` sessions.
//! It simulates the in-game request with `AppFlow::open_library`. Production
//! single-title sessions still use `prepare_process_exit`.

use fn64_app::{LaunchPlan, LibraryTitle, RegistryEntry, TitleRegistry};
use fn64_boot_harness::TitleManifest;

use crate::title::{LinkedTitlePlugin, LINKED_TITLE_MANIFEST};

/// Display descriptor for a linked manifest: the normalized ROM SHA-256 is the
/// stable launch identity, the baked-in title the display name, and the TV
/// standard plus port count the one-line detail.
pub fn library_title_for_manifest(manifest: &TitleManifest) -> LibraryTitle {
    LibraryTitle::new(
        manifest.normalized_rom_sha256,
        manifest.title,
        Some(format!(
            "{:?} · {} ports",
            manifest.tv_standard, manifest.port_count
        )),
    )
}

/// Register the linked manifest, if present. Multi-title builds follow in #439.
pub fn linked_title_registry() -> TitleRegistry<LinkedTitlePlugin> {
    let entries = match LINKED_TITLE_MANIFEST.as_ref() {
        Some(manifest) => vec![RegistryEntry::new(
            library_title_for_manifest(manifest),
            LinkedTitlePlugin::new(manifest),
        )],
        None => Vec::new(),
    };
    TitleRegistry::new(entries)
}

/// Resolve this process's launch policy from the compiled-in registry.
pub fn launch_plan() -> LaunchPlan {
    linked_title_registry().launch_plan()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulation_session::{
        run_paced, EmulationEndpoint, EmulationSession, Flow, PacedEmulator, Schedule,
        TeardownGuard, TerminalTeardown, Waker,
    };
    use crate::title::TitlePlugin;
    use fn64_app::{AppFlow, AppStage, AppTransition};
    use fn64_boot_harness::{AcceptedRomInput, CartridgeSaveChip, TvType};
    use fn64_runtime::SessionTeardownSummary;
    use fn64_ui::{
        GamepadNavEvent, Library, LibraryCommand, LibraryEntry, LibrarySnapshot, SettingDecl,
    };
    use std::process::Command;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    const CHILD_ENV: &str = "FN64_LIBRARY_SWITCH_CHILD";

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    static NO_INPUTS: [AcceptedRomInput; 0] = [];

    static MANIFEST_A: TitleManifest = TitleManifest {
        title: "Stage 8B Title A",
        normalized_rom_sha256: SHA_A,
        boot_context_sha256: None,
        video_profile_id: None,
        save_chip: CartridgeSaveChip::Eeprom4k,
        cart_handle_vram: None,
        resident_sections: None,
        tv_standard: TvType::Ntsc,
        port_count: 1,
        accepted_inputs: &NO_INPUTS,
    };

    static MANIFEST_B: TitleManifest = TitleManifest {
        title: "Stage 8B Title B",
        normalized_rom_sha256: SHA_B,
        boot_context_sha256: None,
        video_profile_id: None,
        save_chip: CartridgeSaveChip::Eeprom16k,
        cart_handle_vram: None,
        resident_sections: None,
        tv_standard: TvType::Pal,
        port_count: 4,
        accepted_inputs: &NO_INPUTS,
    };

    struct TitleAPlugin;
    struct TitleBPlugin;

    impl TitlePlugin for TitleAPlugin {
        fn manifest(&self) -> &'static TitleManifest {
            &MANIFEST_A
        }
        fn settings(&self) -> &'static [SettingDecl] {
            &[]
        }
    }

    impl TitlePlugin for TitleBPlugin {
        fn manifest(&self) -> &'static TitleManifest {
            &MANIFEST_B
        }
        fn settings(&self) -> &'static [SettingDecl] {
            &[]
        }
    }

    fn test_registry() -> TitleRegistry<Arc<dyn TitlePlugin>> {
        TitleRegistry::new(vec![
            RegistryEntry::new(
                library_title_for_manifest(&MANIFEST_A),
                Arc::new(TitleAPlugin),
            ),
            RegistryEntry::new(
                library_title_for_manifest(&MANIFEST_B),
                Arc::new(TitleBPlugin),
            ),
        ])
    }

    /// Exact OS thread count of the current process (the Stage 8a census).
    #[cfg(target_os = "macos")]
    fn os_thread_count() -> usize {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let expected = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let ret = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast::<libc::c_void>(),
                expected,
            )
        };
        assert_eq!(ret, expected, "proc_pidinfo(PROC_PIDTASKINFO) failed");
        usize::try_from(info.pti_threadnum).expect("negative macOS thread count")
    }

    #[cfg(target_os = "linux")]
    fn os_thread_count() -> usize {
        std::fs::read_dir("/proc/self/task")
            .expect("read /proc/self/task")
            .count()
    }

    /// Wait briefly for kernel thread accounting to reflect an already-joined
    /// thread, failing loudly if threads remain leaked. Platforms without a
    /// cheap exact counter (Windows) prove the lifecycle through the join plus
    /// the teardown summary instead; the exact OS-thread census stays gated to
    /// the platforms where the `fn64-abi` session_teardown suite runs.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn assert_os_thread_count_returns_to(expected: usize, label: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let current = os_thread_count();
            if current == expected {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "{label}: OS thread leak detected (expected {expected}, observed {current})"
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    struct InProcessSessionReset;

    impl TerminalTeardown for InProcessSessionReset {
        type Stopped = ();
        type Sealed = SessionTeardownSummary;
        fn stop(&mut self) {}
        fn seal(&mut self) -> SessionTeardownSummary {
            fn64_abi::teardown_and_reset_session()
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SwitchCommand {
        Shutdown,
    }

    struct SwitchExit {
        title_id: &'static str,
        teardown: SessionTeardownSummary,
        initial_state: fn64_abi::AbiHostEvidenceSnapshot,
        mutation_observable: bool,
        reset_to_pristine: bool,
    }

    /// No guest is booted: the session exists to prove the session lifecycle,
    /// so it idles until the consumer sends its shutdown command.
    struct ShutdownPump;

    impl PacedEmulator<(), (), SwitchCommand> for ShutdownPump {
        fn schedule(&mut self) -> Schedule {
            Schedule::Idle
        }
        fn pump(&mut self, _endpoint: &EmulationEndpoint<(), (), SwitchCommand>) -> Flow {
            Flow::Continue
        }
        fn command(
            &mut self,
            _endpoint: &EmulationEndpoint<(), (), SwitchCommand>,
            command: SwitchCommand,
        ) -> Flow {
            match command {
                SwitchCommand::Shutdown => Flow::Exit,
            }
        }
        fn disconnected(&mut self) {
            panic!("host disconnected before shutdown")
        }
    }

    /// Signal a guest-style exit without a shutdown command.
    struct SelfExitingPump(mpsc::Sender<()>);

    impl PacedEmulator<(), (), SwitchCommand> for SelfExitingPump {
        fn schedule(&mut self) -> Schedule {
            Schedule::Now
        }
        fn pump(&mut self, _endpoint: &EmulationEndpoint<(), (), SwitchCommand>) -> Flow {
            self.0.send(()).expect("host waiting for pump exit");
            Flow::Exit
        }
        fn command(
            &mut self,
            _endpoint: &EmulationEndpoint<(), (), SwitchCommand>,
            _command: SwitchCommand,
        ) -> Flow {
            panic!("unexpected command during self-exit")
        }
        fn disconnected(&mut self) {
            panic!("host disconnected before self-exit")
        }
    }

    #[test]
    #[should_panic(expected = "host disconnected before self-exit")]
    fn library_early_join_cannot_pass_as_a_self_exit() {
        use crate::emulation_session::CommandPoll;
        let (ack, _received) = mpsc::channel();
        let session = EmulationSession::<(), (), SwitchCommand, ()>::spawn(
            Arc::new(|_| {}),
            move |mut endpoint| {
                endpoint.announce_ready(());
                // Force join to drop the sender before run_paced polls its first command.
                assert!(matches!(
                    endpoint.command_until(std::time::Instant::now() + Duration::from_secs(5)),
                    CommandPoll::Disconnected
                ));
                run_paced(&mut SelfExitingPump(ack), &endpoint);
            },
        )
        .unwrap();
        session.wait_ready().unwrap();
        if let Err(failure) = session.join() {
            std::panic::resume_unwind(failure);
        }
    }

    fn switch_session_body(
        handle: Arc<dyn TitlePlugin>,
        mut pump: impl PacedEmulator<(), (), SwitchCommand>,
        mut endpoint: EmulationEndpoint<(), (), SwitchCommand>,
    ) -> SwitchExit {
        let pristine = fn64_abi::host_evidence_snapshot();
        fn64_abi::set_cart_rom_handle_vram(0x8000_0400);
        fn64_abi::set_debug_hardware(fn64_abi::DebugHardware::Kmc);
        let mutated = fn64_abi::host_evidence_snapshot();
        let mutation_observable = mutated != pristine
            && mutated.cart_rom_handle_vram == Some(0x8000_0400)
            && mutated.debug_hardware == fn64_abi::DebugHardware::Kmc;

        let mut guard = TeardownGuard::arm(InProcessSessionReset);
        let title_id = handle.manifest().normalized_rom_sha256;
        endpoint.announce_ready(());
        run_paced(&mut pump, &endpoint);
        let teardown = guard.seal();
        let after = fn64_abi::host_evidence_snapshot();
        SwitchExit {
            title_id,
            teardown,
            mutation_observable,
            reset_to_pristine: after == pristine,
            initial_state: pristine,
        }
    }

    fn spawn_switch_session(
        registry: &TitleRegistry<Arc<dyn TitlePlugin>>,
        transition: AppTransition,
        pump: impl PacedEmulator<(), (), SwitchCommand> + Send + 'static,
        label: &str,
    ) -> EmulationSession<(), (), SwitchCommand, SwitchExit> {
        let AppTransition::Boot { index } = transition else {
            panic!("{label}: expected Boot, got {transition:?}");
        };
        let entry = registry.get(index).expect("registered title");
        let handle = Arc::clone(&entry.handle);
        let waker: Waker = Arc::new(|_| {});
        EmulationSession::<(), (), SwitchCommand, SwitchExit>::spawn(waker, move |endpoint| {
            switch_session_body(handle, pump, endpoint)
        })
        .unwrap_or_else(|error| panic!("{label}: failed to spawn fn64-emu session: {error}"))
    }

    fn apply_library_commands(flow: &mut AppFlow, commands: &[LibraryCommand]) -> AppTransition {
        match commands {
            [LibraryCommand::Launch { index }] => flow.launch(*index),
            [LibraryCommand::Quit] => flow.quit(),
            _ => panic!("expected one library command, got {commands:?}"),
        }
    }

    fn gamepad_action(
        library: &mut Library,
        snapshot: &LibrarySnapshot<'_>,
        flow: &mut AppFlow,
        event: GamepadNavEvent,
    ) -> AppTransition {
        assert!(library.handle_gamepad_nav(event));
        let mut frame = library.run_frame((800, 600), 1.0, snapshot);
        frame.full_output.textures_delta.clear();
        apply_library_commands(flow, &frame.commands)
    }

    fn run_child_switch_proof() {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let baseline = os_thread_count();

        let registry = test_registry();
        assert_eq!(registry.launch_plan(), LaunchPlan::Library);

        let (mut flow, transition) = AppFlow::start(&registry);
        assert_eq!(transition, AppTransition::ShowLibrary);
        assert_eq!(flow.stage(), AppStage::Library);

        let rows: Vec<LibraryEntry<'_>> = registry
            .entries()
            .iter()
            .map(|entry| LibraryEntry {
                id: &entry.title.id,
                title: &entry.title.name,
                detail: entry.title.detail.as_deref(),
            })
            .collect();
        let snapshot = LibrarySnapshot {
            entries: &rows,
            status: None,
            error: None,
        };
        let mut library = Library::new();
        let mut frame = library.run_frame((800, 600), 1.0, &snapshot);
        frame.full_output.textures_delta.clear();

        let boot = gamepad_action(
            &mut library,
            &snapshot,
            &mut flow,
            GamepadNavEvent::Activate,
        );
        assert_eq!(flow.stage(), AppStage::Running { index: 0 });

        // Simulate the host requesting the library while A is running.
        let session = spawn_switch_session(&registry, boot, ShutdownPump, "Title A");
        session
            .wait_ready()
            .expect("Title A: session announced ready");
        assert_eq!(
            flow.open_library(),
            AppTransition::TeardownAndShowLibrary,
            "the in-game trigger from a running title must resolve to teardown+library"
        );
        assert_eq!(flow.stage(), AppStage::Library);
        session
            .send(SwitchCommand::Shutdown)
            .expect("Title A: session accepted shutdown");
        let exit = session
            .join()
            .expect("Title A: session thread joined cleanly");
        assert_eq!(
            exit.title_id, SHA_A,
            "the session must echo the title identity it booted"
        );
        assert!(
            exit.mutation_observable,
            "the session's host-state mutation must be observable before teardown"
        );
        assert!(
            exit.reset_to_pristine,
            "the Stage 8a teardown must reset the session's full host-evidence state to pristine"
        );
        assert_eq!(
            exit.teardown,
            SessionTeardownSummary {
                threads: 0,
                reclaimed_coroutines: 0,
            },
            "Title A's session thread must find nothing leaked at teardown"
        );
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert_os_thread_count_returns_to(baseline, "post-Title-A");

        let initial_state_a = exit.initial_state;
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        let boot = gamepad_action(
            &mut library,
            &snapshot,
            &mut flow,
            GamepadNavEvent::Activate,
        );
        assert_eq!(flow.stage(), AppStage::Running { index: 1 });

        let (ack, pump_exited) = mpsc::channel();
        let session = spawn_switch_session(&registry, boot, SelfExitingPump(ack), "Title B");
        session
            .wait_ready()
            .expect("Title B: session announced ready");
        // Joining immediately after Ready drops the command sender before run_paced
        // polls it. Keep the session alive until pump itself commits to Flow::Exit.
        pump_exited
            .recv_timeout(Duration::from_secs(5))
            .expect("Title B: missing pump exit");
        let exit = session
            .join()
            .expect("Title B: session thread joined cleanly");
        assert_eq!(
            exit.title_id, SHA_B,
            "the session must echo the title identity it booted"
        );
        assert_eq!(
            initial_state_a, exit.initial_state,
            "title sessions must start with identical ABI host evidence"
        );
        assert!(exit.mutation_observable);
        assert!(exit.reset_to_pristine);
        assert_eq!(
            exit.teardown,
            SessionTeardownSummary {
                threads: 0,
                reclaimed_coroutines: 0,
            },
            "Title B's session thread must find nothing leaked at teardown"
        );
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert_os_thread_count_returns_to(baseline, "post-Title-B");

        assert_eq!(flow.session_ended(), AppTransition::ShowLibrary);
        assert_eq!(flow.stage(), AppStage::Library);
        assert_eq!(registry.launch_plan(), LaunchPlan::Library);

        assert_eq!(
            gamepad_action(&mut library, &snapshot, &mut flow, GamepadNavEvent::Back),
            AppTransition::Exit
        );

        // Idempotent teardown on the untouched child thread: the Stage 8a reset
        // is callable and reports zero reclaimed owners.
        assert_eq!(
            fn64_abi::teardown_and_reset_session(),
            SessionTeardownSummary {
                threads: 0,
                reclaimed_coroutines: 0,
            },
            "teardown on an untouched thread must be idempotent"
        );

        println!("LIBRARY_SWITCH_CHILD=ok");
    }

    #[test]
    fn library_multi_title_switch_title_a_to_library_to_title_b_leaks_no_threads_or_state() {
        if std::env::var_os(CHILD_ENV).is_some() {
            run_child_switch_proof();
            return;
        }
        // The proof measures whole-process thread counts, so it runs in a
        // dedicated child process (the Stage 8a pattern) where no parallel
        // test's threads can skew the census.
        let _forks = crate::hold_test_forks();
        let output = Command::new(std::env::current_exe().expect("locate shell test binary"))
            .arg("--exact")
            .arg(
                "library::tests::library_multi_title_switch_title_a_to_library_to_title_b_leaks_no_threads_or_state",
            )
            .arg("--nocapture")
            .arg("--test-threads=1")
            .env(CHILD_ENV, "1")
            .output()
            .expect("launch library-switch child");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "library-switch child failed: status={}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        assert!(
            stdout.contains("LIBRARY_SWITCH_CHILD=ok"),
            "library-switch child did not complete the proof\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    #[test]
    fn library_linked_registry_matches_the_compiled_title_manifest() {
        let registry = linked_title_registry();
        match LINKED_TITLE_MANIFEST.as_ref() {
            None => {
                assert_eq!(registry.launch_plan(), LaunchPlan::Empty);
                assert!(registry.is_empty());
            }
            Some(manifest) => {
                assert_eq!(registry.launch_plan(), LaunchPlan::Direct { index: 0 });
                let entry = registry.get(0).expect("one registered title");
                assert_eq!(entry.title.id, manifest.normalized_rom_sha256);
                assert_eq!(entry.title.name, manifest.title);
            }
        }
    }
}
