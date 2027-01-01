pub(super) mod import;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use fn64_render_wgpu::texture_pack::{
    is_rom_zip_archive, is_supported_pack_archive_extension, looks_like_texture_pack_zip,
    unsupported_archive_extension, StagedTexturePack, TextureOverrideFormat,
    TexturePackDiagnostics, TexturePackError, TexturePackFormat, TexturePackScanReport,
};
use fn64_render_wgpu::{PresentationGeometryControl, RomSha256, TexturePackConfig};
use serde::{Deserialize, Serialize};
use fn64_ui::couch::{
    LocalTextures, TextureAction, TextureConflictItem, TextureImportAction, TextureImportNrmInfo,
    TextureImportPreview, TextureImportRowItem, TextureInvalidItem, TextureMatchedItem,
};

use self::import::proof::{
    commit_staged_import, preview_directory_import, preview_manual_pair_import,
    preview_nrm_file_import, stage_import_preview, PinnedImportPreview, PinnedImportSource,
    StagedImportCommit, TextureImportError,
};
use self::import::MAX_DISPLAYED_PREVIEW_ROWS;
use crate::profile_paths::ProfilePaths;
use crate::video_config::{RenderResolution, VideoConfig};

const PREVIEW_LIMIT: usize = 8;
const IMPORT_PAGE_SIZE: usize = 8;
const PACK_REGISTRY_FILE: &str = "pack-registry.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedPackEntry {
    pub active_pack_path: PathBuf,
    pub pack_name: String,
    pub pack_format: String,
    pub overrides_enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedPackRegistry {
    packs: BTreeMap<String, PersistedPackEntry>,
}

fn read_pack_registry(textures_root: &Path) -> PersistedPackRegistry {
    let path = textures_root.join(PACK_REGISTRY_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => PersistedPackRegistry::default(),
    }
}

fn write_pack_registry(textures_root: &Path, registry: &PersistedPackRegistry) {
    if std::fs::create_dir_all(textures_root).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_string_pretty(registry) else {
        return;
    };
    let final_path = textures_root.join(PACK_REGISTRY_FILE);
    let tmp_path = textures_root.join(format!(
        ".{PACK_REGISTRY_FILE}.{}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp_path, json).is_ok() {
        let _ = std::fs::rename(&tmp_path, &final_path);
    }
}

pub(crate) fn load_persisted_pack_for_rom(
    textures_root: &Path,
    rom_sha: &RomSha256,
) -> Option<PersistedPackEntry> {
    read_pack_registry(textures_root)
        .packs
        .remove(rom_sha.as_str())
}

fn save_persisted_pack_for_rom(
    textures_root: &Path,
    rom_sha: &RomSha256,
    entry: PersistedPackEntry,
) {
    let mut reg = read_pack_registry(textures_root);
    reg.packs.insert(rom_sha.as_str().to_owned(), entry);
    write_pack_registry(textures_root, &reg);
}

fn clear_persisted_pack_for_rom(textures_root: &Path, rom_sha: &RomSha256) {
    let mut reg = read_pack_registry(textures_root);
    if reg.packs.remove(rom_sha.as_str()).is_some() {
        write_pack_registry(textures_root, &reg);
    }
}

pub(super) fn is_zipped_rom_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        && is_rom_zip_archive(path)
}

pub(super) fn is_pack_archive_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if ext.eq_ignore_ascii_case("rtz") {
        return true;
    }
    if ext.eq_ignore_ascii_case("zip") {
        return looks_like_texture_pack_zip(path);
    }
    false
}

pub(super) fn is_rom_file(path: &Path) -> bool {
    !path.is_dir()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                fn64_ui::couch::RAW_ROM_EXTENSIONS
                    .iter()
                    .any(|rom| ext.eq_ignore_ascii_case(rom))
            })
}

pub(super) fn is_nrm_file(path: &Path) -> bool {
    !path.is_dir()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("nrm"))
}

enum WorkerOutcome {
    Message {
        message: String,
        invalidate: bool,
    },
    Staged {
        staged: StagedTexturePack,
        set_active_dir: bool,
        verb: &'static str,
    },
    ImportPreview {
        preview: Box<PinnedImportPreview>,
    },
    ImportStaged {
        staged: Box<StagedImportCommit>,
    },
    Error(String),
}

struct PendingJob {
    cancel: Arc<AtomicBool>,
    rx: Receiver<WorkerOutcome>,
}

#[derive(Default)]
struct PreviewCache {
    initialized: bool,
    synced_revision: u64,
    pack_name: Option<String>,
    pack_format: Option<&'static str>,
    matched: Vec<(String, String, &'static str, u32, u32)>,
    matched_total: usize,
    invalid: Vec<(String, &'static str, String)>,
    invalid_total: usize,
    conflicts: Vec<(String, String, String)>,
    conflicts_total: usize,
    rejected_preview: bool,
}

impl PreviewCache {
    fn update_from_diagnostics(&mut self, revision: u64, diag: &TexturePackDiagnostics) {
        self.initialized = true;
        self.synced_revision = revision;
        self.pack_name = None;
        self.pack_format = None;
        self.matched.clear();
        self.invalid.clear();
        self.conflicts.clear();

        // Keep matched keys and format conflicts tied to the currently active
        // working pack so a rejected scan never obscures active pack state.
        if let Some(active) = diag.active_report.as_ref() {
            if !active.pack_name.is_empty() {
                self.pack_name = Some(active.pack_name.clone());
            }
            self.pack_format = Some(active.pack_format.label());
            self.matched_total = active.matched.len();
            self.matched
                .extend(active.matched.iter().take(PREVIEW_LIMIT).map(|m| {
                    let fmt = match m.format {
                        TextureOverrideFormat::Ktx2 => "KTX2",
                        TextureOverrideFormat::Dds => "DDS",
                        TextureOverrideFormat::Png => "PNG",
                    };
                    (m.display_key(), m.file_name.clone(), fmt, m.width, m.height)
                }));
            self.conflicts_total = active.conflicts.len();
            self.conflicts
                .extend(active.conflicts.iter().take(PREVIEW_LIMIT).map(|c| {
                    (
                        c.hash.to_hex(),
                        c.winner_file.clone(),
                        c.shadowed_file.clone(),
                    )
                }));
        } else {
            self.matched_total = 0;
            self.conflicts_total = 0;
        }

        // Surface blocking errors from the last rejected scan when present;
        // otherwise show non-blocking skipped files from the active pack.
        let (invalid_source, rejected) = match (&diag.last_rejected_report, &diag.active_report) {
            (Some(rejected), _) => (Some(rejected), true),
            (None, active) => (active.as_ref(), false),
        };
        self.rejected_preview = rejected;
        if let Some(report) = invalid_source {
            self.invalid_total = report.invalid.len();
            self.invalid
                .extend(report.invalid.iter().take(PREVIEW_LIMIT).map(|bad| {
                    (
                        bad.file_name.clone(),
                        bad.reason.category(),
                        bad.reason.detail_message(),
                    )
                }));
        } else {
            self.invalid_total = 0;
        }
    }

    fn sync_if_needed(&mut self, control: &PresentationGeometryControl) {
        let rev = control.texture_pack_diagnostics_revision();
        if !self.initialized || self.synced_revision != rev {
            let diag = control.texture_pack_diagnostics();
            self.update_from_diagnostics(rev, &diag);
        }
    }
}

struct ImportPreviewView {
    pinned: PinnedImportPreview,
    subset_approved: bool,
    page_index: usize,
    nrm_id: String,
    nrm_game_id: String,
    nrm_version: String,
    nrm_display_name: Option<String>,
    nrm_authors: String,
    nrm_dependencies: String,
    nrm_unknown_fields: String,
    nrm_metadata_only_reason: Option<String>,
    /// Bounded diagnostic rows (at most MAX_DISPLAYED_PREVIEW_ROWS = 128).
    rendered_rows: Vec<(String, &'static str, Option<String>, String)>,
    confirm_blocked_reason: Option<String>,
}

impl ImportPreviewView {
    fn from_pinned(pinned: PinnedImportPreview, pinned_session: bool) -> Self {
        let (
            nrm_id,
            nrm_game_id,
            nrm_version,
            nrm_display_name,
            nrm_authors,
            nrm_dependencies,
            nrm_unknown_fields,
            nrm_metadata_only_reason,
        ) = if let Some(m) = &pinned.nrm_manifest {
            (
                m.id.clone().unwrap_or_else(|| "<missing id>".into()),
                m.game_id.clone().unwrap_or_default(),
                m.version.clone().unwrap_or_else(|| "<missing>".into()),
                m.display_name.clone(),
                m.authors.join(", "),
                m.dependencies.join(", "),
                m.unknown_fields.join(", "),
                (!m.metadata_only_reasons.is_empty()).then(|| m.metadata_only_reasons.join("; ")),
            )
        } else {
            (
                String::new(),
                String::new(),
                String::new(),
                None,
                String::new(),
                String::new(),
                String::new(),
                None,
            )
        };
        let rendered_rows = pinned
            .rows
            .iter()
            .take(MAX_DISPLAYED_PREVIEW_ROWS)
            .map(|r| {
                (
                    r.source_path.clone(),
                    r.status.category(),
                    r.status.target_key().map(|k| k.to_hex()),
                    r.status.detail(),
                )
            })
            .collect();
        let confirm_blocked_reason = pinned.confirm_blocked_reason(false, pinned_session);
        Self {
            pinned,
            subset_approved: false,
            page_index: 0,
            nrm_id,
            nrm_game_id,
            nrm_version,
            nrm_display_name,
            nrm_authors,
            nrm_dependencies,
            nrm_unknown_fields,
            nrm_metadata_only_reason,
            rendered_rows,
            confirm_blocked_reason,
        }
    }

    fn page_count(&self) -> usize {
        self.rendered_rows.len().div_ceil(IMPORT_PAGE_SIZE).max(1)
    }

    fn refresh_blocked_reason(&mut self, pinned_session: bool) {
        self.confirm_blocked_reason = self
            .pinned
            .confirm_blocked_reason(self.subset_approved, pinned_session);
    }
}

pub(super) struct TextureSnapshot<'a> {
    folder: &'a str,
    pack_name: Option<&'a str>,
    pack_format: Option<&'a str>,
    default_folder: bool,
    dumps: &'a str,
    overrides_enabled: bool,
    indexed: Option<usize>,
    loaded_on_gpu: usize,
    generation: u64,
    dumping: bool,
    dumped_count: u64,
    skipped_existing_dumps: u64,
    dump_errors: u64,
    matched: Vec<TextureMatchedItem<'a>>,
    matched_total: usize,
    invalid: Vec<TextureInvalidItem<'a>>,
    invalid_total: usize,
    conflicts: Vec<TextureConflictItem<'a>>,
    conflicts_total: usize,
    rejected_preview: bool,
    drop_hovered: bool,
    inactive_reason: Option<&'static str>,
    busy: bool,
    message: Option<&'a str>,
    message_is_error: bool,
    observed_tiles: usize,
    observations_invalidated: Option<&'a str>,
    last_import_tree_hash: Option<&'a str>,
    import_rows: Vec<TextureImportRowItem<'a>>,
    import_preview_meta: Option<ImportPreviewSnapMeta<'a>>,
}

struct ImportPreviewSnapMeta<'a> {
    job_id: u64,
    source_label: &'a str,
    is_nrm: bool,
    inspection_only: bool,
    nrm_info: Option<TextureImportNrmInfo<'a>>,
    proven_count: usize,
    manual_count: usize,
    unmatched_count: usize,
    ambiguous_count: usize,
    unsupported_count: usize,
    invalid_count: usize,
    unsafe_count: usize,
    coalesced_duplicates: usize,
    total_rows: usize,
    displayed_cap: usize,
    page_index: usize,
    page_count: usize,
    requires_subset_approval: bool,
    subset_approved: bool,
    can_confirm: bool,
    confirm_blocked_reason: Option<&'a str>,
}

impl TextureSnapshot<'_> {
    pub fn as_ui(&self) -> LocalTextures<'_> {
        let import_preview = self.import_preview_meta.as_ref().map(|m| TextureImportPreview {
            job_id: m.job_id,
            source_label: m.source_label,
            is_nrm: m.is_nrm,
            inspection_only: m.inspection_only,
            nrm_info: m.nrm_info,
            proven_count: m.proven_count,
            manual_count: m.manual_count,
            unmatched_count: m.unmatched_count,
            ambiguous_count: m.ambiguous_count,
            unsupported_count: m.unsupported_count,
            invalid_count: m.invalid_count,
            unsafe_count: m.unsafe_count,
            coalesced_duplicates: m.coalesced_duplicates,
            rows: &self.import_rows,
            total_rows: m.total_rows,
            displayed_cap: m.displayed_cap,
            page_index: m.page_index,
            page_count: m.page_count,
            requires_subset_approval: m.requires_subset_approval,
            subset_approved: m.subset_approved,
            can_confirm: m.can_confirm,
            confirm_blocked_reason: m.confirm_blocked_reason,
        });
        LocalTextures {
            folder: self.folder,
            pack_name: self.pack_name,
            pack_format: self.pack_format,
            default_folder: self.default_folder,
            dumps: self.dumps,
            overrides_enabled: self.overrides_enabled,
            indexed: self.indexed,
            loaded_on_gpu: self.loaded_on_gpu,
            generation: self.generation,
            dumping: self.dumping,
            dumped_count: self.dumped_count,
            skipped_existing_dumps: self.skipped_existing_dumps,
            dump_errors: self.dump_errors,
            matched: &self.matched,
            matched_total: self.matched_total,
            invalid: &self.invalid,
            invalid_total: self.invalid_total,
            conflicts: &self.conflicts,
            conflicts_total: self.conflicts_total,
            rejected_preview: self.rejected_preview,
            drop_hovered: self.drop_hovered,
            inactive_reason: self.inactive_reason,
            busy: self.busy,
            message: self.message,
            message_is_error: self.message_is_error,
            observed_tiles: self.observed_tiles,
            observations_invalidated: self.observations_invalidated,
            last_import_tree_hash: self.last_import_tree_hash,
            import_preview,
        }
    }
}

pub(super) struct TextureFolder {
    rom_sha: RomSha256,
    textures_root: PathBuf,
    default_folder: PathBuf,
    active_folder: PathBuf,
    dumps: PathBuf,
    pinned_by_mod_profile: bool,
    drop_hovered: bool,
    pending: Option<PendingJob>,
    message: Option<String>,
    message_is_error: bool,
    preview: PreviewCache,
    observed_rev: u64,
    observed_tiles: usize,
    observations_invalidated: Option<String>,
    import_preview: Option<ImportPreviewView>,
    last_import_tree_hash: Option<String>,
}

impl TextureFolder {
    #[allow(dead_code)]
    pub fn new(video: &VideoConfig, paths: &ProfilePaths) -> Option<Self> {
        Self::new_with_pin(video, paths, false)
    }

    pub fn new_with_pin(
        video: &VideoConfig,
        paths: &ProfilePaths,
        pinned_by_mod_profile: bool,
    ) -> Option<Self> {
        let sha = RomSha256::try_new(video.rom_sha.as_ref()?).ok()?;
        let textures_root =
            std::path::absolute(paths.textures_dir()).unwrap_or_else(|_| paths.textures_dir());
        let config = TexturePackConfig::for_rom(&textures_root, &sha);
        let default_folder =
            std::path::absolute(&config.override_dir).unwrap_or(config.override_dir);
        let active_folder = video
            .geometry_control
            .as_ref()
            .and_then(|c| c.texture_pack_stats().override_dir)
            .map(|dir| std::path::absolute(&dir).unwrap_or(dir))
            .unwrap_or_else(|| default_folder.clone());
        let dumps = std::path::absolute(&config.dump_dir).unwrap_or(config.dump_dir);
        let mut preview = PreviewCache::default();
        if let Some(control) = video.geometry_control.as_ref() {
            if pinned_by_mod_profile {
                control.set_texture_hot_replacement_pinned(true);
            }
            preview.sync_if_needed(control);
        }
        Some(Self {
            rom_sha: sha,
            textures_root,
            default_folder,
            active_folder,
            dumps,
            pinned_by_mod_profile,
            drop_hovered: false,
            pending: None,
            message: None,
            message_is_error: false,
            preview,
            observed_rev: 0,
            observed_tiles: 0,
            observations_invalidated: None,
            import_preview: None,
            last_import_tree_hash: None,
        })
    }

    pub fn set_drop_hovered(&mut self, hovered: bool) {
        self.drop_hovered = hovered;
    }

    fn set_info_message(&mut self, message: impl Into<String>) {
        self.message = Some(message.into());
        self.message_is_error = false;
    }

    fn set_error_message(&mut self, message: impl Into<String>) {
        crate::diagnostics_export::record(crate::diagnostics_export::Event::TextureFailed);
        self.message = Some(message.into());
        self.message_is_error = true;
    }

    pub fn snapshot(&mut self, video: &VideoConfig) -> TextureSnapshot<'_> {
        let stats = video
            .geometry_control
            .as_ref()
            .map(|c| c.texture_pack_stats())
            .filter(|s| s.override_dir.is_some());
        if let Some(control) = video.geometry_control.as_ref() {
            self.preview.sync_if_needed(control);
            let obs_rev = control.tile_observation_revision();
            if self.observed_rev != obs_rev {
                let snap = control.tile_observations_snapshot();
                self.observed_rev = obs_rev;
                self.observed_tiles = snap.originals_by_key.len();
                self.observations_invalidated = snap.invalidated.map(|inv| inv.description());
            }
            if let Some(view) = self.import_preview.as_mut() {
                view.refresh_blocked_reason(control.texture_hot_replacement_pinned());
            }
        }
        let loaded_on_gpu = video
            .geometry_control
            .as_ref()
            .map_or(0, |c| c.texture_pack_loaded_override_count());
        let generation = video
            .geometry_control
            .as_ref()
            .map_or(0, |c| c.texture_pack().overrides_generation());
        let inactive_reason = match &stats {
            None if video.geometry_control.is_none() => {
                Some("Overrides and dumps need the wgpu renderer.")
            }
            None => Some("Texture setup failed. Check the folder and restart."),
            Some(s) if !s.overrides_enabled => {
                Some("Texture overrides are disabled. Enable overrides to apply them.")
            }
            Some(_) if video.game_resolution() == RenderResolution::Native => {
                Some("wgpu replay is off at 1×. Select 2× or 4× to use overrides.")
            }
            Some(_) if video.staged_render_scale <= 1 => {
                Some("wgpu replay is inactive on this field. Overrides need an enhanced field.")
            }
            Some(_) => None,
        };
        let matched = self
            .preview
            .matched
            .iter()
            .map(|(hash, file_name, format, width, height)| TextureMatchedItem {
                hash: hash.as_str(),
                file_name: file_name.as_str(),
                format,
                width: *width,
                height: *height,
            })
            .collect();
        let invalid = self
            .preview
            .invalid
            .iter()
            .map(|(file_name, category, detail)| TextureInvalidItem {
                file_name: file_name.as_str(),
                category,
                detail: detail.as_str(),
            })
            .collect();
        let conflicts = self
            .preview
            .conflicts
            .iter()
            .map(|(hash, winner_file, shadowed_file)| TextureConflictItem {
                hash: hash.as_str(),
                winner_file: winner_file.as_str(),
                shadowed_file: shadowed_file.as_str(),
            })
            .collect();

        let (import_rows, import_preview_meta) = if let Some(view) = self.import_preview.as_ref() {
            let page_count = view.page_count();
            let page_index = view.page_index.min(page_count.saturating_sub(1));
            let start = page_index * IMPORT_PAGE_SIZE;
            let end = (start + IMPORT_PAGE_SIZE).min(view.rendered_rows.len());
            let rows = view.rendered_rows[start..end]
                .iter()
                .map(|(source_path, category, target_key, detail)| TextureImportRowItem {
                    source_path: source_path.as_str(),
                    category,
                    target_key: target_key.as_deref(),
                    detail: detail.as_str(),
                })
                .collect();
            let nrm_info = view.pinned.nrm_manifest.as_ref().map(|_| TextureImportNrmInfo {
                id: view.nrm_id.as_str(),
                game_id: view.nrm_game_id.as_str(),
                version: view.nrm_version.as_str(),
                display_name: view.nrm_display_name.as_deref(),
                authors: view.nrm_authors.as_str(),
                dependencies: view.nrm_dependencies.as_str(),
                unknown_fields: view.nrm_unknown_fields.as_str(),
                metadata_only_reason: view.nrm_metadata_only_reason.as_deref(),
            });
            let meta = ImportPreviewSnapMeta {
                job_id: view.pinned.job_id,
                source_label: view.pinned.source_label.as_str(),
                is_nrm: matches!(view.pinned.source, PinnedImportSource::NrmArchive { .. }),
                inspection_only: view.pinned.inspection_only,
                nrm_info,
                proven_count: view.pinned.counts.proven,
                manual_count: view.pinned.counts.manual,
                unmatched_count: view.pinned.counts.unmatched,
                ambiguous_count: view.pinned.counts.ambiguous,
                unsupported_count: view.pinned.counts.unsupported,
                invalid_count: view.pinned.counts.syntactic_invalid,
                unsafe_count: view.pinned.counts.unsafe_count,
                coalesced_duplicates: view.pinned.counts.coalesced_duplicates,
                total_rows: view.pinned.rows.len(),
                displayed_cap: MAX_DISPLAYED_PREVIEW_ROWS,
                page_index,
                page_count,
                requires_subset_approval: view.pinned.requires_subset_approval,
                subset_approved: view.subset_approved,
                can_confirm: view.confirm_blocked_reason.is_none(),
                confirm_blocked_reason: view.confirm_blocked_reason.as_deref(),
            };
            (rows, Some(meta))
        } else {
            (Vec::new(), None)
        };

        let default_folder = self.active_folder == self.default_folder;
        let show_pack_meta = !default_folder || self.preview.matched_total > 0;
        TextureSnapshot {
            folder: self
                .active_folder
                .to_str()
                .unwrap_or("Path is not valid Unicode"),
            pack_name: show_pack_meta
                .then(|| self.preview.pack_name.as_deref())
                .flatten(),
            pack_format: show_pack_meta.then(|| self.preview.pack_format).flatten(),
            default_folder,
            dumps: self.dumps.to_str().unwrap_or("Path is not valid Unicode"),
            overrides_enabled: stats.as_ref().is_some_and(|s| s.overrides_enabled),
            indexed: stats.as_ref().map(|s| s.indexed_overrides),
            loaded_on_gpu,
            generation,
            dumping: stats.as_ref().is_some_and(|s| s.dump_enabled),
            dumped_count: stats.as_ref().map_or(0, |s| s.dumped_count),
            skipped_existing_dumps: stats.as_ref().map_or(0, |s| s.skipped_existing_count),
            dump_errors: stats
                .as_ref()
                .map_or(0, |s| s.error_count + s.decode_error_count),
            matched,
            matched_total: self.preview.matched_total,
            invalid,
            invalid_total: self.preview.invalid_total,
            conflicts,
            conflicts_total: self.preview.conflicts_total,
            rejected_preview: self.preview.rejected_preview,
            drop_hovered: self.drop_hovered,
            inactive_reason,
            busy: self.pending.is_some(),
            message: self.message.as_deref(),
            message_is_error: self.message_is_error,
            observed_tiles: self.observed_tiles,
            observations_invalidated: self.observations_invalidated.as_deref(),
            last_import_tree_hash: self.last_import_tree_hash.as_deref(),
            import_rows,
            import_preview_meta,
        }
    }

    /// Handle a drawer texture action. Returns `true` if the renderer's
    /// presentation cache must be invalidated immediately.
    pub fn start(
        &mut self,
        action: TextureAction,
        control: Option<PresentationGeometryControl>,
        wake: impl FnOnce() + Send + 'static,
    ) -> bool {
        if self.pinned_by_mod_profile
            && matches!(
                action,
                TextureAction::ChooseFolder
                    | TextureAction::AddPack
                    | TextureAction::ResetFolder
                    | TextureAction::Reload
                    | TextureAction::SetOverridesEnabled(_)
            )
        {
            self.set_error_message(
                "Texture pack selection is frozen by the active mod profile until relaunch.",
            );
            return false;
        }
        if action == TextureAction::Cancel {
            if let Some(pending) = self.pending.take() {
                pending.cancel.store(true, Ordering::Release);
                self.set_info_message("Texture scan canceled; previous pack kept active.");
            }
            return false;
        }
        if let TextureAction::Import(import_action) = action {
            return self.handle_import_action(import_action, control, wake);
        }
        if let TextureAction::SetOverridesEnabled(enabled) = action {
            if self.pending.is_some() {
                return false;
            }
            let Some(control) = control else {
                self.set_error_message("Overrides require the wgpu renderer.");
                return false;
            };
            control.set_texture_overrides_enabled(enabled);
            if self.active_folder != self.default_folder {
                if let Some(mut entry) =
                    load_persisted_pack_for_rom(&self.textures_root, &self.rom_sha)
                {
                    entry.overrides_enabled = enabled;
                    save_persisted_pack_for_rom(&self.textures_root, &self.rom_sha, entry);
                }
            }
            self.set_info_message(if enabled {
                "Texture overrides enabled."
            } else {
                "Texture overrides disabled."
            });
            return true;
        }
        if self.pending.is_some() {
            return false;
        }
        let active_path = self.active_folder.clone();
        let default_path = self.default_folder.clone();
        self.spawn_worker(
            move |cancel| run(action, active_path, default_path, control, &cancel),
            wake,
        );
        false
    }

    fn handle_import_action(
        &mut self,
        action: TextureImportAction,
        control: Option<PresentationGeometryControl>,
        wake: impl FnOnce() + Send + 'static,
    ) -> bool {
        match action {
            TextureImportAction::Cancel => {
                if let Some(pending) = self.pending.take() {
                    pending.cancel.store(true, Ordering::Release);
                }
                self.import_preview = None;
                self.set_info_message("Texture import canceled; active pack unchanged.");
                return false;
            }
            TextureImportAction::ToggleSubsetApproval(approved) => {
                if let Some(view) = self.import_preview.as_mut() {
                    view.subset_approved = approved;
                    let pinned = control
                        .as_ref()
                        .is_some_and(|c| c.texture_hot_replacement_pinned());
                    view.refresh_blocked_reason(pinned);
                }
                return false;
            }
            TextureImportAction::PrevPage => {
                if let Some(view) = self.import_preview.as_mut() {
                    view.page_index = view.page_index.saturating_sub(1);
                }
                return false;
            }
            TextureImportAction::NextPage => {
                if let Some(view) = self.import_preview.as_mut() {
                    let max_page = view.page_count().saturating_sub(1);
                    if view.page_index < max_page {
                        view.page_index += 1;
                    }
                }
                return false;
            }
            TextureImportAction::Confirm => {
                if self.pending.is_some() {
                    return false;
                }
                let Some(control) = control else {
                    self.set_error_message("Texture import requires the wgpu renderer.");
                    return false;
                };
                let Some(view) = self.import_preview.as_ref() else {
                    self.set_error_message("No texture import preview is active.");
                    return false;
                };
                let pinned = view.pinned.clone();
                let subset_approved = view.subset_approved;
                let textures_root = self.textures_root.clone();
                self.spawn_worker(
                    move |cancel| {
                        let outcome = match stage_import_preview(
                            &pinned,
                            subset_approved,
                            &textures_root,
                            &control,
                            Some(&cancel),
                        ) {
                            Ok(staged) => WorkerOutcome::ImportStaged {
                                staged: Box::new(staged),
                            },
                            Err(TextureImportError::Pack(TexturePackError::StagingCanceled)) => {
                                WorkerOutcome::Message {
                                    message: "Texture import canceled; active pack unchanged."
                                        .into(),
                                    invalidate: false,
                                }
                            }
                            Err(err) => WorkerOutcome::Error(format!(
                                "Import rejected; active pack unchanged. {err}"
                            )),
                        };
                        (outcome, None)
                    },
                    wake,
                );
                return false;
            }
            TextureImportAction::ChooseSourceFolder
            | TextureImportAction::ChooseNrmArchive
            | TextureImportAction::ChooseManualPair => {
                if self.pending.is_some() {
                    return false;
                }
                let Some(control) = control else {
                    self.set_error_message("Texture import requires the wgpu renderer.");
                    return false;
                };
                let rom_sha = self.rom_sha.clone();
                let dumps_dir = self.dumps.clone();
                self.spawn_worker(
                    move |cancel| {
                        let outcome = match action {
                            TextureImportAction::ChooseSourceFolder => match pick_folder() {
                                Ok(Some(dir)) => match preview_directory_import(
                                    &dir,
                                    &rom_sha,
                                    &control,
                                    Some(&cancel),
                                ) {
                                    Ok(preview) => WorkerOutcome::ImportPreview {
                                        preview: Box::new(preview),
                                    },
                                    Err(TextureImportError::Pack(
                                        TexturePackError::StagingCanceled,
                                    )) => WorkerOutcome::Message {
                                        message:
                                            "Texture preview canceled; active pack unchanged."
                                                .into(),
                                        invalidate: false,
                                    },
                                    Err(err) => WorkerOutcome::Error(err.to_string()),
                                },
                                Ok(None) => WorkerOutcome::Message {
                                    message: "Import folder selection canceled.".into(),
                                    invalidate: false,
                                },
                                Err(err) => WorkerOutcome::Error(err),
                            },
                            TextureImportAction::ChooseNrmArchive => match pick_file(
                                "nrm",
                                "Choose a .nrm mod archive to inspect",
                            ) {
                                Ok(Some(path)) => match preview_nrm_file_import(
                                    &path,
                                    &rom_sha,
                                    &control,
                                    Some(&cancel),
                                ) {
                                    Ok(preview) => WorkerOutcome::ImportPreview {
                                        preview: Box::new(preview),
                                    },
                                    Err(TextureImportError::Pack(
                                        TexturePackError::StagingCanceled,
                                    )) => WorkerOutcome::Message {
                                        message: ".nrm inspection canceled; active pack unchanged."
                                            .into(),
                                        invalidate: false,
                                    },
                                    Err(err) => WorkerOutcome::Error(err.to_string()),
                                },
                                Ok(None) => WorkerOutcome::Message {
                                    message: ".nrm selection canceled.".into(),
                                    invalidate: false,
                                },
                                Err(err) => WorkerOutcome::Error(err),
                            },
                            TextureImportAction::ChooseManualPair => {
                                let dump_hint = format!(
                                    "Choose an original fn64 dump PNG (from {})",
                                    dumps_dir.display()
                                );
                                match pick_file("png", &dump_hint) {
                                    Ok(Some(dump_path)) => match pick_file(
                                        "png",
                                        "Choose the replacement HD PNG",
                                    ) {
                                        Ok(Some(repl_path)) => match preview_manual_pair_import(
                                            &dump_path,
                                            &repl_path,
                                            &rom_sha,
                                            &control,
                                            Some(&cancel),
                                        ) {
                                            Ok(preview) => WorkerOutcome::ImportPreview {
                                                preview: Box::new(preview),
                                            },
                                            Err(TextureImportError::Pack(
                                                TexturePackError::StagingCanceled,
                                            )) => WorkerOutcome::Message {
                                                message:
                                                    "Manual pair preview canceled; active pack unchanged."
                                                        .into(),
                                                invalidate: false,
                                            },
                                            Err(err) => WorkerOutcome::Error(err.to_string()),
                                        },
                                        Ok(None) => WorkerOutcome::Message {
                                            message: "Replacement PNG selection canceled.".into(),
                                            invalidate: false,
                                        },
                                        Err(err) => WorkerOutcome::Error(err),
                                    },
                                    Ok(None) => WorkerOutcome::Message {
                                        message: "Original dump PNG selection canceled.".into(),
                                        invalidate: false,
                                    },
                                    Err(err) => WorkerOutcome::Error(err),
                                }
                            }
                            _ => unreachable!(),
                        };
                        (outcome, None)
                    },
                    wake,
                );
                return false;
            }
        }
    }

    /// Stage a dropped local texture pack directory, or route a user-selected
    /// `.nrm` archive through M3 read-only inspection BEFORE F1's generic
    /// archive rejection.
    pub fn drop_path(
        &mut self,
        path: PathBuf,
        control: Option<PresentationGeometryControl>,
        wake: impl FnOnce() + Send + 'static,
    ) {
        self.drop_hovered = false;
        if is_nrm_file(&path) {
            let Some(control) = control else {
                self.set_error_message("Texture inspection requires the wgpu renderer.");
                return;
            };
            if let Some(prev) = self.pending.take() {
                prev.cancel.store(true, Ordering::Release);
            }
            let rom_sha = self.rom_sha.clone();
            self.spawn_worker(
                move |cancel| {
                    let outcome =
                        match preview_nrm_file_import(&path, &rom_sha, &control, Some(&cancel)) {
                            Ok(preview) => WorkerOutcome::ImportPreview {
                                preview: Box::new(preview),
                            },
                            Err(TextureImportError::Pack(TexturePackError::StagingCanceled)) => {
                                WorkerOutcome::Message {
                                    message: ".nrm inspection canceled; active pack unchanged."
                                        .into(),
                                    invalidate: false,
                                }
                            }
                            Err(err) => WorkerOutcome::Error(err.to_string()),
                        };
                    (outcome, None)
                },
                wake,
            );
            return;
        }
        if self.pinned_by_mod_profile {
            self.set_error_message(
                "Texture pack selection is frozen by the active mod profile until relaunch.",
            );
            return;
        }
        if let Some(ext) = unsupported_archive_extension(&path) {
            self.set_error_message(format!(
                "Archive .{ext} files are not supported; drop an RT64/fn64 folder, .rtz, .zip, or .nrm archive."
            ));
            return;
        }
        let is_zip = path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
        if is_zip && is_rom_zip_archive(&path) {
            self.set_error_message(
                "This .zip contains an N64 ROM, not a texture pack.",
            );
            return;
        }
        let is_supported_archive = path.is_file() && is_supported_pack_archive_extension(&path);
        if !path.is_dir() && !is_supported_archive {
            self.set_error_message(
                "Drop an RT64/fn64 folder, .rtz, .zip, or .nrm archive.",
            );
            return;
        }
        let Some(control) = control else {
            self.set_error_message("Texture packs require the wgpu renderer.");
            return;
        };
        if let Some(prev) = self.pending.take() {
            prev.cancel.store(true, Ordering::Release);
        }
        self.spawn_worker(
            move |cancel| (stage_dropped_path(path, Some(control), &cancel), None),
            wake,
        );
    }

    fn spawn_worker(
        &mut self,
        work: impl FnOnce(Arc<AtomicBool>) -> (WorkerOutcome, Option<Child>) + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        self.message = None;
        self.message_is_error = false;
        match std::thread::Builder::new()
            .name("fn64-texture-folder".into())
            .spawn(move || {
                let (outcome, opener) = work(worker_cancel);
                let _ = tx.send(outcome);
                wake();
                // Explorer can exit 1 after a successful launch. A foreground
                // file manager can outlive the drawer, so release Reload first.
                if let Some(mut child) = opener {
                    let _ = child.wait();
                }
            }) {
            Ok(_) => self.pending = Some(PendingJob { cancel, rx }),
            Err(err) => self.set_error_message(format!("Could not start texture action. {err}")),
        }
    }

    /// Poll background worker completion and perform the atomic generation swap
    /// ONLY on valid, non-canceled staged results. Returns `true` only when the
    /// renderer needs another presentation.
    pub fn poll(&mut self, control: Option<&PresentationGeometryControl>) -> bool {
        let (pending_cancel, outcome) = {
            let Some(pending) = &self.pending else {
                return false;
            };
            match pending.rx.try_recv() {
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => (
                    Arc::clone(&pending.cancel),
                    WorkerOutcome::Error("Texture worker stopped.".into()),
                ),
                Ok(outcome) => (Arc::clone(&pending.cancel), outcome),
            }
        };
        self.pending = None;
        let invalidate = match outcome {
            WorkerOutcome::Message {
                message,
                invalidate,
            } => {
                self.set_info_message(message);
                invalidate
            }
            WorkerOutcome::Staged {
                staged,
                set_active_dir,
                verb,
            } => {
                let Some(control) = control else {
                    self.set_error_message("Reload requires wgpu.");
                    return false;
                };
                match control.commit_staged_texture_pack(staged) {
                    Ok(report) => {
                        if set_active_dir {
                            self.active_folder = std::path::absolute(&report.pack_dir)
                                .unwrap_or_else(|_| report.pack_dir.clone());
                            if self.active_folder == self.default_folder {
                                clear_persisted_pack_for_rom(&self.textures_root, &self.rom_sha);
                            } else {
                                if !control.texture_overrides_enabled() {
                                    control.set_texture_overrides_enabled(true);
                                }
                                save_persisted_pack_for_rom(
                                    &self.textures_root,
                                    &self.rom_sha,
                                    PersistedPackEntry {
                                        active_pack_path: self.active_folder.clone(),
                                        pack_name: report.pack_name.clone(),
                                        pack_format: report.pack_format.label().to_owned(),
                                        overrides_enabled: control.texture_overrides_enabled(),
                                    },
                                );
                            }
                        }
                        self.set_info_message(format_commit_summary(verb, &report));
                        true
                    }
                    Err(err) => {
                        self.set_error_message(format!(
                            "Reload rejected; previous pack kept active. {err}"
                        ));
                        false
                    }
                }
            }
            WorkerOutcome::ImportPreview { preview } => {
                let pinned_session = control.is_some_and(|c| c.texture_hot_replacement_pinned());
                let thumb_note = preview
                    .nrm_thumbnail
                    .as_ref()
                    .map(|t| format!(" / thumb {}x{}", t.width, t.height))
                    .unwrap_or_default();
                let hint_note = if preview.ignored_hints.is_empty() {
                    String::new()
                } else {
                    format!(" / {} ignored hint(s)", preview.ignored_hints.len())
                };
                let summary = if preview.inspection_only {
                    format!(
                        "Inspected {} (inspection-only; 0 imported){thumb_note}{hint_note}.",
                        preview.source_label
                    )
                } else {
                    format!(
                        "Preview ready: {} proven, {} manual, {} unmatched, {} ambiguous, {} unsupported{thumb_note}{hint_note}.",
                        preview.counts.proven,
                        preview.counts.manual,
                        preview.counts.unmatched,
                        preview.counts.ambiguous,
                        preview.counts.unsupported,
                    )
                };
                self.import_preview = Some(ImportPreviewView::from_pinned(*preview, pinned_session));
                self.set_info_message(summary);
                false
            }
            WorkerOutcome::ImportStaged { staged } => {
                let Some(control) = control else {
                    self.set_error_message("Texture import requires wgpu.");
                    return false;
                };
                match commit_staged_import(*staged, control, Some(&pending_cancel)) {
                    Ok(committed) => {
                        self.active_folder = std::path::absolute(&committed.pack_dir)
                            .unwrap_or_else(|_| committed.pack_dir.clone());
                        self.last_import_tree_hash = Some(committed.tree_sha256.clone());
                        self.import_preview = None;
                        let short_tree =
                            &committed.tree_sha256[..committed.tree_sha256.len().min(12)];
                        self.set_info_message(format!(
                            "Imported {} verified overrides (tree {short_tree}…).",
                            committed.report.matched.len()
                        ));
                        true
                    }
                    Err(TextureImportError::Pack(TexturePackError::StagingCanceled)) => {
                        self.set_info_message("Texture import canceled; active pack unchanged.");
                        false
                    }
                    Err(err) => {
                        self.set_error_message(format!(
                            "Import rejected; active pack unchanged. {err}"
                        ));
                        false
                    }
                }
            }
            WorkerOutcome::Error(error) => {
                self.set_error_message(error);
                false
            }
        };
        if invalidate {
            crate::diagnostics_export::record(crate::diagnostics_export::Event::TextureApplied);
        }
        if let Some(control) = control {
            self.preview.sync_if_needed(control);
        }
        invalidate
    }
}

fn format_commit_summary(verb: &str, report: &TexturePackScanReport) -> String {
    let header = if report.pack_format != TexturePackFormat::Fn64Native
        && !report.pack_name.is_empty()
    {
        format!(
            "{verb} {} ({}): {} indexed overrides",
            report.pack_name,
            report.pack_format.label(),
            report.matched.len()
        )
    } else {
        format!("{verb} {} indexed overrides", report.matched.len())
    };
    let mut parts = vec![header];
    if !report.conflicts.is_empty() {
        parts.push(format!("{} format conflict(s)", report.conflicts.len()));
    }
    if !report.invalid.is_empty() {
        parts.push(format!("{} skipped file(s)", report.invalid.len()));
    }
    format!("{}.", parts.join(" / "))
}

fn stage_dropped_path(
    path: PathBuf,
    control: Option<PresentationGeometryControl>,
    cancel: &AtomicBool,
) -> WorkerOutcome {
    if let Some(ext) = unsupported_archive_extension(&path) {
        return WorkerOutcome::Error(format!(
            "Archive .{ext} files are not supported; drop an RT64/fn64 folder, .rtz, or .zip pack."
        ));
    }
    let is_zip = path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));
    if is_zip && is_rom_zip_archive(&path) {
        return WorkerOutcome::Error(
            "This .zip contains an N64 ROM, not a texture pack; previous pack kept active.".into(),
        );
    }
    if is_zip && !looks_like_texture_pack_zip(&path) {
        // Distinguish a corrupt/unreadable ZIP (surfaced by `stage_texture_pack_dir`)
        // from a valid ZIP that holds no supported texture pack files.
        if fn64_render_wgpu::texture_pack::ZipPackArchive::open(
            &path,
            fn64_render_wgpu::texture_pack::ZipPackLimits::default(),
        )
        .is_ok()
        {
            return WorkerOutcome::Error(
                "This .zip does not contain a supported RT64 or fn64 texture pack; previous pack kept active."
                    .into(),
            );
        }
    }
    let Some(control) = control else {
        return WorkerOutcome::Error("Texture packs require the wgpu renderer.".into());
    };
    match control.stage_texture_pack_dir(&path, Some(cancel), false) {
        Ok(staged) if !staged.has_blocking_errors() && staged.matched_count() == 0 => {
            let name = staged.report().pack_name.clone();
            WorkerOutcome::Error(format!(
                "No supported fn64 or RT64 textures found in {name} (standalone Rice folders without rt64.json are not supported); previous pack kept active."
            ))
        }
        Ok(staged) => WorkerOutcome::Staged {
            staged,
            set_active_dir: true,
            verb: "Loaded",
        },
        Err(TexturePackError::StagingCanceled) => WorkerOutcome::Message {
            message: "Texture scan canceled; previous pack kept active.".into(),
            invalidate: false,
        },
        Err(TexturePackError::UnsupportedArchive { extension, .. }) => WorkerOutcome::Error(format!(
            "Archive .{extension} files are not supported; drop an RT64/fn64 folder, .rtz, or .zip pack."
        )),
        Err(err) => WorkerOutcome::Error(format!(
            "Cannot load pack; previous pack kept active. {err}"
        )),
    }
}

#[cfg(test)]
fn open_folder(path: &Path, opener: &mut Command) -> Result<Child, String> {
    crate::save_file::open_folder_with_command(path, opener)
}

#[cfg(target_os = "macos")]
fn pick_folder() -> Result<Option<PathBuf>, String> {
    let output = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "POSIX path of (choose folder with prompt \"Choose a local HD texture pack folder\")",
        ])
        .output()
        .map_err(|err| format!("Cannot open folder dialog: {err}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "Chosen folder path is not UTF-8; drop the folder instead.".to_owned())?;
    let path = path.trim_end_matches('\n').trim_end_matches('/');
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

#[cfg(windows)]
fn pick_folder() -> Result<Option<PathBuf>, String> {
    let script = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
        Add-Type -AssemblyName System.Windows.Forms; \
        $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
        $d.Description = 'Choose a local HD texture pack folder'; \
        if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.SelectedPath }";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .map_err(|_| {
            "Cannot open folder dialog: drop a texture pack folder onto the window.".to_owned()
        })?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "Chosen folder path is not UTF-8; drop the folder instead.".to_owned())?;
    let path = path.trim();
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_folder() -> Result<Option<PathBuf>, String> {
    let try_tool = |cmd: &str, args: &[&str]| -> Option<Result<Option<PathBuf>, String>> {
        let output = Command::new(cmd).args(args).output().ok()?;
        if !output.status.success() {
            return Some(Ok(None));
        }
        let text = match String::from_utf8(output.stdout) {
            Ok(s) => s,
            Err(_) => {
                return Some(Err(
                    "Chosen folder path is not UTF-8; drop the folder instead.".to_owned(),
                ))
            }
        };
        let path = text.trim();
        Some(Ok((!path.is_empty()).then(|| PathBuf::from(path))))
    };
    if let Some(res) = try_tool(
        "zenity",
        &[
            "--file-selection",
            "--directory",
            "--title=Choose a local HD texture pack folder",
        ],
    ) {
        return res;
    }
    if let Some(res) = try_tool("kdialog", &["--getexistingdirectory"]) {
        return res;
    }
    Err("No folder dialog available: drop a texture pack folder onto the window.".to_owned())
}

#[cfg(target_os = "macos")]
fn pick_file(extension: &str, prompt: &str) -> Result<Option<PathBuf>, String> {
    let escaped_prompt = prompt.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "POSIX path of (choose file with prompt \"{escaped_prompt}\" of type {{\"{extension}\"}})"
    );
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
        .map_err(|err| format!("Cannot open file dialog: {err}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "Chosen file path is not UTF-8.".to_owned())?;
    let path = path.trim_end_matches('\n');
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

#[cfg(windows)]
fn pick_file(extension: &str, prompt: &str) -> Result<Option<PathBuf>, String> {
    let escaped_prompt = prompt.replace('\'', "''");
    let script = format!(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
        Add-Type -AssemblyName System.Windows.Forms; \
        $d = New-Object System.Windows.Forms.OpenFileDialog; \
        $d.Title = '{escaped_prompt}'; \
        $d.Filter = '*.{extension}|*.{extension}|All files|*.*'; \
        if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{ Write-Output $d.FileName }}"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", &script])
        .output()
        .map_err(|_| format!("Cannot open .{extension} file dialog."))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "Chosen file path is not UTF-8.".to_owned())?;
    let path = path.trim();
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_file(extension: &str, prompt: &str) -> Result<Option<PathBuf>, String> {
    let title_arg = format!("--title={prompt}");
    let filter_arg = format!("--file-filter=*.{extension}");
    if let Ok(output) = Command::new("zenity")
        .args(["--file-selection", &title_arg, &filter_arg])
        .output()
    {
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8(output.stdout)
            .map_err(|_| "Chosen file path is not UTF-8.".to_owned())?;
        let path = text.trim();
        return Ok((!path.is_empty()).then(|| PathBuf::from(path)));
    }
    Err(format!(
        "No file dialog available: drop a .{extension} file onto the window."
    ))
}

#[cfg(target_os = "macos")]
fn pick_pack_archive() -> Result<Option<PathBuf>, String> {
    let script = "POSIX path of (choose file with prompt \"Choose a community HD texture pack (.zip or .rtz)\" of type {\"zip\", \"rtz\"})";
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .output()
        .map_err(|err| format!("Cannot open pack dialog: {err}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "Chosen pack path is not UTF-8; drop the pack instead.".to_owned())?;
    let path = path.trim_end_matches('\n');
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

#[cfg(windows)]
fn pick_pack_archive() -> Result<Option<PathBuf>, String> {
    let script = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
        Add-Type -AssemblyName System.Windows.Forms; \
        $d = New-Object System.Windows.Forms.OpenFileDialog; \
        $d.Title = 'Choose a community HD texture pack (.zip or .rtz)'; \
        $d.Filter = 'Texture Packs (*.zip;*.rtz)|*.zip;*.rtz|All files|*.*'; \
        if ($d.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $d.FileName }";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .map_err(|_| {
            "Cannot open pack dialog: drop a texture pack folder, .zip, or .rtz onto the window."
                .to_owned()
        })?;
    if !output.status.success() {
        return Ok(None);
    }
    let path = String::from_utf8(output.stdout)
        .map_err(|_| "Chosen pack path is not UTF-8; drop the pack instead.".to_owned())?;
    let path = path.trim();
    Ok((!path.is_empty()).then(|| PathBuf::from(path)))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn pick_pack_archive() -> Result<Option<PathBuf>, String> {
    if let Ok(output) = Command::new("zenity")
        .args([
            "--file-selection",
            "--title=Choose a community HD texture pack (.zip or .rtz)",
            "--file-filter=Texture Packs (*.zip *.rtz) | *.zip *.rtz",
        ])
        .output()
    {
        if !output.status.success() {
            return Ok(None);
        }
        let text = String::from_utf8(output.stdout)
            .map_err(|_| "Chosen pack path is not UTF-8; drop the pack instead.".to_owned())?;
        let path = text.trim();
        return Ok((!path.is_empty()).then(|| PathBuf::from(path)));
    }
    Err(
        "No pack dialog available: drop a texture pack folder, .zip, or .rtz onto the window."
            .to_owned(),
    )
}

fn run(
    action: TextureAction,
    active_path: PathBuf,
    default_path: PathBuf,
    control: Option<PresentationGeometryControl>,
    cancel: &AtomicBool,
) -> (WorkerOutcome, Option<Child>) {
    match action {
        TextureAction::OpenFolder => {
            match crate::save_file::open_folder_in_os(&active_path) {
                Ok(()) => (
                    WorkerOutcome::Message {
                        message: "Folder opener started.".into(),
                        invalidate: false,
                    },
                    None,
                ),
                Err(err) => (WorkerOutcome::Error(err), None),
            }
        }
        TextureAction::CopyPath => {
            let outcome = match active_path.to_str() {
                None => WorkerOutcome::Error("Path is not valid Unicode.".into()),
                Some(text) => match crate::clipboard::copy(text) {
                    Ok(()) => WorkerOutcome::Message {
                        message: "Texture path copied.".into(),
                        invalidate: false,
                    },
                    Err(err) => WorkerOutcome::Error(format!("Cannot copy path. {err}")),
                },
            };
            (outcome, None)
        }
        TextureAction::ChooseFolder => {
            let outcome = match pick_folder() {
                Ok(Some(chosen)) => stage_dropped_path(chosen, control, cancel),
                Ok(None) => WorkerOutcome::Message {
                    message: "Folder selection canceled.".into(),
                    invalidate: false,
                },
                Err(err) => WorkerOutcome::Error(err),
            };
            (outcome, None)
        }
        TextureAction::AddPack => {
            let outcome = match pick_pack_archive() {
                Ok(Some(chosen)) => stage_dropped_path(chosen, control, cancel),
                Ok(None) => WorkerOutcome::Message {
                    message: "Pack selection canceled.".into(),
                    invalidate: false,
                },
                Err(err) => WorkerOutcome::Error(err),
            };
            (outcome, None)
        }
        TextureAction::ResetFolder => {
            let outcome = match control {
                None => WorkerOutcome::Error("Reload requires wgpu.".into()),
                Some(control) => match control.stage_texture_pack_dir(&default_path, Some(cancel), true)
                {
                    Ok(staged) => WorkerOutcome::Staged {
                        staged,
                        set_active_dir: true,
                        verb: "Restored default folder:",
                    },
                    Err(TexturePackError::StagingCanceled) => WorkerOutcome::Message {
                        message: "Texture scan canceled; previous pack kept active.".into(),
                        invalidate: false,
                    },
                    Err(err) => WorkerOutcome::Error(format!("Reload failed. {err}")),
                },
            };
            (outcome, None)
        }
        TextureAction::Reload => {
            let allow_missing = active_path == default_path;
            let outcome = match control {
                None => WorkerOutcome::Error("Reload requires wgpu.".into()),
                Some(control) => {
                    match control.stage_texture_pack_dir(&active_path, Some(cancel), allow_missing) {
                        Ok(staged) => WorkerOutcome::Staged {
                            staged,
                            set_active_dir: false,
                            verb: "Reloaded",
                        },
                        Err(TexturePackError::StagingCanceled) => WorkerOutcome::Message {
                            message: "Texture scan canceled; previous pack kept active.".into(),
                            invalidate: false,
                        },
                        Err(err) => WorkerOutcome::Error(format!("Reload failed. {err}")),
                    }
                }
            };
            (outcome, None)
        }
        TextureAction::SetDump(enabled) => {
            let outcome = match control {
                None => WorkerOutcome::Error("Dumping requires wgpu.".into()),
                Some(control) => match control.set_texture_dump_enabled(enabled) {
                    Ok(()) => WorkerOutcome::Message {
                        message: if enabled {
                            "Texture dumping on."
                        } else {
                            "Texture dumping off."
                        }
                        .into(),
                        invalidate: true,
                    },
                    Err(err) => WorkerOutcome::Error(format!("Cannot change dumping. {err}")),
                },
            };
            (outcome, None)
        }
        TextureAction::Cancel
        | TextureAction::SetOverridesEnabled(_)
        | TextureAction::Import(_) => (
            WorkerOutcome::Message {
                message: String::new(),
                invalidate: false,
            },
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render_wgpu::texture_pack::{encode_ktx2_rgba8, encode_rgba8_png};
    use std::{fs, time::Duration};

    fn valid_png_bytes(rgba: [u8; 4]) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            pixels.extend_from_slice(&rgba);
        }
        encode_rgba8_png(4, 4, &pixels).unwrap()
    }

    fn valid_ktx2_bytes(rgba: [u8; 4]) -> Vec<u8> {
        let mut mip0 = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            mip0.extend_from_slice(&rgba);
        }
        encode_ktx2_rgba8(4, 4, &[&mip0], true).unwrap()
    }

    fn complete(
        folder: &mut TextureFolder,
        control: &PresentationGeometryControl,
        action: TextureAction,
    ) -> bool {
        let (tx, rx) = mpsc::channel();
        let immediate = folder.start(action, Some(control.clone()), move || {
            tx.send(std::thread::current().id()).unwrap()
        });
        if immediate || folder.pending.is_none() {
            return immediate;
        }
        assert_ne!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            std::thread::current().id()
        );
        folder.poll(Some(control))
    }

    fn complete_drop(
        folder: &mut TextureFolder,
        control: &PresentationGeometryControl,
        path: PathBuf,
    ) -> bool {
        let (tx, rx) = mpsc::channel();
        folder.drop_path(path, Some(control.clone()), move || {
            tx.send(std::thread::current().id()).unwrap()
        });
        if folder.pending.is_none() {
            return false;
        }
        assert_ne!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            std::thread::current().id()
        );
        folder.poll(Some(control))
    }

    #[cfg(unix)]
    #[test]
    fn drawer_visuals_opener_reports_launch_before_foreground_exit_one() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new folder");
        let (release, gate) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut opener = Command::new("/bin/sh");
            opener
                .args(["-c", "read -r line; exit 1"])
                .stdin(OwnedFd::from(gate));
            let result = open_folder(&path, &mut opener);
            tx.send(result.is_ok()).unwrap();
            result.unwrap().wait().unwrap().code()
        });
        let started = rx.recv_timeout(Duration::from_secs(5));
        drop(release);
        assert_eq!(worker.join().unwrap(), Some(1));
        assert_eq!(started, Ok(true));
    }

    #[test]
    fn drawer_visuals_missing_opener_creates_the_copyable_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new folder");
        let mut missing = Command::new(dir.path().join("missing"));
        assert!(open_folder(&path, &mut missing)
            .unwrap_err()
            .contains("Copy Path"));
        assert!(path.is_dir());
    }

    #[test]
    fn drawer_visuals_reload_empty_malformed_updated_and_failed_texture_folders() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let id = "d".repeat(64);
        let sha = RomSha256::try_new(&id).unwrap();
        let control = PresentationGeometryControl::default();
        let mut video = VideoConfig {
            rom_sha: Some(id),
            ..Default::default()
        };
        let mut folder = TextureFolder::new(
            &video,
            &ProfilePaths::from_config_override(paths.config_dir()),
        )
        .unwrap();
        assert_eq!(folder.active_folder, paths.textures_dir().join(sha.as_str()));
        assert_eq!(folder.dumps, folder.active_folder.join("dumps"));
        assert!(folder
            .snapshot(&video)
            .as_ui()
            .inactive_reason
            .unwrap()
            .contains("wgpu renderer"));
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
        assert_eq!(control.configure_texture_pack(config).unwrap(), 0);
        video.geometry_control = Some(control.clone());
        assert!(folder
            .snapshot(&video)
            .as_ui()
            .inactive_reason
            .unwrap()
            .contains("1×"));
        video.resolution_override = Some(RenderResolution::Double);
        assert!(folder
            .snapshot(&video)
            .as_ui()
            .inactive_reason
            .unwrap()
            .contains("this field"));
        video.staged_render_scale = 2;
        assert_eq!(folder.snapshot(&video).as_ui().inactive_reason, None);

        // Empty folder reloads cleanly.
        fs::create_dir_all(&folder.active_folder).unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(0));

        // Non-key filename is reported as InvalidKey without crashing.
        fs::write(folder.active_folder.join("bad.png"), b"bad").unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.indexed, Some(0));
            assert_eq!(ui.invalid_total, 1);
            assert_eq!(ui.invalid[0].file_name, "bad.png");
            assert_eq!(ui.invalid[0].category, "bad key");
        }

        // Valid PNG + KTX2 for same hash: KTX2 wins and reports a format conflict.
        let key = "e".repeat(32);
        let png = folder.active_folder.join(format!("{key}.png"));
        fs::write(&png, valid_png_bytes([10, 20, 30, 255])).unwrap();
        fs::write(png.with_extension("ktx2"), valid_ktx2_bytes([200, 100, 50, 255])).unwrap();
        let generation = control.texture_pack().overrides_generation();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.indexed, Some(1));
            assert_eq!(ui.matched_total, 1);
            assert_eq!(ui.matched[0].format, "KTX2");
            assert_eq!(ui.conflicts_total, 1);
            assert_eq!(ui.conflicts[0].winner_file, format!("{key}.ktx2"));
            assert_eq!(ui.conflicts[0].shadowed_file, format!("{key}.png"));
        }
        assert_ne!(generation, control.texture_pack().overrides_generation());

        // Malformed keyed PNG rejects the reload and preserves previous working generation!
        // Active pack's matched & conflict previews stay visible alongside the rejected error list.
        fs::write(&png, b"corrupt png payload").unwrap();
        let preserved_gen = control.texture_pack().overrides_generation();
        assert!(!complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(preserved_gen, control.texture_pack().overrides_generation());
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.indexed, Some(1));
            assert_eq!(ui.matched_total, 1);
            assert_eq!(ui.conflicts_total, 1);
            assert!(ui.rejected_preview);
            assert!(ui.message_is_error);
            assert!(ui
                .invalid
                .iter()
                .any(|item| item.file_name == format!("{key}.png")
                    && item.category == "malformed image"));
            assert!(ui.message.unwrap().contains("previous pack kept active"));
        }
        // Unrelated info actions while rejected_preview is shown must not set message_is_error.
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetOverridesEnabled(false)
        ));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert!(ui.rejected_preview);
            assert!(!ui.message_is_error);
        }
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetOverridesEnabled(true)
        ));

        // Fix PNG back and verify toggle overrides + dump cleanly.
        fs::write(&png, valid_png_bytes([10, 20, 30, 255])).unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert!(!folder.snapshot(&video).as_ui().rejected_preview);

        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetOverridesEnabled(false)
        ));
        assert!(!folder.snapshot(&video).as_ui().overrides_enabled);
        assert!(folder
            .snapshot(&video)
            .as_ui()
            .inactive_reason
            .unwrap()
            .contains("disabled"));
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetOverridesEnabled(true)
        ));
        assert!(folder.snapshot(&video).as_ui().overrides_enabled);

        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetDump(true)
        ));
        assert!(folder.snapshot(&video).as_ui().dumping);
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetDump(false)
        ));
        assert!(!folder.snapshot(&video).as_ui().dumping);

        // Non-directory path preserves previous generation.
        fs::rename(&folder.active_folder, dir.path().join("previous")).unwrap();
        fs::write(&folder.active_folder, b"not a directory").unwrap();
        let generation = control.texture_pack().overrides_generation();
        assert!(!complete(&mut folder, &control, TextureAction::Reload));
        assert!(folder.message.as_ref().unwrap().contains("Reload failed"));
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(1));
        assert_eq!(generation, control.texture_pack().overrides_generation());
        fs::remove_file(&folder.active_folder).unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(0));
    }

    #[test]
    fn drawer_local_pack_drop_archive_rejection_reset_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let id = "a".repeat(64);
        let sha = RomSha256::try_new(&id).unwrap();
        let control = PresentationGeometryControl::default();
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
        assert_eq!(control.configure_texture_pack(config).unwrap(), 0);
        let mut video = VideoConfig {
            rom_sha: Some(id),
            resolution_override: Some(RenderResolution::Double),
            staged_render_scale: 2,
            geometry_control: Some(control.clone()),
            ..Default::default()
        };
        let mut folder = TextureFolder::new(
            &video,
            &ProfilePaths::from_config_override(paths.config_dir()),
        )
        .unwrap();

        // Create an external local pack directory with 2 valid overrides.
        let ext_pack = dir.path().join("my_hd_pack");
        fs::create_dir_all(&ext_pack).unwrap();
        let key1 = "1".repeat(32);
        let key2 = "2".repeat(32);
        fs::write(
            ext_pack.join(format!("{key1}.png")),
            valid_png_bytes([255, 0, 0, 255]),
        )
        .unwrap();
        fs::write(
            ext_pack.join(format!("{key2}.ktx2")),
            valid_ktx2_bytes([0, 255, 0, 255]),
        )
        .unwrap();

        // Drop the external pack folder -> atomically activates it!
        assert!(complete_drop(&mut folder, &control, ext_pack.clone()));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.indexed, Some(2));
            assert!(!ui.default_folder);
            assert_eq!(ui.matched_total, 2);
            assert_eq!(ui.invalid_total, 0);
            assert_eq!(ui.conflicts_total, 0);
        }

        // Dropping an unsupported archive (.htc / .hts) rejects loudly
        // and preserves the active external pack generation; dropping a
        // malformed .zip or .rtz fails loudly with archive diagnostics while
        // preserving active pack generation; dropping a .nrm routes through M3
        // read-only inspection.
        let active_gen = control.texture_pack().overrides_generation();
        for archive_name in ["pack.htc", "pack.hts"] {
            let archive_path = dir.path().join(archive_name);
            fs::write(&archive_path, b"PK\x03\x04").unwrap();
            assert!(!complete_drop(&mut folder, &control, archive_path));
            assert_eq!(control.texture_pack().overrides_generation(), active_gen);
            assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(2));
            assert!(folder
                .message
                .as_ref()
                .unwrap()
                .contains("are not supported"));
        }
        for bad_pack_name in ["corrupt.zip", "corrupt.rtz"] {
            let bad_pack = dir.path().join(bad_pack_name);
            fs::write(&bad_pack, b"PK\x03\x04").unwrap();
            assert!(!complete_drop(&mut folder, &control, bad_pack));
            assert_eq!(control.texture_pack().overrides_generation(), active_gen);
            assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(2));
            assert!(folder
                .message
                .as_ref()
                .unwrap()
                .contains("previous pack kept active"));
        }
        let bad_nrm = dir.path().join("mod.nrm");
        fs::write(&bad_nrm, b"PK\x03\x04").unwrap();
        assert!(!complete_drop(&mut folder, &control, bad_nrm));
        assert_eq!(control.texture_pack().overrides_generation(), active_gen);
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(2));
        assert!(folder
            .message
            .as_ref()
            .unwrap()
            .contains("unsafe or malformed .nrm"));

        // Resetting to default folder restores the default per-ROM directory.
        assert!(complete(&mut folder, &control, TextureAction::ResetFolder));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert!(ui.default_folder);
            assert_eq!(ui.indexed, Some(0));
        }

        // Accidental non-directory or unsupported archive drops during an
        // in-flight scan must NOT cancel the active scan.
        let stray_file = dir.path().join("notes.txt");
        fs::write(&stray_file, b"hello").unwrap();
        let stray_htc = dir.path().join("ignored.htc");
        fs::write(&stray_htc, b"HTC!").unwrap();

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let ext_pack_keep = ext_pack.clone();
        let control_keep = control.clone();
        folder.spawn_worker(
            move |cancel| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                (
                    stage_dropped_path(ext_pack_keep, Some(control_keep), &cancel),
                    None,
                )
            },
            move || {
                let _ = done_tx.send(());
            },
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        folder.drop_path(stray_file, Some(control.clone()), || {});
        assert!(folder.pending.is_some(), "non-dir drop must not cancel in-flight scan");
        assert!(folder.message_is_error);
        folder.drop_path(stray_htc, Some(control.clone()), || {});
        assert!(folder.pending.is_some(), "unsupported archive drop must not cancel in-flight scan");
        let _ = release_tx.send(());
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(folder.poll(Some(&control)));
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(2));

        // Reset back to default before testing explicit cancel.
        assert!(complete(&mut folder, &control, TextureAction::ResetFolder));
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(0));

        // Canceling an in-flight staged job prevents any generation swap even if
        // the background worker subsequently finishes.
        let gen_before_cancel = control.texture_pack().overrides_generation();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let ext_pack_for_worker = ext_pack.clone();
        let control_for_worker = control.clone();
        folder.spawn_worker(
            move |cancel| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                (
                    stage_dropped_path(ext_pack_for_worker, Some(control_for_worker), &cancel),
                    None,
                )
            },
            || {},
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(folder.snapshot(&video).as_ui().busy);
        assert!(!folder.start(TextureAction::Cancel, Some(control.clone()), || {}));
        assert!(!folder.snapshot(&video).as_ui().busy);
        assert!(folder
            .message
            .as_ref()
            .unwrap()
            .contains("canceled; previous pack kept active"));
        let _ = release_tx.send(());
        // Poll must not commit the canceled worker's result.
        assert!(!folder.poll(Some(&control)));
        assert_eq!(
            control.texture_pack().overrides_generation(),
            gen_before_cancel
        );
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(0));
        video.staged_render_scale = 2;
    }

    #[test]
    fn late_cancel_after_import_worker_staging_preserves_renderer_generation() {
        use fn64_render_wgpu::texture_pack::{
            compute_admitted_rt64_v5_hash, TileBindingParams, TmemGpuProjection,
        };

        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let id = "b".repeat(64);
        let sha = RomSha256::try_new(&id).unwrap();
        let control = PresentationGeometryControl::default();
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
        assert_eq!(control.configure_texture_pack(config).unwrap(), 0);
        let video = VideoConfig {
            rom_sha: Some(id),
            resolution_override: Some(RenderResolution::Double),
            staged_render_scale: 2,
            geometry_control: Some(control.clone()),
            ..Default::default()
        };
        let mut folder = TextureFolder::new(
            &video,
            &ProfilePaths::from_config_override(paths.config_dir()),
        )
        .unwrap();

        // Record an admitted 4x1 RGBA16 tile observation for active ROM D.
        let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
        let mut proj = TmemGpuProjection {
            bytes: [0u8; 4096],
            validity_words: [0u32; 128],
        };
        for (i, &b) in raw_rgba16.iter().enumerate() {
            proj.bytes[i] = b;
            proj.validity_words[i >> 5] |= 1 << (i & 31);
        }
        let tile = TileBindingParams {
            tmem_word_address: 0,
            line_words: 1,
            mask_s: 0,
            shift_s: 0,
            mode_s_mirror: 0,
            mode_s_clamp: 1,
            mask_t: 0,
            shift_t: 0,
            mode_t_mirror: 0,
            mode_t_clamp: 1,
            low_s: 0,
            low_t: 0,
            high_s: 3 << 2,
            high_t: 0,
            bound: 1,
            format: 0,
            pixel_size: 2,
            palette: 0,
            lut_mode: 0,
            reserved_zero: 0,
        };
        let v5 = compute_admitted_rt64_v5_hash(&proj, tile).unwrap();
        control.texture_pack().record_observed_tmem_tile(&proj, tile);

        let pack_dir = dir.path().join("rt64_late_cancel");
        fs::create_dir_all(&pack_dir).unwrap();
        fs::write(
            pack_dir.join("tex.png"),
            valid_png_bytes([10, 220, 40, 255]),
        )
        .unwrap();
        fs::write(
            pack_dir.join("rt64.json"),
            format!(
                r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"tex.png"}}]}}"#,
                v5.to_hex()
            ),
        )
        .unwrap();

        let preview = preview_directory_import(&pack_dir, &sha, &control, None).unwrap();
        assert_eq!(preview.counts.proven, 1);

        let initial_folder = folder.active_folder.clone();
        let start_gen = control.texture_pack().overrides_generation();
        folder.import_preview = Some(ImportPreviewView::from_pinned(preview.clone(), false));

        // 1. Start Confirm, wait for the worker thread to finish staging and
        // enqueue WorkerOutcome::ImportStaged, then issue a late Cancel BEFORE
        // poll() runs on the UI owner thread.
        let (done_tx, done_rx) = mpsc::channel();
        assert!(!folder.start(
            TextureAction::Import(TextureImportAction::Confirm),
            Some(control.clone()),
            move || {
                let _ = done_tx.send(());
            },
        ));
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("import staging worker finishes");

        // Staging finished on worker, but renderer MUST NOT have swapped yet!
        assert_eq!(
            control.texture_pack().overrides_generation(),
            start_gen,
            "worker thread must stage only and never commit renderer generation"
        );

        // Late Cancel arrives on UI thread before poll() drains ImportStaged.
        assert!(!folder.start(TextureAction::Cancel, Some(control.clone()), || {}));
        assert!(
            !folder.poll(Some(&control)),
            "poll() must not commit a canceled staged import"
        );
        assert_eq!(
            control.texture_pack().overrides_generation(),
            start_gen,
            "late cancel must keep renderer on previous generation"
        );
        assert_eq!(
            folder.active_folder, initial_folder,
            "late cancel must keep UI active_folder unchanged"
        );
        assert!(folder
            .message
            .as_ref()
            .unwrap()
            .contains("canceled; previous pack kept active"));

        // 2. Confirm again without canceling: poll() commits atomically on UI thread!
        folder.import_preview = Some(ImportPreviewView::from_pinned(preview, false));
        let (done_tx2, done_rx2) = mpsc::channel();
        assert!(!folder.start(
            TextureAction::Import(TextureImportAction::Confirm),
            Some(control.clone()),
            move || {
                let _ = done_tx2.send(());
            },
        ));
        done_rx2
            .recv_timeout(Duration::from_secs(5))
            .expect("second import staging worker finishes");
        assert_eq!(control.texture_pack().overrides_generation(), start_gen);
        assert!(
            folder.poll(Some(&control)),
            "uncanceled poll() commits staged import on UI thread"
        );
        assert_eq!(
            control.texture_pack().overrides_generation(),
            start_gen + 1
        );
        assert_ne!(folder.active_folder, initial_folder);
        assert_eq!(folder.snapshot(&video).as_ui().indexed, Some(1));
    }

    #[test]
    fn community_rt64_folder_zip_and_rtz_drop_persists_per_game_and_refuses_empty_or_rom_zips() {
        use fn64_render_wgpu::texture_pack::encode_dds_rgba8;

        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let id = "c".repeat(64);
        let sha = RomSha256::try_new(&id).unwrap();
        let control = PresentationGeometryControl::default();
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
        assert_eq!(control.configure_texture_pack(config).unwrap(), 0);
        let video = VideoConfig {
            rom_sha: Some(id),
            resolution_override: Some(RenderResolution::Double),
            staged_render_scale: 2,
            geometry_control: Some(control.clone()),
            ..Default::default()
        };
        let mut folder = TextureFolder::new(
            &video,
            &ProfilePaths::from_config_override(paths.config_dir()),
        )
        .unwrap();

        // 1. Drop an RT64 folder using `autoPath: "rice"` + empty path + paired _rgb/_a PNGs.
        let rt64_dir = dir.path().join("synth_rt64_folder");
        fs::create_dir_all(rt64_dir.join("ui/badges")).unwrap();
        fs::write(
            rt64_dir.join("rt64.json"),
            br#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rice"},"textures":[{"hashes":{"rt64":"1122334455667788","rice":"11223344#0#2"},"path":""}]}"#,
        )
        .unwrap();
        fs::write(
            rt64_dir.join("ui/badges/SYNTH#11223344#0#2_rgb.png"),
            valid_png_bytes([220, 40, 80, 255]),
        )
        .unwrap();
        fs::write(
            rt64_dir.join("ui/badges/SYNTH#11223344#0#2_a.png"),
            valid_png_bytes([200, 200, 200, 255]),
        )
        .unwrap();

        assert!(complete_drop(&mut folder, &control, rt64_dir.clone()));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.pack_name, Some("synth_rt64_folder"));
            assert_eq!(ui.pack_format, Some("RT64 folder"));
            assert_eq!(ui.indexed, Some(1));
            assert!(!ui.default_folder);
        }
        let persisted = load_persisted_pack_for_rom(&paths.textures_dir(), &sha)
            .expect("RT64 folder persisted for ROM");
        assert_eq!(persisted.pack_format, "RT64 folder");
        assert!(persisted.overrides_enabled);

        // 2. Drop an RT64 .zip archive (`rt64.json` inside wrapper folder + `.png` -> `.dds` probe).
        let dds_zip = encode_dds_rgba8(4, 4, &[&[10, 240, 120, 255].repeat(16)]).unwrap();
        let rt64_zip_path = dir.path().join("synth_rt64_pack.zip");
        let zip_bytes = crate::zip_fixture::build_zip(&[
            (
                "PackRoot/rt64.json",
                br#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rice"},"textures":[{"hashes":{"rt64":"aabbccdd11223344"},"path":"nested/hero.png"}]}"#,
                8,
            ),
            ("PackRoot/nested/hero.dds", &dds_zip, 0),
        ]);
        fs::write(&rt64_zip_path, &zip_bytes).unwrap();
        assert!(is_pack_archive_file(&rt64_zip_path));
        assert!(!is_zipped_rom_file(&rt64_zip_path));
        assert!(complete_drop(&mut folder, &control, rt64_zip_path.clone()));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.pack_name, Some("synth_rt64_pack.zip"));
            assert_eq!(ui.pack_format, Some("RT64 .zip"));
            assert_eq!(ui.indexed, Some(1));
        }

        // 3. A zipped ROM must be recognized as a zipped ROM and refused even if dropped into `drop_path`.
        let gen_before_rom_zip = control.texture_pack().overrides_generation();
        let rom_zip = dir.path().join("synth_rom.zip");
        fs::write(
            &rom_zip,
            crate::zip_fixture::build_zip(&[("synth.z64", &[0x80, 0x37, 0x12, 0x40], 0)]),
        )
        .unwrap();
        assert!(!is_pack_archive_file(&rom_zip));
        assert!(is_zipped_rom_file(&rom_zip));
        assert!(!complete_drop(&mut folder, &control, rom_zip.clone()));
        assert_eq!(control.texture_pack().overrides_generation(), gen_before_rom_zip);
        assert!(folder.message.as_ref().unwrap().contains("N64 ROM"));
        // Also refused through `stage_dropped_path` (the `Add Pack...` code path).
        assert!(matches!(
            stage_dropped_path(rom_zip, Some(control.clone()), &AtomicBool::new(false)),
            WorkerOutcome::Error(msg) if msg.contains("N64 ROM")
        ));

        // 4. A 0-match pack (e.g., standalone Rice folder with no `rt64.json` or empty folder)
        // must be refused cleanly without replacing the active pack or overwriting persistence.
        let empty_pack = dir.path().join("standalone_rice_no_json");
        fs::create_dir_all(&empty_pack).unwrap();
        fs::write(
            empty_pack.join("SYNTH#AABBCCDD#0#2_all.png"),
            valid_png_bytes([1, 2, 3, 255]),
        )
        .unwrap();
        assert!(!complete_drop(&mut folder, &control, empty_pack));
        assert_eq!(control.texture_pack().overrides_generation(), gen_before_rom_zip);
        assert_eq!(folder.snapshot(&video).as_ui().pack_name, Some("synth_rt64_pack.zip"));
        assert!(folder.message.as_ref().unwrap().contains("No supported"));
        assert_eq!(
            load_persisted_pack_for_rom(&paths.textures_dir(), &sha)
                .unwrap()
                .pack_name,
            "synth_rt64_pack.zip"
        );

        // 5. Drop an RT64 .rtz archive with rt64.json + .dds texture.
        let dds = encode_dds_rgba8(4, 4, &[&[0, 120, 255, 255].repeat(16)]).unwrap();
        let rt64_json = br#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"},"textures":[{"hashes":{"rt64":"0123456789abcdef"},"path":"tex/hero"}]}"#;
        let rtz_path = dir.path().join("synth_hd.rtz");
        fs::write(
            &rtz_path,
            crate::zip_fixture::build_zip(&[
                ("rt64.json", rt64_json, 8),
                ("tex/hero.dds", &dds, 0),
            ]),
        )
        .unwrap();
        assert!(is_pack_archive_file(&rtz_path));
        assert!(complete_drop(&mut folder, &control, rtz_path.clone()));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert_eq!(ui.pack_name, Some("synth_hd.rtz"));
            assert_eq!(ui.pack_format, Some("RT64 .rtz"));
            assert_eq!(ui.indexed, Some(1));
        }

        // Live toggle off updates both runtime state and per-game persisted preference.
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetOverridesEnabled(false)
        ));
        assert!(!control.texture_overrides_enabled());
        let persisted_off = load_persisted_pack_for_rom(&paths.textures_dir(), &sha).unwrap();
        assert!(!persisted_off.overrides_enabled);

        // ResetFolder clears custom persisted pack back to default per-ROM directory.
        assert!(complete(&mut folder, &control, TextureAction::ResetFolder));
        assert!(load_persisted_pack_for_rom(&paths.textures_dir(), &sha).is_none());
    }
}
