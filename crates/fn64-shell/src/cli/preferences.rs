use super::*;
use std::ffi::OsString;

#[derive(Clone, Copy, Debug, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    CrtPurist,
    HdWidescreen,
    #[value(name = "120hz-modern")]
    #[serde(rename = "120hz-modern")]
    Modern120,
    OnlineLockstep,
}

impl Preset {
    pub fn apply(self, cli: &mut Cli) {
        match self {
            Self::CrtPurist => {
                cli.camera.get_or_insert(CameraAspect::Original);
                cli.widescreen_mode.get_or_insert(WidescreenMode::Classic);
                cli.render_scale.get_or_insert(RenderResolution::Native);
                cli.integer_scale.get_or_insert(true);
                cli.crt.get_or_insert(CrtMode::Scanlines);
                cli.frame_rate.get_or_insert(FrameRateTarget::Native);
            }
            Self::HdWidescreen => {
                cli.camera.get_or_insert(CameraAspect::Widescreen);
                cli.widescreen_mode.get_or_insert(WidescreenMode::Wide16x9);
                cli.render_scale.get_or_insert(RenderResolution::Quadruple);
                cli.crt.get_or_insert(CrtMode::Off);
            }
            Self::Modern120 => {
                cli.frame_rate.get_or_insert(FrameRateTarget::Hz120);
                cli.motion_interpolation
                    .get_or_insert(MotionInterpolation::Guarded3d);
                cli.latency_preset.get_or_insert(LatencyPreset::Low);
            }
            Self::OnlineLockstep => {
                cli.frame_rate.get_or_insert(FrameRateTarget::Native);
                cli.motion_interpolation
                    .get_or_insert(MotionInterpolation::Off);
                cli.latency_preset.get_or_insert(LatencyPreset::Safe);
                cli.instant_replay.get_or_insert(false);
            }
        }
    }
}

pub(super) fn switch(raw: &str) -> Result<bool, String> {
    match raw {
        "on" | "true" => Ok(true),
        "off" | "false" => Ok(false),
        _ => Err("expected on or off".into()),
    }
}

pub(super) fn art_url(raw: &str) -> Result<String, String> {
    fn64_net::validate_https_url(raw).map_err(|e| e.to_string())?;
    Ok(raw.into())
}

// Keep restarts and native handoffs on the same argument grammar as --rom.
pub fn play_args(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.get(1).is_some_and(|a| a == "play")
        && args
            .get(2)
            .is_some_and(|a| !a.to_string_lossy().starts_with('-'))
    {
        args[1] = "--rom".into();
        if !args.iter().any(|a| a == "--players-game") {
            args.push("--players-game".into());
        }
        if !args.iter().any(|a| {
            matches!(
                a.to_str(),
                Some("--build-first" | "--no-build-first" | "--no-launcher")
            )
        }) {
            args.push("--no-build-first".into());
        }
    }
    normalize_rom_argv(args)
}

pub(super) fn export(knobs: &Knobs) -> Result<String, String> {
    let mut settings: toml::Table = toml::from_str(&knobs.to_toml()).map_err(|e| e.to_string())?;
    settings.retain(|key, _| {
        matches!(
            key,
            "audio"
                | "video"
                | "game"
                | "render"
                | "quick-launch"
                | "auto-fetch-box-art"
                | "box-art-index-url"
                | "fullscreen"
                | "hd-texture-pack"
        )
    });
    for (section, keys) in [
        ("audio", &["priority", "priority-join-budget-ms"][..]),
        ("video", &["screenshot-dir"][..]),
    ] {
        if let Some(table) = settings
            .get_mut(section)
            .and_then(toml::Value::as_table_mut)
        {
            for key in keys {
                table.remove(*key);
            }
        }
    }
    let text = toml::to_string_pretty(&settings).map_err(|e| e.to_string())?;
    Ok(format!("# fn64 playback defaults. Command-line options take priority.\n# Audio volume ranges from 0.0 to 1.0.\n{text}"))
}
