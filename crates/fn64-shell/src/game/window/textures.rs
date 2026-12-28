use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use fn64_render_wgpu::texture_pack::{
    unsupported_archive_extension, StagedTexturePack, TextureOverrideFormat,
    TexturePackDiagnostics, TexturePackError, TexturePackScanReport,
};
use fn64_render_wgpu::{PresentationGeometryControl, RomSha256, TexturePackConfig};
use fn64_ui::couch::{
    LocalTextures, TextureAction, TextureConflictItem, TextureInvalidItem, TextureMatchedItem,
};

use crate::profile_paths::ProfilePaths;
use crate::video_config::{RenderResolution, VideoConfig};

const PREVIEW_LIMIT: usize = 8;

pub(super) fn is_rom_file(path: &Path) -> bool {
    !path.is_dir()
        && path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                fn64_ui::couch::ROM_EXTENSIONS
                    .iter()
                    .any(|rom| ext.eq_ignore_ascii_case(rom))
            })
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
        self.matched.clear();
        self.invalid.clear();
        self.conflicts.clear();

        // Keep matched keys and format conflicts tied to the currently active
        // working pack so a rejected scan never obscures active pack state.
        if let Some(active) = diag.active_report.as_ref() {
            self.matched_total = active.matched.len();
            self.matched
                .extend(active.matched.iter().take(PREVIEW_LIMIT).map(|m| {
                    let fmt = match m.format {
                        TextureOverrideFormat::Ktx2 => "KTX2",
                        TextureOverrideFormat::Png => "PNG",
                    };
                    (m.hash.to_hex(), m.file_name.clone(), fmt, m.width, m.height)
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

pub(super) struct TextureSnapshot<'a> {
    folder: &'a str,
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
}

impl TextureSnapshot<'_> {
    pub fn as_ui(&self) -> LocalTextures<'_> {
        LocalTextures {
            folder: self.folder,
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
        }
    }
}

pub(super) struct TextureFolder {
    default_folder: PathBuf,
    active_folder: PathBuf,
    dumps: PathBuf,
    drop_hovered: bool,
    pending: Option<PendingJob>,
    message: Option<String>,
    message_is_error: bool,
    preview: PreviewCache,
}

impl TextureFolder {
    pub fn new(video: &VideoConfig, paths: &ProfilePaths) -> Option<Self> {
        let sha = RomSha256::try_new(video.rom_sha.as_ref()?).ok()?;
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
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
            preview.sync_if_needed(control);
        }
        Some(Self {
            default_folder,
            active_folder,
            dumps,
            drop_hovered: false,
            pending: None,
            message: None,
            message_is_error: false,
            preview,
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

        TextureSnapshot {
            folder: self
                .active_folder
                .to_str()
                .unwrap_or("Path is not valid Unicode"),
            default_folder: self.active_folder == self.default_folder,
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
        if action == TextureAction::Cancel {
            if let Some(pending) = self.pending.take() {
                pending.cancel.store(true, Ordering::Release);
                self.set_info_message("Texture scan canceled; previous pack kept active.");
            }
            return false;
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

    /// Stage a dropped local texture pack directory off the window and
    /// emulation threads. Validates that the drop is actually a directory pack
    /// BEFORE canceling any in-flight scan so accidental non-directory or
    /// archive drops never interrupt a valid active scan.
    pub fn drop_path(
        &mut self,
        path: PathBuf,
        control: Option<PresentationGeometryControl>,
        wake: impl FnOnce() + Send + 'static,
    ) {
        self.drop_hovered = false;
        if let Some(ext) = unsupported_archive_extension(&path) {
            self.set_error_message(format!(
                "Archive .{ext} files are not supported; drop an unpacked folder of fn64-keyed PNG/KTX2 files."
            ));
            return;
        }
        if !path.is_dir() {
            self.set_error_message(
                "Drop a directory containing fn64-keyed PNG or KTX2 textures.",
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
        let Some(pending) = &self.pending else {
            return false;
        };
        let outcome = match pending.rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                WorkerOutcome::Error("Texture worker stopped.".into())
            }
            Ok(outcome) => outcome,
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
            WorkerOutcome::Error(error) => {
                self.set_error_message(error);
                false
            }
        };
        if let Some(control) = control {
            self.preview.sync_if_needed(control);
        }
        invalidate
    }
}

fn format_commit_summary(verb: &str, report: &TexturePackScanReport) -> String {
    let mut parts = vec![format!("{verb} {} indexed overrides", report.matched.len())];
    if !report.conflicts.is_empty() {
        parts.push(format!("{} format conflict(s)", report.conflicts.len()));
    }
    if !report.invalid.is_empty() {
        parts.push(format!("{} skipped file(s)", report.invalid.len()));
    }
    format!("{}.", parts.join(" · "))
}

fn stage_dropped_path(
    path: PathBuf,
    control: Option<PresentationGeometryControl>,
    cancel: &AtomicBool,
) -> WorkerOutcome {
    if let Some(ext) = unsupported_archive_extension(&path) {
        return WorkerOutcome::Error(format!(
            "Archive .{ext} files are not supported; drop an unpacked folder of fn64-keyed PNG/KTX2 files."
        ));
    }
    let Some(control) = control else {
        return WorkerOutcome::Error("Texture packs require the wgpu renderer.".into());
    };
    match control.stage_texture_pack_dir(&path, Some(cancel), false) {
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
            "Archive .{extension} files are not supported; drop an unpacked folder of fn64-keyed PNG/KTX2 files."
        )),
        Err(err) => WorkerOutcome::Error(format!(
            "Cannot load pack; previous pack kept active. {err}"
        )),
    }
}

fn open_folder(path: &Path, opener: &mut Command) -> Result<Child, String> {
    std::fs::create_dir_all(path).map_err(|err| format!("Cannot create folder. {err}"))?;
    opener
        .arg(path)
        .spawn()
        .map_err(|_| "Cannot open this folder. Use Copy Path to open it manually.".into())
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

fn run(
    action: TextureAction,
    active_path: PathBuf,
    default_path: PathBuf,
    control: Option<PresentationGeometryControl>,
    cancel: &AtomicBool,
) -> (WorkerOutcome, Option<Child>) {
    match action {
        TextureAction::OpenFolder => {
            let opener = if cfg!(target_os = "macos") {
                "/usr/bin/open"
            } else if cfg!(windows) {
                "explorer.exe"
            } else {
                "xdg-open"
            };
            match open_folder(&active_path, &mut Command::new(opener)) {
                Ok(child) => (
                    WorkerOutcome::Message {
                        message: "Folder opener started.".into(),
                        invalidate: false,
                    },
                    Some(child),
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
        TextureAction::Cancel | TextureAction::SetOverridesEnabled(_) => (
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

        // Dropping an unsupported archive (.zip / .htc / .nrm) rejects loudly
        // and preserves the active external pack generation!
        let active_gen = control.texture_pack().overrides_generation();
        for archive_name in ["pack.zip", "pack.htc", "pack.hts", "mod.nrm"] {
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

        // Resetting to default folder restores the default per-ROM directory.
        assert!(complete(&mut folder, &control, TextureAction::ResetFolder));
        {
            let snap = folder.snapshot(&video);
            let ui = snap.as_ui();
            assert!(ui.default_folder);
            assert_eq!(ui.indexed, Some(0));
        }

        // Accidental non-directory or archive drops during an in-flight scan
        // must NOT cancel the active scan.
        let stray_file = dir.path().join("notes.txt");
        fs::write(&stray_file, b"hello").unwrap();
        let stray_zip = dir.path().join("ignored.zip");
        fs::write(&stray_zip, b"PK\x03\x04").unwrap();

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
        folder.drop_path(stray_zip, Some(control.clone()), || {});
        assert!(folder.pending.is_some(), "archive drop must not cancel in-flight scan");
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
}
