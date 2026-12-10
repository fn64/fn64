//! Persisted host audio presentation preferences (`[audio]` in `fn64.toml`).
//!
//! Host presentation only (master volume, mute, mute-on-unfocus, optional soft
//! peak compression) — never touches guest AI timing or determinism.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Session-only overrides from an external `--config` or shard-root `fn64.toml`
/// that apply for the current run without overwriting saved profile settings.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioOverrides {
    pub volume: Option<f32>,
    pub music_volume: Option<f32>,
    pub sfx_volume: Option<f32>,
    pub muted: Option<bool>,
    pub mute_on_unfocus: Option<bool>,
    pub limiter: Option<bool>,
    pub audio_pack: Option<bool>,
}

/// Live host audio presentation preferences owned by the window/overlay loop.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioConfig {
    pub master_volume: f32,
    pub music_volume: f32,
    pub sfx_volume: f32,
    pub muted: bool,
    pub mute_on_unfocus: bool,
    pub limiter_enabled: bool,
    pub custom_audio_pack_enabled: bool,
    pub persist: bool,
    pub config_dir_override: Option<PathBuf>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            master_volume: 1.0,
            music_volume: 1.0,
            sfx_volume: 1.0,
            muted: false,
            mute_on_unfocus: false,
            limiter_enabled: false,
            custom_audio_pack_enabled: true,
            persist: true,
            config_dir_override: None,
        }
    }
}

impl AudioConfig {
    pub fn load_in(config_dir_override: Option<&Path>) -> Self {
        Self::load_in_with_overrides(config_dir_override, AudioOverrides::default())
    }

    pub fn load_in_with_overrides(
        config_dir_override: Option<&Path>,
        overrides: AudioOverrides,
    ) -> Self {
        let dir = config_dir_override
            .map(Path::to_path_buf)
            .or_else(crate::video_config::VideoConfig::config_dir);
        let mut cfg = Self {
            config_dir_override: config_dir_override.map(Path::to_path_buf),
            ..Self::default()
        };
        if let Some(dir) = dir {
            let path = dir.join("fn64.toml");
            match fs::read_to_string(&path) {
                Ok(text) => match toml::from_str::<crate::cli::FileConfig>(&text) {
                    Ok(file) => {
                        if let Some(v) = file.audio.volume {
                            if v.is_finite() {
                                cfg.master_volume = v.clamp(0.0, 1.0);
                            } else {
                                eprintln!(
                                    "[fn64-shell] ignoring non-finite [audio].volume ({v:?}) in {}",
                                    path.display()
                                );
                            }
                        }
                        if let Some(v) = file.audio.music_volume {
                            if v.is_finite() {
                                cfg.music_volume = v.clamp(0.0, 1.0);
                            } else {
                                eprintln!(
                                    "[fn64-shell] ignoring non-finite [audio].music-volume ({v:?}) in {}",
                                    path.display()
                                );
                            }
                        }
                        if let Some(v) = file.audio.sfx_volume {
                            if v.is_finite() {
                                cfg.sfx_volume = v.clamp(0.0, 1.0);
                            } else {
                                eprintln!(
                                    "[fn64-shell] ignoring non-finite [audio].sfx-volume ({v:?}) in {}",
                                    path.display()
                                );
                            }
                        }
                        if let Some(m) = file.audio.muted {
                            cfg.muted = m;
                        }
                        if let Some(u) = file.audio.mute_on_unfocus {
                            cfg.mute_on_unfocus = u;
                        }
                        if let Some(l) = file.audio.limiter {
                            cfg.limiter_enabled = l;
                        }
                        if let Some(p) = file.audio.audio_pack {
                            cfg.custom_audio_pack_enabled = p;
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "[fn64-shell] audio config {} is malformed ({err}) -- using defaults",
                            path.display()
                        );
                    }
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    eprintln!(
                        "[fn64-shell] failed to read audio config {}: {err} -- using defaults",
                        path.display()
                    );
                }
            }
        }
        if let Some(v) = overrides.volume {
            if v.is_finite() {
                cfg.master_volume = v.clamp(0.0, 1.0);
            }
        }
        if let Some(v) = overrides.music_volume {
            if v.is_finite() {
                cfg.music_volume = v.clamp(0.0, 1.0);
            }
        }
        if let Some(v) = overrides.sfx_volume {
            if v.is_finite() {
                cfg.sfx_volume = v.clamp(0.0, 1.0);
            }
        }
        if let Some(m) = overrides.muted {
            cfg.muted = m;
        }
        if let Some(u) = overrides.mute_on_unfocus {
            cfg.mute_on_unfocus = u;
        }
        if let Some(l) = overrides.limiter {
            cfg.limiter_enabled = l;
        }
        if let Some(p) = overrides.audio_pack {
            cfg.custom_audio_pack_enabled = p;
        }
        cfg
    }

    pub fn apply_to(&self, controls: &fn64_audio::AudioPresentationControls, focused: bool) {
        controls.set_volume(self.master_volume);
        controls.set_music_volume(self.music_volume);
        controls.set_sfx_volume(self.sfx_volume);
        controls.set_muted(self.muted);
        controls.set_unfocused_muted(!focused && self.mute_on_unfocus);
        controls.set_limiter_enabled(self.limiter_enabled);
        controls.set_custom_audio_pack_enabled(self.custom_audio_pack_enabled);
    }

    pub fn save(&self) {
        if !self.persist {
            return;
        }
        let Some(dir) = self
            .config_dir_override
            .clone()
            .or_else(crate::video_config::VideoConfig::config_dir)
        else {
            eprintln!("[fn64-shell] no config directory on this platform -- audio config not saved");
            return;
        };
        let path = dir.join("fn64.toml");
        if let Err(err) = self.save_into_fn64_toml(&path) {
            eprintln!(
                "[fn64-shell] failed to save audio config {}: {err}",
                path.display()
            );
        }
    }

    fn save_into_fn64_toml(&self, path: &Path) -> io::Result<()> {
        let mut root = match fs::read_to_string(path) {
            Ok(text) => toml::from_str::<toml::Table>(&text).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("refusing to overwrite malformed {}: {err}", path.display()),
                )
            })?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => toml::Table::new(),
            Err(err) => return Err(err),
        };
        let audio_table = match root.get_mut("audio") {
            Some(toml::Value::Table(t)) => t,
            _ => {
                root.insert("audio".into(), toml::Value::Table(toml::Table::new()));
                match root.get_mut("audio") {
                    Some(toml::Value::Table(t)) => t,
                    _ => unreachable!(),
                }
            }
        };
        let round_milli = |v: f32| ((f64::from(v.clamp(0.0, 1.0)) * 1000.0).round()) / 1000.0;
        audio_table.insert(
            "volume".into(),
            toml::Value::Float(round_milli(self.master_volume)),
        );
        audio_table.insert(
            "music-volume".into(),
            toml::Value::Float(round_milli(self.music_volume)),
        );
        audio_table.insert(
            "sfx-volume".into(),
            toml::Value::Float(round_milli(self.sfx_volume)),
        );
        audio_table.insert("muted".into(), toml::Value::Boolean(self.muted));
        audio_table.insert(
            "mute-on-unfocus".into(),
            toml::Value::Boolean(self.mute_on_unfocus),
        );
        audio_table.insert(
            "limiter".into(),
            toml::Value::Boolean(self.limiter_enabled),
        );
        audio_table.insert(
            "audio-pack".into(),
            toml::Value::Boolean(self.custom_audio_pack_enabled),
        );

        let rendered = toml::to_string_pretty(&root).expect("serialize fn64.toml");
        crate::video_config::write_atomic(path, &rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_config_roundtrips_inside_fn64_toml_without_disturbing_other_sections() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fn64.toml");
        fs::write(&path, "[video]\nhud = true\n").unwrap();

        let cfg = AudioConfig {
            master_volume: 0.4,
            music_volume: 0.6,
            sfx_volume: 0.85,
            muted: true,
            mute_on_unfocus: true,
            limiter_enabled: true,
            custom_audio_pack_enabled: false,
            persist: true,
            config_dir_override: Some(tmp.path().to_path_buf()),
        };
        cfg.save();

        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("volume = 0.4"),
            "rounded volume avoids f32 float noise, got:\n{text}"
        );
        assert!(text.contains("music-volume = 0.6"), "got:\n{text}");
        assert!(text.contains("sfx-volume = 0.85"), "got:\n{text}");
        assert!(text.contains("audio-pack = false"), "got:\n{text}");

        let reloaded = AudioConfig::load_in(Some(tmp.path()));
        assert!((reloaded.master_volume - 0.4).abs() < 1e-6);
        assert!((reloaded.music_volume - 0.6).abs() < 1e-6);
        assert!((reloaded.sfx_volume - 0.85).abs() < 1e-6);
        assert!(reloaded.muted);
        assert!(reloaded.mute_on_unfocus);
        assert!(reloaded.limiter_enabled);
        assert!(!reloaded.custom_audio_pack_enabled);

        let parsed: crate::cli::FileConfig = toml::from_str(&text).expect("valid fn64.toml");
        assert_eq!(parsed.video.hud, Some(true));
    }

    #[test]
    fn session_audio_overrides_apply_from_external_config_without_mutating_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let profile_cfg = AudioConfig {
            master_volume: 0.9,
            music_volume: 0.9,
            sfx_volume: 0.9,
            muted: false,
            mute_on_unfocus: false,
            limiter_enabled: false,
            custom_audio_pack_enabled: true,
            persist: true,
            config_dir_override: Some(tmp.path().to_path_buf()),
        };
        profile_cfg.save();

        let loaded = AudioConfig::load_in_with_overrides(
            Some(tmp.path()),
            AudioOverrides {
                volume: Some(0.3),
                music_volume: Some(0.25),
                sfx_volume: Some(0.75),
                muted: Some(true),
                mute_on_unfocus: None,
                limiter: Some(true),
                audio_pack: Some(false),
            },
        );
        assert!((loaded.master_volume - 0.3).abs() < 1e-6);
        assert!((loaded.music_volume - 0.25).abs() < 1e-6);
        assert!((loaded.sfx_volume - 0.75).abs() < 1e-6);
        assert!(loaded.muted);
        assert!(!loaded.mute_on_unfocus);
        assert!(loaded.limiter_enabled);
        assert!(!loaded.custom_audio_pack_enabled);
    }
}
