//! Offline title boot on the emulation thread. Call `start` after installing the
//! guest, then `LiveLaunch::field` for each completed field. Check the warp and mute
//! flags at each pump, including pumps without video. The title is a heuristic.
//! As for manual saves, the caller owns the game's save-state lock.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fn64_net::{hex, SIMULATION_PROTOCOL_VERSION};
use fn64_render::PresentedPostViField;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profile_paths::ProfilePaths;
use crate::save_file::write_atomic;

const MIN_BOOT_FIELDS: u64 = 90;
const POLL_WINDOW: u64 = 12;
const MAX_GUEST_FIELDS: u64 = 900;
const MAX_WALL_MS: u64 = 10_000;
// Live launches use a tighter budget than the detector's absolute ceiling.
const LIVE_WARP_FIELDS: u64 = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootDecision {
    Continue,
    Title,
    TimedOut,
}

#[derive(Debug, Default)]
pub struct TitleBootDetector {
    last_field: u64,
    last_hash: Option<u64>,
    polls: u64,
    recent_changes: u64,
}

impl TitleBootDetector {
    /// One-based fields since warp began. Blank fields, missing observations
    /// and interrupted polling break the evidence for an interactive picture.
    pub fn observe(
        &mut self,
        field_index: u64,
        has_non_blank_video: bool,
        frame_hash: u64,
        controller_polled: bool,
        elapsed_wall_ms: u64,
    ) -> BootDecision {
        if elapsed_wall_ms >= MAX_WALL_MS || field_index >= MAX_GUEST_FIELDS {
            return BootDecision::TimedOut;
        }
        if field_index <= self.last_field {
            return BootDecision::Continue;
        }
        let candidate = has_non_blank_video && controller_polled;
        if field_index != self.last_field + 1 || !candidate {
            *self = Self::default();
        }
        self.last_field = field_index;
        if !candidate {
            return BootDecision::Continue;
        }

        self.polls += 1;
        if let Some(previous) = self.last_hash.replace(frame_hash) {
            // One bit per transition within the current polling window.
            const WINDOW_MASK: u64 = (1 << (POLL_WINDOW - 1)) - 1;
            self.recent_changes =
                ((self.recent_changes << 1) | u64::from(previous != frame_hash)) & WINDOW_MASK;
        }
        let settled = self.recent_changes & 0b11 == 0;
        let animated = self.recent_changes.count_ones() >= 3;
        if field_index >= MIN_BOOT_FIELDS && self.polls >= POLL_WINDOW && (settled || animated) {
            BootDecision::Title
        } else {
            BootDecision::Continue
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuickLaunchPhase {
    Inactive,
    PendingInstantRestore,
    WarpingToTitle {
        started_at: Instant,
        fields_warped: u64,
    },
    CaptureSnapshotReady,
    Ready,
}

#[derive(Debug)]
pub struct QuickLaunchSession {
    phase: QuickLaunchPhase,
    detector: TitleBootDetector,
}

impl QuickLaunchSession {
    pub fn new(
        enabled: bool,
        netplay_active: bool,
        recording_active: bool,
        has_valid_snapshot: bool,
    ) -> Self {
        let phase = if !enabled || netplay_active || recording_active {
            QuickLaunchPhase::Inactive
        } else if has_valid_snapshot {
            QuickLaunchPhase::PendingInstantRestore
        } else {
            Self::warp()
        };
        Self {
            phase,
            detector: TitleBootDetector::default(),
        }
    }

    fn warp() -> QuickLaunchPhase {
        QuickLaunchPhase::WarpingToTitle {
            started_at: Instant::now(),
            fields_warped: 0,
        }
    }

    pub fn phase(&self) -> QuickLaunchPhase {
        match self.phase {
            QuickLaunchPhase::WarpingToTitle { started_at, .. }
                if started_at.elapsed() >= Duration::from_millis(MAX_WALL_MS) =>
            {
                QuickLaunchPhase::Ready
            }
            phase => phase,
        }
    }

    pub fn should_turbo_warp(&self) -> bool {
        matches!(self.phase(), QuickLaunchPhase::WarpingToTitle { .. })
    }

    #[cfg(test)]
    pub fn should_mute_audio(&self) -> bool {
        self.should_turbo_warp()
    }

    pub fn on_user_input(&mut self) {
        if matches!(self.phase, QuickLaunchPhase::WarpingToTitle { .. }) {
            self.phase = QuickLaunchPhase::Ready;
        }
    }

    pub fn on_field(
        &mut self,
        has_non_blank_video: bool,
        frame_hash: u64,
        controller_polled: bool,
    ) {
        let QuickLaunchPhase::WarpingToTitle {
            started_at,
            fields_warped,
        } = self.phase
        else {
            return;
        };
        let fields_warped = fields_warped + 1;
        let decision = self.detector.observe(
            fields_warped,
            has_non_blank_video,
            frame_hash,
            controller_polled,
            started_at.elapsed().as_millis() as u64,
        );
        self.phase = match decision {
            _ if fields_warped >= LIVE_WARP_FIELDS => QuickLaunchPhase::Ready,
            BootDecision::TimedOut => QuickLaunchPhase::Ready,
            BootDecision::Title => QuickLaunchPhase::CaptureSnapshotReady,
            BootDecision::Continue => QuickLaunchPhase::WarpingToTitle {
                started_at,
                fields_warped,
            },
        };
    }

    fn restore(&mut self, store: &QuickLaunchStore, apply: impl FnOnce(&[u8]) -> io::Result<()>) {
        if self.phase != QuickLaunchPhase::PendingInstantRestore {
            return;
        }
        self.phase = match store.read().and_then(|bytes| apply(&bytes)) {
            Ok(()) => QuickLaunchPhase::Ready,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("[fn64-shell] Quick Launch snapshot rejected: {error}");
                }
                if let Err(error) = store.clear() {
                    eprintln!("[fn64-shell] cannot clear Quick Launch snapshot: {error}");
                }
                Self::warp()
            }
        };
    }

    fn capture(
        &mut self,
        store: &QuickLaunchStore,
        title: Option<&PresentedPostViField>,
        encode: impl FnOnce() -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        if self.phase != QuickLaunchPhase::CaptureSnapshotReady {
            return Ok(());
        }
        self.phase = QuickLaunchPhase::Ready;
        store.write(&encode()?, self.detector.last_field, title)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotMeta {
    controller_mask: u8,
    protocol_version: u16,
    rom_sha256: String,
    captured_at_epoch_s: u64,
    fields_skipped: u64,
    has_title_png: bool,
    state_sha256: String,
}

// Same upper bound as the session save-state reader.
const MAX_STATE_BYTES: u64 = 64 << 20;

#[derive(Debug)]
pub struct QuickLaunchStore {
    controller_mask: u8,
    directory: PathBuf,
    rom_digest: [u8; 32],
}

impl QuickLaunchStore {
    pub fn new(paths: &ProfilePaths, rom_digest: [u8; 32]) -> Self {
        Self {
            controller_mask: 1,
            directory: paths.states_dir().join(hex(&rom_digest)),
            rom_digest,
        }
    }

    fn with_controller_mask(mut self, mask: u8) -> Self {
        self.controller_mask = mask;
        self
    }

    pub fn state_path(&self) -> PathBuf {
        self.directory.join("quick-launch.state")
    }

    pub fn meta_path(&self) -> PathBuf {
        self.directory.join("quick-launch.meta.json")
    }

    pub fn png_path(&self) -> PathBuf {
        self.directory.join("quick-launch.png")
    }

    fn write(
        &self,
        state: &[u8],
        fields_skipped: u64,
        title: Option<&PresentedPostViField>,
    ) -> io::Result<()> {
        if state.is_empty() || state.len() as u64 > MAX_STATE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid state size",
            ));
        }
        let meta = SnapshotMeta {
            controller_mask: self.controller_mask,
            protocol_version: SIMULATION_PROTOCOL_VERSION,
            rom_sha256: hex(&self.rom_digest),
            captured_at_epoch_s: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_secs(),
            fields_skipped,
            has_title_png: title.is_some(),
            state_sha256: hex(&Sha256::digest(state)),
        };
        // Publish metadata last. Its digest prevents pairing an old protocol
        // marker with a new state if replacement stops between renames.
        write_atomic(&self.state_path(), state)?;
        if let Some(title) = title {
            let png = fn64_render_reference::png_dump::encode_rgba8(
                title.width(),
                title.height(),
                title.try_rgba8().map_err(io::Error::other)?,
            );
            write_atomic(&self.png_path(), &png)?;
        } else {
            remove_if_present(&self.png_path())?;
        }
        write_atomic(&self.meta_path(), &serde_json::to_vec(&meta)?)
    }

    fn read(&self) -> io::Result<Vec<u8>> {
        let meta: SnapshotMeta = serde_json::from_slice(&read_bounded(&self.meta_path(), 4096)?)?;
        if meta.controller_mask != self.controller_mask
            || meta.protocol_version != SIMULATION_PROTOCOL_VERSION
            || meta.rom_sha256 != hex(&self.rom_digest)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incompatible title snapshot",
            ));
        }
        let state = read_bounded(&self.state_path(), MAX_STATE_BYTES)?;
        if meta.state_sha256 != hex(&Sha256::digest(&state)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "damaged title snapshot",
            ));
        }
        Ok(state)
    }

    fn clear(&self) -> io::Result<()> {
        let meta = remove_if_present(&self.meta_path());
        let state = remove_if_present(&self.state_path());
        let png = remove_if_present(&self.png_path());
        meta.and(state).and(png)
    }
}

#[cfg(test)]
pub fn clear_title_snapshot(paths: &ProfilePaths, rom_digest: [u8; 32]) -> io::Result<()> {
    QuickLaunchStore::new(paths, rom_digest).clear()
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || !(1..=limit).contains(&meta.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot file or size",
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)?
        .take(meta.len() + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot changed while reading",
        ));
    }
    Ok(bytes)
}

#[cfg(fn64_runtime_rom)]
pub use live::{Launch, LiveLaunch};

#[cfg(fn64_runtime_rom)]
mod live {
    use super::*;
    use fn64_session::save_states::{
        capture_session_with_extension, check_save_state_policy, decode_file_with_meta,
        encode_file_with_meta, prepare_extension_restore_from_meta, restore_session_with_extension,
        LoadableState, SaveStateError, SaveStatePolicy, SlotMeta,
    };

    pub enum Launch {
        Inactive,
        Pending,
        Running(LiveLaunch),
    }

    impl Launch {
        pub fn new(requested: bool) -> Self {
            if requested {
                Self::Pending
            } else {
                Self::Inactive
            }
        }

        pub fn pending(&self) -> bool {
            matches!(self, Self::Pending)
        }

        pub fn warping(&self) -> bool {
            matches!(self, Self::Running(launch) if launch.warping())
        }

        pub fn cancel(&mut self) {
            if let Self::Running(launch) = self {
                launch.on_user_input();
            }
            *self = Self::Inactive;
        }
    }

    pub struct LiveLaunch {
        store: QuickLaunchStore,
        policy: SaveStatePolicy,
        session: QuickLaunchSession,
        operations: usize,
    }

    impl LiveLaunch {
        pub fn start(
            paths: &ProfilePaths,
            digest: [u8; 32],
            mask: u8,
            policy: &SaveStatePolicy,
        ) -> Self {
            let store = QuickLaunchStore::new(paths, digest).with_controller_mask(mask);
            let session = QuickLaunchSession::start(true, false, false, &store, policy);
            Self {
                store,
                policy: policy.clone(),
                session,
                operations: 0,
            }
        }

        pub fn warping(&self) -> bool {
            self.session.should_turbo_warp()
        }

        pub fn on_user_input(&mut self) {
            self.session.on_user_input();
        }

        pub fn field(&mut self, mask: u8, displayed: Option<&[u8]>) -> io::Result<()> {
            if mask != self.store.controller_mask {
                self.on_user_input();
            }
            if !self.warping() {
                return Ok(());
            }
            let events = fn64_abi::copy_controller_operations_since(self.operations);
            self.operations += events.len();
            let polled = events.iter().any(|op| {
                op.device == fn64_runtime::ControllerOperationDevice::StandardController
                    && op.operation == fn64_runtime::ControllerOperationKind::Read
            });
            // Release the ABI borrow before capture settles guest devices.
            let field = fn64_abi::inspect_pending_vi_fields(|current, _| match current {
                Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) => {
                    Some(field.share_native_field())
                }
                _ => None,
            });
            self.session
                .observe_vi(&self.store, &self.policy, field.as_ref(), polled, displayed)
        }
    }

    impl QuickLaunchSession {
        /// Probe once, only after the offline guard. A missing file is a normal first boot.
        pub fn start(
            enabled: bool,
            netplay_active: bool,
            recording_active: bool,
            store: &QuickLaunchStore,
            policy: &SaveStatePolicy,
        ) -> Self {
            let mut session = Self::new(enabled, netplay_active, recording_active, true);
            session.restore(store, |bytes| {
                let (meta, payload) =
                    decode_file_with_meta(store.rom_digest, bytes).map_err(io::Error::other)?;
                check_save_state_policy(&meta, policy).map_err(io::Error::other)?;
                let extension =
                    prepare_extension_restore_from_meta(&meta, policy).map_err(io::Error::other)?;
                let state = LoadableState::decode(&payload).map_err(io::Error::other)?;
                restore_session_with_extension(state, extension, preserve_progress)
                    .map_err(io::Error::other)?;
                fn64_abi::memory_rules::restore_fired_write_once_sequence_numbers(
                    &meta.memory_rules_fired_sequences,
                );
                Ok(())
            });
            session
        }

        /// A missing VI image still consumes a field of the warp budget. Read
        /// GPU pixels only when the field can contribute to the polling window.
        #[cfg(test)]
        pub fn on_vi_field(
            &mut self,
            store: &QuickLaunchStore,
            policy: &SaveStatePolicy,
            field: Option<&PresentedPostViField>,
            controller_polled: bool,
        ) -> io::Result<()> {
            self.observe_vi(store, policy, field, controller_polled, None)
        }

        fn observe_vi(
            &mut self,
            store: &QuickLaunchStore,
            policy: &SaveStatePolicy,
            field: Option<&PresentedPostViField>,
            controller_polled: bool,
            displayed: Option<&[u8]>,
        ) -> io::Result<()> {
            if !self.should_turbo_warp() {
                return Ok(());
            }
            let pixels = field
                .filter(|_| controller_polled)
                .map(PresentedPostViField::try_rgba8)
                .transpose();
            let pixels = match pixels {
                Ok(pixels) => pixels
                    .or(displayed.filter(|_| controller_polled))
                    .unwrap_or_default(),
                Err(error) => {
                    self.on_field(false, 0, controller_polled);
                    return Err(io::Error::other(error));
                }
            };
            let visible = !pixels.is_empty() && !crate::framebuffer::is_flat(pixels);
            self.on_field(
                visible,
                crate::framebuffer::rgba_hash(pixels),
                controller_polled,
            );
            self.capture(store, field, || {
                let (payload, extension) =
                    capture_session_with_extension().map_err(io::Error::other)?;
                let meta = SlotMeta::from_system_time(SystemTime::now(), None, None)
                    .with_live_memory_rules()
                    .with_mod_profile(policy.mod_profile)
                    .with_extension_checkpoint(extension);
                check_save_state_policy(&meta, policy).map_err(io::Error::other)?;
                Ok(encode_file_with_meta(store.rom_digest, &meta, &payload))
            })
        }
    }

    // A title state includes writable game data. Compare after settlement,
    // immediately before applying it, so even a last guest write is preserved.
    fn preserve_progress(state: &LoadableState) -> Result<(), SaveStateError> {
        let (cartridge, pak) = fn64_abi::save_state::live_saves();
        if state.cartridge_save() != cartridge.as_deref()
            || state.controller_pak_image(0) != pak.as_deref()
            || (1..fn64_runtime::multiplayer::CONTROLLER_PORT_COUNT)
                .any(|port| state.controller_pak_image(port).is_some())
        {
            return Err(SaveStateError::Incompatible(
                "in-game saves differ from the title snapshot",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use QuickLaunchPhase::*;

    fn profile() -> (tempfile::TempDir, ProfilePaths) {
        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve_with_platform_dirs(Some(root.path()), None, None);
        (root, paths)
    }

    fn picture() -> PresentedPostViField {
        use fn64_render::{ViPresentation, ViScanoutRegisters, ViScanoutState};
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 2;
        words[2] = 3;
        words[9] = 3;
        words[10] = 4;
        let vi = ViPresentation {
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            ..Default::default()
        };
        PresentedPostViField::rgba8888(vi, 3, 2, (0..24).collect()).unwrap()
    }

    fn assert_warp(session: &QuickLaunchSession, expected: bool) {
        assert_eq!(session.should_turbo_warp(), expected);
        assert_eq!(session.should_mute_audio(), expected);
    }

    #[test]
    fn disabled_netplay_and_recording_never_touch_the_snapshot() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [1; 32]);
        store.write(b"offline", 128, None).unwrap();
        for present in [false, true] {
            for (enabled, online, recording) in [
                (false, false, false),
                (true, true, false),
                (true, false, true),
                (true, true, true),
            ] {
                let mut session = QuickLaunchSession::new(enabled, online, recording, present);
                session.restore(&store, |_| panic!("restored while disabled"));
                for _ in 0..120 {
                    session.on_field(true, 1, true);
                }
                session
                    .capture(&store, None, || panic!("captured while disabled"))
                    .unwrap();
                session.on_user_input();
                assert_eq!(session.phase(), Inactive);
                assert_warp(&session, false);
            }
        }
        assert_eq!(store.read().unwrap(), b"offline");
    }

    #[test]
    fn offline_instant_restore_runs_once_without_warping() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [2; 32]);
        store.write(b"title", 117, None).unwrap();
        let mut session = QuickLaunchSession::new(true, false, false, true);
        assert_eq!(session.phase(), PendingInstantRestore);
        assert_warp(&session, false);
        session.restore(&store, |bytes| {
            assert_eq!(bytes, b"title");
            Ok(())
        });
        session.restore(&store, |_| panic!("second restore"));
        assert_eq!(session.phase(), Ready);
        assert_warp(&session, false);
    }

    #[test]
    fn warp_requires_visible_sustained_polling_and_captures_once() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [3; 32]);
        let mut session = QuickLaunchSession::new(true, false, false, false);
        for i in 1..=120 {
            session.on_field(i > 100, i, i != 109);
            assert_warp(&session, true);
        }
        session.on_field(true, 121, true);
        assert_eq!(session.phase(), CaptureSnapshotReady);
        assert_warp(&session, false);
        session
            .capture(&store, Some(&picture()), || Ok(b"captured".to_vec()))
            .unwrap();
        assert_eq!(session.phase(), Ready);
        session
            .capture(&store, None, || panic!("second capture"))
            .unwrap();
        let meta: SnapshotMeta =
            serde_json::from_slice(&fs::read(store.meta_path()).unwrap()).unwrap();
        assert_eq!(meta.fields_skipped, 121);
        assert_eq!(store.read().unwrap(), b"captured");
    }

    #[test]
    fn settled_video_respects_boot_floor_and_single_transition_is_not_animation() {
        let mut detector = TitleBootDetector::default();
        for i in 1..90 {
            assert_eq!(
                detector.observe(i, true, i.min(10), true, 0),
                BootDecision::Continue
            );
        }
        for i in 90..92 {
            assert_eq!(
                detector.observe(i, true, 11, true, 0),
                BootDecision::Continue
            );
        }
        assert_eq!(detector.observe(92, true, 11, true, 0), BootDecision::Title);
    }

    #[test]
    fn blank_unpolled_and_skipped_fields_break_the_window() {
        for (visible, polled, skip) in [
            (false, true, false),
            (true, false, false),
            (true, true, true),
        ] {
            let mut detector = TitleBootDetector::default();
            for i in 80..90 {
                assert_eq!(
                    detector.observe(i, true, 5, true, 0),
                    BootDecision::Continue
                );
            }
            if !skip {
                assert_eq!(
                    detector.observe(90, visible, 5, polled, 0),
                    BootDecision::Continue
                );
            }
            for i in 91..102 {
                for _ in 0..2 {
                    assert_eq!(
                        detector.observe(i, true, 5, true, 0),
                        BootDecision::Continue
                    );
                }
            }
            assert_eq!(detector.observe(102, true, 5, true, 0), BootDecision::Title);
        }
    }

    #[test]
    fn hard_limits_end_warp_without_caching_an_unconfirmed_frame() {
        let mut detector = TitleBootDetector::default();
        assert_eq!(
            detector.observe(899, false, 0, false, 9_999),
            BootDecision::Continue
        );
        assert_eq!(
            detector.observe(900, false, 0, false, 9_999),
            BootDecision::TimedOut
        );
        assert_eq!(
            TitleBootDetector::default().observe(1, false, 0, false, 10_000),
            BootDecision::TimedOut
        );
        let mut session = QuickLaunchSession::new(true, false, false, false);
        for _ in 0..600 {
            assert_warp(&session, true);
            session.on_field(false, 0, false);
        }
        assert_eq!(session.phase(), Ready);
        assert_warp(&session, false);
    }

    #[test]
    fn wall_clock_releases_mute_and_turbo_even_if_video_stalls() {
        let mut session = QuickLaunchSession::new(true, false, false, false);
        session.phase = WarpingToTitle {
            started_at: Instant::now() - Duration::from_secs(10),
            fields_warped: 1,
        };
        assert_warp(&session, false);
        assert_eq!(session.phase(), Ready);
        session.on_field(true, 1, true);
        assert_eq!(session.phase(), Ready);
    }

    #[test]
    fn input_cancels_without_capturing_or_restarting() {
        let mut session = QuickLaunchSession::new(true, false, false, false);
        session.on_field(true, 7, true);
        session.on_user_input();
        assert_warp(&session, false);
        for _ in 0..120 {
            session.on_field(true, 7, true);
        }
        assert_eq!(session.phase(), Ready);
    }

    #[test]
    fn atomic_replacement_and_clear_preserve_other_slots_and_profiles() {
        let (root, paths) = profile();
        let digest = [0xab; 32];
        let store = QuickLaunchStore::new(&paths, digest);
        let directory = root.path().join("states").join("ab".repeat(32));
        assert_eq!(store.state_path(), directory.join("quick-launch.state"));
        assert_eq!(store.meta_path(), directory.join("quick-launch.meta.json"));
        assert_eq!(store.png_path(), directory.join("quick-launch.png"));
        let other = QuickLaunchStore::new(&paths, [0xcd; 32]);
        other.write(b"other game", 100, None).unwrap();
        let (_root, second_paths) = profile();
        let second = QuickLaunchStore::new(&second_paths, digest);
        second.write(b"other profile", 100, None).unwrap();
        fs::create_dir_all(&directory).unwrap();
        let protected = [
            "slot-0.fn64state",
            "slot-1.fn64state",
            "slot-2.fn64state",
            "slot-3.fn64state",
            "slot-4.fn64state",
            "slot-5.fn64state",
            "slot-6.fn64state",
            "slot-7.fn64state",
            "slot-8.fn64state",
            "slot-9.fn64state",
            crate::save_states::AUTO_SAVE_FILE_NAME,
            "auto.state",
        ];
        for name in protected {
            fs::write(directory.join(name), name).unwrap();
        }
        // In-place writes would also change the hard-linked original files.
        for (name, path) in
            protected
                .iter()
                .zip([store.state_path(), store.meta_path(), store.png_path()])
        {
            fs::hard_link(directory.join(name), path).unwrap();
        }
        let frame = picture();
        store.write(b"first", 102, Some(&frame)).unwrap();
        assert_eq!(store.read().unwrap(), b"first");
        let meta: SnapshotMeta =
            serde_json::from_slice(&fs::read(store.meta_path()).unwrap()).unwrap();
        assert_eq!(meta.protocol_version, SIMULATION_PROTOCOL_VERSION);
        assert_eq!(meta.rom_sha256, "ab".repeat(32));
        assert!(meta.captured_at_epoch_s > 0);
        assert_eq!(meta.fields_skipped, 102);
        assert!(meta.has_title_png);
        let png = crate::game_identity::decode_local_cover_png(&store.png_path()).unwrap();
        assert_eq!((png.width, png.height), (3, 2));
        assert_eq!(png.rgba.as_ref(), frame.rgba8());
        store.write(b"replacement", 118, None).unwrap();
        assert_eq!(store.read().unwrap(), b"replacement");
        assert!(!store.png_path().exists());
        store.write(b"latest", 121, Some(&frame)).unwrap();
        clear_title_snapshot(&paths, digest).unwrap();
        clear_title_snapshot(&paths, digest).unwrap();
        assert_eq!(fs::read_dir(&directory).unwrap().count(), protected.len());
        for name in protected {
            assert_eq!(fs::read_to_string(directory.join(name)).unwrap(), name);
        }
        assert_eq!(other.read().unwrap(), b"other game");
        assert_eq!(second.read().unwrap(), b"other profile");
    }

    fn assert_rejected(store: &QuickLaunchStore) {
        let mut session = QuickLaunchSession::new(true, false, false, true);
        session.restore(store, |_| panic!("invalid snapshot reached guest"));
        assert_warp(&session, true);
        assert!(!store.state_path().exists());
        assert!(!store.meta_path().exists());
        assert!(!store.png_path().exists());
    }

    #[test]
    fn changed_controller_ports_require_a_fresh_boot() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [4; 32]).with_controller_mask(3);
        store.write(b"two players", 113, None).unwrap();
        assert_eq!(store.read().unwrap(), b"two players");
        assert_rejected(&store.with_controller_mask(1));
    }

    #[test]
    fn protocol_or_rom_mismatch_invalidates_the_snapshot_before_decode() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [4; 32]);
        for stale_protocol in [true, false] {
            store.write(b"old", 112, Some(&picture())).unwrap();
            let mut meta: SnapshotMeta =
                serde_json::from_slice(&fs::read(store.meta_path()).unwrap()).unwrap();
            if stale_protocol {
                meta.protocol_version ^= 1;
            } else {
                meta.rom_sha256 = hex(&[5; 32]);
            }
            fs::write(store.meta_path(), serde_json::to_vec(&meta).unwrap()).unwrap();
            assert_rejected(&store);
        }
    }

    #[test]
    fn damaged_or_partially_published_snapshots_restart_warp() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [6; 32]);
        store.write(b"first", 100, None).unwrap();
        write_atomic(&store.state_path(), b"interrupted replacement").unwrap();
        assert_rejected(&store);
        store.write(b"second", 100, None).unwrap();
        fs::remove_file(store.state_path()).unwrap();
        assert_rejected(&store);
        store.write(b"third", 100, None).unwrap();
        fs::write(store.meta_path(), b"{").unwrap();
        assert_rejected(&store);
        store.write(b"fourth", 100, None).unwrap();
        fs::remove_file(store.meta_path()).unwrap();
        assert_rejected(&store);
    }

    #[test]
    fn failed_guest_restore_falls_back_and_capture_failure_releases_control() {
        let (_root, paths) = profile();
        let store = QuickLaunchStore::new(&paths, [7; 32]);
        store
            .write(b"unreadable guest state", 117, Some(&picture()))
            .unwrap();
        let mut session = QuickLaunchSession::new(true, false, false, true);
        session.restore(&store, |_| Err(io::Error::other("incompatible session")));
        assert_warp(&session, true);
        assert!(!store.state_path().exists());
        assert!(!store.meta_path().exists());
        assert!(!store.png_path().exists());
        for _ in 0..90 {
            session.on_field(true, 77, true);
        }
        assert!(session
            .capture(&store, None, || Err(io::Error::other("busy")))
            .is_err());
        assert_eq!(session.phase(), Ready);
        assert_warp(&session, false);
        assert!(!store.state_path().exists());
    }

    #[cfg(fn64_runtime_rom)]
    #[test]
    fn zip_guest_restores_quick_launch_captured_from_raw() {
        use fn64_session::save_states::{capture_session, decode_file_with_meta, SaveStatePolicy};
        use fn64_session::{PreparedRom, StartOptions};

        fn boot(save_byte: u8, path: &std::path::Path) -> [u8; 32] {
            use fn64_runtime::{InMemorySaveStorage, SaveStorage, SaveType};
            const ENTRY: u32 = 0x8000_0400;
            let mut image = vec![0; 0x2000];
            image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
            image[8..12].copy_from_slice(&ENTRY.to_be_bytes());
            // Synthetic guest increments a register in a branch delay slot.
            image[0x1000..0x1004].copy_from_slice(&0x1000_ffff_u32.to_be_bytes());
            image[0x1004..0x1008].copy_from_slice(&0x2508_0001_u32.to_be_bytes());
            if path.extension().unwrap() == "zip" {
                image.chunks_exact_mut(4).for_each(<[u8]>::reverse);
                image = crate::zip_fixture::build_zip(&[("test.n64", &image, 8)]);
            }
            fs::write(path, image).unwrap();
            let image = fn64_rom_intake::ingest_rom_file(path).unwrap();
            let guest = PreparedRom::from_boot_bank_for_test(
                image.bytes,
                0x1000,
                0x2000,
                ENTRY,
                Default::default(),
            );
            let digest = guest.sha256();
            let installed = guest.install();
            fn64_session::configure_interactive_observation();
            let mut save = InMemorySaveStorage::for_device(SaveType::Eeprom4k);
            save.write_from(0, &[save_byte]);
            fn64_abi::set_save(Box::new(save));
            installed.start(StartOptions::default()).unwrap();
            assert!(fn64_abi::run_one_step());
            digest
        }

        let (_root, paths) = profile();
        let raw = _root.path().join("test.z64");
        let archive = _root.path().join("test.zip");
        let store = QuickLaunchStore::new(&paths, boot(1, &raw));
        let policy = SaveStatePolicy::default();
        let start = || QuickLaunchSession::start(true, false, false, &store, &policy);
        let mut session = start();
        assert!(session.should_turbo_warp());
        let field = picture();
        for _ in 0..MIN_BOOT_FIELDS {
            assert!(fn64_abi::run_one_step());
            session
                .on_vi_field(&store, &policy, Some(&field), true)
                .unwrap();
        }
        assert_eq!(session.phase(), Ready);
        let saved_time = fn64_abi::emulated_now();
        assert!(store.png_path().exists());
        let (_, saved) = decode_file_with_meta(store.rom_digest, &store.read().unwrap()).unwrap();
        let _ = fn64_abi::teardown_and_reset_session();
        let restored_store = QuickLaunchStore::new(&paths, boot(1, &archive));
        assert_eq!(restored_store.rom_digest, store.rom_digest);
        let start = || QuickLaunchSession::start(true, false, false, &restored_store, &policy);
        assert!(fn64_abi::emulated_now() < saved_time);
        let started = Instant::now();
        let restored = start();
        let elapsed = started.elapsed();
        eprintln!("synthetic title restore took {elapsed:?}");
        assert_eq!(restored.phase(), Ready);
        assert_eq!(fn64_abi::emulated_now(), saved_time);
        assert_eq!(
            Sha256::digest(capture_session().unwrap()),
            Sha256::digest(&saved)
        );
        assert!(!restored.should_turbo_warp());
        assert!(!restored.should_mute_audio());
        let _ = fn64_abi::teardown_and_reset_session();
        assert_eq!(boot(2, &archive), store.rom_digest);
        let changed = start();
        assert_warp(&changed, true);
        assert_eq!(fn64_abi::save_state::live_saves().0.unwrap()[0], 2);
        assert!(!store.state_path().exists());
        let _ = fn64_abi::teardown_and_reset_session();
    }

    #[cfg(fn64_runtime_rom)]
    #[test]
    fn quick_launch_soft_patch_and_mod_profile_isolate_by_effective_sha_and_invalidate_on_change() {
        use fn64_session::save_states::{ModProfileStatePolicy, SaveStatePolicy};
        use fn64_session::{PreparedRom, StartOptions};

        const ENTRY: u32 = 0x8000_0400;
        let mut base = vec![0u8; 0x2000];
        base[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        base[8..12].copy_from_slice(&ENTRY.to_be_bytes());
        base[0x1000..0x1004].copy_from_slice(&0x1000_ffff_u32.to_be_bytes());
        base[0x1004..0x1008].copy_from_slice(&0x2508_0001_u32.to_be_bytes());

        let base_img = fn64_rom_intake::normalize_rom_bytes(base).unwrap();
        let mut ips_v1 = Vec::from(&b"PATCH"[..]);
        ips_v1.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x04]);
        ips_v1.extend_from_slice(b"MOD1");
        ips_v1.extend_from_slice(b"EOF");
        let patched_v1 = fn64_rom_intake::apply_soft_patch_to_image(&base_img, &ips_v1).unwrap();
        let base_digest: [u8; 32] = Sha256::digest(&base_img.bytes).into();
        let v1_digest: [u8; 32] = Sha256::digest(&patched_v1.image.bytes).into();
        assert_ne!(base_digest, v1_digest);

        let (_root, paths) = profile();
        let base_store = QuickLaunchStore::new(&paths, base_digest);
        let v1_store = QuickLaunchStore::new(&paths, v1_digest);
        assert_ne!(base_store.state_path(), v1_store.state_path());

        let prepared = PreparedRom::from_boot_bank_for_test(
            patched_v1.image.bytes.clone(),
            0x1000,
            0x2000,
            ENTRY,
            Default::default(),
        )
        .with_patch_provenance(patched_v1.provenance);
        let installed = prepared.install();
        fn64_session::configure_interactive_observation();
        installed.start(StartOptions::default()).unwrap();
        assert!(fn64_abi::run_one_step());

        let policy_r1 = SaveStatePolicy::default().with_mod_profile(ModProfileStatePolicy {
            receipt_sha256: [0x11; 32],
            simulation_policy_sha256: [0x22; 32],
        });
        let policy_r2 = SaveStatePolicy::default().with_mod_profile(ModProfileStatePolicy {
            receipt_sha256: [0x33; 32],
            simulation_policy_sha256: [0x44; 32],
        });

        let mut session = QuickLaunchSession::start(true, false, false, &v1_store, &policy_r1);
        assert!(session.should_turbo_warp());
        let field = picture();
        for _ in 0..MIN_BOOT_FIELDS {
            assert!(fn64_abi::run_one_step());
            session
                .on_vi_field(&v1_store, &policy_r1, Some(&field), true)
                .unwrap();
        }
        assert_eq!(session.phase(), Ready);
        assert!(v1_store.state_path().exists());
        assert!(!base_store.state_path().exists());

        // Matching effective SHA + mod-profile policy restores immediately without warping.
        let restored = QuickLaunchSession::start(true, false, false, &v1_store, &policy_r1);
        assert_eq!(restored.phase(), Ready);
        assert!(!restored.should_turbo_warp());

        // Changing mod-profile receipt/policy (`R1 -> R2`) rejects & clears the stale snapshot.
        let invalidated = QuickLaunchSession::start(true, false, false, &v1_store, &policy_r2);
        assert!(invalidated.should_turbo_warp());
        assert!(!v1_store.state_path().exists());
        let _ = fn64_abi::teardown_and_reset_session();
    }
}
