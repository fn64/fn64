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
//! real `fn64-app` flow, and the real `fn64-emu` session machinery (including
//! the Stage 8a `fn64_abi::teardown_and_reset_session` terminal teardown) with
//! gamepad-only navigation, and measures that a Title A -> Library -> Title B
//! switch leaves zero leaked OS threads and zero session state behind.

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

    /// Two registered titles: the registry every switch proof runs over.
    fn test_registry() -> TitleRegistry<Box<dyn TitlePlugin>> {
        TitleRegistry::new(vec![
            RegistryEntry::new(
                library_title_for_manifest(&MANIFEST_A),
                Box::new(TitleAPlugin),
            ),
            RegistryEntry::new(
                library_title_for_manifest(&MANIFEST_B),
                Box::new(TitleBPlugin),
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

    /// The shell's terminal teardown for a synthetic session: the real Stage 8a
    /// in-process teardown, so the switch proof exercises the production reset
    /// path rather than a stub.
    struct AbiTeardown;

    impl TerminalTeardown for AbiTeardown {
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
        teardown: SessionTeardownSummary,
    }

    /// No guest is booted: the session exists to prove the session lifecycle,
    /// so it idles until the consumer sends its shutdown command.
    struct SwitchPump;

    impl PacedEmulator<(), (), SwitchCommand> for SwitchPump {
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

    fn switch_session_body(mut endpoint: EmulationEndpoint<(), (), SwitchCommand>) -> SwitchExit {
        let mut guard = TeardownGuard::arm(AbiTeardown);
        endpoint.announce_ready(());
        run_paced(&mut SwitchPump, &endpoint);
        let teardown = guard.seal();
        SwitchExit { teardown }
    }

    /// Boot one synthetic title on the real `fn64-emu` session machinery and
    /// join it after the real terminal teardown.
    fn boot_and_join_switch_session(label: &str) -> SwitchExit {
        let waker: Waker = Arc::new(|_| {});
        let session = EmulationSession::<(), (), SwitchCommand, SwitchExit>::spawn(
            waker,
            switch_session_body,
        )
        .unwrap_or_else(|error| panic!("{label}: failed to spawn fn64-emu session: {error}"));
        session
            .wait_ready()
            .unwrap_or_else(|| panic!("{label}: session ended before announcing ready"));
        session
            .send(SwitchCommand::Shutdown)
            .unwrap_or_else(|command| {
                panic!("{label}: session ended before shutdown: {command:?}")
            });
        session
            .join()
            .unwrap_or_else(|panic| panic!("{label}: session thread panicked: {panic:?}"))
    }

    /// Gamepad-only navigation through the real `fn64-ui` Library view: walk
    /// focus to `index` with D-pad/stick events (wraparound makes every row
    /// reachable from any focus), then East to launch.
    fn gamepad_launch(library: &mut Library, snapshot: &LibrarySnapshot<'_>, index: usize) {
        while library.selected() != index {
            assert!(library.handle_gamepad_nav(GamepadNavEvent::Down));
        }
        assert!(library.handle_gamepad_nav(GamepadNavEvent::Activate));
        let mut frame = library.run_frame((800, 600), 1.0, snapshot);
        frame.full_output.textures_delta.clear();
        assert_eq!(
            frame.commands,
            vec![LibraryCommand::Launch { index }],
            "gamepad-only navigation must launch the focused title"
        );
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

        // Title A: focus it, East launches it, boot the real session, tear it
        // down, and prove the process is back to its baseline thread count.
        gamepad_launch(&mut library, &snapshot, 0);
        assert_eq!(
            flow.launch(0),
            AppTransition::Boot { index: 0 },
            "the focused Title A launch must resolve to Boot"
        );
        let exit = boot_and_join_switch_session("Title A");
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

        // The session ended: a library build returns to the library.
        assert_eq!(flow.session_ended(), AppTransition::ShowLibrary);
        assert_eq!(flow.stage(), AppStage::Library);

        // Title B: same gamepad-only path from the same library.
        gamepad_launch(&mut library, &snapshot, 1);
        assert_eq!(flow.launch(1), AppTransition::Boot { index: 1 });
        let exit = boot_and_join_switch_session("Title B");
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

        // Title B's session ends: still a library build, still the library.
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