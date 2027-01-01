//! Clean-room structural/signature graphics microcode classifier for
//! presentation-only HLE observation (`Fast3D`, `F3DEX`, `F3DEX2`, `S2DEX`,
//! `S2DEX2`).
//!
//! Provenance: standard Nintendo N64 SDK / libultra ASCII microcode version
//! banners embedded in RSP `ucode_data` DMEM (`"RSP SW Version: ..."` for
//! Fast3D and `"RSP Gfx ucode ..."` for F3DEX/F3DLX/F3DLP/F3DEX2/F3DLX2/
//! F3DZEX/S2DEX/S2DEX2), documented in Nintendo's public *N64 Programming
//! Manual*, `gbi.h`, `gs2dex.h`, and MIT RT64 (`rt64_gbi.cpp`).
//!
//! Clean-room & safety invariants:
//! - Contains zero copyrighted microcode bytes, zero commercial ROM titles,
//!   and zero commercial ROM hashes.
//! - Used strictly for Presentation-only HLE observation (True Widescreen
//!   16:9 / 21:9, 120 Hz guarded interpolation, and High-Precision float
//!   vertex geometry) while LLE remains the sole authority for guest RDRAM.
//! - Unknown, line-only (`L3DEX`/`L3DEX2`), or custom third-party microcodes
//!   return `None` and fall back cleanly to LLE presentation.

use fn64_render::OsTask;
use fn64_runtime::{RdramAddr, RdramView, RSP_MEMORY_BANK_SIZE};

use super::KnownGraphicsUcode;

/// Presentation-only microcode geometry profile resolved from a task's public
/// Nintendo SDK `ucode_data` banner.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PresentationUcodeProfile {
    pub(crate) ucode: KnownGraphicsUcode,
    /// Vertex cache capacity (`16` Fast3D, `32` F3DEX/F3DEX2, `64` `.Rej`, `128` F3DZEX).
    pub(crate) vertex_cache_limit: u8,
    /// True for F3DZEX2-family banners where opcode `0x04` is `G_BRANCH_W`.
    pub(crate) is_f3dzex2: bool,
    /// True for `.NoN` / F3DZEX variants that omit near-plane clipping.
    pub(crate) no_near_clip: bool,
    /// True for `.Rej` reject-triangle variants.
    pub(crate) is_reject: bool,
}

impl PresentationUcodeProfile {
    pub(crate) const fn standard(ucode: KnownGraphicsUcode) -> Self {
        let vertex_cache_limit = match ucode {
            KnownGraphicsUcode::Fast3D => 16,
            KnownGraphicsUcode::F3dEx | KnownGraphicsUcode::F3dEx2 => 32,
            KnownGraphicsUcode::S2dEx | KnownGraphicsUcode::S2dEx2 => 0,
        };
        Self {
            ucode,
            vertex_cache_limit,
            is_f3dzex2: false,
            no_near_clip: false,
            is_reject: false,
        }
    }
}

const RSP_GFX_UCODE_PREFIX: &[u8] = b"RSP Gfx ucode ";
const RSP_SW_VERSION_PREFIX: &[u8] = b"RSP SW Version: ";

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn is_token_delimiter(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' || b == 0
}

fn parse_banner_major_version(after_token: &[u8]) -> Option<u8> {
    let line_len = after_token
        .iter()
        .position(|&b| b == 0 || b == b'\n' || b == b'\r')
        .unwrap_or(after_token.len())
        .min(64);
    let line = &after_token[..line_len];
    let mut i = 0;
    while i < line.len() {
        while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
            i += 1;
        }
        let start = i;
        while i < line.len() && !is_token_delimiter(line[i]) {
            i += 1;
        }
        let tok = &line[start..i];
        if tok.len() >= 3
            && tok[0].is_ascii_digit()
            && tok[1] == b'.'
            && tok[2].is_ascii_digit()
        {
            return Some(tok[0] - b'0');
        }
    }
    None
}

fn parse_rsp_gfx_token(token: &[u8], after_token: &[u8]) -> Option<PresentationUcodeProfile> {
    if token.is_empty() {
        return None;
    }
    // Split base family name from optional `.NoN` / `.Rej` / `.L` qualifiers.
    let dot_pos = token.iter().position(|&b| b == b'.');
    let (base, suffix) = match dot_pos {
        Some(pos) => (&token[..pos], &token[pos..]),
        None => (token, &[][..]),
    };

    let has_non = find_subslice(suffix, b"NoN").is_some();
    let has_rej = find_subslice(suffix, b"Rej").is_some();
    let is_v2_banner = parse_banner_major_version(after_token).is_some_and(|major| major >= 2);

    match base {
        b"S2DEX2" => Some(PresentationUcodeProfile::standard(
            KnownGraphicsUcode::S2dEx2,
        )),
        b"S2DEX" => Some(PresentationUcodeProfile::standard(if is_v2_banner {
            KnownGraphicsUcode::S2dEx2
        } else {
            KnownGraphicsUcode::S2dEx
        })),
        b"F3DZEX" | b"F3DZEX2" => Some(PresentationUcodeProfile {
            ucode: KnownGraphicsUcode::F3dEx2,
            vertex_cache_limit: 128,
            is_f3dzex2: true,
            no_near_clip: true,
            is_reject: has_rej,
        }),
        b"F3DEX2" | b"F3DLX2" | b"F3DLP2" => Some(PresentationUcodeProfile {
            ucode: KnownGraphicsUcode::F3dEx2,
            vertex_cache_limit: if has_rej { 64 } else { 32 },
            is_f3dzex2: false,
            no_near_clip: has_non,
            is_reject: has_rej,
        }),
        // Standard Nintendo SDK F3DEX2 banners keep the `F3DEX`/`F3DLX`/`F3DLP`
        // prefix and indicate the modern F3DEX2 wire encoding via version `2.xx`
        // (e.g. `RSP Gfx ucode F3DEX fifo 2.08`), whereas `1.xx` is legacy F3DEX.
        b"F3DEX" | b"F3DLX" | b"F3DLP" => Some(PresentationUcodeProfile {
            ucode: if is_v2_banner {
                KnownGraphicsUcode::F3dEx2
            } else {
                KnownGraphicsUcode::F3dEx
            },
            vertex_cache_limit: if has_rej { 64 } else { 32 },
            is_f3dzex2: false,
            no_near_clip: has_non,
            is_reject: has_rej,
        }),
        // L3DEX / L3DEX2 (line-only) and unknown/custom families decline cleanly to LLE.
        _ => None,
    }
}

/// Inspects a logical big-endian `ucode_data` DMEM buffer for a public
/// Nintendo N64 SDK graphics microcode version banner.
pub(crate) fn classify_ucode_data_banner(bytes: &[u8]) -> Option<PresentationUcodeProfile> {
    if let Some(pos) = find_subslice(bytes, RSP_GFX_UCODE_PREFIX) {
        let rest = &bytes[pos + RSP_GFX_UCODE_PREFIX.len()..];
        let trimmed_start = rest
            .iter()
            .position(|&b| b != b' ' && b != b'\t')
            .unwrap_or(rest.len());
        let token_slice = &rest[trimmed_start..];
        let token_len = token_slice
            .iter()
            .position(|&b| is_token_delimiter(b))
            .unwrap_or(token_slice.len())
            .min(32);
        return parse_rsp_gfx_token(&token_slice[..token_len], &token_slice[token_len..]);
    }

    if let Some(pos) = find_subslice(bytes, RSP_SW_VERSION_PREFIX) {
        let rest = &bytes[pos + RSP_SW_VERSION_PREFIX.len()..];
        // Standard Nintendo Fast3D banners follow `"RSP SW Version: "` with a
        // major version digit (e.g. `2.0D`..`2.0H`).
        if rest.first().is_some_and(u8::is_ascii_digit) {
            return Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::Fast3D,
            ));
        }
    }

    None
}

/// Identifies a standard Nintendo graphics microcode profile for task entry.
///
/// Inspects logical `rdram` bytes at `task.ucode_data` first so tasks observed
/// after RSP execution (where mid-task `G_LOAD_UCODE` may have overwritten DMEM
/// with a secondary microcode's data segment) still classify their initial
/// microcode cleanly, falling back to live RSP DMEM (`rsp_memory.bank(Dmem)`)
/// when `task.ucode_data` does not provide a recognized banner.
pub(crate) fn identify_presentation_ucode(
    dmem: &[u8; RSP_MEMORY_BANK_SIZE],
    rdram: &[u8],
    task: &OsTask,
) -> Option<PresentationUcodeProfile> {
    if let Ok(size) = usize::try_from(task.ucode_data_size) {
        let clamped = size.min(RSP_MEMORY_BANK_SIZE);
        if clamped >= RSP_GFX_UCODE_PREFIX.len() {
            if let Some(profile) =
                classify_rdram_ucode_data(rdram, task.ucode_data & 0x00ff_ffff, clamped)
            {
                return Some(profile);
            }
        }
    }
    classify_ucode_data_banner(dmem)
}

/// Identifies a `ucode_data` image directly from logical RDRAM bytes (used for
/// both task-entry fallback and `G_LOAD_UCODE` mid-task switches).
pub(crate) fn classify_rdram_ucode_data(
    rdram: &[u8],
    phys_addr: u32,
    size: usize,
) -> Option<PresentationUcodeProfile> {
    let clamped = size.min(RSP_MEMORY_BANK_SIZE);
    if clamped < RSP_GFX_UCODE_PREFIX.len() {
        return None;
    }
    let start = phys_addr as usize;
    let end = start.checked_add(clamped)?;
    if end > rdram.len() {
        return None;
    }
    let mut buf = [0u8; RSP_MEMORY_BANK_SIZE];
    let dst = &mut buf[..clamped];
    RdramView::from_storage(rdram).copy_logical_bytes(RdramAddr::from_offset(phys_addr), dst);
    classify_ucode_data_banner(dst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_standard_public_nintendo_sdk_banners() {
        assert_eq!(
            classify_ucode_data_banner(b"prefix RSP SW Version: 2.0D, 04-01-96\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::Fast3D
            ))
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DEX         fifo 1.21  Nintendo.\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::F3dEx
            ))
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DLX.Rej     fifo 1.21  Nintendo.\0"),
            Some(PresentationUcodeProfile {
                ucode: KnownGraphicsUcode::F3dEx,
                vertex_cache_limit: 64,
                is_f3dzex2: false,
                no_near_clip: false,
                is_reject: true,
            })
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DEX2        fifo 2.04  Nintendo.\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::F3dEx2
            ))
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DEX2.NoN    fifo 2.08  Nintendo.\0"),
            Some(PresentationUcodeProfile {
                ucode: KnownGraphicsUcode::F3dEx2,
                vertex_cache_limit: 32,
                is_f3dzex2: false,
                no_near_clip: true,
                is_reject: false,
            })
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DZEX.NoN   fifo 2.06H Nintendo.\0"),
            Some(PresentationUcodeProfile {
                ucode: KnownGraphicsUcode::F3dEx2,
                vertex_cache_limit: 128,
                is_f3dzex2: true,
                no_near_clip: true,
                is_reject: false,
            })
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DEX         fifo 2.06  Nintendo.\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::F3dEx2
            ))
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode F3DLX.Rej     fifo 2.08  Nintendo.\0"),
            Some(PresentationUcodeProfile {
                ucode: KnownGraphicsUcode::F3dEx2,
                vertex_cache_limit: 64,
                is_f3dzex2: false,
                no_near_clip: false,
                is_reject: true,
            })
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode S2DEX         fifo 1.07  Nintendo.\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::S2dEx
            ))
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode S2DEX         fifo 2.04  Nintendo.\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::S2dEx2
            ))
        );
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode S2DEX2        fifo 2.04  Nintendo.\0"),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::S2dEx2
            ))
        );
    }

    #[test]
    fn identifies_banner_from_swizzled_rdram_when_dmem_is_empty() {
        let mut rdram = vec![0u8; 4096];
        let banner = b"RSP Gfx ucode F3DEX.NoN     fifo 2.08  Nintendo.\0";
        fn64_runtime::RdramViewMut::from_storage(&mut rdram)
            .write_logical_bytes(RdramAddr::from_offset(0x200), banner);
        let task = OsTask {
            task_type: fn64_render::M_GFXTASK,
            flags: 0,
            ucode_boot: 0,
            ucode_boot_size: 0,
            ucode: 0,
            ucode_size: RSP_MEMORY_BANK_SIZE as u32,
            ucode_data: 0x8000_0200,
            ucode_data_size: 0x800,
            dram_stack: 0,
            dram_stack_size: 0,
            output_buff: 0,
            output_buff_size: 0,
            data_ptr: 0,
            data_size: 0,
        };
        let empty_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
        assert_eq!(
            identify_presentation_ucode(&empty_dmem, &rdram, &task),
            Some(PresentationUcodeProfile {
                ucode: KnownGraphicsUcode::F3dEx2,
                vertex_cache_limit: 32,
                is_f3dzex2: false,
                no_near_clip: true,
                is_reject: false,
            })
        );

        // When post-run DMEM holds a secondary microcode loaded mid-task via
        // G_LOAD_UCODE (e.g. S2DEX2), RDRAM `task.ucode_data` takes precedence
        // so task lowering starts in the initial F3DEX2 microcode profile.
        let mut post_run_dmem = [0u8; RSP_MEMORY_BANK_SIZE];
        let s2dex2 = b"RSP Gfx ucode S2DEX2        fifo 2.04  Nintendo.\0";
        post_run_dmem[..s2dex2.len()].copy_from_slice(s2dex2);
        assert_eq!(
            identify_presentation_ucode(&post_run_dmem, &rdram, &task),
            Some(PresentationUcodeProfile {
                ucode: KnownGraphicsUcode::F3dEx2,
                vertex_cache_limit: 32,
                is_f3dzex2: false,
                no_near_clip: true,
                is_reject: false,
            })
        );

        // When `task.ucode_data_size` is empty, fall back to live DMEM cleanly.
        let mut dmem_only_task = task;
        dmem_only_task.ucode_data_size = 0;
        assert_eq!(
            identify_presentation_ucode(&post_run_dmem, &rdram, &dmem_only_task),
            Some(PresentationUcodeProfile::standard(
                KnownGraphicsUcode::S2dEx2
            ))
        );
    }

    #[test]
    fn declines_line_only_and_custom_third_party_banners() {
        assert_eq!(
            classify_ucode_data_banner(b"RSP Gfx ucode L3DEX2        fifo 2.08  Nintendo.\0"),
            None
        );
        assert_eq!(
            classify_ucode_data_banner(b"Custom Third-Party Microcode v1.0\0"),
            None
        );
        assert_eq!(classify_ucode_data_banner(&[0u8; 256]), None);
    }
}
