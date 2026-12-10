//! Compiled `TitleManifest` + `TitlePlugin` contract for `fn64-shell`.
//!
//! `build.rs` emits `$OUT_DIR/title_manifest.rs` declaring
//! `LINKED_TITLE_MANIFEST: Option<fn64_boot_harness::TitleManifest>`.
//!
//! Simulation-affecting setting digests are computed mechanically via
//! [`simulation_digest`] over [`TitlePlugin::settings`] — never via an
//! overridable trait method with a default `0` return.

use std::collections::BTreeMap;

use crate::hud_anchor::{camera_aspect_setting_decl, hud_anchoring_setting_decl, HudHookScope};
use crate::video_config::CameraAspect;
use fn64_boot_harness::{CartridgeSaveChip, TitleManifest};
use fn64_runtime::SaveStorage;
use fn64_ui::{
    simulation_settings_digest, SettingDecl, SettingDefault, SettingKind, SettingScope,
    SettingStore, SettingValue,
};

include!(concat!(env!("OUT_DIR"), "/title_manifest.rs"));

/// Declarative per-title plugin contract shared by standalone single-title
/// builds and future multi-title Library builds.
pub trait TitlePlugin: Send + Sync {
    /// Compiled-in boot, identity, save-device, TV, and port invariants.
    fn manifest(&self) -> &'static TitleManifest;

    /// Declarative settings owned by this title. `fn64-ui` renders them
    /// generically and [`simulation_digest`] hashes every
    /// [`SettingScope::Simulation`] entry mechanically.
    fn settings(&self) -> &'static [SettingDecl];

    /// Apply a validated declarative setting update to title-local hooks.
    fn on_setting_changed(&self, _key: &str, _value: &SettingValue) {}
}

/// Mechanically compute the SHA-256 simulation settings digest for `plugin`.
///
/// Deliberately a free function rather than a trait method so no `TitlePlugin`
/// can accidentally override it to return zero.
pub fn simulation_digest(plugin: &dyn TitlePlugin, store: &SettingStore) -> [u8; 32] {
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

const STANDARD_TITLE_SETTINGS: &[SettingDecl] = &[CONTROLLER_PAK_SETTING];
const WIDESCREEN_TITLE_SETTINGS: &[SettingDecl] =
    &[WIDESCREEN_CAMERA_SETTINGS[0], CONTROLLER_PAK_SETTING];

/// Standalone single-title plugin backed by the build-time compiled
/// [`TitleManifest`].
pub struct LinkedTitlePlugin {
    manifest: &'static TitleManifest,
}

impl LinkedTitlePlugin {
    pub const fn new(manifest: &'static TitleManifest) -> Self {
        Self { manifest }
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
        if self.manifest.video_profile_id.is_some() {
            WIDESCREEN_TITLE_SETTINGS
        } else {
            STANDARD_TITLE_SETTINGS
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

/// Populate and validate a [`SettingStore`] from `[game.<sha>.settings]` in
/// `fn64.toml` against a title's declared [`SettingDecl`] slice.
///
/// Panics loudly on any unknown setting key or invalid value type/domain so
/// misconfigured title settings are never silently ignored.
pub fn load_validated_title_settings(
    decls: &[SettingDecl],
    raw: &BTreeMap<String, toml::Value>,
) -> SettingStore {
    for decl in decls {
        decl.validate_schema();
    }
    let mut store = SettingStore::new();
    for (key, value) in raw {
        let decl = decls
            .iter()
            .find(|d| d.key == key.as_str())
            .unwrap_or_else(|| {
                let declared: Vec<&str> = decls.iter().map(|d| d.key).collect();
                panic!(
                    "fn64: unknown setting `{key}` in [game.<sha>.settings] \
                     (this title declares: {declared:?})"
                )
            });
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

/// Live per-title plugin + validated [`SettingStore`] owned by the shell/window
/// loop so declarative settings drive title hooks, persist to `fn64.toml`, and
/// feed [`simulation_digest`] from the real active state.
pub struct TitleSettingsState {
    plugin: Box<dyn TitlePlugin>,
    store: SettingStore,
    boot_values: BTreeMap<String, SettingValue>,
    rom_sha256: String,
}

impl TitleSettingsState {
    pub fn new(
        plugin: Box<dyn TitlePlugin>,
        raw_settings: Option<&BTreeMap<String, toml::Value>>,
        rom_sha256: String,
    ) -> Self {
        let store = match raw_settings {
            Some(raw) => load_validated_title_settings(plugin.settings(), raw),
            None => {
                for decl in plugin.settings() {
                    decl.validate_schema();
                }
                SettingStore::new()
            }
        };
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
        }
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
        for decl in self.plugin.settings() {
            let value = self.store.effective(decl);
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
        self.store.set(decl, value.clone()).unwrap_or_else(|err| {
            panic!("fn64: TitleSettingsState rejected value for `{key}`: {err}")
        });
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
    fn content_free_build_manifest_matches_cfg_link_state() {
        #[cfg(not(fn64_game_linked))]
        assert!(LinkedTitlePlugin::linked().is_none());
        #[cfg(fn64_game_linked)]
        assert!(LinkedTitlePlugin::linked().is_some());
    }

    #[test]
    fn load_validated_title_settings_accepts_declared_values_and_rejects_unknown_keys() {
        let mut raw = BTreeMap::new();
        raw.insert(
            "camera".to_owned(),
            toml::Value::String("widescreen".into()),
        );
        let store = load_validated_title_settings(WIDESCREEN_CAMERA_SETTINGS, &raw);
        assert_eq!(
            store.effective(&WIDESCREEN_CAMERA_SETTINGS[0]),
            SettingValue::Enum("widescreen".into())
        );
    }

    #[test]
    #[should_panic(expected = "unknown setting `draw-distance`")]
    fn load_validated_title_settings_panics_on_unknown_key() {
        let mut raw = BTreeMap::new();
        raw.insert("draw-distance".to_owned(), toml::Value::Integer(2));
        let _ = load_validated_title_settings(WIDESCREEN_CAMERA_SETTINGS, &raw);
    }
}
