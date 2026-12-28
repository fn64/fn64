use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use fn64_render_wgpu::{PresentationGeometryControl, RomSha256, TexturePackConfig};
use fn64_ui::couch::{LocalTextures, TextureAction};

use crate::profile_paths::ProfilePaths;
use crate::video_config::{RenderResolution, VideoConfig};

pub(super) struct TextureFolder {
    folder: PathBuf,
    dumps: PathBuf,
    pending: Option<Receiver<Result<(TextureAction, String), String>>>,
    message: Option<String>,
}

impl TextureFolder {
    pub fn new(video: &VideoConfig, paths: &ProfilePaths) -> Option<Self> {
        let sha = RomSha256::try_new(video.rom_sha.as_ref()?).ok()?;
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
        Some(Self {
            folder: std::path::absolute(&config.override_dir).unwrap_or(config.override_dir),
            dumps: std::path::absolute(&config.dump_dir).unwrap_or(config.dump_dir),
            pending: None,
            message: None,
        })
    }

    pub fn snapshot(&self, video: &VideoConfig) -> LocalTextures<'_> {
        let stats = video
            .geometry_control
            .as_ref()
            .map(|c| c.texture_pack_stats())
            .filter(|s| s.override_dir.is_some());
        let inactive_reason = match &stats {
            None if video.geometry_control.is_none() => {
                Some("Overrides and dumps need the wgpu renderer.")
            }
            None => Some("Texture setup failed. Check the folder and restart."),
            Some(s) if !s.overrides_enabled => {
                Some("Texture overrides are disabled for this session.")
            }
            Some(_) if video.game_resolution() == RenderResolution::Native => {
                Some("wgpu replay is off at 1×. Select 2× or 4× to use overrides.")
            }
            Some(_) if video.staged_render_scale <= 1 => {
                Some("wgpu replay is inactive on this field. Overrides need an enhanced field.")
            }
            Some(_) => None,
        };
        LocalTextures {
            folder: self.folder.to_str().unwrap_or("Path is not valid Unicode"),
            dumps: self.dumps.to_str().unwrap_or("Path is not valid Unicode"),
            indexed: stats.as_ref().map(|s| s.indexed_overrides),
            dumping: stats.is_some_and(|s| s.dump_enabled),
            inactive_reason,
            busy: self.pending.is_some(),
            message: self.message.as_deref(),
        }
    }

    pub fn start(
        &mut self,
        action: TextureAction,
        control: Option<PresentationGeometryControl>,
        wake: impl FnOnce() + Send + 'static,
    ) {
        if self.pending.is_some() {
            return;
        }
        let path = self.folder.clone();
        let (tx, rx) = mpsc::channel();
        self.message = None;
        match std::thread::Builder::new()
            .name("fn64-texture-folder".into())
            .spawn(move || {
                let (result, opener) = match run(action, path, control) {
                    Ok((message, opener)) => (Ok((action, message)), opener),
                    Err(error) => (Err(error), None),
                };
                let _ = tx.send(result);
                wake();
                // Explorer can exit 1 after a successful launch. A foreground
                // file manager can outlive the drawer, so release Reload first.
                if let Some(mut child) = opener {
                    let _ = child.wait();
                }
            }) {
            Ok(_) => self.pending = Some(rx),
            Err(err) => self.message = Some(format!("Could not start texture action. {err}")),
        }
    }

    /// Only successful renderer changes require another presentation.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Texture worker stopped.".into()),
            Ok(result) => result,
        };
        self.pending = None;
        match result {
            Ok((action, message)) => {
                self.message = Some(message);
                matches!(action, TextureAction::Reload | TextureAction::SetDump(_))
            }
            Err(error) => {
                self.message = Some(error);
                false
            }
        }
    }
}

fn open_folder(path: &Path, opener: &mut Command) -> Result<Child, String> {
    std::fs::create_dir_all(path).map_err(|err| format!("Cannot create folder. {err}"))?;
    opener
        .arg(path)
        .spawn()
        .map_err(|_| "Cannot open this folder. Use Copy Path to open it manually.".into())
}

fn run(
    action: TextureAction,
    path: PathBuf,
    control: Option<PresentationGeometryControl>,
) -> Result<(String, Option<Child>), String> {
    let message = match action {
        TextureAction::OpenFolder => {
            let opener = if cfg!(target_os = "macos") {
                "/usr/bin/open"
            } else if cfg!(windows) {
                "explorer.exe"
            } else {
                "xdg-open"
            };
            let child = open_folder(&path, &mut Command::new(opener))?;
            return Ok(("Folder opener started.".into(), Some(child)));
        }
        TextureAction::CopyPath => {
            let text = path.to_str().ok_or("Path is not valid Unicode.")?;
            crate::clipboard::copy(text).map_err(|err| format!("Cannot copy path. {err}"))?;
            "Texture path copied.".into()
        }
        TextureAction::Reload => {
            let count = control
                .ok_or("Reload requires wgpu.")?
                .reload_texture_pack()
                .map_err(|err| format!("Reload failed. {err}"))?;
            format!("Reloaded {count} indexed overrides.")
        }
        TextureAction::SetDump(enabled) => {
            control
                .ok_or("Dumping requires wgpu.")?
                .set_texture_dump_enabled(enabled)
                .map_err(|err| format!("Cannot change dumping. {err}"))?;
            if enabled {
                "Texture dumping on."
            } else {
                "Texture dumping off."
            }
            .into()
        }
    };
    Ok((message, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::Duration};

    fn complete(
        folder: &mut TextureFolder,
        control: &PresentationGeometryControl,
        action: TextureAction,
    ) -> bool {
        let (tx, rx) = mpsc::channel();
        folder.start(action, Some(control.clone()), move || {
            tx.send(std::thread::current().id()).unwrap()
        });
        assert!(folder.pending.is_some());
        assert_ne!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            std::thread::current().id()
        );
        folder.poll()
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
        assert_eq!(folder.folder, paths.textures_dir().join(sha.as_str()));
        assert_eq!(folder.dumps, folder.folder.join("dumps"));
        assert!(folder
            .snapshot(&video)
            .inactive_reason
            .unwrap()
            .contains("wgpu renderer"));
        let config = TexturePackConfig::for_rom(&paths.textures_dir(), &sha);
        assert_eq!(control.configure_texture_pack(config).unwrap(), 0);
        video.geometry_control = Some(control.clone());
        assert!(folder
            .snapshot(&video)
            .inactive_reason
            .unwrap()
            .contains("1×"));
        video.resolution_override = Some(RenderResolution::Double);
        assert!(folder
            .snapshot(&video)
            .inactive_reason
            .unwrap()
            .contains("this field"));
        video.staged_render_scale = 2;
        assert_eq!(folder.snapshot(&video).inactive_reason, None);
        fs::create_dir_all(&folder.folder).unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(folder.snapshot(&video).indexed, Some(0));
        fs::write(folder.folder.join("bad.png"), b"bad").unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(folder.snapshot(&video).indexed, Some(0));
        let key = "e".repeat(32);
        let png = folder.folder.join(format!("{key}.png"));
        fs::write(&png, b"index only").unwrap();
        fs::write(png.with_extension("ktx2"), b"index only").unwrap();
        let generation = control.texture_pack().overrides_generation();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(folder.snapshot(&video).indexed, Some(1));
        assert_ne!(generation, control.texture_pack().overrides_generation());
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetDump(true)
        ));
        assert!(folder.snapshot(&video).dumping);
        assert!(complete(
            &mut folder,
            &control,
            TextureAction::SetDump(false)
        ));
        assert!(!folder.snapshot(&video).dumping);
        fs::rename(&folder.folder, dir.path().join("previous")).unwrap();
        fs::write(&folder.folder, b"not a directory").unwrap();
        let generation = control.texture_pack().overrides_generation();
        assert!(!complete(&mut folder, &control, TextureAction::Reload));
        assert!(folder.message.as_ref().unwrap().contains("Reload failed"));
        assert_eq!(folder.snapshot(&video).indexed, Some(1));
        assert_eq!(generation, control.texture_pack().overrides_generation());
        fs::remove_file(&folder.folder).unwrap();
        assert!(complete(&mut folder, &control, TextureAction::Reload));
        assert_eq!(folder.snapshot(&video).indexed, Some(0));
    }
}
