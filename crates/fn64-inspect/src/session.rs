//! Live and replayable inspection session abstractions for `fn64-inspect`.
//!
//! [`InspectSessionBackend`] exposes read-only guest RDRAM, display-list roots,
//! append-only recorded call/projection traces, symbol metadata, and controlled
//! frame stepping + controller input injection. Agents can never mutate guest
//! RDRAM directly through this boundary.

use crate::census::{
    compute_call_census, diff_call_census, CallCensusDiffReport, CallCensusOptions,
    CallCensusReport, CallEventRecord, SymbolEntry,
};
use crate::diff::{
    diff_named_watches, diff_rdram_snapshots, read_rdram_region, validate_rdram_layout_len,
    DiffPredicate, NamedWatch, RdramDiffOutcome, RdramDiffQuery, RdramDiffReport, RdramReadReport,
    ScanValueType, WatchRole, WatchSnapshotDiffReport, DEFAULT_DIFF_LIMIT, MAX_CANDIDATE_SET_LEN,
};
use crate::profile::{draft_title_profile, TitleProfileDraft};
use crate::{
    dump_display_list, dump_tmem_textures, encode_hex, hex32, parse_u32_hex_or_dec,
    physical_offset, scan_hooks, DlDumpReport, DlMode, InspectError, ProjectionCallRecord,
    RdramLayout, ScanHooksReport, TmemDumpReport,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const LIVE_SNAPSHOT_ID: &str = "live";
pub const DEFAULT_MAX_SNAPSHOTS: usize = 32;
pub const DEFAULT_MAX_WATCHES: usize = 64;
pub const DEFAULT_MAX_CANDIDATE_SETS: usize = 16;
pub const MAX_STEP_FRAMES: u32 = 3_600;
pub const MAX_LIVE_STEP_FRAMES: u32 = 32;
pub const SESSION_BUNDLE_SCHEMA_V1: &str = "fn64.inspect.session-bundle.v1";

/// Controller state injected by an agent on one N64 controller port (0..4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InspectPadInput {
    #[serde(default)]
    pub buttons: u16,
    #[serde(default)]
    pub stick_x: i8,
    #[serde(default)]
    pub stick_y: i8,
}

/// Live session status summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub title_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rom_sha256_hex: Option<String>,
    pub layout: RdramLayout,
    pub rdram_len: usize,
    pub frame: u64,
    pub steppable: bool,
    pub input_driven: bool,
    pub display_list_roots_hex: Vec<String>,
    pub call_events_recorded: usize,
    pub projection_calls_recorded: usize,
    pub symbols_loaded: usize,
    pub snapshot_count: usize,
    pub watch_count: usize,
    pub candidate_set_count: usize,
}

/// Read-only guest memory + stepping contract implemented by live hosts,
/// scripted test guests, and static snapshot loaders.
///
/// # Append-only trace invariant
/// `call_events()` and `projection_calls()` MUST be append-only across the
/// lifetime of a session. [`InspectSession`] records slice watermarks when
/// snapshots are captured and fails loudly with
/// [`InspectError::TraceTruncated`] if a backend ever shrinks either trace.
pub trait InspectSessionBackend: Send {
    fn title_id(&self) -> &str;
    fn rom_sha256_hex(&self) -> Option<&str>;
    fn layout(&self) -> RdramLayout;
    fn frame(&self) -> u64;
    fn steppable(&self) -> bool;
    fn input_driven(&self) -> bool;
    fn rdram(&self) -> &[u8];
    fn display_list_roots(&self) -> Vec<u32>;
    /// Append-only projection call records observed so far.
    fn projection_calls(&self) -> &[ProjectionCallRecord];
    /// Append-only function call events observed so far.
    fn call_events(&self) -> &[CallEventRecord];
    fn symbols(&self) -> &[SymbolEntry];
    fn set_pad_input(&mut self, port: u8, input: InspectPadInput) -> Result<(), InspectError>;
    fn step_frames(&mut self, frames: u32) -> Result<(), InspectError>;
}

/// Read-only single-snapshot backend used by `fn64-inspect serve --rdram ...`.
///
/// Traps loudly with [`InspectError::SessionNotSteppable`] if an agent tries to
/// step frames or inject controller input on a static snapshot.
pub struct StaticSnapshotBackend {
    title_id: String,
    rom_sha256_hex: Option<String>,
    layout: RdramLayout,
    rdram: Vec<u8>,
    dl_roots: Vec<u32>,
    projection_calls: Vec<ProjectionCallRecord>,
    call_events: Vec<CallEventRecord>,
    symbols: Vec<SymbolEntry>,
}

impl StaticSnapshotBackend {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        title_id: impl Into<String>,
        rom_sha256_hex: Option<String>,
        layout: RdramLayout,
        rdram: Vec<u8>,
        dl_roots: Vec<u32>,
        projection_calls: Vec<ProjectionCallRecord>,
        call_events: Vec<CallEventRecord>,
        symbols: Vec<SymbolEntry>,
    ) -> Result<Self, InspectError> {
        validate_rdram_layout_len(&rdram, layout)?;
        Ok(Self {
            title_id: title_id.into(),
            rom_sha256_hex,
            layout,
            rdram,
            dl_roots,
            projection_calls,
            call_events,
            symbols,
        })
    }
}

impl InspectSessionBackend for StaticSnapshotBackend {
    fn title_id(&self) -> &str {
        &self.title_id
    }

    fn rom_sha256_hex(&self) -> Option<&str> {
        self.rom_sha256_hex.as_deref()
    }

    fn layout(&self) -> RdramLayout {
        self.layout
    }

    fn frame(&self) -> u64 {
        0
    }

    fn steppable(&self) -> bool {
        false
    }

    fn input_driven(&self) -> bool {
        false
    }

    fn rdram(&self) -> &[u8] {
        &self.rdram
    }

    fn display_list_roots(&self) -> Vec<u32> {
        self.dl_roots.clone()
    }

    fn projection_calls(&self) -> &[ProjectionCallRecord] {
        &self.projection_calls
    }

    fn call_events(&self) -> &[CallEventRecord] {
        &self.call_events
    }

    fn symbols(&self) -> &[SymbolEntry] {
        &self.symbols
    }

    fn set_pad_input(&mut self, _port: u8, _input: InspectPadInput) -> Result<(), InspectError> {
        Err(InspectError::SessionNotSteppable(
            "cannot inject pad input on a static RDRAM snapshot session".to_owned(),
        ))
    }

    fn step_frames(&mut self, _frames: u32) -> Result<(), InspectError> {
        Err(InspectError::SessionNotSteppable(
            "cannot step frames on a static RDRAM snapshot session".to_owned(),
        ))
    }
}

/// Mutable state passed to a live/scripted guest step function inside
/// [`LiveSessionBackend`].
///
/// `projection_calls` and `call_events` must be treated as append-only;
/// a frame commits only after its callback succeeds and both trace prefixes
/// and the RDRAM extent have been validated.
#[derive(Clone)]
pub struct LiveGuestState {
    pub rdram: Vec<u8>,
    pub dl_roots: Vec<u32>,
    pub projection_calls: Vec<ProjectionCallRecord>,
    pub call_events: Vec<CallEventRecord>,
    pub symbols: Vec<SymbolEntry>,
}

type StepFn = Box<
    dyn FnMut(u64, &[InspectPadInput; 4], &mut LiveGuestState) -> Result<(), InspectError> + Send,
>;

/// Steppable in-process session backend driven by a host simulation callback
/// (for live host integration or deterministic synthetic test guests).
/// Callbacks must stage every retry-sensitive effect in the supplied
/// [`LiveGuestState`]. A failed frame discards its staged state. Changes to
/// captured host counters, external devices, or files survive a retry.
pub struct LiveSessionBackend {
    title_id: String,
    rom_sha256_hex: Option<String>,
    layout: RdramLayout,
    frame: u64,
    pads: [InspectPadInput; 4],
    state: LiveGuestState,
    step_fn: StepFn,
}

impl LiveSessionBackend {
    pub fn new<F>(
        title_id: impl Into<String>,
        rom_sha256_hex: Option<String>,
        layout: RdramLayout,
        initial_state: LiveGuestState,
        step_fn: F,
    ) -> Result<Self, InspectError>
    where
        F: FnMut(u64, &[InspectPadInput; 4], &mut LiveGuestState) -> Result<(), InspectError>
            + Send
            + 'static,
    {
        validate_rdram_layout_len(&initial_state.rdram, layout)?;
        Ok(Self {
            title_id: title_id.into(),
            rom_sha256_hex,
            layout,
            frame: 0,
            pads: [InspectPadInput::default(); 4],
            state: initial_state,
            step_fn: Box::new(step_fn),
        })
    }
}

impl InspectSessionBackend for LiveSessionBackend {
    fn title_id(&self) -> &str {
        &self.title_id
    }

    fn rom_sha256_hex(&self) -> Option<&str> {
        self.rom_sha256_hex.as_deref()
    }

    fn layout(&self) -> RdramLayout {
        self.layout
    }

    fn frame(&self) -> u64 {
        self.frame
    }

    fn steppable(&self) -> bool {
        true
    }

    fn input_driven(&self) -> bool {
        true
    }

    fn rdram(&self) -> &[u8] {
        &self.state.rdram
    }

    fn display_list_roots(&self) -> Vec<u32> {
        self.state.dl_roots.clone()
    }

    fn projection_calls(&self) -> &[ProjectionCallRecord] {
        &self.state.projection_calls
    }

    fn call_events(&self) -> &[CallEventRecord] {
        &self.state.call_events
    }

    fn symbols(&self) -> &[SymbolEntry] {
        &self.state.symbols
    }

    fn set_pad_input(&mut self, port: u8, input: InspectPadInput) -> Result<(), InspectError> {
        if port >= 4 {
            return Err(InspectError::InvalidArgument(format!(
                "controller port {port} out of range (expected 0..4)"
            )));
        }
        self.pads[port as usize] = input;
        Ok(())
    }

    fn step_frames(&mut self, frames: u32) -> Result<(), InspectError> {
        if frames == 0 || frames > MAX_LIVE_STEP_FRAMES {
            return Err(InspectError::InvalidArgument(format!(
                "step_frames count {frames} must be in 1..={MAX_LIVE_STEP_FRAMES}"
            )));
        }
        for completed in 0..frames {
            let next_frame = self.frame.checked_add(1).ok_or_else(|| {
                InspectError::InvalidArgument(format!(
                    "guest frame counter overflowed u64 after advancing {completed} frame(s) (now at frame {})",
                    self.frame
                ))
            })?;
            let mut next = self.state.clone();
            if let Err(err) = (self.step_fn)(next_frame, &self.pads, &mut next) {
                return Err(InspectError::InvalidArgument(format!(
                    "step_frames failed on frame {next_frame} after advancing {completed} frame(s) (session remains at frame {}): {err}",
                    self.frame
                )));
            }
            if let Err(err) = validate_rdram_layout_len(&next.rdram, self.layout) {
                return Err(InspectError::InvalidArgument(format!(
                    "step_frames left invalid RDRAM length on frame {next_frame} after advancing {completed} frame(s): {err}"
                )));
            }
            if !next.call_events.starts_with(&self.state.call_events)
                || !next
                    .projection_calls
                    .starts_with(&self.state.projection_calls)
            {
                return Err(InspectError::InvalidArgument(format!(
                    "step_frames violated the append-only trace invariant on frame {next_frame} after advancing {completed} frame(s)"
                )));
            }
            self.state = next;
            self.frame = next_frame;
        }
        Ok(())
    }
}

/// On-disk multi-frame session bundle (`fn64.inspect.session-bundle.v1`) so
/// `fn64-inspect serve --session <bundle.json>` can step through recorded
/// multi-frame RDRAM captures and traces over stdio MCP/JSON-RPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBundleFrame {
    pub frame: u64,
    pub rdram_path: String,
    #[serde(default)]
    pub dl_roots: Vec<String>,
    #[serde(default)]
    pub call_events: Vec<CallEventRecord>,
    #[serde(default)]
    pub projection_calls: Vec<ProjectionCallRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionBundleManifest {
    pub schema: String,
    pub title_id: String,
    #[serde(default)]
    pub rom_sha256_hex: Option<String>,
    #[serde(default)]
    pub layout: RdramLayout,
    #[serde(default)]
    pub symbols: Vec<SymbolEntry>,
    pub frames: Vec<SessionBundleFrame>,
}

struct LoadedBundleFrame {
    frame: u64,
    rdram: Vec<u8>,
    dl_roots: Vec<u32>,
    call_events: Vec<CallEventRecord>,
    projection_calls: Vec<ProjectionCallRecord>,
}

/// Steppable session backend backed by a [`SessionBundleManifest`].
///
/// Frame numbers in the bundle must be strictly ascending. Stepping advances
/// by bundle entries (1 step = next recorded frame entry).
pub struct BundleSessionBackend {
    title_id: String,
    rom_sha256_hex: Option<String>,
    layout: RdramLayout,
    symbols: Vec<SymbolEntry>,
    frames: Vec<LoadedBundleFrame>,
    cursor: usize,
    accumulated_calls: Vec<CallEventRecord>,
    accumulated_projections: Vec<ProjectionCallRecord>,
}

impl BundleSessionBackend {
    pub fn from_file(manifest_path: &Path) -> Result<Self, InspectError> {
        let raw = std::fs::read_to_string(manifest_path)?;
        let manifest: SessionBundleManifest = serde_json::from_str(&raw)?;
        if manifest.schema != SESSION_BUNDLE_SCHEMA_V1 {
            return Err(InspectError::InvalidArgument(format!(
                "unsupported session bundle schema `{}` (expected `{SESSION_BUNDLE_SCHEMA_V1}`)",
                manifest.schema
            )));
        }
        if manifest.frames.is_empty() {
            return Err(InspectError::InvalidArgument(
                "session bundle must contain at least one frame".to_owned(),
            ));
        }

        let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
        let mut loaded = Vec::with_capacity(manifest.frames.len());
        let mut expected_rdram_len = None;
        let mut prev_frame: Option<u64> = None;

        for entry in manifest.frames {
            if let Some(prev) = prev_frame {
                if entry.frame <= prev {
                    return Err(InspectError::InvalidArgument(format!(
                        "session bundle frame numbers must be strictly increasing (got {} after {})",
                        entry.frame, prev
                    )));
                }
            }
            prev_frame = Some(entry.frame);

            let rdram_path = Path::new(&entry.rdram_path);
            let resolved = if rdram_path.is_absolute() {
                rdram_path.to_path_buf()
            } else {
                base_dir.join(rdram_path)
            };
            let rdram = std::fs::read(&resolved)?;
            validate_rdram_layout_len(&rdram, manifest.layout)?;
            match expected_rdram_len {
                None => expected_rdram_len = Some(rdram.len()),
                Some(len) if len != rdram.len() => {
                    return Err(InspectError::InvalidArgument(format!(
                        "bundle frame {} RDRAM length {} differs from frame 0 length {}",
                        entry.frame,
                        rdram.len(),
                        len
                    )));
                }
                Some(_) => {}
            }
            let dl_roots = entry
                .dl_roots
                .iter()
                .map(|s| parse_u32_hex_or_dec(s))
                .collect::<Result<Vec<_>, _>>()?;
            loaded.push(LoadedBundleFrame {
                frame: entry.frame,
                rdram,
                dl_roots,
                call_events: entry.call_events,
                projection_calls: entry.projection_calls,
            });
        }

        let accumulated_calls = loaded[0].call_events.clone();
        let accumulated_projections = loaded[0].projection_calls.clone();

        Ok(Self {
            title_id: manifest.title_id,
            rom_sha256_hex: manifest.rom_sha256_hex,
            layout: manifest.layout,
            symbols: manifest.symbols,
            frames: loaded,
            cursor: 0,
            accumulated_calls,
            accumulated_projections,
        })
    }
}

impl InspectSessionBackend for BundleSessionBackend {
    fn title_id(&self) -> &str {
        &self.title_id
    }

    fn rom_sha256_hex(&self) -> Option<&str> {
        self.rom_sha256_hex.as_deref()
    }

    fn layout(&self) -> RdramLayout {
        self.layout
    }

    fn frame(&self) -> u64 {
        self.frames[self.cursor].frame
    }

    fn steppable(&self) -> bool {
        true
    }

    fn input_driven(&self) -> bool {
        false
    }

    fn rdram(&self) -> &[u8] {
        &self.frames[self.cursor].rdram
    }

    fn display_list_roots(&self) -> Vec<u32> {
        self.frames[self.cursor].dl_roots.clone()
    }

    fn projection_calls(&self) -> &[ProjectionCallRecord] {
        &self.accumulated_projections
    }

    fn call_events(&self) -> &[CallEventRecord] {
        &self.accumulated_calls
    }

    fn symbols(&self) -> &[SymbolEntry] {
        &self.symbols
    }

    fn set_pad_input(&mut self, _port: u8, _input: InspectPadInput) -> Result<(), InspectError> {
        Err(InspectError::SessionNotSteppable(
            "recorded session bundles have fixed frames and do not accept live pad injection"
                .to_owned(),
        ))
    }

    fn step_frames(&mut self, frames: u32) -> Result<(), InspectError> {
        if frames == 0 || frames > MAX_STEP_FRAMES {
            return Err(InspectError::InvalidArgument(format!(
                "step_frames count {frames} must be in 1..={MAX_STEP_FRAMES}"
            )));
        }
        let target = self.cursor.saturating_add(frames as usize);
        if target >= self.frames.len() {
            return Err(InspectError::InvalidArgument(format!(
                "cannot step {frames} bundle entry/entries from index {} (bundle has {} entries)",
                self.cursor,
                self.frames.len()
            )));
        }
        for idx in (self.cursor + 1)..=target {
            self.accumulated_calls
                .extend(self.frames[idx].call_events.iter().cloned());
            self.accumulated_projections
                .extend(self.frames[idx].projection_calls.iter().cloned());
        }
        self.cursor = target;
        Ok(())
    }
}

/// Metadata for a captured named RDRAM + trace-watermark snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub id: String,
    pub frame: u64,
    pub byte_len: usize,
    pub sha256_hex: String,
    pub call_event_index: usize,
    pub projection_call_index: usize,
}

/// Metadata for a stored interactive diff candidate address set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSetSummary {
    pub id: String,
    pub value_type: ScanValueType,
    pub count: usize,
    pub truncated: bool,
}

struct CapturedSnapshot {
    summary: SnapshotSummary,
    rdram: Vec<u8>,
    dl_roots: Vec<u32>,
}

struct CandidateSet {
    value_type: ScanValueType,
    addrs: Vec<u32>,
    truncated: bool,
}

/// Stateful interactive inspection session orchestrating snapshots, RDRAM
/// diffing, live watches, call census, hook scanning, and `TitlePlugin` profile
/// synthesis.
pub struct InspectSession {
    backend: Box<dyn InspectSessionBackend>,
    snapshots: BTreeMap<String, CapturedSnapshot>,
    candidate_sets: BTreeMap<String, CandidateSet>,
    watches: BTreeMap<String, NamedWatch>,
    max_snapshots: usize,
    max_watches: usize,
    max_candidate_sets: usize,
}

impl InspectSession {
    pub fn new(backend: Box<dyn InspectSessionBackend>) -> Self {
        Self {
            backend,
            snapshots: BTreeMap::new(),
            candidate_sets: BTreeMap::new(),
            watches: BTreeMap::new(),
            max_snapshots: DEFAULT_MAX_SNAPSHOTS,
            max_watches: DEFAULT_MAX_WATCHES,
            max_candidate_sets: DEFAULT_MAX_CANDIDATE_SETS,
        }
    }

    pub fn with_max_snapshots(mut self, max_snapshots: usize) -> Self {
        assert!(max_snapshots >= 1, "max_snapshots must be >= 1");
        self.max_snapshots = max_snapshots;
        self
    }

    pub fn with_max_watches(mut self, max_watches: usize) -> Self {
        assert!(max_watches >= 1, "max_watches must be >= 1");
        self.max_watches = max_watches;
        self
    }

    pub fn with_max_candidate_sets(mut self, max_candidate_sets: usize) -> Self {
        assert!(max_candidate_sets >= 1, "max_candidate_sets must be >= 1");
        self.max_candidate_sets = max_candidate_sets;
        self
    }

    pub(crate) fn frame(&self) -> u64 {
        self.backend.frame()
    }

    pub fn status(&self) -> SessionStatus {
        SessionStatus {
            title_id: self.backend.title_id().to_owned(),
            rom_sha256_hex: self.backend.rom_sha256_hex().map(str::to_owned),
            layout: self.backend.layout(),
            rdram_len: self.backend.rdram().len(),
            frame: self.backend.frame(),
            steppable: self.backend.steppable(),
            input_driven: self.backend.input_driven(),
            display_list_roots_hex: self
                .backend
                .display_list_roots()
                .into_iter()
                .map(hex32)
                .collect(),
            call_events_recorded: self.backend.call_events().len(),
            projection_calls_recorded: self.backend.projection_calls().len(),
            symbols_loaded: self.backend.symbols().len(),
            snapshot_count: self.snapshots.len(),
            watch_count: self.watches.len(),
            candidate_set_count: self.candidate_sets.len(),
        }
    }

    pub fn set_pad_input(&mut self, port: u8, input: InspectPadInput) -> Result<(), InspectError> {
        self.backend.set_pad_input(port, input)
    }

    pub fn step_frames(
        &mut self,
        frames: u32,
        capture_snapshot_id: Option<&str>,
        overwrite_snapshot: bool,
    ) -> Result<(SessionStatus, Option<SnapshotSummary>), InspectError> {
        let (_, snapshot) =
            self.step_and_capture(frames, capture_snapshot_id, overwrite_snapshot)?;
        Ok((self.status(), snapshot))
    }

    pub(crate) fn step_and_capture(
        &mut self,
        frames: u32,
        capture_snapshot_id: Option<&str>,
        overwrite_snapshot: bool,
    ) -> Result<(u64, Option<SnapshotSummary>), InspectError> {
        if let Some(id) = capture_snapshot_id {
            self.validate_new_snapshot_id(id, overwrite_snapshot)?;
        }
        self.backend.step_frames(frames)?;
        let snapshot = match capture_snapshot_id {
            Some(id) => Some(self.capture_snapshot(id, overwrite_snapshot)?),
            None => None,
        };
        Ok((self.backend.frame(), snapshot))
    }

    fn validate_new_snapshot_id(&self, id: &str, overwrite: bool) -> Result<(), InspectError> {
        let trimmed = id.trim();
        if trimmed.is_empty() || trimmed == LIVE_SNAPSHOT_ID {
            return Err(InspectError::InvalidSnapshotId(id.to_owned()));
        }
        let exists = self.snapshots.contains_key(trimmed);
        if exists && !overwrite {
            return Err(InspectError::DuplicateSnapshotId(trimmed.to_owned()));
        }
        if !exists && self.snapshots.len() >= self.max_snapshots {
            return Err(InspectError::SnapshotLimitExceeded {
                limit: self.max_snapshots,
            });
        }
        Ok(())
    }

    pub fn capture_snapshot(
        &mut self,
        id: &str,
        overwrite: bool,
    ) -> Result<SnapshotSummary, InspectError> {
        self.validate_new_snapshot_id(id, overwrite)?;
        let trimmed = id.trim().to_owned();
        let live = self.backend.rdram();
        validate_rdram_layout_len(live, self.backend.layout())?;
        let rdram = live.to_vec();
        let sha256_hex = encode_hex(&Sha256::digest(&rdram));
        let summary = SnapshotSummary {
            id: trimmed.clone(),
            frame: self.backend.frame(),
            byte_len: rdram.len(),
            sha256_hex,
            call_event_index: self.backend.call_events().len(),
            projection_call_index: self.backend.projection_calls().len(),
        };
        self.snapshots.insert(
            trimmed,
            CapturedSnapshot {
                summary: summary.clone(),
                rdram,
                dl_roots: self.backend.display_list_roots(),
            },
        );
        Ok(summary)
    }

    pub fn list_snapshots(&self) -> Vec<SnapshotSummary> {
        self.snapshots.values().map(|s| s.summary.clone()).collect()
    }

    pub fn drop_snapshot(&mut self, id: &str) -> Result<SnapshotSummary, InspectError> {
        let key = id.trim();
        self.snapshots
            .remove(key)
            .map(|s| s.summary)
            .ok_or_else(|| InspectError::UnknownSnapshot(key.to_owned()))
    }

    pub fn list_candidate_sets(&self) -> Vec<CandidateSetSummary> {
        self.candidate_sets
            .iter()
            .map(|(id, set)| CandidateSetSummary {
                id: id.clone(),
                value_type: set.value_type,
                count: set.addrs.len(),
                truncated: set.truncated,
            })
            .collect()
    }

    pub fn drop_candidate_set(&mut self, id: &str) -> Result<CandidateSetSummary, InspectError> {
        let key = id.trim();
        self.candidate_sets
            .remove(key)
            .map(|set| CandidateSetSummary {
                id: key.to_owned(),
                value_type: set.value_type,
                count: set.addrs.len(),
                truncated: set.truncated,
            })
            .ok_or_else(|| InspectError::UnknownCandidateSet(key.to_owned()))
    }

    fn resolve_rdram(&self, snapshot_id: Option<&str>) -> Result<(&str, u64, &[u8]), InspectError> {
        match snapshot_id.map(str::trim) {
            None | Some(LIVE_SNAPSHOT_ID) => {
                Ok((LIVE_SNAPSHOT_ID, self.backend.frame(), self.backend.rdram()))
            }
            Some(id) => {
                let snap = self
                    .snapshots
                    .get(id)
                    .ok_or_else(|| InspectError::UnknownSnapshot(id.to_owned()))?;
                Ok((&snap.summary.id, snap.summary.frame, &snap.rdram))
            }
        }
    }

    pub fn read_rdram(
        &self,
        addr: u32,
        len: usize,
        value_type: Option<ScanValueType>,
        snapshot_id: Option<&str>,
    ) -> Result<RdramReadReport, InspectError> {
        let (id, frame, rdram) = self.resolve_rdram(snapshot_id)?;
        read_rdram_region(
            id,
            frame,
            rdram,
            addr,
            len,
            value_type,
            self.backend.layout(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn diff_snapshots(
        &mut self,
        before_snapshot_id: &str,
        after_snapshot_id: Option<&str>,
        start_addr: Option<u32>,
        len: Option<usize>,
        value_type: ScanValueType,
        predicate: DiffPredicate,
        refine_candidate_set_id: Option<&str>,
        save_candidate_set_id: Option<&str>,
        limit: Option<usize>,
    ) -> Result<RdramDiffReport, InspectError> {
        let outcome = self.prepare_diff(
            before_snapshot_id,
            after_snapshot_id,
            start_addr,
            len,
            value_type,
            predicate,
            refine_candidate_set_id,
            save_candidate_set_id,
            limit,
        )?;
        Ok(self.commit_diff(outcome))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_diff(
        &self,
        before_snapshot_id: &str,
        after_snapshot_id: Option<&str>,
        start_addr: Option<u32>,
        len: Option<usize>,
        value_type: ScanValueType,
        predicate: DiffPredicate,
        refine_candidate_set_id: Option<&str>,
        save_candidate_set_id: Option<&str>,
        limit: Option<usize>,
    ) -> Result<RdramDiffOutcome, InspectError> {
        let candidates_owned: Option<Vec<u32>> = match refine_candidate_set_id {
            Some(raw_cid) => {
                if start_addr.is_some() || len.is_some() {
                    return Err(InspectError::InvalidArgument(
                        "start_addr and len cannot be combined with refine_candidate_set_id"
                            .to_owned(),
                    ));
                }
                let cid = raw_cid.trim();
                let set = self
                    .candidate_sets
                    .get(cid)
                    .ok_or_else(|| InspectError::UnknownCandidateSet(cid.to_owned()))?;
                if set.truncated {
                    return Err(InspectError::TruncatedCandidateSet {
                        id: cid.to_owned(),
                        count: set.addrs.len(),
                        max_len: MAX_CANDIDATE_SET_LEN,
                    });
                }
                if set.value_type != value_type {
                    return Err(InspectError::CandidateSetTypeMismatch {
                        id: cid.to_owned(),
                        expected: set.value_type,
                        actual: value_type,
                    });
                }
                Some(set.addrs.clone())
            }
            None => None,
        };

        if let Some(save_id) = save_candidate_set_id {
            let trimmed = save_id.trim();
            if trimmed.is_empty() {
                return Err(InspectError::InvalidArgument(
                    "save_candidate_set_id must not be empty".to_owned(),
                ));
            }
            if !self.candidate_sets.contains_key(trimmed)
                && self.candidate_sets.len() >= self.max_candidate_sets
            {
                return Err(InspectError::CandidateSetLimitExceeded {
                    limit: self.max_candidate_sets,
                });
            }
        }

        let (before_id, _, before_rdram) = self.resolve_rdram(Some(before_snapshot_id))?;
        let (after_id, _, after_rdram) = self.resolve_rdram(after_snapshot_id)?;
        let query = RdramDiffQuery {
            before_snapshot_id: before_id,
            after_snapshot_id: after_id,
            start_addr: start_addr.unwrap_or(0x8000_0000),
            len,
            value_type,
            predicate,
            candidates: candidates_owned.as_deref(),
            limit: limit.unwrap_or(DEFAULT_DIFF_LIMIT),
        };
        let mut outcome =
            diff_rdram_snapshots(before_rdram, after_rdram, self.backend.layout(), &query)?;

        if let Some(save_id) = save_candidate_set_id {
            let trimmed = save_id.trim();
            let saved_count = outcome.matched_addrs.len();
            outcome.report.candidate_set_id = Some(trimmed.to_owned());
            outcome.report.candidate_set_count = Some(saved_count);
            outcome.report.candidate_set_truncated = outcome.matched_addrs_truncated;
        }

        Ok(outcome)
    }

    pub(crate) fn commit_diff(&mut self, outcome: RdramDiffOutcome) -> RdramDiffReport {
        if let Some(id) = &outcome.report.candidate_set_id {
            self.candidate_sets.insert(
                id.clone(),
                CandidateSet {
                    value_type: outcome.report.value_type,
                    addrs: outcome.matched_addrs,
                    truncated: outcome.matched_addrs_truncated,
                },
            );
        }
        outcome.report
    }

    pub fn add_watch(
        &mut self,
        label: &str,
        addr: u32,
        len: usize,
        value_type: Option<ScanValueType>,
        role: WatchRole,
        overwrite: bool,
    ) -> Result<NamedWatch, InspectError> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(InspectError::InvalidArgument(
                "watch label must not be empty".to_owned(),
            ));
        }
        if len == 0 || len > 65_536 {
            return Err(InspectError::InvalidArgument(format!(
                "watch length {len} must be in 1..=65536"
            )));
        }
        let rdram = self.backend.rdram();
        validate_rdram_layout_len(rdram, self.backend.layout())?;
        let rdram_len = rdram.len();
        let phys = physical_offset(addr).ok_or(InspectError::OutOfBounds {
            addr,
            len,
            rdram_len,
        })?;
        if phys.checked_add(len).is_none_or(|end| end > rdram_len) {
            return Err(InspectError::OutOfBounds {
                addr,
                len,
                rdram_len,
            });
        }
        if let Some(vt) = value_type {
            if len < vt.byte_width() {
                return Err(InspectError::InvalidArgument(format!(
                    "watch length {len} is smaller than {:?} width {}",
                    vt,
                    vt.byte_width()
                )));
            }
            if !phys.is_multiple_of(vt.alignment()) {
                return Err(InspectError::Unaligned {
                    addr,
                    align: vt.alignment() as u32,
                });
            }
        }
        let exists = self.watches.contains_key(trimmed);
        if exists && !overwrite {
            return Err(InspectError::DuplicateWatch(trimmed.to_owned()));
        }
        if !exists && self.watches.len() >= self.max_watches {
            return Err(InspectError::WatchLimitExceeded {
                limit: self.max_watches,
            });
        }
        let watch = NamedWatch {
            label: trimmed.to_owned(),
            addr,
            len,
            value_type,
            role,
        };
        self.watches.insert(trimmed.to_owned(), watch.clone());
        Ok(watch)
    }

    pub fn remove_watch(&mut self, label: &str) -> Result<NamedWatch, InspectError> {
        let key = label.trim();
        self.watches
            .remove(key)
            .ok_or_else(|| InspectError::UnknownWatch(key.to_owned()))
    }

    pub fn list_watches(&self) -> Vec<NamedWatch> {
        self.watches.values().cloned().collect()
    }

    pub fn diff_watches(
        &self,
        before_snapshot_id: &str,
        after_snapshot_id: Option<&str>,
        labels: Option<&[String]>,
    ) -> Result<WatchSnapshotDiffReport, InspectError> {
        let (before_id, before_frame, before_rdram) =
            self.resolve_rdram(Some(before_snapshot_id))?;
        let (after_id, after_frame, after_rdram) = self.resolve_rdram(after_snapshot_id)?;

        if labels.map_or(self.watches.len(), <[String]>::len) > self.max_watches {
            return Err(InspectError::WatchLimitExceeded {
                limit: self.max_watches,
            });
        }
        let selected: Vec<NamedWatch> = match labels {
            Some(names) => {
                let mut seen = BTreeSet::new();
                let mut out = Vec::with_capacity(names.len());
                for name in names {
                    let key = name.trim();
                    if !seen.insert(key) {
                        return Err(InspectError::InvalidArgument(format!(
                            "duplicate watch selection `{key}`"
                        )));
                    }
                    let w = self
                        .watches
                        .get(key)
                        .ok_or_else(|| InspectError::UnknownWatch(key.to_owned()))?;
                    out.push(w.clone());
                }
                out
            }
            None => self.watches.values().cloned().collect(),
        };

        diff_named_watches(
            before_id,
            before_frame,
            before_rdram,
            after_id,
            after_frame,
            after_rdram,
            &selected,
            self.backend.layout(),
        )
    }

    pub fn dump_dl(
        &self,
        start_addr: u32,
        end_addr: Option<u32>,
        mode: DlMode,
        snapshot_id: Option<&str>,
    ) -> Result<DlDumpReport, InspectError> {
        let (_, _, rdram) = self.resolve_rdram(snapshot_id)?;
        dump_display_list(rdram, start_addr, end_addr, mode, self.backend.layout())
    }

    pub fn dump_tmem(
        &self,
        start_addr: u32,
        end_addr: Option<u32>,
        mode: DlMode,
        snapshot_id: Option<&str>,
    ) -> Result<TmemDumpReport, InspectError> {
        let (_, _, rdram) = self.resolve_rdram(snapshot_id)?;
        dump_tmem_textures(rdram, start_addr, end_addr, mode, self.backend.layout())
    }

    fn resolve_call_watermark(&self, id: &str, current_len: usize) -> Result<usize, InspectError> {
        let key = id.trim();
        let idx = self
            .snapshots
            .get(key)
            .ok_or_else(|| InspectError::UnknownSnapshot(key.to_owned()))?
            .summary
            .call_event_index;
        if idx > current_len {
            return Err(InspectError::TraceTruncated {
                snapshot_id: key.to_owned(),
                trace_kind: "call_events",
                recorded_index: idx,
                current_len,
            });
        }
        Ok(idx)
    }

    fn slice_call_events_by_snapshots(
        &self,
        from_snapshot_id: Option<&str>,
        to_snapshot_id: Option<&str>,
    ) -> Result<&[CallEventRecord], InspectError> {
        let all = self.backend.call_events();
        let start = match from_snapshot_id.map(str::trim) {
            None => 0,
            Some(LIVE_SNAPSHOT_ID) => all.len(),
            Some(id) => self.resolve_call_watermark(id, all.len())?,
        };
        let end = match to_snapshot_id.map(str::trim) {
            None | Some(LIVE_SNAPSHOT_ID) => all.len(),
            Some(id) => self.resolve_call_watermark(id, all.len())?,
        };
        if start > end {
            return Err(InspectError::InvalidArgument(format!(
                "call-census snapshot window start index {start} exceeds end index {end}"
            )));
        }
        Ok(&all[start..end])
    }

    pub fn call_census(
        &self,
        from_snapshot_id: Option<&str>,
        to_snapshot_id: Option<&str>,
        opts: &CallCensusOptions,
    ) -> Result<CallCensusReport, InspectError> {
        opts.validate()?;
        let slice = self.slice_call_events_by_snapshots(from_snapshot_id, to_snapshot_id)?;
        Ok(compute_call_census(slice, self.backend.symbols(), opts))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn call_census_diff(
        &self,
        before_from_snapshot: Option<&str>,
        before_to_snapshot: Option<&str>,
        after_from_snapshot: Option<&str>,
        after_to_snapshot: Option<&str>,
        before_frame_range: Option<(u64, u64)>,
        after_frame_range: Option<(u64, u64)>,
        top: Option<usize>,
    ) -> Result<CallCensusDiffReport, InspectError> {
        if top == Some(0) {
            return Err(InspectError::InvalidArgument(
                "call_census_diff top must be >= 1".to_owned(),
            ));
        }
        if let Some((lo, hi)) = before_frame_range {
            if lo > hi {
                return Err(InspectError::InvalidArgument(format!(
                    "call_census_diff before frame range {lo}..={hi} is inverted"
                )));
            }
        }
        if let Some((lo, hi)) = after_frame_range {
            if lo > hi {
                return Err(InspectError::InvalidArgument(format!(
                    "call_census_diff after frame range {lo}..={hi} is inverted"
                )));
            }
        }
        let before_slice =
            self.slice_call_events_by_snapshots(before_from_snapshot, before_to_snapshot)?;
        let after_slice =
            self.slice_call_events_by_snapshots(after_from_snapshot, after_to_snapshot)?;

        let filter_frames =
            |events: &[CallEventRecord], range: Option<(u64, u64)>| -> Vec<CallEventRecord> {
                match range {
                    None => events.to_vec(),
                    Some((lo, hi)) => events
                        .iter()
                        .filter(|e| e.frame >= lo && e.frame <= hi)
                        .cloned()
                        .collect(),
                }
            };

        let before_filtered = filter_frames(before_slice, before_frame_range);
        let after_filtered = filter_frames(after_slice, after_frame_range);
        Ok(diff_call_census(
            &before_filtered,
            &after_filtered,
            self.backend.symbols(),
            top,
        ))
    }

    pub fn scan_hooks(
        &self,
        dl_roots_override: Option<&[u32]>,
        snapshot_id: Option<&str>,
    ) -> Result<ScanHooksReport, InspectError> {
        let (_, _, rdram) = self.resolve_rdram(snapshot_id)?;
        let default_roots = match snapshot_id.map(str::trim) {
            None | Some(LIVE_SNAPSHOT_ID) => self.backend.display_list_roots(),
            Some(id) => self
                .snapshots
                .get(id)
                .ok_or_else(|| InspectError::UnknownSnapshot(id.to_owned()))?
                .dl_roots
                .clone(),
        };
        let roots = dl_roots_override.unwrap_or(&default_roots);
        let all_proj = self.backend.projection_calls();
        let proj_calls = match snapshot_id.map(str::trim) {
            None | Some(LIVE_SNAPSHOT_ID) => all_proj,
            Some(id) => {
                let idx = self
                    .snapshots
                    .get(id)
                    .ok_or_else(|| InspectError::UnknownSnapshot(id.to_owned()))?
                    .summary
                    .projection_call_index;
                if idx > all_proj.len() {
                    return Err(InspectError::TraceTruncated {
                        snapshot_id: id.to_owned(),
                        trace_kind: "projection_calls",
                        recorded_index: idx,
                        current_len: all_proj.len(),
                    });
                }
                &all_proj[..idx]
            }
        };
        scan_hooks(rdram, roots, proj_calls, self.backend.layout())
    }

    pub fn draft_title_profile(
        &self,
        dl_roots_override: Option<&[u32]>,
        snapshot_id: Option<&str>,
    ) -> Result<TitleProfileDraft, InspectError> {
        let hooks = self.scan_hooks(dl_roots_override, snapshot_id)?;
        let census = self.call_census(None, snapshot_id, &CallCensusOptions::default())?;
        let (_, frame, rdram) = self.resolve_rdram(snapshot_id)?;
        let watches = self.list_watches();
        draft_title_profile(
            self.backend.title_id(),
            self.backend.rom_sha256_hex(),
            frame,
            rdram,
            self.backend.layout(),
            &hooks,
            &watches,
            &census,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_backend_trace_fails_loudly_instead_of_clamping() {
        let initial = LiveGuestState {
            rdram: vec![0u8; 0x100],
            dl_roots: vec![],
            projection_calls: vec![ProjectionCallRecord {
                callee_vram: 0x8004_1000,
                return_address: 0x8004_0100,
                arg0_dest_vram: 0x8000_0040,
                aspect_bits: (4.0f32 / 3.0).to_bits(),
            }],
            call_events: vec![CallEventRecord {
                callee_vram: 0x8004_1000,
                caller_vram: 0x8004_0100,
                frame: 0,
                arg0: None,
                arg1: None,
                arg2: None,
                arg3: None,
                duration_cycles: None,
            }],
            symbols: vec![],
        };
        let backend = LiveSessionBackend::new(
            "shrink-test",
            None,
            RdramLayout::WordNative,
            initial,
            |_frame, _pads, state| {
                // Violates append-only invariant.
                state.call_events.clear();
                state.projection_calls.clear();
                Ok(())
            },
        )
        .unwrap();

        let mut session = InspectSession::new(Box::new(backend));
        session.capture_snapshot("s0", false).unwrap();
        assert!(matches!(
            session.step_frames(1, None, false),
            Err(InspectError::InvalidArgument(msg)) if msg.contains("append-only")
        ));

        assert_eq!(session.status().call_events_recorded, 1);
        assert_eq!(session.status().projection_calls_recorded, 1);

        // Independently simulate an external backend losing both recorded traces.
        session.backend = Box::new(
            StaticSnapshotBackend::new(
                "shrink-test",
                None,
                RdramLayout::WordNative,
                vec![0; 0x100],
                vec![],
                vec![],
                vec![],
                vec![],
            )
            .unwrap(),
        );
        assert!(matches!(
            session.call_census(None, Some("s0"), &CallCensusOptions::default()),
            Err(InspectError::TraceTruncated {
                trace_kind: "call_events",
                recorded_index: 1,
                current_len: 0,
                ..
            })
        ));
        assert!(matches!(
            session.scan_hooks(None, Some("s0")),
            Err(InspectError::TraceTruncated {
                trace_kind: "projection_calls",
                recorded_index: 1,
                current_len: 0,
                ..
            })
        ));
    }

    #[test]
    fn refine_rejects_range_params_and_enforces_caps_and_trimming() {
        let backend = StaticSnapshotBackend::new(
            "caps-test",
            None,
            RdramLayout::WordNative,
            vec![0u8; 0x100],
            vec![],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let mut session = InspectSession::new(Box::new(backend))
            .with_max_candidate_sets(1)
            .with_max_watches(1);

        // Trimming consistency on snapshot capture/drop and watch add/remove.
        session.capture_snapshot(" s0 ", false).unwrap();
        assert!(session.read_rdram(0x8000_0000, 4, None, Some("s0")).is_ok());

        session
            .diff_snapshots(
                " s0 ",
                Some("live"),
                None,
                None,
                ScanValueType::U32,
                DiffPredicate::Unchanged,
                None,
                Some("c1"),
                Some(16),
            )
            .unwrap();

        // Combining start_addr/len with refine_candidate_set_id fails loudly.
        assert!(matches!(
            session.diff_snapshots(
                "s0",
                Some("live"),
                Some(0x8000_0000),
                Some(0x40),
                ScanValueType::U32,
                DiffPredicate::Unchanged,
                Some("c1"),
                None,
                Some(16),
            ),
            Err(InspectError::InvalidArgument(_))
        ));

        // Exceeding candidate set cap fails loudly; dropping frees the slot.
        assert!(matches!(
            session.diff_snapshots(
                "s0",
                Some("live"),
                None,
                None,
                ScanValueType::U32,
                DiffPredicate::Unchanged,
                None,
                Some("c2"),
                Some(16),
            ),
            Err(InspectError::CandidateSetLimitExceeded { limit: 1 })
        ));
        assert_eq!(session.drop_candidate_set(" c1 ").unwrap().id, "c1");

        // Watch cap + trimming.
        session
            .add_watch(
                " w1 ",
                0x8000_0000,
                4,
                Some(ScanValueType::U32),
                WatchRole::Custom,
                false,
            )
            .unwrap();
        assert!(matches!(
            session.add_watch("w2", 0x8000_0004, 4, None, WatchRole::Custom, false),
            Err(InspectError::WatchLimitExceeded { limit: 1 })
        ));
        assert_eq!(session.remove_watch(" w1 ").unwrap().label, "w1");
        assert_eq!(session.drop_snapshot(" s0 ").unwrap().id, "s0");
    }

    #[test]
    fn bundle_rejects_non_ascending_frame_numbers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 0x20]).unwrap();
        let manifest = SessionBundleManifest {
            schema: SESSION_BUNDLE_SCHEMA_V1.to_owned(),
            title_id: "bad-order".to_owned(),
            rom_sha256_hex: None,
            layout: RdramLayout::WordNative,
            symbols: vec![],
            frames: vec![
                SessionBundleFrame {
                    frame: 10,
                    rdram_path: "a.bin".to_owned(),
                    dl_roots: vec![],
                    call_events: vec![],
                    projection_calls: vec![],
                },
                SessionBundleFrame {
                    frame: 10,
                    rdram_path: "a.bin".to_owned(),
                    dl_roots: vec![],
                    call_events: vec![],
                    projection_calls: vec![],
                },
            ],
        };
        let path = dir.path().join("bundle.json");
        std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();
        assert!(matches!(
            BundleSessionBackend::from_file(&path),
            Err(InspectError::InvalidArgument(_))
        ));
    }
}
