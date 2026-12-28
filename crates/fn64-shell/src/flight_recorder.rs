//! Input Flight Recorder & deterministic bug-report bundle (`fn64.flight-recorder.v1`).
//!
//! Captures everything required to reproduce a session deterministically on a
//! fresh process without ever embedding ROM bytes:
//! - compiled title manifest & boot-context identity digests,
//! - typed simulation policy IDs (RDP retirement, audio, widescreen, declarative
//!   `Simulation`-scoped settings digest),
//! - optional boot-time cartridge save snapshot (in-memory bytes, never
//!   overwriting the replaying machine's local save file),
//! - ordinal-stamped `Simulation`-scoped setting changes,
//! - the authoritative `RecordingInputSource` poll log (`InputBundle`s),
//! - committed `SimulationStateDigest` checkpoints.

use fn64_runtime::{
    ContInput, ControllerPollOrdinal, ControllerPort, ControllerPortSet, InputBundle,
    InputRecording, NetplaySessionId, SimulationStateDigest,
};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// Offline frame-perfect MP4/WebM video exporter driven from flight bundles.
pub mod video;

pub const FLIGHT_RECORDER_SCHEMA_V1: &str = "fn64.flight-recorder.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightManifest {
    pub title_id: String,
    pub normalized_rom_sha256: String,
    pub boot_context_sha256: Option<String>,
    pub save_type: String,
    pub tv_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightPolicyIds {
    pub rdp_retirement_policy: String,
    pub audio_policy: String,
    pub simulation_settings_digest_sha256: String,
    pub widescreen_profile_id: Option<String>,
    /// Canonical SHA-256 of active simulation memory rules, omitted when no
    /// simulation-mutating rules are active (zero JSON delta).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_rules_digest_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrdinalStampedSimulationChange {
    pub poll_ordinal: u64,
    pub setting_key: String,
    pub value_repr: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPortInput {
    pub port: u8,
    pub button: u16,
    pub stick_x: i8,
    pub stick_y: i8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedPollEntry {
    pub poll_ordinal: u64,
    pub inputs: Vec<RecordedPortInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestCheckpoint {
    pub poll_ordinal: u64,
    pub digest_sha256_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightRecorderBundle {
    pub schema: String,
    pub manifest: FlightManifest,
    pub policies: FlightPolicyIds,
    pub boot_save_snapshot_hex: Option<String>,
    pub simulation_changes: Vec<OrdinalStampedSimulationChange>,
    pub session_id_hex: String,
    pub ports: Vec<u8>,
    pub initial_ordinal: u64,
    pub input_log: Vec<RecordedPollEntry>,
    pub state_digests: Vec<DigestCheckpoint>,
}

#[derive(Debug, thiserror::Error)]
pub enum FlightRecorderError {
    #[error("unsupported flight recorder schema `{0}` (expected `{FLIGHT_RECORDER_SCHEMA_V1}`)")]
    UnsupportedSchema(String),
    #[error("invalid hex in field `{field}`: {reason}")]
    InvalidHex { field: &'static str, reason: String },
    #[error("invalid controller port index {0} (expected 0..=3)")]
    InvalidPort(u8),
    #[error("flight recorder port set is empty")]
    EmptyPortSet,
    #[error("duplicate controller port {0} in flight recorder header")]
    DuplicateHeaderPort(u8),
    #[error("input bundle build failed at poll {poll_ordinal}: {reason}")]
    InvalidBundle { poll_ordinal: u64, reason: String },
    #[error("input recording append failed at poll {poll_ordinal}: {reason}")]
    RecordingOrder { poll_ordinal: u64, reason: String },
    #[error("flight recorder I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("flight recorder JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl FlightRecorderBundle {
    pub fn from_recording(
        manifest: FlightManifest,
        policies: FlightPolicyIds,
        boot_save_snapshot: Option<&[u8]>,
        simulation_changes: Vec<OrdinalStampedSimulationChange>,
        recording: &InputRecording,
        state_digests: Vec<DigestCheckpoint>,
    ) -> Self {
        let ports: Vec<u8> = recording
            .ports()
            .iter()
            .map(|p| p.index() as u8)
            .collect();

        let input_log: Vec<RecordedPollEntry> = recording
            .bundles()
            .iter()
            .map(|bundle| {
                let inputs = bundle
                    .ports()
                    .iter()
                    .map(|port| {
                        let pad = bundle
                            .input(port)
                            .expect("bundle port membership guarantees ContInput");
                        RecordedPortInput {
                            port: port.index() as u8,
                            button: pad.button,
                            stick_x: pad.stick_x,
                            stick_y: pad.stick_y,
                        }
                    })
                    .collect();
                RecordedPollEntry {
                    poll_ordinal: bundle.poll_ordinal().get(),
                    inputs,
                }
            })
            .collect();

        Self {
            schema: FLIGHT_RECORDER_SCHEMA_V1.to_owned(),
            manifest,
            policies,
            boot_save_snapshot_hex: boot_save_snapshot.map(encode_hex),
            simulation_changes,
            session_id_hex: encode_hex(recording.session().as_bytes()),
            ports,
            initial_ordinal: recording.first_ordinal().get(),
            input_log,
            state_digests,
        }
    }

    pub fn validate(&self) -> Result<(), FlightRecorderError> {
        if self.schema != FLIGHT_RECORDER_SCHEMA_V1 {
            return Err(FlightRecorderError::UnsupportedSchema(self.schema.clone()));
        }
        let _ = self.session_id()?;
        let _ = self.port_set()?;
        let _ = self.boot_save_snapshot()?;
        for cp in &self.state_digests {
            let _ = parse_digest_hex(&cp.digest_sha256_hex)?;
        }
        let _ = self.to_input_recording()?;
        Ok(())
    }

    pub fn session_id(&self) -> Result<NetplaySessionId, FlightRecorderError> {
        let bytes = decode_hex_exact::<16>(&self.session_id_hex, "session_id_hex")?;
        Ok(NetplaySessionId::from_bytes(bytes))
    }

    pub fn port_set(&self) -> Result<ControllerPortSet, FlightRecorderError> {
        if self.ports.is_empty() {
            return Err(FlightRecorderError::EmptyPortSet);
        }
        let mut set = ControllerPortSet::empty();
        for &raw in &self.ports {
            let port = port_from_u8(raw)?;
            if set.contains(port) {
                return Err(FlightRecorderError::DuplicateHeaderPort(raw));
            }
            set.insert(port);
        }
        Ok(set)
    }

    pub fn boot_save_snapshot(&self) -> Result<Option<Vec<u8>>, FlightRecorderError> {
        match self.boot_save_snapshot_hex.as_deref() {
            None => Ok(None),
            Some(hex) => Ok(Some(decode_hex(hex, "boot_save_snapshot_hex")?)),
        }
    }

    pub fn to_input_recording(&self) -> Result<InputRecording, FlightRecorderError> {
        if self.schema != FLIGHT_RECORDER_SCHEMA_V1 {
            return Err(FlightRecorderError::UnsupportedSchema(self.schema.clone()));
        }
        let session = self.session_id()?;
        let ports = self.port_set()?;
        let first = ControllerPollOrdinal::new(self.initial_ordinal);
        let mut recording = InputRecording::new(session, ports, first).map_err(|err| {
            FlightRecorderError::InvalidBundle {
                poll_ordinal: self.initial_ordinal,
                reason: err.to_string(),
            }
        })?;
        for entry in &self.input_log {
            let mut pairs = Vec::with_capacity(entry.inputs.len());
            for item in &entry.inputs {
                let port = port_from_u8(item.port)?;
                pairs.push((
                    port,
                    ContInput {
                        button: item.button,
                        stick_x: item.stick_x,
                        stick_y: item.stick_y,
                    },
                ));
            }
            let bundle = InputBundle::try_new(
                session,
                ControllerPollOrdinal::new(entry.poll_ordinal),
                pairs,
            )
            .map_err(|err| FlightRecorderError::InvalidBundle {
                poll_ordinal: entry.poll_ordinal,
                reason: err.to_string(),
            })?;
            recording.append(bundle).map_err(|err| {
                FlightRecorderError::RecordingOrder {
                    poll_ordinal: entry.poll_ordinal,
                    reason: err.to_string(),
                }
            })?;
        }
        Ok(recording)
    }

    pub fn write_json(&self, path: &Path) -> Result<(), FlightRecorderError> {
        self.validate()?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_string_pretty(self)?;
        let tmp_name = format!(
            ".{}.tmp.{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("flight-recorder"),
            std::process::id()
        );
        let tmp_path = path.with_file_name(tmp_name);
        std::fs::write(&tmp_path, payload.as_bytes())?;
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    pub fn read_json(path: &Path) -> Result<Self, FlightRecorderError> {
        let raw = std::fs::read_to_string(path)?;
        let bundle: Self = serde_json::from_str(&raw)?;
        bundle.validate()?;
        Ok(bundle)
    }
}

/// Live UI/session state for the opt-in Debug tab and `--record-flight`.
#[derive(Debug, Clone)]
pub struct FlightRecorderSession {
    manifest: FlightManifest,
    policies: FlightPolicyIds,
    boot_save_snapshot: Option<Vec<u8>>,
    recording_active: bool,
    recording: InputRecording,
    simulation_changes: Vec<OrdinalStampedSimulationChange>,
    state_digests: Vec<DigestCheckpoint>,
    export_dir: PathBuf,
    explicit_export_path: Option<PathBuf>,
    export_counter: u64,
    last_state_digest_hex: Option<String>,
    last_export_path: Option<String>,
    status_message: Option<String>,
}

impl FlightRecorderSession {
    pub fn new(
        manifest: FlightManifest,
        policies: FlightPolicyIds,
        boot_save_snapshot: Option<Vec<u8>>,
        session: NetplaySessionId,
        ports: ControllerPortSet,
        export_dir: PathBuf,
        explicit_export_path: Option<PathBuf>,
        start_recording: bool,
    ) -> Self {
        let recording = InputRecording::new(session, ports, ControllerPollOrdinal::ZERO)
            .expect("FlightRecorderSession requires at least one controller port");
        let status_message = if start_recording {
            Some("Flight recording armed from startup.".to_owned())
        } else {
            Some("Ready — start recording or capture a state digest.".to_owned())
        };
        Self {
            manifest,
            policies,
            boot_save_snapshot,
            recording_active: start_recording,
            recording,
            simulation_changes: Vec::new(),
            state_digests: Vec::new(),
            export_dir,
            explicit_export_path,
            export_counter: 0,
            last_state_digest_hex: None,
            last_export_path: None,
            status_message,
        }
    }

    pub fn is_recording(&self) -> bool {
        self.recording_active
    }

    pub fn recorded_polls(&self) -> u64 {
        self.recording.bundles().len() as u64
    }

    pub fn toggle_recording(&mut self) -> bool {
        self.recording_active = !self.recording_active;
        self.status_message = Some(if self.recording_active {
            "Flight recording started.".to_owned()
        } else {
            format!(
                "Flight recording paused ({} polls captured).",
                self.recorded_polls()
            )
        });
        self.recording_active
    }

    pub fn record_bundle(&mut self, bundle: InputBundle) -> Result<(), FlightRecorderError> {
        if !self.recording_active {
            return Ok(());
        }
        let poll_ordinal = bundle.poll_ordinal().get();
        self.recording
            .append(bundle)
            .map_err(|err| FlightRecorderError::RecordingOrder {
                poll_ordinal,
                reason: err.to_string(),
            })
    }

    pub fn record_simulation_change(
        &mut self,
        poll_ordinal: u64,
        setting_key: impl Into<String>,
        value_repr: impl Into<String>,
    ) {
        self.simulation_changes.push(OrdinalStampedSimulationChange {
            poll_ordinal,
            setting_key: setting_key.into(),
            value_repr: value_repr.into(),
        });
    }

    pub fn record_state_digest(&mut self, poll_ordinal: u64, digest: SimulationStateDigest) {
        let hex = encode_hex(digest.as_bytes());
        self.last_state_digest_hex = Some(hex.clone());
        self.state_digests.push(DigestCheckpoint {
            poll_ordinal,
            digest_sha256_hex: hex,
        });
        self.status_message = Some(format!(
            "Captured SimulationStateDigest at poll {poll_ordinal}."
        ));
    }

    pub fn set_status_message(&mut self, message: impl Into<String>) {
        self.status_message = Some(message.into());
    }

    pub fn build_bundle(&self) -> FlightRecorderBundle {
        FlightRecorderBundle::from_recording(
            self.manifest.clone(),
            self.policies.clone(),
            self.boot_save_snapshot.as_deref(),
            self.simulation_changes.clone(),
            &self.recording,
            self.state_digests.clone(),
        )
    }

    pub fn export_bundle(&mut self) -> Result<PathBuf, FlightRecorderError> {
        let path = if let Some(explicit) = self.explicit_export_path.clone() {
            explicit
        } else {
            self.export_counter += 1;
            self.export_dir.join(format!(
                "fn64-flight-{}-{}.json",
                self.manifest.title_id, self.export_counter
            ))
        };
        let bundle = self.build_bundle();
        bundle.write_json(&path)?;
        let display = path.display().to_string();
        self.last_export_path = Some(display.clone());
        self.status_message = Some(format!(
            "Exported flight bundle ({} polls, {} digests) to {display}",
            self.recorded_polls(),
            self.state_digests.len()
        ));
        Ok(path)
    }

    pub fn debug_snapshot<'a>(&'a self, active_renderer: &'a str) -> fn64_ui::DebugSnapshot<'a> {
        fn64_ui::DebugSnapshot {
            active_renderer,
            simulation_policy_digest_hex: Some(
                self.policies.simulation_settings_digest_sha256.as_str(),
            ),
            recording_active: self.recording_active,
            recorded_polls: self.recorded_polls(),
            last_state_digest_hex: self.last_state_digest_hex.as_deref(),
            last_export_path: self.last_export_path.as_deref(),
            status_message: self.status_message.as_deref(),
            ..fn64_ui::DebugSnapshot::default()
        }
    }
}

/// Snapshot crossed from `fn64-emu` to the window thread for the opt-in Debug tab.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DebugUiTelemetry {
    pub simulation_policy_digest_hex: Option<String>,
    pub recording_active: bool,
    pub recorded_polls: u64,
    pub last_state_digest_hex: Option<String>,
    pub last_export_path: Option<String>,
    pub status_message: Option<String>,
    pub texture_dump_enabled: bool,
    pub textures_dumped: u64,
    pub texture_overrides_indexed: usize,
    pub texture_dump_dir: Option<String>,
    pub rich_presence_details: Option<String>,
    pub rich_presence_state: Option<String>,
    pub rdram_watchers_count: usize,
    pub achievements_unlocked: usize,
}

impl DebugUiTelemetry {
    pub fn as_ui_snapshot<'a>(&'a self, active_renderer: &'a str) -> fn64_ui::DebugSnapshot<'a> {
        fn64_ui::DebugSnapshot {
            active_renderer,
            simulation_policy_digest_hex: self.simulation_policy_digest_hex.as_deref(),
            recording_active: self.recording_active,
            recorded_polls: self.recorded_polls,
            last_state_digest_hex: self.last_state_digest_hex.as_deref(),
            last_export_path: self.last_export_path.as_deref(),
            status_message: self.status_message.as_deref(),
            texture_dump_enabled: self.texture_dump_enabled,
            textures_dumped: self.textures_dumped,
            texture_overrides_indexed: self.texture_overrides_indexed,
            texture_dump_dir: self.texture_dump_dir.as_deref(),
            rich_presence_details: self.rich_presence_details.as_deref(),
            rich_presence_state: self.rich_presence_state.as_deref(),
            rdram_watchers_count: self.rdram_watchers_count,
            achievements_unlocked: self.achievements_unlocked,
        }
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub fn decode_hex(hex: &str, field: &'static str) -> Result<Vec<u8>, FlightRecorderError> {
    if !hex.len().is_multiple_of(2) {
        return Err(FlightRecorderError::InvalidHex {
            field,
            reason: format!("odd hex length {}", hex.len()),
        });
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0]).ok_or_else(|| FlightRecorderError::InvalidHex {
            field,
            reason: format!("non-hex byte 0x{:02x}", pair[0]),
        })?;
        let lo = hex_nibble(pair[1]).ok_or_else(|| FlightRecorderError::InvalidHex {
            field,
            reason: format!("non-hex byte 0x{:02x}", pair[1]),
        })?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn decode_hex_exact<const N: usize>(
    hex: &str,
    field: &'static str,
) -> Result<[u8; N], FlightRecorderError> {
    let raw = decode_hex(hex, field)?;
    raw.try_into().map_err(|v: Vec<u8>| FlightRecorderError::InvalidHex {
        field,
        reason: format!("expected {N} bytes, got {}", v.len()),
    })
}

pub fn parse_digest_hex(hex: &str) -> Result<SimulationStateDigest, FlightRecorderError> {
    let bytes = decode_hex_exact::<32>(hex, "digest_sha256_hex")?;
    Ok(SimulationStateDigest::from_bytes(bytes))
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn port_from_u8(index: u8) -> Result<ControllerPort, FlightRecorderError> {
    ControllerPort::ALL
        .get(usize::from(index))
        .copied()
        .ok_or(FlightRecorderError::InvalidPort(index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_abi::{
        advance_virtual_time, boot_thread0, configure_tv_type, next_device_deadline,
        osContGetReadData_recomp, osContInit_recomp, osContStartReadData_recomp,
        osCreateMesgQueue_recomp, osInitialize_recomp, osRecvMesg_recomp, osSetEventMesg_recomp,
        osViSetMode_recomp, osViSwapBuffer_recomp, run_one_step, set_controller_port_state,
        set_render_backend, sim_time, simulation_state_digest, AuthoritativeControllerInput,
        RecompContext,
    };
    use fn64_render::{RenderBackend, RenderConfig};
    use fn64_render_reference::ReferenceBackend;
    use fn64_runtime::{
        bounded_input_loopback, rdram::DEFAULT_RDRAM_SIZE, ControllerInputSource, InputPollRequest,
        InputSourceError, PortState, RdramAddr, RdramView, RdramViewMut, RecordingInputSource,
        ReplayInputSource, TvType,
    };
    use std::cell::{Cell, RefCell};
    use std::num::NonZeroUsize;
    use std::rc::Rc;

    const TEST_SESSION: NetplaySessionId = NetplaySessionId::from_bytes([
        0x46, 0x4E, 0x36, 0x34, 0x46, 0x4C, 0x49, 0x47, 0x48, 0x54, 0x56, 0x31, 0x00, 0x00, 0x00,
        0x01,
    ]);

    fn sample_manifest() -> FlightManifest {
        FlightManifest {
            title_id: "synthetic-flight-guest".to_owned(),
            normalized_rom_sha256: "a".repeat(64),
            boot_context_sha256: Some("b".repeat(64)),
            save_type: "sram-32k".to_owned(),
            tv_type: "ntsc".to_owned(),
        }
    }

    fn sample_policies() -> FlightPolicyIds {
        FlightPolicyIds {
            rdp_retirement_policy: "raw-dpc-deterministic-v1".to_owned(),
            audio_policy: "lle-deterministic-v1".to_owned(),
            simulation_settings_digest_sha256: "c".repeat(64),
            widescreen_profile_id: Some("synthetic".to_owned()),
            memory_rules_digest_sha256: None,
        }
    }

    #[test]
    fn flight_recorder_bundle_round_trips_manifest_policies_save_changes_inputs_and_digests() {
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]);
        let tmp = tempfile::tempdir().unwrap();
        let mut session = FlightRecorderSession::new(
            sample_manifest(),
            sample_policies(),
            Some(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            TEST_SESSION,
            ports,
            tmp.path().to_path_buf(),
            None,
            true,
        );

        for poll in 0..4u64 {
            let bundle = InputBundle::try_new(
                TEST_SESSION,
                ControllerPollOrdinal::new(poll),
                [
                    (
                        ControllerPort::PORT_1,
                        ContInput {
                            button: 0x8000 | (poll as u16),
                            stick_x: (poll as i8) * 10,
                            stick_y: -(poll as i8) * 5,
                        },
                    ),
                    (
                        ControllerPort::PORT_2,
                        ContInput {
                            button: 0x4000,
                            stick_x: -12,
                            stick_y: 24,
                        },
                    ),
                ],
            )
            .unwrap();
            session.record_bundle(bundle).unwrap();
            session.record_state_digest(
                poll,
                SimulationStateDigest::from_bytes([poll as u8; 32]),
            );
        }
        session.record_simulation_change(2, "camera", "widescreen");

        let path = session.export_bundle().unwrap();
        let loaded = FlightRecorderBundle::read_json(&path).unwrap();
        assert_eq!(loaded.schema, FLIGHT_RECORDER_SCHEMA_V1);
        assert_eq!(loaded.manifest, sample_manifest());
        assert_eq!(loaded.policies, sample_policies());
        assert_eq!(
            loaded.boot_save_snapshot().unwrap(),
            Some(vec![0xDE, 0xAD, 0xBE, 0xEF])
        );
        assert_eq!(loaded.simulation_changes.len(), 1);
        assert_eq!(loaded.simulation_changes[0].poll_ordinal, 2);
        assert_eq!(loaded.state_digests.len(), 4);

        let recording = loaded.to_input_recording().unwrap();
        assert_eq!(recording.bundles().len(), 4);
        assert_eq!(recording.session(), TEST_SESSION);
        assert_eq!(recording.ports(), ports);
    }

    #[test]
    fn flight_recorder_rejects_bad_schema_corrupt_hex_and_non_monotonic_ordinals() {
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let recording = InputRecording::new(TEST_SESSION, ports, ControllerPollOrdinal::ZERO).unwrap();
        let base = FlightRecorderBundle::from_recording(
            sample_manifest(),
            sample_policies(),
            None,
            Vec::new(),
            &recording,
            Vec::new(),
        );

        let mut bad_schema = base.clone();
        bad_schema.schema = "fn64.flight-recorder.v999".to_owned();
        assert!(matches!(
            bad_schema.validate(),
            Err(FlightRecorderError::UnsupportedSchema(_))
        ));

        let mut bad_hex = base.clone();
        bad_hex.session_id_hex = "zzzz".to_owned();
        assert!(matches!(
            bad_hex.validate(),
            Err(FlightRecorderError::InvalidHex { .. })
        ));

        let mut bad_order = base;
        bad_order.input_log.push(RecordedPollEntry {
            poll_ordinal: 3,
            inputs: vec![RecordedPortInput {
                port: 0,
                button: 0,
                stick_x: 0,
                stick_y: 0,
            }],
        });
        assert!(matches!(
            bad_order.validate(),
            Err(FlightRecorderError::RecordingOrder { .. })
        ));
    }

    // --- Fresh-process deterministic replay harness (content-free synthetic guest) ---

    const SYNTH_POLLS: u64 = 6;
    const SI_Q: u32 = 0x1000;
    const SI_B: u32 = 0x1100;
    const VI_Q: u32 = 0x1200;
    const VI_B: u32 = 0x1300;
    const CONT_STATUS: u32 = 0x1800;
    const CONT_PATTERN: u32 = 0x1880;
    const CONT_PADS: u32 = 0x1900;
    const VI_MODE: u32 = 0x1A00;
    const STATE_ADDR: u32 = 0x2000;
    const FB_ADDR: u32 = 0x10_0000;

    thread_local! {
        static SYNTH_DONE: Cell<u64> = const { Cell::new(0) };
        static SYNTH_SIM_CHANGE_AT: Cell<Option<u64>> = const { Cell::new(None) };
    }

    struct SharedRecordingSource<S>(Rc<RefCell<RecordingInputSource<S>>>);
    impl<S: ControllerInputSource> ControllerInputSource for SharedRecordingSource<S> {
        fn take_for_poll(&mut self, request: InputPollRequest) -> Result<InputBundle, InputSourceError> {
            self.0.borrow_mut().take_for_poll(request)
        }
    }

    fn kseg0(offset: u32) -> u64 {
        0xFFFF_FFFF_8000_0000u64 | u64::from(offset)
    }

    fn ctx0() -> RecompContext {
        unsafe { std::mem::zeroed() }
    }

    unsafe extern "C" fn flight_synth_guest(rdram: *mut u8, _ctx: *mut RecompContext) {
        let mut ctx = ctx0();
        osInitialize_recomp(rdram, &mut ctx);

        for (q, b) in [(SI_Q, SI_B), (VI_Q, VI_B)] {
            let mut c = ctx0();
            c.r4 = kseg0(q);
            c.r5 = kseg0(b);
            c.r6 = 4;
            osCreateMesgQueue_recomp(rdram, &mut c);
        }
        for (ev, q, msg) in [(5u32, SI_Q, 0x51u32), (fn64_runtime::executor::OS_EVENT_VI, VI_Q, 0x71)] {
            let mut c = ctx0();
            c.r4 = u64::from(ev);
            c.r5 = kseg0(q);
            c.r6 = u64::from(msg);
            osSetEventMesg_recomp(rdram, &mut c);
        }

        // Write NTSC LAN1 VI mode struct.
        {
            let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
            let mut view = RdramViewMut::from_storage(slice);
            let words: [(u32, u32); 15] = [
                (0x00, 2),
                (0x04, 0x0000_320E),
                (0x08, 32),
                (0x0C, 0x03E5_2239),
                (0x10, 0x0000_020D),
                (0x14, 0x0000_0C15),
                (0x18, 0x0C15_0C15),
                (0x1C, 0x006C_02EC),
                (0x20, 0x0000_0200),
                (0x24, 0),
                (0x28, 64),
                (0x2C, 0x0000_0400),
                (0x30, 0x0025_01FF),
                (0x34, 0x000E_0204),
                (0x38, 0x0000_0200),
            ];
            for (off, val) in words {
                view.write_u32(RdramAddr::from_offset(VI_MODE + off), val);
            }
        }
        let mut vi = ctx0();
        vi.r4 = kseg0(VI_MODE);
        osViSetMode_recomp(rdram, &mut vi);

        let mut init = ctx0();
        init.r4 = kseg0(SI_Q);
        init.r5 = kseg0(CONT_PATTERN);
        init.r6 = kseg0(CONT_STATUS);
        osContInit_recomp(rdram, &mut init);

        let change_at = SYNTH_SIM_CHANGE_AT.get();
        let mut acc = 0x2468_ACE1u32;
        for poll in 0..SYNTH_POLLS {
            let mut sr = ctx0();
            sr.r4 = kseg0(SI_Q);
            osContStartReadData_recomp(rdram, &mut sr);
            let mut recv = ctx0();
            recv.r4 = kseg0(SI_Q);
            recv.r6 = 1;
            osRecvMesg_recomp(rdram, &mut recv);

            let mut gr = ctx0();
            gr.r4 = kseg0(CONT_PADS);
            osContGetReadData_recomp(rdram, &mut gr);

            let pad_word = {
                let slice = std::slice::from_raw_parts(rdram, DEFAULT_RDRAM_SIZE);
                let view = RdramView::from_storage(slice);
                let b = u32::from(view.read_u16(RdramAddr::from_offset(CONT_PADS)));
                let x = u32::from(view.read_u8(RdramAddr::from_offset(CONT_PADS + 2)));
                let y = u32::from(view.read_u8(RdramAddr::from_offset(CONT_PADS + 3)));
                (b << 16) | (x << 8) | y
            };
            let sim_flag = u32::from(change_at.is_some_and(|at| poll >= at));
            acc = acc.wrapping_mul(1_664_525).wrapping_add(pad_word ^ (sim_flag << 24));
            {
                let slice = std::slice::from_raw_parts_mut(rdram, DEFAULT_RDRAM_SIZE);
                let mut view = RdramViewMut::from_storage(slice);
                view.write_u32(RdramAddr::from_offset(STATE_ADDR), acc);
                view.write_u32(RdramAddr::from_offset(STATE_ADDR + 4), poll as u32);
            }

            let mut swap = ctx0();
            swap.r4 = kseg0(FB_ADDR);
            osViSwapBuffer_recomp(rdram, &mut swap);

            SYNTH_DONE.set(poll + 1);
            let mut vi_recv = ctx0();
            vi_recv.r4 = kseg0(VI_Q);
            vi_recv.r6 = 1;
            osRecvMesg_recomp(rdram, &mut vi_recv);
        }
    }

    #[derive(Default, Debug, PartialEq, Eq)]
    struct SyntheticTrace {
        rdram: Vec<u64>,
        presents: Vec<u64>,
    }

    struct ReferencePixelBackend {
        inner: ReferenceBackend,
        frames: Rc<RefCell<Vec<u64>>>,
    }

    impl RenderBackend for ReferencePixelBackend {
        fn create(&mut self, cfg: &RenderConfig) -> Result<(), fn64_render::RenderError> {
            self.inner.create(cfg)
        }

        fn observe_non_rdp_write16(
            &mut self,
            write: fn64_render::NonRdpWrite16,
        ) -> fn64_render::NonRdpWrite16Disposition {
            self.inner.observe_non_rdp_write16(write)
        }

        fn process_task(
            &mut self,
            rdram: &mut [u8],
            rsp_memory: &mut fn64_runtime::RspMemory,
            task: &fn64_render::OsTask,
            output_addr: u32,
        ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
            self.inner
                .process_task(rdram, rsp_memory, task, output_addr)
        }

        fn present(
            &mut self,
            request: fn64_render::PresentRequest<'_>,
        ) -> Result<(), fn64_render::RenderError> {
            self.inner.present(request)?;
            let pixels = &self.inner.presented_framebuffer().unwrap().pixels;
            self.frames
                .borrow_mut()
                .push(fn64_boot_harness::field_replay::fnv1a_64(pixels));
            Ok(())
        }

        fn resize(&mut self, width: u32, height: u32) {
            self.inner.resize(width, height);
        }

        fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
            self.inner.supported_ucodes()
        }
    }

    impl fn64_render::RawDpcBackend for ReferencePixelBackend {}

    impl fn64_render::SettingsSink for ReferencePixelBackend {}

    fn execute_synthetic_flight(
        replay_bundle: Option<&FlightRecorderBundle>,
        boot_save: Option<&[u8]>,
        sim_change_at: Option<u64>,
        measure: bool,
    ) -> (
        Vec<DigestCheckpoint>,
        Option<FlightRecorderBundle>,
        SyntheticTrace,
    ) {
        let replay_cloned = replay_bundle.cloned();
        let save_cloned = boot_save.map(|s| s.to_vec());
        std::thread::spawn(move || {
            SYNTH_DONE.set(0);
            SYNTH_SIM_CHANGE_AT.set(sim_change_at);

            let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE].leak();
            // Seed deterministic boot-save bytes into a guest scratch slot so
            // boot_save_snapshot participates directly in RDRAM state digests.
            if let Some(save) = save_cloned.as_deref() {
                let mut view = RdramViewMut::from_storage(&mut rdram);
                view.write_logical_bytes(RdramAddr::from_offset(0x3000), save);
            }

            configure_tv_type(TvType::Ntsc);
            let frames = Rc::new(RefCell::new(Vec::new()));
            let mut backend = ReferencePixelBackend {
                inner: ReferenceBackend::new(),
                frames: frames.clone(),
            };
            backend.create(&RenderConfig::ntsc(32, 16)).unwrap();
            set_render_backend(Box::new(backend), rdram.len());
            set_controller_port_state(0, PortState::StandardControllerNoPak);
            for p in 1..4 {
                set_controller_port_state(p, PortState::Absent);
            }

            let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
            let mut recorder: Option<Rc<RefCell<RecordingInputSource<_>>>> = None;
            let gate = if let Some(bundle) = replay_cloned.as_ref() {
                let rec = bundle.to_input_recording().unwrap();
                AuthoritativeControllerInput::install(
                    Box::new(ReplayInputSource::new(rec)),
                    bundle.session_id().unwrap(),
                    bundle.port_set().unwrap(),
                    ControllerPollOrdinal::new(bundle.initial_ordinal),
                )
                .unwrap()
            } else {
                let (ingress, broker) = bounded_input_loopback(
                    TEST_SESSION,
                    ports,
                    NonZeroUsize::new(16).unwrap(),
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap();
                for poll in 0..SYNTH_POLLS {
                    let b = InputBundle::try_new(
                        TEST_SESSION,
                        ControllerPollOrdinal::new(poll),
                        [(
                            ControllerPort::PORT_1,
                            ContInput {
                                button: if poll % 2 == 0 { 0x8000 } else { 0x4000 },
                                stick_x: ((poll as i8) * 11).wrapping_sub(25),
                                stick_y: 40 - (poll as i8) * 7,
                            },
                        )],
                    )
                    .unwrap();
                    ingress.try_submit(b).unwrap();
                }
                let rec = Rc::new(RefCell::new(
                    RecordingInputSource::new(
                        broker,
                        TEST_SESSION,
                        ports,
                        ControllerPollOrdinal::ZERO,
                    )
                    .unwrap(),
                ));
                recorder = Some(Rc::clone(&rec));
                AuthoritativeControllerInput::install(
                    Box::new(SharedRecordingSource(rec)),
                    TEST_SESSION,
                    ports,
                    ControllerPollOrdinal::ZERO,
                )
                .unwrap()
            };

            unsafe {
                boot_thread0(rdram.as_mut_ptr(), rdram.len(), flight_synth_guest, 1, 10);
            }

            #[cfg(feature = "field-costs")]
            if measure {
                fn64_runtime::field_costs::begin(fn64_abi::thread_cpu_time);
            }
            let mut perf =
                measure.then(|| crate::perf::Recorder::new(crate::netplay::ExecutionLane::NativeOverlays, None));
            let mut wall = std::time::Instant::now();
            let mut field_start = perf.as_ref().map(|_| crate::perf::Snapshot::at(wall));
            let mut trace = Vec::new();
            let mut checkpoints = Vec::new();
            let mut captured = 0u64;
            for _ in 0..50_000 {
                if run_one_step() {
                    continue;
                }
                let done = SYNTH_DONE.get();
                if done > captured {
                    assert_eq!(
                        advance_virtual_time(sim_time()).controller_input_wait(),
                        None
                    );
                    if let Some(perf) = &mut perf {
                        perf.complete(
                            field_start.take(),
                            wall.elapsed(),
                            std::time::Duration::from_millis(17),
                            None,
                        );
                    }
                    trace.push(fn64_boot_harness::field_replay::fnv1a_64(&rdram));
                    let digest = simulation_state_digest().expect("state digest");
                    checkpoints.push(DigestCheckpoint {
                        poll_ordinal: done - 1,
                        digest_sha256_hex: encode_hex(digest.as_bytes()),
                    });
                    wall = std::time::Instant::now();
                    field_start = perf.as_ref().map(|_| crate::perf::Snapshot::at(wall));
                    captured = done;
                    if captured == SYNTH_POLLS {
                        if let Some(vi_deadline) = fn64_abi::next_vi_deadline() {
                            assert_eq!(
                                advance_virtual_time(vi_deadline).controller_input_wait(),
                                None
                            );
                        }
                        while run_one_step() {}
                        break;
                    }
                }
                let deadline = next_device_deadline().expect("next device deadline");
                assert_eq!(
                    advance_virtual_time(deadline).controller_input_wait(),
                    None
                );
            }
            assert_eq!(captured, SYNTH_POLLS);
            #[cfg(feature = "field-costs")]
            if measure {
                fn64_runtime::field_costs::finish();
            }
            drop(gate);

            let out_bundle = recorder.map(|rc| {
                let mut changes = Vec::new();
                if let Some(at) = sim_change_at {
                    changes.push(OrdinalStampedSimulationChange {
                        poll_ordinal: at,
                        setting_key: "camera".to_owned(),
                        value_repr: "widescreen".to_owned(),
                    });
                }
                FlightRecorderBundle::from_recording(
                    sample_manifest(),
                    sample_policies(),
                    save_cloned.as_deref(),
                    changes,
                    rc.borrow().recording(),
                    checkpoints.clone(),
                )
            });
            let presents = frames.take();
            (
                checkpoints,
                out_bundle,
                SyntheticTrace {
                    rdram: trace,
                    presents,
                },
            )
        })
        .join()
        .expect("synthetic flight thread panicked")
    }

    #[test]
    fn perf_preserves_synthetic_field_trace() {
        let (off, _, trace) = execute_synthetic_flight(None, None, None, false);
        let (on, _, measured) = execute_synthetic_flight(None, None, None, true);
        assert_eq!(on, off);
        assert_eq!(measured, trace);
        assert_eq!(trace.rdram.len(), SYNTH_POLLS as usize);
        assert!(!trace.presents.is_empty());
        assert!(trace.rdram.windows(2).any(|w| w[0] != w[1]));
    }

    #[test]
    fn flight_recorder_replays_deterministically_on_a_fresh_os_process() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle_path = tmp.path().join("flight-replay.json");
        let boot_save = [0x12u8, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0];

        let (recorded_checkpoints, bundle, _) =
            execute_synthetic_flight(None, Some(&boot_save), Some(3), false);
        let bundle = bundle.expect("recorded bundle");
        bundle.write_json(&bundle_path).unwrap();

        // Spawn a brand-new OS process to prove zero shared in-memory state
        // between recording and replay.
        let _forks = crate::hold_test_forks();
        let exe = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("flight_recorder::tests::fresh_process_flight_replay_worker")
            .arg("--ignored")
            .arg("--nocapture")
            .env("FLIGHT_REPLAY_BUNDLE_PATH", &bundle_path)
            .output()
            .expect("spawn fresh replay worker process");

        assert!(
            output.status.success(),
            "fresh-process replay failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(recorded_checkpoints.len(), SYNTH_POLLS as usize);
    }

    #[test]
    #[ignore = "invoked as a child process by flight_recorder_replays_deterministically_on_a_fresh_os_process"]
    fn fresh_process_flight_replay_worker() {
        let path = PathBuf::from(
            std::env::var_os("FLIGHT_REPLAY_BUNDLE_PATH")
                .expect("FLIGHT_REPLAY_BUNDLE_PATH must be set by parent test"),
        );
        let bundle = FlightRecorderBundle::read_json(&path).expect("load flight bundle");
        let boot_save = bundle.boot_save_snapshot().expect("decode boot save");
        let sim_change_at = bundle
            .simulation_changes
            .iter()
            .find(|c| c.setting_key == "camera" && c.value_repr == "widescreen")
            .map(|c| c.poll_ordinal);
        let (replayed_checkpoints, _, _) =
            execute_synthetic_flight(Some(&bundle), boot_save.as_deref(), sim_change_at, false);
        assert_eq!(
            replayed_checkpoints, bundle.state_digests,
            "fresh-process replay diverged from recorded SimulationStateDigest checkpoints"
        );
    }

    #[test]
    fn flight_policy_ids_omit_memory_rules_digest_when_inactive_and_round_trip_when_active() {
        let inactive = sample_policies();
        let inactive_json = serde_json::to_string(&inactive).expect("serialize inactive");
        assert!(
            !inactive_json.contains("memory_rules_digest_sha256"),
            "inactive memory rules must produce zero JSON delta: {inactive_json}"
        );
        let decoded_inactive: FlightPolicyIds =
            serde_json::from_str(&inactive_json).expect("deserialize legacy shape");
        assert_eq!(decoded_inactive, inactive);

        let mut active = sample_policies();
        active.memory_rules_digest_sha256 = Some("d".repeat(64));
        let active_json = serde_json::to_string(&active).expect("serialize active");
        assert!(active_json.contains("memory_rules_digest_sha256"));
        let decoded_active: FlightPolicyIds =
            serde_json::from_str(&active_json).expect("deserialize active");
        assert_eq!(decoded_active, active);
    }
}
