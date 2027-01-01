//! Drawer presets own only these presentation preferences. In particular,
//! the profiled camera is a simulation setting and can have a session value.

use super::*;
use fn64_ui::couch::VisualPreset;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
struct Look {
    #[serde(skip)]
    resolution: Option<RenderResolution>,
    zoom_fill: bool,
    overscan: u32,
    display_filter: DisplayFilter,
    upscale_style: UpscaleStyle,
    sprite_filter: SpriteFilter,
    anisotropic_filtering: AnisotropicFiltering,
    color_32bit: Color32BitMode,
    msaa: MsaaMode,
    anti_aliasing: AntiAliasing,
    vi_deblur: bool,
    crt: CrtMode,
    integer_scale: bool,
    hdr: HdrMode,
    remaster_lighting: RemasterLightingMode,
}

impl Look {
    fn current(video: &VideoConfig, id: &str) -> Self {
        Self {
            resolution: video.game_resolutions.get(id).copied(),
            zoom_fill: video.zoom_fill,
            overscan: video.editable_overscan(),
            display_filter: video.display_filter,
            upscale_style: video.upscale_style,
            sprite_filter: video.sprite_filter,
            anisotropic_filtering: video.anisotropic_filtering,
            color_32bit: video.color_32bit,
            msaa: video.msaa,
            anti_aliasing: video.anti_aliasing,
            vi_deblur: video.vi_deblur,
            crt: video.crt,
            integer_scale: video.integer_scale,
            hdr: video.hdr,
            remaster_lighting: video.remaster_lighting,
        }
    }

    fn preset(self, preset: VisualPreset) -> Self {
        let original = Self {
            resolution: Some(RenderResolution::Native),
            zoom_fill: false,
            overscan: 0,
            display_filter: DisplayFilter::Sharp,
            sprite_filter: SpriteFilter::Off,
            anisotropic_filtering: AnisotropicFiltering::Off,
            color_32bit: Color32BitMode::Off,
            msaa: MsaaMode::Off,
            anti_aliasing: AntiAliasing::Off,
            vi_deblur: false,
            crt: CrtMode::Off,
            integer_scale: false,
            hdr: HdrMode::Off,
            remaster_lighting: RemasterLightingMode::Off,
            ..self
        };
        match preset {
            VisualPreset::Original => original,
            VisualPreset::Crt => Self {
                crt: CrtMode::StudioMonitor,
                ..original
            },
            VisualPreset::CrispHd => Self {
                resolution: Some(RenderResolution::Double),
                display_filter: DisplayFilter::Sharp,
                upscale_style: UpscaleStyle::CrispHd,
                sprite_filter: SpriteFilter::EdgeSmooth,
                msaa: MsaaMode::X4,
                anti_aliasing: AntiAliasing::Off,
                crt: CrtMode::Off,
                remaster_lighting: RemasterLightingMode::Off,
                ..self
            },
            VisualPreset::Remaster => Self {
                resolution: Some(RenderResolution::Auto),
                display_filter: DisplayFilter::Sharp,
                upscale_style: UpscaleStyle::CrispHd,
                sprite_filter: SpriteFilter::EdgeSmooth,
                anisotropic_filtering: AnisotropicFiltering::X16,
                color_32bit: Color32BitMode::On,
                msaa: MsaaMode::X4,
                anti_aliasing: AntiAliasing::Off,
                crt: CrtMode::Off,
                remaster_lighting: RemasterLightingMode::Subtle,
                ..self
            },
        }
    }

    fn apply(self, video: &mut VideoConfig, id: String) {
        if let Some(res) = self.resolution {
            video.game_resolutions.insert(id, res);
            video.auto_scale_cap = None;
        } else {
            video.game_resolutions.remove(&id);
        }
        video.zoom_fill = self.zoom_fill;
        if let Some(saved) = &mut video.saved_overscan {
            *saved = self.overscan;
        } else {
            video.overscan = self.overscan;
        }
        video.display_filter = self.display_filter;
        video.upscale_style = self.upscale_style;
        video.sprite_filter = self.sprite_filter;
        video.anisotropic_filtering = self.anisotropic_filtering;
        video.color_32bit = self.color_32bit;
        video.msaa = self.msaa;
        video.msaa_explicit = true;
        video.dynamic_fallback_msaa_off = false;
        video.anti_aliasing = self.anti_aliasing;
        video.vi_deblur = self.vi_deblur;
        video.crt = self.crt;
        video.integer_scale = self.integer_scale;
        video.hdr = self.hdr;
        video.remaster_lighting = self.remaster_lighting;
        video.apply_resolution();
    }

    fn shared(self) -> toml::Table {
        toml::Table::try_from(self).expect("serialize presentation preferences")
    }

    fn save(self, video: &VideoConfig, id: &str) -> io::Result<()> {
        if !video.persist {
            return Ok(());
        }
        let dir = video
            .effective_config_dir()
            .ok_or_else(|| io::Error::other("No config directory"))?;
        let path = dir.join("fn64.toml");
        let mut root = crate::cli::read_fn64_toml_for_edit(&path)?;
        table(&mut root, "video")?.extend(self.shared());
        let game = table(table(&mut root, "game")?, id)?;
        if let Some(res) = self.resolution {
            game.insert(
                "render-scale".into(),
                toml::Value::try_from(res).expect("serialize resolution"),
            );
        } else {
            game.remove("render-scale");
        }
        write_atomic(
            &path,
            &toml::to_string_pretty(&root).expect("serialize fn64.toml"),
        )
    }
}

fn table<'a>(root: &'a mut toml::Table, key: &str) -> io::Result<&'a mut toml::Table> {
    root.entry(key.to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Expected table at {key}"),
            )
        })
}

#[derive(Default)]
pub struct PresetHistory {
    previous: Option<Look>,
    pub message: Option<String>,
}

impl PresetHistory {
    pub fn can_restore(&self) -> bool {
        self.previous.is_some()
    }

    pub fn select(&mut self, video: &mut VideoConfig, preset: Option<VisualPreset>) {
        let Some(id) = video
            .resolution_key()
            .filter(|id| fn64_boot_harness::is_valid_sha256_hex(id))
            .map(str::to_owned)
        else {
            self.message = Some("Presets need a game profile.".into());
            return;
        };
        let before = Look::current(video, &id);
        let next = match preset {
            Some(choice) => before.preset(choice),
            None => match self.previous {
                Some(previous) => previous,
                None => return,
            },
        };
        let mut changed = Vec::new();
        if before.resolution != next.resolution {
            changed.push(format!(
                "resolution {}",
                next.resolution.unwrap_or_default().label()
            ));
        }
        let old = before.shared();
        for (key, value) in next.shared() {
            if old.get(&key) != Some(&value) {
                let name = key.replace('-', " ");
                changed.push(format!(
                    "{name} {}",
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_owned)
                ));
            }
        }
        let mut message = if changed.is_empty() {
            "No preference changes.".to_owned()
        } else {
            if let Err(error) = next.save(video, &id) {
                self.message = Some(format!("Could not save preset. {error}"));
                return;
            }
            next.apply(video, id);
            self.previous.get_or_insert(before);
            format!("Changed preferences for {}.", changed.join(", "))
        };
        if preset.is_none() {
            self.previous = None;
        } else if matches!(preset, Some(VisualPreset::CrispHd | VisualPreset::Remaster))
            && video.geometry_control.is_none()
        {
            message.push_str(" 2x requires wgpu. This renderer stays at 1x.");
        }
        let overrides: Vec<_> = [
            ("resolution", video.resolution_override.is_some()),
            ("overscan", video.saved_overscan.is_some()),
            ("upscale style", video.upscale_style_override.is_some()),
            ("sprite filter", video.sprite_filter_override.is_some()),
            (
                "anisotropic filtering",
                video.anisotropic_filtering_override.is_some(),
            ),
            ("32-bit color", video.color_32bit_override.is_some()),
            ("MSAA", video.msaa_override.is_some()),
            ("FXAA", video.anti_aliasing_override.is_some()),
            ("VI deblur", video.vi_deblur_override.is_some()),
            ("CRT", video.crt_override.is_some()),
            ("integer scale", video.integer_scale_override.is_some()),
            ("HDR", video.hdr_override.is_some()),
            (
                "remaster lighting",
                video.remaster_lighting_override.is_some(),
            ),
        ]
        .into_iter()
        .filter_map(|(name, active)| active.then_some(name))
        .collect();
        if !overrides.is_empty() {
            message.push_str(&format!(
                " Session overrides still control {}.",
                overrides.join(", ")
            ));
        }
        self.message = Some(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render_wgpu::{
        PostPassKind, PostProcessPlan, PresentationComposeMode, PresentationGeometryControl,
    };

    #[test]
    fn drawer_visuals_roundtrip_and_restore_only_presentation_preferences() {
        for choice in [
            VisualPreset::Original,
            VisualPreset::CrispHd,
            VisualPreset::Remaster,
            VisualPreset::Crt,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fn64.toml");
            let id = "b".repeat(64);
            fs::write(
                &path,
                format!(
                    r#"
[video]
zoom-fill = true
overscan = 5
display-filter = "smooth"
upscale-style = "native-match"
frame-rate = "60hz"
crt = "scanlines"
vi-deblur = true
[game.{id}]
camera = "original"
render-scale = "4x"
[game.{id}.settings]
controller-pak = true
"#
                ),
            )
            .unwrap();
            let mut video = VideoConfig::load_in(Some(dir.path()), None);
            video.rom_sha = Some(id.clone());
            let control = PresentationGeometryControl::default();
            video.geometry_control = Some(control.clone());
            video
                .game_cameras
                .insert(id.clone(), CameraAspect::Ultrawide);
            let prior = Look::current(&video, &id);
            assert_eq!(prior.resolution, Some(RenderResolution::Quadruple));
            let mut history = PresetHistory::default();
            history.select(&mut video, Some(choice));
            assert!(history.can_restore());
            assert!(history.message.as_ref().unwrap().contains("resolution"));
            let plan = PostProcessPlan::build(video.post_process_config(), Default::default());
            match choice {
                VisualPreset::Original | VisualPreset::Crt => {
                    assert_eq!(video.game_resolution(), RenderResolution::Native);
                    assert_eq!(video.frame_shape(), FrameShape::Original);
                    assert_eq!(video.overscan, 0);
                    assert!(!control.vi_deblur());
                    assert_eq!(control.msaa(), MsaaMode::Off.presentation());
                    assert_eq!(control.sprite_filter(), SpriteFilter::Off.presentation());
                    if choice == VisualPreset::Crt {
                        assert_eq!(video.effective_crt(), CrtMode::StudioMonitor);
                        assert_eq!(plan.passes, [PostPassKind::Present, PostPassKind::Crt]);
                    } else {
                        assert_eq!(plan.passes, [PostPassKind::Present]);
                    }
                }
                VisualPreset::CrispHd => {
                    assert_eq!(video.game_resolution(), RenderResolution::Double);
                    assert_eq!(control.compose_mode(), PresentationComposeMode::Direct);
                    assert_eq!(
                        control.sprite_filter(),
                        SpriteFilter::EdgeSmooth.presentation()
                    );
                    assert_eq!(control.msaa(), MsaaMode::X4.presentation());
                    assert_eq!(video.effective_anti_aliasing(), AntiAliasing::Off);
                    assert_eq!(plan.passes, [PostPassKind::Present]);
                }
                VisualPreset::Remaster => {
                    assert_eq!(video.game_resolution(), RenderResolution::Auto);
                    assert_eq!(control.compose_mode(), PresentationComposeMode::Direct);
                    assert_eq!(
                        control.sprite_filter(),
                        SpriteFilter::EdgeSmooth.presentation()
                    );
                    assert_eq!(
                        control.anisotropy(),
                        AnisotropicFiltering::X16.presentation()
                    );
                    assert_eq!(video.effective_color_32bit_mode(), Color32BitMode::On);
                    assert_eq!(
                        video.effective_remaster_lighting(),
                        RemasterLightingMode::Subtle
                    );
                    assert_eq!(control.msaa(), MsaaMode::X4.presentation());
                    assert_eq!(video.effective_anti_aliasing(), AntiAliasing::Off);
                }
            }
            let saved = VideoConfig::load_in(Some(dir.path()), None);
            assert_eq!(Look::current(&saved, &id), Look::current(&video, &id));
            assert_eq!(saved.game_cameras[&id], CameraAspect::Original);
            assert_eq!(saved.frame_rate, FrameRateTarget::Hz60);
            history.select(&mut video, None);
            assert!(!history.can_restore());
            assert_eq!(Look::current(&video, &id), prior);
            assert_eq!(
                Look::current(&VideoConfig::load_in(Some(dir.path()), None), &id),
                prior
            );
            assert_eq!(video.game_cameras[&id], CameraAspect::Ultrawide);
            let file = read_preferences(&path).unwrap();
            assert_eq!(
                file["game"][&id]["settings"]["controller-pak"].as_bool(),
                Some(true)
            );
            assert_eq!(file["game"][&id]["camera"].as_str(), Some("original"));
        }
    }

    #[test]
    fn drawer_visuals_preserve_session_overrides_and_absent_scale() {
        let dir = tempfile::tempdir().unwrap();
        let id = "c".repeat(64);
        let mut video = VideoConfig {
            rom_sha: Some(id.clone()),
            config_dir_override: Some(dir.path().to_owned()),
            resolution_override: Some(RenderResolution::Quadruple),
            crt_override: Some(CrtMode::Scanlines),
            anti_aliasing_override: Some(AntiAliasing::Off),
            msaa_override: Some(MsaaMode::Off),
            sprite_filter_override: Some(SpriteFilter::Smooth),
            upscale_style_override: Some(UpscaleStyle::NativeMatch),
            vi_deblur_override: Some(true),
            integer_scale_override: Some(true),
            hdr_override: Some(HdrMode::Auto),
            saved_overscan: Some(3),
            overscan: 7,
            ..Default::default()
        };
        let mut history = PresetHistory::default();
        let original = Look::current(&video, &id);
        let post = video.post_process_config();
        for choice in [
            VisualPreset::CrispHd,
            VisualPreset::Original,
            VisualPreset::Crt,
        ] {
            history.select(&mut video, Some(choice));
            assert!(history
                .message
                .as_ref()
                .unwrap()
                .contains("Session overrides"));
            assert_eq!(video.game_resolution(), RenderResolution::Quadruple);
            assert_eq!(video.overscan, 7);
            assert_eq!(video.effective_msaa(), MsaaMode::Off);
            assert_eq!(video.effective_upscale_style(), UpscaleStyle::NativeMatch);
            assert_eq!(video.effective_sprite_filter(), SpriteFilter::Smooth);
            assert_eq!(video.post_process_config(), post);
            let saved = VideoConfig::load_in(Some(dir.path()), None);
            assert_eq!(Look::current(&saved, &id), original.preset(choice));
            history.select(&mut video, None);
            assert_eq!(video.post_process_config(), post);
            assert_eq!(
                Look::current(&VideoConfig::load_in(Some(dir.path()), None), &id),
                original
            );
        }
    }

    #[test]
    fn drawer_visuals_restore_keeps_the_first_snapshot_across_presets() {
        let dir = tempfile::tempdir().unwrap();
        let id = "d".repeat(64);
        let mut video = VideoConfig {
            rom_sha: Some(id.clone()),
            config_dir_override: Some(dir.path().to_owned()),
            zoom_fill: true,
            overscan: 6,
            ..Default::default()
        };
        let before = Look::current(&video, &id);
        let mut history = PresetHistory::default();
        history.select(&mut video, Some(VisualPreset::Original));
        assert_eq!(video.overscan, 0);
        history.select(&mut video, Some(VisualPreset::Crt));
        assert_eq!(video.crt, CrtMode::StudioMonitor);
        history.select(&mut video, None);
        assert!(!history.can_restore());
        assert_eq!(Look::current(&video, &id), before);
        let saved = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(Look::current(&saved, &id), before);
    }

    #[test]
    fn drawer_visuals_crisp_hd_explains_missing_geometry_replay() {
        let mut video = VideoConfig {
            rom_sha: Some("d".repeat(64)),
            persist: false,
            ..Default::default()
        };
        let mut history = PresetHistory::default();
        for supported in [false, false, true] {
            video.geometry_control = supported.then(PresentationGeometryControl::default);
            history.select(&mut video, Some(VisualPreset::CrispHd));
            assert_eq!(video.game_resolution(), RenderResolution::Double);
            assert_eq!(
                history
                    .message
                    .as_deref()
                    .unwrap()
                    .contains("2x requires wgpu"),
                !supported
            );
        }
    }

    #[test]
    fn drawer_visuals_failed_save_does_not_change_live_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fn64.toml");
        fs::write(&path, "[").unwrap();
        let mut video = VideoConfig {
            rom_sha: Some("a".repeat(64)),
            config_dir_override: Some(dir.path().to_owned()),
            ..Default::default()
        };
        let mut history = PresetHistory::default();
        history.select(&mut video, Some(VisualPreset::CrispHd));
        assert!(!history.can_restore());
        assert!(history.message.unwrap().contains("Could not save"));
        assert_eq!(video.game_resolution(), RenderResolution::Native);
        assert_eq!(fs::read_to_string(path).unwrap(), "[");
    }

    #[test]
    fn drawer_visuals_presets_never_silently_grant_motion_interpolation_consent() {
        let dir = tempfile::tempdir().unwrap();
        let id = "e".repeat(64);
        let mut video = VideoConfig {
            rom_sha: Some(id.clone()),
            config_dir_override: Some(dir.path().to_owned()),
            frame_rate: FrameRateTarget::Hz120,
            motion_interpolation: MotionInterpolation::Off,
            ..Default::default()
        };
        let mut history = PresetHistory::default();
        for choice in [
            VisualPreset::Original,
            VisualPreset::CrispHd,
            VisualPreset::Remaster,
            VisualPreset::Crt,
        ] {
            history.select(&mut video, Some(choice));
            assert_eq!(
                video.effective_motion_interpolation(),
                MotionInterpolation::Off,
                "preset {choice:?} must NEVER silently enable MotionInterpolation::Guarded3d"
            );
        }
        history.select(&mut video, None);
        assert_eq!(video.effective_motion_interpolation(), MotionInterpolation::Off);
        // Existing explicit consent is also preserved untouched by presets.
        video.set_motion_interpolation(MotionInterpolation::Guarded3d);
        video.save();
        history.select(&mut video, Some(VisualPreset::CrispHd));
        assert_eq!(
            video.effective_motion_interpolation(),
            MotionInterpolation::Guarded3d
        );
        let reloaded = VideoConfig::load_in(Some(dir.path()), None);
        assert_eq!(reloaded.motion_interpolation, MotionInterpolation::Guarded3d);
    }
}
