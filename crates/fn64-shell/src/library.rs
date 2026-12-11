//! Stage 8b multi-title library orchestration: the shell's `TitlePlugin`
//! registry, the standalone-vs-library launch policy, and the in-process
//! Title A -> Library -> Title B switch proof.
//!
//! `fn64-app` owns the platform-agnostic registry/flow types; this module maps
//! the build's compiled-in [`TitleManifest`](fn64_boot_harness::TitleManifest)
//! onto them and resolves the [`LaunchPlan`] the launch path follows. A
//! content-free build registers zero titles (the intake contract path is
//! unchanged); a linked standalone build registers exactly one and launches
//! directly into it. The library window for N-title builds lands with the
//! `fn64-pack` multi-title lane (Stage 8c); until then the interactive launch
//! path traps loudly on a [`LaunchPlan::Library`] registry instead of silently
//! launching one title from an N-title build.
//!
//! The switch proof in [`tests`] drives the real `fn64-ui` Library view, the
//! real `fn64-app` flow, and the real `fn64-emu` session machinery with
//! gamepad-only navigation: each launched session consumes its registry
//! entry's plugin handle, echoes the title identity back through the joined
//! exit report, makes an observable host-state mutation before the Stage 8a
//! `fn64_abi::teardown_and_reset_session` terminal teardown, and proves the
//! full `fn64-abi` host-evidence snapshot resets to pristine; both return
//! paths (the in-game `open_library` trigger and a guest-shaped self-exit)
//! are exercised, and the OS thread census is measured back to baseline on
//! macOS/Linux.
//!
//! Nonclaims: the sessions are guest-free (a content-free workspace links no
//! ROM), so this proves the shell orchestration layer -- title identity,
//! session lifecycle, observable host-state reset, thread census -- not a
//! guest boot; the guest-level zero-leak teardown and second-boot digest
//! identity remain the `fn64-abi` `session_teardown` suite's proof (Stage
//! 8a). The production window-loop switching lifecycle (the `LiveAbiTeardown`
//! variant that resets instead of sealing the process) lands with the
//! desktop library window (card #439); the shell's current production exit
//! path seals the process via `prepare_process_exit`, which is correct for
//! single-title builds.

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

/// The build-time title registry: zero titles in a content-free build, exactly
/// one in a linked standalone build. A multi-title build (the `fn64-pack`
/// library lane) registers N; [`launch_plan`] resolves the policy from
/// whatever the registry holds.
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
    use std::sync::Arc;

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

    /// Two registered titles: the registry every switch proof runs over. The
    /// handles are `Arc` so a booted session can consume its launched entry's
    /// plugin exactly as a production host would.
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
                panic!("{label}: OS thread leak detected (expected {expected}, observed {current})");
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// The Stage 8a in-process session reset: the production `fn64-abi`
    /// primitive (`fn64_abi::teardown_and_reset_session`) that the production
    /// window-loop switching lifecycle wraps when the desktop library window
    /// lands (card #439). The shell's current production exit path
    /// (`LiveAbiTeardown` in `main.rs`) seals the process via
    /// `prepare_process_exit` -- correct for single-title builds, which exit
    /// the process; this reset is what makes in-process switching possible.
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

    /// What a booted session hands back when it ends: the title identity it
    /// booted (echoed from its consumed registry handle), the teardown
    /// summary, and the two state proofs the body measured from inside the
    /// session thread.
    struct SwitchExit {
        title: String,
        teardown: SessionTeardownSummary,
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
    }

    /// The guest-exit shape: the session ends on its own without a host
    /// command, exactly as a booted title whose guest finished would.
    struct SelfExitingPump;

    impl PacedEmulator<(), (), SwitchCommand> for SelfExitingPump {
        fn schedule(&mut self) -> Schedule {
            Schedule::Now
        }
        fn pump(&mut self, _endpoint: &EmulationEndpoint<(), (), SwitchCommand>) -> Flow {
            Flow::Exit
        }
        fn command(
            &mut self,
            _endpoint: &EmulationEndpoint<(), (), SwitchCommand>,
            _command: SwitchCommand,
        ) -> Flow {
            Flow::Continue
        }
    }

    /// One booted session's whole life on the `fn64-emu` thread: snapshot the
    /// pristine ABI host state, make an observable mutation, run the paced
    /// session, seal with the Stage 8a in-process reset, and prove the full
    /// host-evidence snapshot reset to pristine. The mutation before teardown
    /// is what makes the reset proof real: a teardown that only looked reset
    /// (or a summary assertion alone) could not satisfy it.
    fn switch_session_body(
        handle: Arc<dyn TitlePlugin>,
        host_shutdown: bool,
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
        let title = handle.manifest().title.to_owned();
        endpoint.announce_ready(());
        if host_shutdown {
            run_paced(&mut ShutdownPump, &endpoint);
        } else {
            run_paced(&mut SelfExitingPump, &endpoint);
        }
        let teardown = guard.seal();
        let after = fn64_abi::host_evidence_snapshot();
        SwitchExit {
            title,
            teardown,
            mutation_observable,
            reset_to_pristine: after == pristine,
        }
    }

    /// Spawn the `fn64-emu` session for the registry entry at `index`, so the
    /// caller interleaves its flow transitions (open the library, self-exit)
    /// at the exact points the production host would.
    fn spawn_switch_session(
        registry: &TitleRegistry<Arc<dyn TitlePlugin>>,
        index: usize,
        host_shutdown: bool,
        label: &str,
    ) -> EmulationSession<(), (), SwitchCommand, SwitchExit> {
        let entry = registry.get(index).expect("registered title");
        let handle = Arc::clone(&entry.handle);
        let waker: Waker = Arc::new(|_| {});
        EmulationSession::<(), (), SwitchCommand, SwitchExit>::spawn(
            waker,
            move |endpoint| switch_session_body(handle, host_shutdown, endpoint),
        )
        .unwrap_or_else(|error| panic!("{label}: failed to spawn fn64-emu session: {error}"))
    }

    /// The host's command routing: every `LibraryCommand` the view resolves is
    /// applied to the flow exactly once, and the flow's transition is what the
    /// host then performs.
    fn apply_library_commands(flow: &mut AppFlow, commands: &[LibraryCommand]) {
        assert_eq!(
            commands.len(),
            1,
            "exactly one terminal action resolves per library frame"
        );
        match &commands[0] {
            LibraryCommand::Launch { index } => {
                assert_eq!(flow.launch(*index), AppTransition::Boot { index: *index });
            }
            LibraryCommand::Quit => {
                assert_eq!(flow.quit(), AppTransition::Exit);
            }
        }
    }

    /// Gamepad-only navigation through the real `fn64-ui` Library view: walk
    /// focus to `index` with D-pad/stick events (wraparound makes every row
    /// reachable from any focus), then A (South) to launch. Returns the frame
    /// whose commands the host routes into the flow.
    fn gamepad_launch(
        library: &mut Library,
        snapshot: &LibrarySnapshot<'_>,
        index: usize,
    ) -> fn64_ui::LibraryFrame {
        while library.selected() != index {
            assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        }
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        let mut frame = library.run_frame((800, 600), 1.0, snapshot);
        frame.full_output.textures_delta.clear();
        frame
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

        // Title A: gamepad-only focus + activate; the view's resolved command
        // is routed into the flow exactly as a host routes it.
        let frame = gamepad_launch(&mut library, &snapshot, 0);
        apply_library_commands(&mut flow, &frame.commands);
        assert_eq!(flow.stage(), AppStage::Running { index: 0 });

        // Boot Title A's session on the real fn64-emu machinery. While it is
        // live, the host opens the library from the running title (the
        // in-game trigger path), then tears the session down with the Stage 8a
        // in-process reset and proves the process is back to its baseline
        // thread count with the session's observable state fully reset.
        let session = spawn_switch_session(&registry, 0, true, "Title A");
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
            exit.title, registry.get(0).expect("Title A").title.name,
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

        // Title B: the same gamepad-only path from the same library; this
        // session ends on its own (the guest-exit shape), and a library build
        // returns to the library -- never exits.
        let frame = gamepad_launch(&mut library, &snapshot, 1);
        apply_library_commands(&mut flow, &frame.commands);
        assert_eq!(flow.stage(), AppStage::Running { index: 1 });

        let session = spawn_switch_session(&registry, 1, false, "Title B");
        session
            .wait_ready()
            .expect("Title B: session announced ready");
        let exit = session
            .join()
            .expect("Title B: session thread joined cleanly");
        assert_eq!(
            exit.title, registry.get(1).expect("Title B").title.name,
            "the session must echo the title identity it booted"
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