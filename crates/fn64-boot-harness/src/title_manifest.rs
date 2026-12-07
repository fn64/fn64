//! Compiled-in per-title manifest and runtime boot invariant checks.
//!
//! Anchors runtime ROM validation on `BootContext.normalized_rom_sha256`
//! (and the build-validated normalized ROM digest) so a linked binary can never
//! silently boot a mismatched ROM, wrong TV standard, wrong save chip, or
//! mismatched video profile.

use fn64_runtime::SaveType;
use sha2::{Digest, Sha256};

use crate::TvType;

/// Hardware cartridge save chip mounted on the cartridge PCB.
///
/// Controller Pak is excluded by construction because it lives on the SI/PIF
/// controller bus, not on cartridge PI domain 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CartridgeSaveChip {
    /// Cartridge carries no onboard save chip (`configure_no_cartridge_save`).
    None,
    /// 4 Kbit (512 B) serial EEPROM.
    Eeprom4k,
    /// 16 Kbit (2048 B) serial EEPROM.
    Eeprom16k,
    /// 256 Kbit (32 KiB) banked SRAM.
    SramBanked,
    /// 1 Mbit (128 KiB) FlashRAM.
    FlashRam,
}

impl CartridgeSaveChip {
    /// Underlying `SaveType` for chips that have a backing save file, or `None`
    /// when the cartridge has no onboard save hardware.
    pub const fn save_type(self) -> Option<SaveType> {
        match self {
            Self::None => None,
            Self::Eeprom4k => Some(SaveType::Eeprom4k),
            Self::Eeprom16k => Some(SaveType::Eeprom16k),
            Self::SramBanked => Some(SaveType::SramBanked),
            Self::FlashRam => Some(SaveType::FlashRam),
        }
    }

    pub const fn byte_len(self) -> Option<usize> {
        match self.save_type() {
            Some(ty) => Some(ty.byte_len()),
            None => None,
        }
    }
}

/// How an accepted user-supplied ROM input becomes the runtime cartridge image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RomTransform {
    /// Retail/canonical image: byte-order normalization (`.z64`/`.v64`/`.n64`)
    /// produces the exact runtime image.
    Identity,
    /// Clean-room transform required from retail input to runtime image
    /// (named by transform identifier, e.g. `"yaz0-decompress-v1"`).
    CleanRoomTransform(&'static str),
    /// Title was compiled against a non-retail build-output ROM (such as a
    /// decomp's decompressed build-output `.z64`) with no registered clean-room
    /// retail transform; ineligible for retail ROM-less linking.
    IneligibleForRetailLinker(&'static str),
}

/// One ROM input accepted by a [`TitleManifest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptedRomInput {
    /// Lowercase 64-hex SHA-256 of the normalized input image.
    pub normalized_sha256: &'static str,
    /// Transform required to reach the runtime ROM bytes.
    pub transform: RomTransform,
}

/// Compiled-in boot and identity contract for one statically linked N64 title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitleManifest {
    /// Human-readable title baked at build time (never derived from ROM header bytes).
    pub title: &'static str,
    /// Expected lowercase 64-hex SHA-256 of the normalized runtime ROM image.
    pub normalized_rom_sha256: &'static str,
    /// Optional expected lowercase 64-hex SHA-256 of the IPL3 boot-context JSON.
    pub boot_context_sha256: Option<&'static str>,
    /// Optional linked video/widescreen profile SHA-256 identifier.
    pub video_profile_id: Option<&'static str>,
    /// Hardware cartridge save chip wired to this cartridge (excludes Controller Pak).
    pub save_chip: CartridgeSaveChip,
    /// Explicitly declared aligned `__CartRomHandle` BSS VRAM address, or `None`
    /// when the build did not declare one.
    pub cart_handle_vram: Option<u32>,
    /// Explicitly declared always-resident section count for C-lane section
    /// seeding, or `None` when the build did not declare one.
    pub resident_sections: Option<usize>,
    /// Hardware TV standard (NTSC / PAL / MPAL).
    pub tv_standard: TvType,
    /// Number of active controller ports supported by this title (`1..=4`).
    pub port_count: u8,
    /// Accepted user-supplied inputs and any required clean-room transforms.
    pub accepted_inputs: &'static [AcceptedRomInput],
}

/// Loud boot-validation failure when runtime inputs disagree with the compiled
/// [`TitleManifest`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TitleManifestError {
    #[error("compiled title manifest for {title:?} has invalid field `{field}`: {reason}")]
    InvalidManifestField {
        title: String,
        field: &'static str,
        reason: &'static str,
    },
    #[error(
        "ROM mismatch for {title:?}: linked binary expects normalized SHA-256 {expected}, \
         but supplied ROM has {actual}"
    )]
    RomDigestMismatch {
        title: String,
        expected: String,
        actual: String,
    },
    #[error(
        "boot-context file mismatch for {title:?}: manifest expects SHA-256 {expected}, \
         but loaded boot context has {actual}"
    )]
    BootContextDigestMismatch {
        title: String,
        expected: String,
        actual: String,
    },
    #[error(
        "boot-context ROM anchor mismatch for {title:?}: manifest expects {manifest}, \
         but boot context binds {boot_context}"
    )]
    BootContextRomMismatch {
        title: String,
        manifest: String,
        boot_context: String,
    },
    #[error(
        "boot-context TV standard mismatch for {title:?}: manifest declares {manifest:?}, \
         but boot context declares {boot_context:?}"
    )]
    BootContextTvMismatch {
        title: String,
        manifest: TvType,
        boot_context: TvType,
    },
    #[error(
        "video profile mismatch for {title:?}: compiled profile binds {profile}, \
         which does not match manifest ROM {manifest}"
    )]
    VideoProfileMismatch {
        title: String,
        profile: String,
        manifest: String,
    },
    #[error(
        "cart_handle_vram override mismatch for {title:?}: manifest declares 0x{declared:08x}, \
         but runtime explicitly requested 0x{requested:08x}"
    )]
    CartHandleOverrideMismatch {
        title: String,
        declared: u32,
        requested: u32,
    },
    #[error(
        "resident_sections override mismatch for {title:?}: manifest declares {declared}, \
         but runtime explicitly requested {requested}"
    )]
    ResidentSectionsOverrideMismatch {
        title: String,
        declared: usize,
        requested: usize,
    },
}

/// True iff `s` is exactly 64 lowercase ASCII hex digits.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compute lowercase 64-hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Parse a canonical cartridge save chip spelling (`none`, `eeprom4k`,
/// `eeprom16k`, `sram`, `sram-banked`, `flash`, `flashram`).
///
/// Controller Pak (`cpak` / `controller-pak`) is intentionally rejected because
/// it attaches to SI/PIF, not cartridge PI domain 2.
pub fn parse_save_chip(raw: &str) -> Option<CartridgeSaveChip> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "no-save" | "nosave" => Some(CartridgeSaveChip::None),
        "eeprom4k" | "eeprom-4k" | "eep4k" => Some(CartridgeSaveChip::Eeprom4k),
        "eeprom16k" | "eeprom-16k" | "eep16k" => Some(CartridgeSaveChip::Eeprom16k),
        "sram" | "sram-banked" | "sram_banked" => Some(CartridgeSaveChip::SramBanked),
        "flash" | "flashram" | "flash-ram" => Some(CartridgeSaveChip::FlashRam),
        _ => None,
    }
}

/// Parse a canonical `TvType` spelling (`ntsc`, `pal`, `mpal`).
pub fn parse_tv_type(raw: &str) -> Option<TvType> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ntsc" => Some(TvType::Ntsc),
        "pal" => Some(TvType::Pal),
        "mpal" => Some(TvType::Mpal),
        _ => None,
    }
}

impl TitleManifest {
    /// Validate internal invariants of the compiled manifest itself.
    pub fn validate_structure(&self) -> Result<(), TitleManifestError> {
        let invalid = |field: &'static str, reason: &'static str| {
            TitleManifestError::InvalidManifestField {
                title: self.title.to_owned(),
                field,
                reason,
            }
        };
        if self.title.trim().is_empty() {
            return Err(invalid("title", "title must not be empty"));
        }
        if !is_valid_sha256_hex(self.normalized_rom_sha256) {
            return Err(invalid(
                "normalized_rom_sha256",
                "must be 64 lowercase hex digits",
            ));
        }
        if let Some(bc) = self.boot_context_sha256 {
            if !is_valid_sha256_hex(bc) {
                return Err(invalid(
                    "boot_context_sha256",
                    "must be 64 lowercase hex digits",
                ));
            }
        }
        if let Some(profile) = self.video_profile_id {
            if !is_valid_sha256_hex(profile) {
                return Err(invalid(
                    "video_profile_id",
                    "must be 64 lowercase hex digits",
                ));
            }
            if profile != self.normalized_rom_sha256 {
                return Err(TitleManifestError::VideoProfileMismatch {
                    title: self.title.to_owned(),
                    profile: profile.to_owned(),
                    manifest: self.normalized_rom_sha256.to_owned(),
                });
            }
        }
        if !(1..=4).contains(&self.port_count) {
            return Err(invalid("port_count", "must be in 1..=4"));
        }
        if self.accepted_inputs.is_empty() {
            return Err(invalid(
                "accepted_inputs",
                "must declare at least one accepted ROM input or explicit ineligibility",
            ));
        }
        for input in self.accepted_inputs {
            if !is_valid_sha256_hex(input.normalized_sha256) {
                return Err(invalid(
                    "accepted_inputs.normalized_sha256",
                    "must be 64 lowercase hex digits",
                ));
            }
        }
        Ok(())
    }

    /// Validate a runtime ROM (and optional boot context) against this manifest.
    ///
    /// Fails loudly on any ROM digest, boot-context digest, boot-context ROM
    /// anchor, TV standard, or video-profile mismatch.
    pub fn validate_runtime_boot(
        &self,
        actual_rom_sha256: &str,
        boot_context_bytes: Option<&[u8]>,
        boot_context_rom_sha256: Option<&str>,
        boot_context_tv: Option<TvType>,
    ) -> Result<(), TitleManifestError> {
        self.validate_structure()?;

        if actual_rom_sha256 != self.normalized_rom_sha256 {
            return Err(TitleManifestError::RomDigestMismatch {
                title: self.title.to_owned(),
                expected: self.normalized_rom_sha256.to_owned(),
                actual: actual_rom_sha256.to_owned(),
            });
        }
        if let (Some(expected_bc), Some(bytes)) = (self.boot_context_sha256, boot_context_bytes) {
            let actual_bc = sha256_hex(bytes);
            if actual_bc != expected_bc {
                return Err(TitleManifestError::BootContextDigestMismatch {
                    title: self.title.to_owned(),
                    expected: expected_bc.to_owned(),
                    actual: actual_bc,
                });
            }
        }
        if let Some(bc_rom) = boot_context_rom_sha256 {
            if bc_rom != self.normalized_rom_sha256 {
                return Err(TitleManifestError::BootContextRomMismatch {
                    title: self.title.to_owned(),
                    manifest: self.normalized_rom_sha256.to_owned(),
                    boot_context: bc_rom.to_owned(),
                });
            }
        }
        if let Some(bc_tv) = boot_context_tv {
            if bc_tv != self.tv_standard {
                return Err(TitleManifestError::BootContextTvMismatch {
                    title: self.title.to_owned(),
                    manifest: self.tv_standard,
                    boot_context: bc_tv,
                });
            }
        }
        Ok(())
    }

    /// Resolve the cartridge handle VRAM address against an optional explicit
    /// runtime override. Traps loudly when both the manifest and runtime
    /// explicitly declare disagreeing addresses.
    pub fn resolve_cart_handle_vram(
        &self,
        explicit_runtime: Option<u32>,
    ) -> Result<Option<u32>, TitleManifestError> {
        match (self.cart_handle_vram, explicit_runtime) {
            (Some(declared), Some(requested)) if declared != requested => {
                Err(TitleManifestError::CartHandleOverrideMismatch {
                    title: self.title.to_owned(),
                    declared,
                    requested,
                })
            }
            (Some(declared), _) => Ok(Some(declared)),
            (None, explicit) => Ok(explicit),
        }
    }

    /// Resolve the resident section count against an optional explicit runtime
    /// override. Traps loudly when both the manifest and runtime explicitly
    /// declare disagreeing counts.
    pub fn resolve_resident_sections(
        &self,
        explicit_runtime: Option<usize>,
    ) -> Result<Option<usize>, TitleManifestError> {
        match (self.resident_sections, explicit_runtime) {
            (Some(declared), Some(requested)) if declared != requested => {
                Err(TitleManifestError::ResidentSectionsOverrideMismatch {
                    title: self.title.to_owned(),
                    declared,
                    requested,
                })
            }
            (Some(declared), _) => Ok(Some(declared)),
            (None, explicit) => Ok(explicit),
        }
    }

    /// Check whether a user-supplied normalized ROM digest is accepted by this
    /// title's retail ROM linker, returning the matching [`AcceptedRomInput`]
    /// or the explicit ineligibility/mismatch reason.
    pub fn match_accepted_input(&self, input_sha256: &str) -> Result<AcceptedRomInput, String> {
        if let Some(entry) = self
            .accepted_inputs
            .iter()
            .copied()
            .find(|entry| entry.normalized_sha256 == input_sha256)
        {
            match entry.transform {
                RomTransform::IneligibleForRetailLinker(reason) => Err(format!(
                    "{:?} is ineligible for retail ROM linking: {reason}",
                    self.title
                )),
                RomTransform::Identity | RomTransform::CleanRoomTransform(_) => Ok(entry),
            }
        } else {
            Err(format!(
                "supplied ROM {input_sha256} is not accepted by {:?} (expected {})",
                self.title, self.normalized_rom_sha256
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const BC_BYTES: &[u8] = b"{\"schema\":\"fn64.boot-context.v1\"}";

    fn sample_manifest(bc_sha: Option<&'static str>) -> TitleManifest {
        static INPUTS: [AcceptedRomInput; 1] = [AcceptedRomInput {
            normalized_sha256: SHA_A,
            transform: RomTransform::Identity,
        }];
        TitleManifest {
            title: "Synthetic Title",
            normalized_rom_sha256: SHA_A,
            boot_context_sha256: bc_sha,
            video_profile_id: Some(SHA_A),
            save_chip: CartridgeSaveChip::Eeprom16k,
            cart_handle_vram: Some(0x8008_39A0),
            resident_sections: Some(2),
            tv_standard: TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &INPUTS,
        }
    }

    #[test]
    fn matching_rom_and_boot_context_pass_validation() {
        let bc_sha: &'static str = Box::leak(sha256_hex(BC_BYTES).into_boxed_str());
        let manifest = sample_manifest(Some(bc_sha));
        assert_eq!(
            manifest.validate_runtime_boot(SHA_A, Some(BC_BYTES), Some(SHA_A), Some(TvType::Ntsc)),
            Ok(())
        );
    }

    #[test]
    fn mismatched_rom_digest_fails_loudly() {
        let manifest = sample_manifest(None);
        assert!(matches!(
            manifest.validate_runtime_boot(SHA_B, None, None, None),
            Err(TitleManifestError::RomDigestMismatch { .. })
        ));
    }

    #[test]
    fn mismatched_boot_context_digest_rom_or_tv_fails_loudly() {
        let manifest = sample_manifest(Some(SHA_B));
        assert!(matches!(
            manifest.validate_runtime_boot(SHA_A, Some(BC_BYTES), Some(SHA_A), Some(TvType::Ntsc)),
            Err(TitleManifestError::BootContextDigestMismatch { .. })
        ));

        let manifest = sample_manifest(None);
        assert!(matches!(
            manifest.validate_runtime_boot(SHA_A, None, Some(SHA_B), Some(TvType::Ntsc)),
            Err(TitleManifestError::BootContextRomMismatch { .. })
        ));
        assert!(matches!(
            manifest.validate_runtime_boot(SHA_A, None, Some(SHA_A), Some(TvType::Pal)),
            Err(TitleManifestError::BootContextTvMismatch { .. })
        ));
    }

    #[test]
    fn mismatched_video_profile_and_invalid_port_count_fail_structure() {
        let mut bad_profile = sample_manifest(None);
        bad_profile.video_profile_id = Some(SHA_B);
        assert!(matches!(
            bad_profile.validate_structure(),
            Err(TitleManifestError::VideoProfileMismatch { .. })
        ));

        let mut bad_ports = sample_manifest(None);
        bad_ports.port_count = 5;
        assert!(matches!(
            bad_ports.validate_structure(),
            Err(TitleManifestError::InvalidManifestField {
                field: "port_count",
                ..
            })
        ));
    }

    #[test]
    fn ineligible_decomp_title_is_rejected_by_retail_linker_check() {
        static DECOMP_INPUTS: [AcceptedRomInput; 1] = [AcceptedRomInput {
            normalized_sha256: SHA_A,
            transform: RomTransform::IneligibleForRetailLinker("decomp build-output z64 required"),
        }];
        let mut manifest = sample_manifest(None);
        manifest.accepted_inputs = &DECOMP_INPUTS;
        let err = manifest
            .match_accepted_input(SHA_A)
            .expect_err("ineligible title must refuse retail linker");
        assert!(err.contains("ineligible"), "{err}");
    }

    #[test]
    fn save_chip_parser_rejects_controller_pak_and_accepts_none() {
        assert_eq!(parse_save_chip("none"), Some(CartridgeSaveChip::None));
        assert_eq!(parse_save_chip("sram"), Some(CartridgeSaveChip::SramBanked));
        assert_eq!(parse_save_chip("cpak"), None);
        assert_eq!(parse_save_chip("controller-pak"), None);
    }

    #[test]
    fn conflicting_explicit_boot_overrides_trap_loudly() {
        let manifest = sample_manifest(None);
        assert_eq!(manifest.resolve_cart_handle_vram(None), Ok(Some(0x8008_39A0)));
        assert_eq!(
            manifest.resolve_cart_handle_vram(Some(0x8008_39A0)),
            Ok(Some(0x8008_39A0))
        );
        assert!(matches!(
            manifest.resolve_cart_handle_vram(Some(0x8000_9EA0)),
            Err(TitleManifestError::CartHandleOverrideMismatch { .. })
        ));
        assert!(matches!(
            manifest.resolve_resident_sections(Some(3)),
            Err(TitleManifestError::ResidentSectionsOverrideMismatch { .. })
        ));
    }
}
