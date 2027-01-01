//! Compiled `TitleManifest` + `TitlePlugin` contract for `fn64-shell`.
//!
//! `build.rs` emits `$OUT_DIR/title_manifest.rs` declaring
//! `LINKED_TITLE_MANIFEST: Option<fn64_boot_harness::TitleManifest>`.
//!
//! Simulation-affecting setting digests are computed mechanically via
//! [`simulation_digest`] over [`TitlePlugin::settings`] — never via an
//! overridable trait method with a default `0` return.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::hud_anchor::{camera_aspect_setting_decl, hud_anchoring_setting_decl, HudHookScope};
use crate::video_config::CameraAspect;
use fn64_audio::{
    AudioPackLoader, AudioPresentationControls, AudioTrackRequest, HostSampleRateHz,
};
use fn64_boot_harness::{CartridgeSaveChip, TitleManifest};
use fn64_runtime::SaveStorage;
use fn64_ui::{
    simulation_settings_digest, DrawDistanceOverride, FogPlanes, LodThresholdOverride,
    SceneHookScope, SettingDecl, SettingDefault, SettingKind, SettingScope, SettingStore,
    SettingValue, DRAW_DISTANCE_SETTING_KEY, FOG_END_SETTING_KEY, FOG_START_SETTING_KEY,
    LOD_DISTANCE_SETTING_KEY,
};

include!(concat!(env!("OUT_DIR"), "/title_manifest.rs"));

/// Typed optional per-title draw-distance / far-clip hook.
///
/// Declares whether the hook mutates guest geometry/cull state
/// ([`SceneHookScope::GuestSimulation`]) or only overrides host presentation
/// uniforms ([`SceneHookScope::PresentationUniform`]); [`validate_plugin_hooks`]
/// verifies that the title's `draw-distance` [`SettingDecl`] carries the exact
/// matching [`SettingScope`].
pub trait DrawDistanceHook: Send + Sync {
    fn scope(&self) -> SceneHookScope;
    fn apply_draw_distance(&self, value: DrawDistanceOverride);
}

/// Typed optional per-title LOD switch-threshold hook.
///
/// Declares its [`SceneHookScope`] so guest LOD mutations (`gSPBranchLessZ*` or
/// guest distance tables) are mechanically folded into [`simulation_digest`].
pub trait LodHook: Send + Sync {
    fn scope(&self) -> SceneHookScope;
    fn apply_lod_threshold(&self, value: LodThresholdOverride);
}

/// Typed optional per-title fog start/end plane hook (`gSPFogPosition` units).
///
/// Declares [`SceneHookScope::GuestSimulation`] when mutating guest fog
/// commands/tables or [`SceneHookScope::PresentationUniform`] when overriding
/// host presentation fog uniforms only.
pub trait FogHook: Send + Sync {
    fn scope(&self) -> SceneHookScope;
    fn default_planes(&self) -> FogPlanes {
        FogPlanes::DEFAULT
    }
    fn apply_fog_planes(&self, planes: FogPlanes);
}

/// Typed optional per-title custom soundtrack / music pack override hook.
///
/// Presentation-only: receives only a read-only `&[u8]` slice of guest RDRAM so
/// guest memory cannot be mutated through the hook argument.
pub trait AudioPackHook: Send + Sync {
    fn active_track(&self, rdram: &[u8]) -> Option<AudioTrackRequest>;
}

/// Emulation-thread driver that polls an optional per-title [`AudioPackHook`]
/// against read-only guest RDRAM on each committed pump tick, forwards track
/// changes and host sample-rate reloads to [`AudioPackLoader`], and reclaims
/// retired track buffers off the realtime audio thread.
pub struct AudioPackDriver {
    loader: AudioPackLoader,
    controls: AudioPresentationControls,
    hook: Option<Arc<dyn AudioPackHook>>,
    last_requested: Option<AudioTrackRequest>,
    last_host_rate: HostSampleRateHz,
}

impl AudioPackDriver {
    pub fn new(
        loader: AudioPackLoader,
        controls: AudioPresentationControls,
        hook: Option<Arc<dyn AudioPackHook>>,
    ) -> Self {
        let last_host_rate = controls.host_sample_rate_hz();
        Self {
            loader,
            controls,
            hook,
            last_requested: None,
            last_host_rate,
        }
    }

    pub fn tracks_indexed(&self) -> usize {
        self.loader.tracks_indexed()
    }

    pub fn pack_dir(&self) -> &std::path::Path {
        self.loader.index().pack_dir()
    }

    /// Reclaim retired track buffers and sync the title's [`AudioPackHook`]
    /// (if any) with [`AudioPackLoader`]. Strictly read-only on `rdram`.
    pub fn poll(&mut self, rdram: &[u8]) {
        self.controls.reclaim_retired_tracks();

        let live_rate = self.controls.host_sample_rate_hz();
        let rate_changed = self.controls.take_rate_mismatch() || live_rate != self.last_host_rate;
        if rate_changed {
            self.last_host_rate = live_rate;
        }

        let Some(hook) = self.hook.as_deref() else {
            return;
        };
        let desired = if self.controls.custom_audio_pack_enabled() {
            hook.active_track(rdram)
        } else {
            None
        };

        if desired != self.last_requested || (rate_changed && desired.is_some()) {
            match desired.clone() {
                Some(req) => {
                    if self.loader.index().get(&req.track_id).is_none() {
                        // Track ID is absent from the pack: stop any previous
                        // custom soundtrack so the game's own audio plays
                        // un-ducked, and advance `last_requested` so we don't
                        // spam `stop_track()` every tick for the same scene.
                        self.loader.stop_track();
                        self.last_requested = desired;
                    } else if self.loader.request_track(req) {
                        self.last_requested = desired;
                    }
                    // If `request_track` returned `false` for an indexed track
                    // (bounded loader channel temporarily full), leave
                    // `last_requested` unchanged so the next poll retries.
                }
                None => {
                    self.loader.stop_track();
                    self.last_requested = None;
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_pending(&self, timeout: std::time::Duration) -> bool {
        self.loader.wait_for_pending(timeout)
    }
}

/// Declarative per-title plugin contract shared by standalone single-title
/// builds and future multi-title Library builds.
pub trait TitlePlugin: Send + Sync {
    /// Compiled-in boot, identity, save-device, TV, and port invariants.
    fn manifest(&self) -> &'static TitleManifest;

    /// Declarative settings owned by this title. `fn64-ui` renders them
    /// generically and [`simulation_digest`] hashes every
    /// [`SettingScope::Simulation`] entry mechanically.
    fn settings(&self) -> &'static [SettingDecl];

    /// Optional typed draw-distance hook (`draw-distance` setting).
    fn draw_distance_hook(&self) -> Option<&dyn DrawDistanceHook> {
        None
    }

    /// Optional typed LOD switch-threshold hook (`lod-distance` setting).
    fn lod_hook(&self) -> Option<&dyn LodHook> {
        None
    }

    /// Optional typed fog start/end plane hook (`fog-start`, `fog-end` settings).
    fn fog_hook(&self) -> Option<&dyn FogHook> {
        None
    }

    /// Optional Presentation-only custom soundtrack / audio pack hook.
    fn audio_pack_hook(&self) -> Option<Arc<dyn AudioPackHook>> {
        None
    }

    /// Optional Presentation-only 60 / 120 Hz camera, model, and HUD transform
    /// interpolation hook (receives read-only `&[u8]` guest RDRAM).
    fn interpolation_hook(
        &self,
    ) -> Option<Arc<dyn fn64_render_wgpu::TransformInterpolationHook>> {
        None
    }

    /// Optional Presentation-only read-only RDRAM watcher hook for Discord Rich
    /// Presence. Never receives mutable RDRAM or alters guest timing.
    fn rich_presence_hook(&self) -> Option<Arc<dyn crate::rich_presence::RichPresenceHook>> {
        None
    }

    /// Optional Presentation-only read-only RDRAM watcher hook for achievements.
    /// Never receives mutable RDRAM or alters guest timing.
    fn achievement_hook(&self) -> Option<Arc<dyn crate::rich_presence::AchievementHook>> {
        None
    }

    /// Apply a validated declarative setting update to title-local hooks.
    fn on_setting_changed(&self, _key: &str, _value: &SettingValue) {}
}

/// Check that every scene hook exposed by `plugin` has matching [`SettingDecl`]
/// entries whose [`SettingScope`] and [`SettingKind`] match the hook's declared
/// scope and value domain.
///
/// Panics loudly on omission, scope mismatch, or kind mismatch. Note: this
/// cross-checks a plugin's hook declarations against its own `settings()` table;
/// honest `GuestSimulation` vs `PresentationUniform` classification remains the
/// plugin author's responsibility (audited by the determinism gate).
pub fn validate_plugin_hooks(plugin: &dyn TitlePlugin) {
    let decls = plugin.settings();
    let require_decl = |key: &str,
                        expected_scope: SettingScope,
                        kind_matches: fn(SettingKind) -> bool,
                        expected_kind: &str,
                        hook_name: &str| {
        let decl = decls.iter().find(|d| d.key == key).unwrap_or_else(|| {
            panic!(
                "fn64: TitlePlugin {:?} exposes `{hook_name}` without declaring `{key}` in settings()",
                plugin.manifest().title
            )
        });
        assert_eq!(
            decl.scope, expected_scope,
            "fn64: TitlePlugin {:?} setting `{key}` scope {:?} contradicts `{hook_name}` scope {:?}",
            plugin.manifest().title, decl.scope, expected_scope
        );
        assert!(
            kind_matches(decl.kind),
            "fn64: TitlePlugin {:?} setting `{key}` kind {:?} must be {expected_kind} for `{hook_name}`",
            plugin.manifest().title, decl.kind
        );
    };

    if let Some(hook) = plugin.draw_distance_hook() {
        require_decl(
            DRAW_DISTANCE_SETTING_KEY,
            hook.scope().setting_scope(),
            |k| matches!(k, SettingKind::FloatRange { .. }),
            "FloatRange",
            "draw_distance_hook",
        );
    }
    if let Some(hook) = plugin.lod_hook() {
        require_decl(
            LOD_DISTANCE_SETTING_KEY,
            hook.scope().setting_scope(),
            |k| matches!(k, SettingKind::FloatRange { .. }),
            "FloatRange",
            "lod_hook",
        );
    }
    if let Some(hook) = plugin.fog_hook() {
        let expected = hook.scope().setting_scope();
        require_decl(
            FOG_START_SETTING_KEY,
            expected,
            |k| matches!(k, SettingKind::IntRange { .. }),
            "IntRange",
            "fog_hook",
        );
        require_decl(
            FOG_END_SETTING_KEY,
            expected,
            |k| matches!(k, SettingKind::IntRange { .. }),
            "IntRange",
            "fog_hook",
        );
    }
}

/// Mechanically compute the SHA-256 simulation settings digest for `plugin`.
///
/// Deliberately a free function rather than a trait method so no `TitlePlugin`
/// can accidentally override it to return zero.
pub fn simulation_digest(plugin: &dyn TitlePlugin, store: &SettingStore) -> [u8; 32] {
    validate_plugin_hooks(plugin);
    simulation_settings_digest(plugin.settings(), store)
}

/// Declarative setting table for linked titles with a guest-matrix-mutating
/// widescreen/ultrawide camera hook (`SettingScope::Simulation`).
pub const WIDESCREEN_CAMERA_SETTINGS: &[SettingDecl] = &[camera_aspect_setting_decl()];

/// Declarative `hud-anchor` setting for titles whose HUD anchoring mutates
/// guest matrices / RDP display lists (`SettingScope::Simulation`).
pub const GUEST_HUD_ANCHOR_SETTING: SettingDecl =
    hud_anchoring_setting_decl(HudHookScope::GuestMatrixMutation);

/// Declarative `hud-anchor` setting for titles whose HUD anchoring operates
/// strictly in host presentation viewport coordinates (`SettingScope::Presentation`).
pub const VIEWPORT_HUD_ANCHOR_SETTING: SettingDecl =
    hud_anchoring_setting_decl(HudHookScope::ViewportPresentation);

const CONTROLLER_PAK_SETTING: SettingDecl = SettingDecl {
    key: "controller-pak",
    label: "Controller Pak",
    description: "Equip controller port 1 with a persistent Controller Pak.",
    scope: SettingScope::Simulation,
    requires_restart: true,
    kind: SettingKind::Bool,
    default: SettingDefault::Bool(false),
};

/// The same setting for a game that starts with the pak unless told not to.
const CONTROLLER_PAK_DEFAULT_ON_SETTING: SettingDecl = SettingDecl {
    default: SettingDefault::Bool(true),
    ..CONTROLLER_PAK_SETTING
};

const STANDARD_TITLE_SETTINGS: &[SettingDecl] = &[CONTROLLER_PAK_SETTING];
const STANDARD_TITLE_SETTINGS_WITH_PAK: &[SettingDecl] = &[CONTROLLER_PAK_DEFAULT_ON_SETTING];
const WIDESCREEN_TITLE_SETTINGS: &[SettingDecl] =
    &[WIDESCREEN_CAMERA_SETTINGS[0], CONTROLLER_PAK_SETTING];
const WIDESCREEN_TITLE_SETTINGS_WITH_PAK: &[SettingDecl] =
    &[WIDESCREEN_CAMERA_SETTINGS[0], CONTROLLER_PAK_DEFAULT_ON_SETTING];

/// Standalone single-title plugin backed by the build-time compiled
/// [`TitleManifest`].
pub struct LinkedTitlePlugin {
    manifest: &'static TitleManifest,
    controller_pak_by_default: bool,
}

impl LinkedTitlePlugin {
    pub const fn new(manifest: &'static TitleManifest) -> Self {
        Self {
            manifest,
            controller_pak_by_default: false,
        }
    }

    /// Start with the Controller Pak unless the player saved another choice.
    pub const fn with_controller_pak_by_default(self) -> Self {
        Self {
            controller_pak_by_default: true,
            ..self
        }
    }

    /// Return the linked build's plugin, or `None` in a content-free build.
    pub fn linked() -> Option<Self> {
        LINKED_TITLE_MANIFEST.as_ref().map(Self::new)
    }
}

impl TitlePlugin for LinkedTitlePlugin {
    fn manifest(&self) -> &'static TitleManifest {
        self.manifest
    }

    fn settings(&self) -> &'static [SettingDecl] {
        let widescreen = self.manifest.video_profile_id.is_some();
        match (widescreen, self.controller_pak_by_default) {
            (true, false) => WIDESCREEN_TITLE_SETTINGS,
            (true, true) => WIDESCREEN_TITLE_SETTINGS_WITH_PAK,
            (false, false) => STANDARD_TITLE_SETTINGS,
            (false, true) => STANDARD_TITLE_SETTINGS_WITH_PAK,
        }
    }

    fn on_setting_changed(&self, key: &str, value: &SettingValue) {
        if key == "camera" {
            match value {
                SettingValue::Enum(mode) => {
                    let aspect = CameraAspect::from_setting_variant(mode).unwrap_or_else(|| {
                        panic!(
                            "LinkedTitlePlugin::on_setting_changed: unexpected camera variant {mode:?}"
                        )
                    });
                    crate::widescreen::request(aspect);
                }
                other => panic!(
                    "LinkedTitlePlugin::on_setting_changed: expected enum for `camera`, got {other:?}"
                ),
            }
        }
    }
}

/// Manifest for a ROM supplied at runtime. A process boots at most one ROM
/// (another ROM is a relaunch), so the leak is bounded.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn runtime_title_manifest(
    identity: &crate::game_identity::GameIdentity,
    tv_standard: fn64_boot_harness::TvType,
    save_chip: CartridgeSaveChip,
) -> &'static TitleManifest {
    let leak = |text: &str| -> &'static str { Box::leak(text.to_owned().into_boxed_str()) };
    let sha256 = leak(identity.id());
    Box::leak(Box::new(TitleManifest {
        title: leak(identity.display_title()),
        normalized_rom_sha256: sha256,
        boot_context_sha256: None,
        video_profile_id: None,
        save_chip,
        cart_handle_vram: None,
        resident_sections: None,
        tv_standard,
        port_count: 4,
        accepted_inputs: Box::leak(Box::new([fn64_boot_harness::AcceptedRomInput {
            normalized_sha256: sha256,
            transform: fn64_boot_harness::RomTransform::Identity,
        }])),
    }))
}

/// The save chip discovery infers from ROM-intrinsic static boot-bank evidence
/// when `fn64.toml` names no explicit `save-type`.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn inferred_save_chip(rom: &fn64_session::PreparedRom) -> CartridgeSaveChip {
    match rom.inferred_save_type() {
        None => CartridgeSaveChip::None,
        Some(fn64_runtime::SaveType::Eeprom4k) => CartridgeSaveChip::Eeprom4k,
        Some(fn64_runtime::SaveType::Eeprom16k) => CartridgeSaveChip::Eeprom16k,
        Some(fn64_runtime::SaveType::SramBanked) => CartridgeSaveChip::SramBanked,
        Some(fn64_runtime::SaveType::FlashRam) => CartridgeSaveChip::FlashRam,
        Some(fn64_runtime::SaveType::ControllerPak) => CartridgeSaveChip::None,
    }
}

/// Optional `save-type` in `[game."<sha256>".settings]` for a ROM supplied at
/// runtime, whose cartridge image does not declare its save chip.
#[cfg(any(all(fn64_runtime_rom, not(fn64_game_linked)), test))]
pub fn take_save_type(settings: &mut BTreeMap<String, toml::Value>) -> Option<CartridgeSaveChip> {
    settings.remove("save-type").map(|value| {
        value
            .as_str()
            .and_then(fn64_boot_harness::parse_save_chip)
            .unwrap_or_else(|| {
                panic!(
                    "fn64: save-type must be \"none\", \"eeprom4k\", \"eeprom16k\", \"sram\" or \
                     \"flash\", got {value}"
                )
            })
    })
}

/// Optional aligned guest BSS address in `[game."<sha256>".settings]`.
/// Flash titles only need it when their guest calls `osFlashInit`.
#[derive(Debug, PartialEq, Eq)]
pub struct FlashHandleVram(u32);

impl FlashHandleVram {
    pub fn take_from(settings: &mut BTreeMap<String, toml::Value>) -> Option<Self> {
        settings.remove("flash-handle-vram").map(|value| {
            let address = value
                .as_integer()
                .and_then(|value| u32::try_from(value).ok())
                .expect("fn64: flash-handle-vram must be a 32-bit integer address");
            assert!(
                (0x8000_0000..0xC000_0000).contains(&address) && address.is_multiple_of(4),
                "fn64: flash-handle-vram must be an aligned KSEG0/KSEG1 address"
            );
            Self(address)
        })
    }

    pub fn register(self, save_chip: CartridgeSaveChip) {
        assert_eq!(
            save_chip,
            CartridgeSaveChip::FlashRam,
            "fn64: flash-handle-vram requires a FlashRAM cartridge save declaration"
        );
        fn64_abi::set_flash_handle_vram(self.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnknownSettingPolicy {
    WarnAndSkip,
    Strict,
}

fn load_title_settings_with_policy(
    decls: &[SettingDecl],
    raw: &BTreeMap<String, toml::Value>,
    unknown_policy: UnknownSettingPolicy,
) -> SettingStore {
    for decl in decls {
        decl.validate_schema();
    }
    let mut store = SettingStore::new();
    for (key, value) in raw {
        let Some(decl) = decls.iter().find(|d| d.key == key.as_str()) else {
            let declared: Vec<&str> = decls.iter().map(|d| d.key).collect();
            match unknown_policy {
                UnknownSettingPolicy::WarnAndSkip => {
                    eprintln!(
                        "[fn64-shell] WARNING: ignoring undeclared setting `{key}` in \
                         [game.<sha>.settings] (this title declares: {declared:?})"
                    );
                    continue;
                }
                UnknownSettingPolicy::Strict => {
                    panic!(
                        "fn64: unknown setting `{key}` in [game.<sha>.settings] \
                         (this title declares: {declared:?})"
                    );
                }
            }
        };
        let typed = match (decl.kind, value) {
            (SettingKind::Bool, toml::Value::Boolean(b)) => SettingValue::Bool(*b),
            (SettingKind::Enum { .. }, toml::Value::String(s)) => SettingValue::Enum(s.clone()),
            (SettingKind::IntRange { .. }, toml::Value::Integer(i)) => SettingValue::Int(*i),
            (SettingKind::FloatRange { .. }, toml::Value::Float(f)) => {
                SettingValue::Float(*f as f32)
            }
            (SettingKind::FloatRange { .. }, toml::Value::Integer(i)) => {
                SettingValue::Float(*i as f32)
            }
            (_, other) => panic!(
                "fn64: setting `{key}` in [game.<sha>.settings] has wrong TOML type ({other})"
            ),
        };
        store.set(decl, typed).unwrap_or_else(|err| {
            panic!("fn64: invalid value for `{key}` in [game.<sha>.settings]: {err}")
        });
    }
    store
}

/// Populate and validate a [`SettingStore`] from `[game.<sha>.settings]` in
/// `fn64.toml` against a title's declared [`SettingDecl`] slice.
///
/// Warns to stderr and skips undeclared keys (for example settings written by a
/// different build configuration or removed in a newer release) while still
/// validating declared keys' types and domains.
pub fn load_validated_title_settings(
    decls: &[SettingDecl],
    raw: &BTreeMap<String, toml::Value>,
) -> SettingStore {
    load_title_settings_with_policy(decls, raw, UnknownSettingPolicy::WarnAndSkip)
}

/// Populate and strictly validate a [`SettingStore`] against a title's declared
/// [`SettingDecl`] slice, panicking on any undeclared key (used for closed mod
/// profiles).
pub fn load_strict_title_settings(
    decls: &[SettingDecl],
    raw: &BTreeMap<String, toml::Value>,
) -> SettingStore {
    load_title_settings_with_policy(decls, raw, UnknownSettingPolicy::Strict)
}

/// Live per-title plugin + validated [`SettingStore`] owned by the shell/window
/// loop so declarative settings drive title hooks, persist to `fn64.toml`, and
/// feed [`simulation_digest`] from the real active state.
pub struct TitleSettingsState {
    plugin: Box<dyn TitlePlugin>,
    store: SettingStore,
    boot_values: BTreeMap<String, SettingValue>,
    rom_sha256: String,
    frozen: bool,
}

impl TitleSettingsState {
    pub fn new(
        plugin: Box<dyn TitlePlugin>,
        raw_settings: Option<&BTreeMap<String, toml::Value>>,
        rom_sha256: String,
    ) -> Self {
        Self::new_with_policy(
            plugin,
            raw_settings,
            rom_sha256,
            UnknownSettingPolicy::WarnAndSkip,
        )
    }

    #[cfg(not(fn64_game_linked))]
    pub fn new_strict(
        plugin: Box<dyn TitlePlugin>,
        raw_settings: Option<&BTreeMap<String, toml::Value>>,
        rom_sha256: String,
    ) -> Self {
        Self::new_with_policy(
            plugin,
            raw_settings,
            rom_sha256,
            UnknownSettingPolicy::Strict,
        )
    }

    fn new_with_policy(
        plugin: Box<dyn TitlePlugin>,
        raw_settings: Option<&BTreeMap<String, toml::Value>>,
        rom_sha256: String,
        unknown_policy: UnknownSettingPolicy,
    ) -> Self {
        validate_plugin_hooks(plugin.as_ref());
        let store = match raw_settings {
            Some(raw) => load_title_settings_with_policy(plugin.settings(), raw, unknown_policy),
            None => {
                for decl in plugin.settings() {
                    decl.validate_schema();
                }
                SettingStore::new()
            }
        };
        if plugin.fog_hook().is_some() {
            let _ = Self::resolve_fog_planes(plugin.as_ref(), &store).unwrap_or_else(|err| {
                panic!(
                    "fn64: invalid fog planes for {:?}: {err}",
                    plugin.manifest().title
                )
            });
        }
        let mut boot_values = BTreeMap::new();
        for decl in plugin.settings() {
            if decl.requires_restart {
                boot_values.insert(decl.key.to_owned(), store.effective(decl));
            }
        }
        Self {
            plugin,
            store,
            boot_values,
            rom_sha256,
            frozen: false,
        }
    }

    /// Freeze profile-owned title settings until relaunch (used by active M2
    /// mod profiles so live UI edits cannot drift from the pinned receipt).
    pub fn freeze(&mut self) {
        self.frozen = true;
    }

    #[allow(dead_code)]
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    fn resolve_fog_planes(
        plugin: &dyn TitlePlugin,
        store: &SettingStore,
    ) -> Result<FogPlanes, fn64_ui::SceneHookError> {
        let start_decl = plugin
            .settings()
            .iter()
            .find(|d| d.key == FOG_START_SETTING_KEY)
            .expect("validated fog-start decl");
        let end_decl = plugin
            .settings()
            .iter()
            .find(|d| d.key == FOG_END_SETTING_KEY)
            .expect("validated fog-end decl");
        let start = match store.effective(start_decl) {
            SettingValue::Int(v) => v as i32,
            _ => {
                return Err(fn64_ui::SceneHookError::WrongSettingValueType {
                    key: FOG_START_SETTING_KEY,
                    expected: "integer",
                });
            }
        };
        let end = match store.effective(end_decl) {
            SettingValue::Int(v) => v as i32,
            _ => {
                return Err(fn64_ui::SceneHookError::WrongSettingValueType {
                    key: FOG_END_SETTING_KEY,
                    expected: "integer",
                });
            }
        };
        FogPlanes::try_new(start, end)
    }

    fn dispatch_typed_hooks(&self, key: &str, value: &SettingValue) {
        match key {
            DRAW_DISTANCE_SETTING_KEY => {
                if let Some(hook) = self.plugin.draw_distance_hook() {
                    let parsed = DrawDistanceOverride::from_setting_value(value).unwrap_or_else(
                        |err| panic!("fn64: invalid `draw-distance` setting value: {err}"),
                    );
                    hook.apply_draw_distance(parsed);
                }
            }
            LOD_DISTANCE_SETTING_KEY => {
                if let Some(hook) = self.plugin.lod_hook() {
                    let parsed = LodThresholdOverride::from_setting_value(value).unwrap_or_else(
                        |err| panic!("fn64: invalid `lod-distance` setting value: {err}"),
                    );
                    hook.apply_lod_threshold(parsed);
                }
            }
            FOG_START_SETTING_KEY | FOG_END_SETTING_KEY => {
                if let Some(hook) = self.plugin.fog_hook() {
                    let planes = Self::resolve_fog_planes(self.plugin.as_ref(), &self.store)
                        .unwrap_or_else(|err| {
                            panic!("fn64: invalid fog planes while applying `{key}`: {err}")
                        });
                    hook.apply_fog_planes(planes);
                }
            }
            _ => {}
        }
    }

    /// Return the plugin's optional Presentation-only custom audio pack hook so
    /// the emulation thread can poll read-only RDRAM without borrowing `self`.
    pub fn audio_pack_hook(&self) -> Option<Arc<dyn AudioPackHook>> {
        self.plugin.audio_pack_hook()
    }

    /// Return the plugin's optional Presentation-only transform interpolation
    /// hook so `fn64-render-wgpu` can capture read-only RDRAM transforms on
    /// committed guest ticks.
    pub fn interpolation_hook(
        &self,
    ) -> Option<Arc<dyn fn64_render_wgpu::TransformInterpolationHook>> {
        self.plugin.interpolation_hook()
    }

    /// Return the plugin's optional Presentation-only Rich Presence RDRAM hook.
    pub fn rich_presence_hook(&self) -> Option<Arc<dyn crate::rich_presence::RichPresenceHook>> {
        self.plugin.rich_presence_hook()
    }

    /// Return the plugin's optional Presentation-only Achievements RDRAM hook.
    pub fn achievement_hook(&self) -> Option<Arc<dyn crate::rich_presence::AchievementHook>> {
        self.plugin.achievement_hook()
    }

    /// Observe read-only guest RDRAM via the plugin's optional Presentation-only
    /// custom soundtrack hook (`None` when the title defines no audio pack hook).
    pub fn resolve_audio_pack_track(&self, rdram: &[u8]) -> Option<AudioTrackRequest> {
        self.plugin.audio_pack_hook()?.active_track(rdram)
    }

    /// True iff any `requires_restart` setting currently differs from its
    /// boot-time value; reverting a setting back clears the banner cleanly.
    pub fn restart_pending(&self) -> bool {
        self.plugin.settings().iter().any(|decl| {
            decl.requires_restart
                && self
                    .boot_values
                    .get(decl.key)
                    .is_some_and(|boot| boot != &self.store.effective(decl))
        })
    }

    /// Apply every currently effective setting to the title plugin's hooks.
    pub fn apply_all(&self) {
        let mut applied_fog = false;
        for decl in self.plugin.settings() {
            let value = self.store.effective(decl);
            if matches!(decl.key, FOG_START_SETTING_KEY | FOG_END_SETTING_KEY) {
                if !applied_fog {
                    self.dispatch_typed_hooks(decl.key, &value);
                    applied_fog = true;
                }
            } else {
                self.dispatch_typed_hooks(decl.key, &value);
            }
            self.plugin.on_setting_changed(decl.key, &value);
        }
    }

    pub fn entries(&self) -> Vec<fn64_ui::TitleSettingEntry<'_>> {
        self.store.entries(self.plugin.settings())
    }

    pub fn effective(&self, key: &str) -> Option<SettingValue> {
        self.plugin
            .settings()
            .iter()
            .find(|d| d.key == key)
            .map(|decl| self.store.effective(decl))
    }

    pub fn is_simulation_scoped(&self, key: &str) -> bool {
        self.plugin
            .settings()
            .iter()
            .find(|d| d.key == key)
            .is_some_and(|decl| decl.scope == SettingScope::Simulation)
    }

    /// Validate, store, dispatch, and persist one setting update from the UI
    /// or boot resolution path. Panics loudly on unknown keys or invalid values.
    pub fn set_and_apply(
        &mut self,
        key: &str,
        value: SettingValue,
        video: &mut crate::video_config::VideoConfig,
        persist: bool,
    ) {
        if self.frozen {
            eprintln!(
                "[fn64-shell] title setting `{key}` is frozen by the active mod profile until relaunch"
            );
            return;
        }
        let decl = self
            .plugin
            .settings()
            .iter()
            .find(|d| d.key == key)
            .unwrap_or_else(|| {
                panic!(
                    "fn64: TitleSettingsState received unknown setting `{key}` for {:?}",
                    self.plugin.manifest().title
                )
            });
        // Guard paired fog-start / fog-end updates before mutating live store so
        // dragging fog-start past fog-end never stores an inverted plane pair.
        if self.plugin.fog_hook().is_some()
            && matches!(key, FOG_START_SETTING_KEY | FOG_END_SETTING_KEY)
        {
            let mut candidate = self.store.clone();
            candidate.set(decl, value.clone()).unwrap_or_else(|err| {
                panic!("fn64: TitleSettingsState rejected value for `{key}`: {err}")
            });
            if let Err(err) = Self::resolve_fog_planes(self.plugin.as_ref(), &candidate) {
                eprintln!("[fn64-shell] rejecting invalid `{key}` update: {err}");
                return;
            }
        }
        self.store.set(decl, value.clone()).unwrap_or_else(|err| {
            panic!("fn64: TitleSettingsState rejected value for `{key}`: {err}")
        });
        self.dispatch_typed_hooks(key, &value);
        self.plugin.on_setting_changed(key, &value);
        if key == "camera" {
            if let SettingValue::Enum(ref mode) = value {
                let aspect = CameraAspect::from_setting_variant(mode)
                    .unwrap_or_else(|| panic!("unexpected camera variant {mode:?}"));
                video.game_cameras.insert(self.rom_sha256.clone(), aspect);
            }
        }
        if persist && video.persist {
            if let Err(err) = crate::video_config::save_title_setting(
                video.config_dir_override.as_deref(),
                &self.rom_sha256,
                key,
                &value,
            ) {
                eprintln!("[fn64-shell] failed to save title setting `{key}` to fn64.toml: {err}");
            }
        }
    }

    /// Mechanical SHA-256 simulation settings digest for netplay/replay handshakes.
    pub fn simulation_digest(&self) -> [u8; 32] {
        let mut active = self.store.clone();
        for decl in self.plugin.settings() {
            if let Some(boot) = self.boot_values.get(decl.key) {
                active
                    .set(decl, boot.clone())
                    .expect("validated boot value");
            }
        }
        simulation_digest(self.plugin.as_ref(), &active)
    }
}

/// Install a save backing store into `fn64-abi` using the exact hardware
/// [`CartridgeSaveChip`] declared by the title's [`TitleManifest`].
pub fn install_save_for_chip(save_chip: CartridgeSaveChip, storage: Option<Box<dyn SaveStorage>>) {
    match save_chip {
        CartridgeSaveChip::None => {
            assert!(
                storage.is_none(),
                "install_save_for_chip: CartridgeSaveChip::None cannot accept backing storage"
            );
            fn64_abi::configure_no_cartridge_save();
        }
        CartridgeSaveChip::Eeprom4k => {
            fn64_abi::set_cartridge_save(
                fn64_abi::CartridgeSaveType::Eeprom4k,
                storage.expect("Eeprom4k requires backing storage"),
            );
        }
        CartridgeSaveChip::Eeprom16k => {
            fn64_abi::set_cartridge_save(
                fn64_abi::CartridgeSaveType::Eeprom16k,
                storage.expect("Eeprom16k requires backing storage"),
            );
        }
        CartridgeSaveChip::SramBanked => {
            fn64_abi::set_cartridge_save(
                fn64_abi::CartridgeSaveType::SramBanked,
                storage.expect("SramBanked requires backing storage"),
            );
        }
        CartridgeSaveChip::FlashRam => {
            fn64_abi::set_cartridge_save(
                fn64_abi::CartridgeSaveType::FlashRam,
                storage.expect("FlashRam requires backing storage"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_boot_harness::{AcceptedRomInput, RomTransform, TvType};

    #[test]
    fn controller_pak_setting_changes_the_linked_title_simulation_digest() {
        let mut raw: BTreeMap<String, toml::Value> =
            toml::from_str("controller-pak = true\nflash-handle-vram = 0x80001200").unwrap();
        assert_eq!(
            FlashHandleVram::take_from(&mut raw),
            Some(FlashHandleVram(0x8000_1200))
        );
        assert_eq!(FlashHandleVram::take_from(&mut raw), None);
        let active = TitleSettingsState::new(
            Box::new(LinkedTitlePlugin::new(&TEST_MANIFEST_PLAIN)),
            Some(&raw),
            SHA_TEST.to_owned(),
        );
        let mut default = TitleSettingsState::new(
            Box::new(LinkedTitlePlugin::new(&TEST_MANIFEST_PLAIN)),
            None,
            SHA_TEST.to_owned(),
        );
        assert_eq!(
            active.effective("controller-pak"),
            Some(SettingValue::Bool(true))
        );
        assert_eq!(
            default.effective("controller-pak"),
            Some(SettingValue::Bool(false))
        );
        assert_ne!(active.simulation_digest(), default.simulation_digest());

        let boot_digest = default.simulation_digest();
        default.set_and_apply(
            "controller-pak",
            SettingValue::Bool(true),
            &mut crate::video_config::VideoConfig::default(),
            false,
        );
        assert!(default.restart_pending());
        assert_eq!(default.simulation_digest(), boot_digest);
    }

    #[test]
    fn a_saved_choice_replaces_the_default_controller_pak() {
        for manifest in [&TEST_MANIFEST_PLAIN, &TEST_MANIFEST_WITH_WIDE] {
            let effective = |saved: Option<bool>| {
                let raw = saved
                    .map(|on| BTreeMap::from([("controller-pak".to_owned(), toml::Value::from(on))]));
                let state = TitleSettingsState::new(
                    Box::new(LinkedTitlePlugin::new(manifest).with_controller_pak_by_default()),
                    raw.as_ref(),
                    SHA_TEST.to_owned(),
                );
                assert!(!state.restart_pending());
                state.effective("controller-pak")
            };
            assert_eq!(effective(None), Some(SettingValue::Bool(true)));
            assert_eq!(effective(Some(false)), Some(SettingValue::Bool(false)));
            assert_eq!(effective(Some(true)), Some(SettingValue::Bool(true)));
        }
    }

    const SHA_TEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    static TEST_INPUTS: [AcceptedRomInput; 1] = [AcceptedRomInput {
        normalized_sha256: SHA_TEST,
        transform: RomTransform::Identity,
    }];
    static TEST_MANIFEST_WITH_WIDE: TitleManifest = TitleManifest {
        title: "Test Widescreen Title",
        normalized_rom_sha256: SHA_TEST,
        boot_context_sha256: None,
        video_profile_id: Some(SHA_TEST),
        save_chip: CartridgeSaveChip::Eeprom16k,
        cart_handle_vram: Some(0x8008_39A0),
        resident_sections: Some(2),
        tv_standard: TvType::Ntsc,
        port_count: 4,
        accepted_inputs: &TEST_INPUTS,
    };
    static TEST_MANIFEST_PLAIN: TitleManifest = TitleManifest {
        video_profile_id: None,
        ..TEST_MANIFEST_WITH_WIDE
    };

    #[test]
    fn linked_plugin_exposes_widescreen_simulation_setting_and_mechanical_digest() {
        let wide_plugin = LinkedTitlePlugin::new(&TEST_MANIFEST_WITH_WIDE);
        assert_eq!(wide_plugin.settings().len(), 2);
        assert_eq!(wide_plugin.settings()[0].key, "camera");
        assert_eq!(wide_plugin.settings()[0].scope, SettingScope::Simulation);

        let mut store = SettingStore::new();
        let d_orig = simulation_digest(&wide_plugin, &store);
        store
            .set(
                &wide_plugin.settings()[0],
                SettingValue::Enum("widescreen".into()),
            )
            .expect("valid camera enum");
        let d_wide = simulation_digest(&wide_plugin, &store);
        assert_ne!(d_orig, d_wide);

        store
            .set(
                &wide_plugin.settings()[0],
                SettingValue::Enum("ultrawide".into()),
            )
            .expect("valid ultrawide camera enum");
        let d_ultra = simulation_digest(&wide_plugin, &store);
        assert_ne!(d_wide, d_ultra);

        let plain_plugin = LinkedTitlePlugin::new(&TEST_MANIFEST_PLAIN);
        assert_eq!(plain_plugin.settings(), STANDARD_TITLE_SETTINGS);
        assert_ne!(
            simulation_digest(&plain_plugin, &SettingStore::new()),
            d_orig
        );
    }

    #[test]
    fn guest_hud_anchor_setting_is_simulation_scoped_and_viewport_is_presentation_scoped() {
        struct GuestHudPlugin;
        static GUEST_SETTINGS: &[SettingDecl] = &[GUEST_HUD_ANCHOR_SETTING, CONTROLLER_PAK_SETTING];
        impl TitlePlugin for GuestHudPlugin {
            fn manifest(&self) -> &'static TitleManifest {
                &TEST_MANIFEST_WITH_WIDE
            }
            fn settings(&self) -> &'static [SettingDecl] {
                GUEST_SETTINGS
            }
        }

        struct ViewportHudPlugin;
        static VIEWPORT_SETTINGS: &[SettingDecl] =
            &[VIEWPORT_HUD_ANCHOR_SETTING, CONTROLLER_PAK_SETTING];
        impl TitlePlugin for ViewportHudPlugin {
            fn manifest(&self) -> &'static TitleManifest {
                &TEST_MANIFEST_PLAIN
            }
            fn settings(&self) -> &'static [SettingDecl] {
                VIEWPORT_SETTINGS
            }
        }
        assert_eq!(GUEST_HUD_ANCHOR_SETTING.scope, SettingScope::Simulation);
        assert_eq!(
            VIEWPORT_HUD_ANCHOR_SETTING.scope,
            SettingScope::Presentation
        );

        // Simulation-scoped HUD anchoring alters the mechanical simulation digest.
        let guest = GuestHudPlugin;
        let mut guest_store = SettingStore::new();
        let g_default = simulation_digest(&guest, &guest_store);
        guest_store
            .set(
                &GUEST_HUD_ANCHOR_SETTING,
                SettingValue::Enum("edges".into()),
            )
            .expect("valid simulation hud-anchor");
        assert_ne!(simulation_digest(&guest, &guest_store), g_default);

        // Presentation-scoped HUD anchoring leaves the simulation digest unchanged.
        let plugin = ViewportHudPlugin;
        let mut store = SettingStore::new();
        let d_default = simulation_digest(&plugin, &store);
        store
            .set(
                &VIEWPORT_HUD_ANCHOR_SETTING,
                SettingValue::Enum("edges".into()),
            )
            .expect("valid presentation hud-anchor");
        assert_eq!(simulation_digest(&plugin, &store), d_default);
        store
            .set(
                &VIEWPORT_HUD_ANCHOR_SETTING,
                SettingValue::Enum("original".into()),
            )
            .expect("valid presentation hud-anchor");
        assert_eq!(simulation_digest(&plugin, &store), d_default);
    }

    #[test]
    fn save_type_setting_is_consumed_before_title_settings_are_validated() {
        let mut raw = BTreeMap::new();
        assert_eq!(take_save_type(&mut raw), None);
        for (name, expected) in [
            ("none", CartridgeSaveChip::None),
            ("eeprom4k", CartridgeSaveChip::Eeprom4k),
            ("eeprom16k", CartridgeSaveChip::Eeprom16k),
            ("sram", CartridgeSaveChip::SramBanked),
            ("flash", CartridgeSaveChip::FlashRam),
        ] {
            raw.insert("save-type".to_owned(), toml::Value::String(name.into()));
            let explicit = take_save_type(&mut raw);
            assert_eq!(explicit, Some(expected));
            // Explicit override always takes precedence over any inferred chip.
            let resolved = explicit.unwrap_or(CartridgeSaveChip::SramBanked);
            assert_eq!(resolved, expected);
            assert!(raw.is_empty());
        }
        raw.insert("save-type".to_owned(), toml::Value::String("cpak".into()));
        assert!(std::panic::catch_unwind(move || take_save_type(&mut raw)).is_err());
    }

    #[test]
    fn content_free_build_manifest_matches_cfg_link_state() {
        #[cfg(not(fn64_game_linked))]
        assert!(LinkedTitlePlugin::linked().is_none());
        #[cfg(fn64_game_linked)]
        assert!(LinkedTitlePlugin::linked().is_some());
    }

    #[test]
    fn load_validated_title_settings_warns_and_skips_undeclared_keys() {
        let mut raw = BTreeMap::new();
        raw.insert(
            "camera".to_owned(),
            toml::Value::String("widescreen".into()),
        );
        raw.insert("draw-distance".to_owned(), toml::Value::Integer(2));
        raw.insert(
            "custom-title-knob".to_owned(),
            toml::Value::String("enabled".into()),
        );
        let store = load_validated_title_settings(WIDESCREEN_CAMERA_SETTINGS, &raw);
        assert_eq!(
            store.effective(&WIDESCREEN_CAMERA_SETTINGS[0]),
            SettingValue::Enum("widescreen".into())
        );

        // Desktop runtime-ROM manifest (video_profile_id: None) declares only
        // `controller-pak`; shared fn64.toml entries written by a linked
        // widescreen build (`camera = "widescreen"`) must skip cleanly instead
        // of panicking on game launch.
        let mut desktop_raw = BTreeMap::new();
        desktop_raw.insert("controller-pak".to_owned(), toml::Value::Boolean(true));
        desktop_raw.insert(
            "camera".to_owned(),
            toml::Value::String("widescreen".into()),
        );
        desktop_raw.insert(
            "custom-title-knob".to_owned(),
            toml::Value::String("enabled".into()),
        );
        let plugin = LinkedTitlePlugin::new(&TEST_MANIFEST_PLAIN);
        let state = TitleSettingsState::new(
            Box::new(plugin),
            Some(&desktop_raw),
            SHA_TEST.to_owned(),
        );
        assert_eq!(
            state.effective("controller-pak"),
            Some(SettingValue::Bool(true))
        );
        assert_eq!(state.effective("camera"), None);
    }

    #[test]
    #[should_panic(expected = "unknown setting `draw-distance`")]
    fn load_strict_title_settings_panics_on_unknown_key() {
        let mut raw = BTreeMap::new();
        raw.insert("draw-distance".to_owned(), toml::Value::Integer(2));
        let _ = load_strict_title_settings(WIDESCREEN_CAMERA_SETTINGS, &raw);
    }

    #[test]
    fn typed_draw_distance_lod_fog_and_audio_pack_hooks_dispatch_and_respect_scope() {
        use fn64_audio::AudioTrackId;
        use fn64_ui::{
            draw_distance_setting_decl, fog_end_setting_decl, fog_start_setting_decl,
            lod_distance_setting_decl,
        };
        use std::sync::{Arc, Mutex};

        struct RecordingHooks {
            draw_distance: Arc<Mutex<Option<DrawDistanceOverride>>>,
            lod: Arc<Mutex<Option<LodThresholdOverride>>>,
            fog: Arc<Mutex<Option<FogPlanes>>>,
        }

        impl DrawDistanceHook for RecordingHooks {
            fn scope(&self) -> SceneHookScope {
                SceneHookScope::GuestSimulation
            }
            fn apply_draw_distance(&self, value: DrawDistanceOverride) {
                *self.draw_distance.lock().unwrap() = Some(value);
            }
        }

        impl LodHook for RecordingHooks {
            fn scope(&self) -> SceneHookScope {
                SceneHookScope::GuestSimulation
            }
            fn apply_lod_threshold(&self, value: LodThresholdOverride) {
                *self.lod.lock().unwrap() = Some(value);
            }
        }

        impl FogHook for RecordingHooks {
            fn scope(&self) -> SceneHookScope {
                SceneHookScope::PresentationUniform
            }
            fn apply_fog_planes(&self, planes: FogPlanes) {
                *self.fog.lock().unwrap() = Some(planes);
            }
        }

        struct TestAudioHook;
        impl AudioPackHook for TestAudioHook {
            fn active_track(&self, rdram: &[u8]) -> Option<AudioTrackRequest> {
                match rdram.first().copied() {
                    Some(0x42) => Some(AudioTrackRequest::looping(
                        AudioTrackId::try_new("stage_theme").unwrap(),
                    )),
                    _ => None,
                }
            }
        }

        static HOOK_DECLS: &[SettingDecl] = &[
            draw_distance_setting_decl(SceneHookScope::GuestSimulation),
            lod_distance_setting_decl(SceneHookScope::GuestSimulation),
            fog_start_setting_decl(SceneHookScope::PresentationUniform, 960),
            fog_end_setting_decl(SceneHookScope::PresentationUniform, 1000),
        ];

        struct HookedPlugin(RecordingHooks);
        impl TitlePlugin for HookedPlugin {
            fn manifest(&self) -> &'static TitleManifest {
                &TEST_MANIFEST_PLAIN
            }
            fn settings(&self) -> &'static [SettingDecl] {
                HOOK_DECLS
            }
            fn draw_distance_hook(&self) -> Option<&dyn DrawDistanceHook> {
                Some(&self.0)
            }
            fn lod_hook(&self) -> Option<&dyn LodHook> {
                Some(&self.0)
            }
            fn fog_hook(&self) -> Option<&dyn FogHook> {
                Some(&self.0)
            }
            fn audio_pack_hook(&self) -> Option<Arc<dyn AudioPackHook>> {
                Some(Arc::new(TestAudioHook))
            }
        }

        let draw_seen = Arc::new(Mutex::new(None));
        let lod_seen = Arc::new(Mutex::new(None));
        let fog_seen = Arc::new(Mutex::new(None));
        let plugin = HookedPlugin(RecordingHooks {
            draw_distance: Arc::clone(&draw_seen),
            lod: Arc::clone(&lod_seen),
            fog: Arc::clone(&fog_seen),
        });

        let mut state = TitleSettingsState::new(Box::new(plugin), None, SHA_TEST.to_owned());
        state.apply_all();
        assert_eq!(*draw_seen.lock().unwrap(), Some(DrawDistanceOverride::NATIVE));
        assert_eq!(*lod_seen.lock().unwrap(), Some(LodThresholdOverride::NATIVE));
        assert_eq!(
            *fog_seen.lock().unwrap(),
            Some(FogPlanes::try_new(960, 1000).unwrap())
        );

        // Read-only AudioPackHook resolves tracks from immutable RDRAM bytes.
        assert_eq!(state.resolve_audio_pack_track(&[0x00]), None);
        assert_eq!(
            state
                .resolve_audio_pack_track(&[0x42])
                .map(|r| r.track_id.as_str().to_owned()),
            Some("stage_theme".to_owned())
        );

        let mut video = crate::video_config::VideoConfig::default();
        let baseline_digest = state.simulation_digest();

        // Presentation-scoped fog leaves policy digest unchanged.
        state.set_and_apply("fog-start", SettingValue::Int(850), &mut video, false);
        state.set_and_apply("fog-end", SettingValue::Int(990), &mut video, false);
        assert_eq!(
            *fog_seen.lock().unwrap(),
            Some(FogPlanes::try_new(850, 990).unwrap())
        );
        assert_eq!(state.simulation_digest(), baseline_digest);

        // Inverted fog-start >= fog-end is rejected without mutating stored planes.
        state.set_and_apply("fog-start", SettingValue::Int(995), &mut video, false);
        assert_eq!(state.effective("fog-start"), Some(SettingValue::Int(850)));
        assert_eq!(
            *fog_seen.lock().unwrap(),
            Some(FogPlanes::try_new(850, 990).unwrap())
        );

        // Simulation-scoped draw-distance and LOD hooks fold into policy digest.
        state.set_and_apply("draw-distance", SettingValue::Float(2.0), &mut video, false);
        assert_eq!(
            *draw_seen.lock().unwrap(),
            Some(DrawDistanceOverride::try_new(2.0).unwrap())
        );
        let after_draw = state.simulation_digest();
        assert_ne!(after_draw, baseline_digest);

        state.set_and_apply("lod-distance", SettingValue::Float(3.5), &mut video, false);
        assert_eq!(
            *lod_seen.lock().unwrap(),
            Some(LodThresholdOverride::try_new(3.5).unwrap())
        );
        let after_lod = state.simulation_digest();
        assert_ne!(after_lod, after_draw);
        assert_ne!(after_lod, baseline_digest);
    }

    #[test]
    #[should_panic(expected = "contradicts `lod_hook` scope")]
    fn misclassified_simulation_lod_hook_panics_loudly() {
        use fn64_ui::lod_distance_setting_decl;

        struct BadLodHook;
        impl LodHook for BadLodHook {
            fn scope(&self) -> SceneHookScope {
                SceneHookScope::GuestSimulation
            }
            fn apply_lod_threshold(&self, _value: LodThresholdOverride) {}
        }

        // Lies by declaring Presentation on a GuestSimulation hook.
        static BAD_DECLS: &[SettingDecl] =
            &[lod_distance_setting_decl(SceneHookScope::PresentationUniform)];

        struct BadPlugin(BadLodHook);
        impl TitlePlugin for BadPlugin {
            fn manifest(&self) -> &'static TitleManifest {
                &TEST_MANIFEST_PLAIN
            }
            fn settings(&self) -> &'static [SettingDecl] {
                BAD_DECLS
            }
            fn lod_hook(&self) -> Option<&dyn LodHook> {
                Some(&self.0)
            }
        }

        let _ = TitleSettingsState::new(
            Box::new(BadPlugin(BadLodHook)),
            None,
            SHA_TEST.to_owned(),
        );
    }

    #[test]
    fn audio_pack_driver_polls_hook_reloads_on_rate_change_and_stops_on_disable() {
        use fn64_audio::{AudioPackConfig, AudioTrackId};
        use std::time::Duration;

        struct ByteTrackHook;
        impl AudioPackHook for ByteTrackHook {
            fn active_track(&self, rdram: &[u8]) -> Option<AudioTrackRequest> {
                match rdram.first().copied() {
                    Some(1) => Some(AudioTrackRequest::looping(
                        AudioTrackId::try_new("arena").unwrap(),
                    )),
                    Some(2) => Some(AudioTrackRequest::looping(
                        AudioTrackId::try_new("missing_boss").unwrap(),
                    )),
                    _ => None,
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let data = [16_384i16, -16_384].repeat(32);
        let mut wav = Vec::new();
        let pcm_bytes: Vec<u8> = data.iter().flat_map(|s| s.to_le_bytes()).collect();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&((36 + pcm_bytes.len()) as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm_bytes.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm_bytes);
        std::fs::write(tmp.path().join("arena.wav"), &wav).unwrap();

        let controls = AudioPresentationControls::new();
        controls.set_host_sample_rate_hz(HostSampleRateHz::new(48_000));
        let loader = AudioPackLoader::start(
            AudioPackConfig {
                pack_dir: tmp.path().to_path_buf(),
                enabled: true,
            },
            controls.clone(),
        )
        .unwrap();
        let mut driver = AudioPackDriver::new(loader, controls.clone(), Some(Arc::new(ByteTrackHook)));

        // RDRAM byte 0 -> no track.
        driver.poll(&[0u8; 4]);
        assert_eq!(controls.active_music_track(), None);

        // RDRAM byte 1 -> loads and plays `arena`.
        driver.poll(&[1u8; 4]);
        assert!(driver.wait_for_pending(Duration::from_secs(5)));
        assert_eq!(controls.active_music_track().as_deref(), Some("arena"));
        let mut mix = [0.0f32; 32];
        controls.process_buffer_in_place(&mut mix);
        assert!(mix.iter().any(|&s| s.abs() > 0.1));

        // Simulate host sample-rate change (48 kHz -> 44.1 kHz): callback retires
        // old track and driver automatically reloads `arena` at 44.1 kHz!
        controls.set_host_sample_rate_hz(HostSampleRateHz::new(44_100));
        let mut fade = [0.0f32; 32];
        controls.process_buffer_in_place(&mut fade);
        driver.poll(&[1u8; 4]);
        assert!(driver.wait_for_pending(Duration::from_secs(5)));
        assert_eq!(controls.active_music_track().as_deref(), Some("arena"));

        // Switching from an indexed track (`arena`) to a track missing from
        // the pack (`missing_boss`) stops `arena` so game audio plays un-ducked.
        driver.poll(&[2u8; 4]);
        assert_eq!(controls.active_music_track(), None);
        let mut fade_missing = [0.0f32; 32];
        controls.process_buffer_in_place(&mut fade_missing);
        let mut steady_missing = [0.0f32; 16];
        controls.process_buffer_in_place(&mut steady_missing);
        assert!(steady_missing.iter().all(|&s| s == 0.0));

        // Returning to `arena` resumes playback, and toggling pack off stops it.
        driver.poll(&[1u8; 4]);
        assert!(driver.wait_for_pending(Duration::from_secs(5)));
        assert_eq!(controls.active_music_track().as_deref(), Some("arena"));
        controls.set_custom_audio_pack_enabled(false);
        driver.poll(&[1u8; 4]);
        assert_eq!(controls.active_music_track(), None);
    }
}
