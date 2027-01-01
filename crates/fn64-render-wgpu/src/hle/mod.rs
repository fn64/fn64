//! Exact-digest Graphics HLE (`Fast3D`, `F3DEX`, `F3DEX2`, `S2DEX`) seam and
//! pure display-list lowerer for [`crate::production::WgpuBackend`].
//!
//! Provenance: GBI opcode numbers, `G_DL`/`G_ENDDL`/`G_MOVEWORD`/`G_SETOTHERMODE`
//! bitfields, and direct RDP pass-through commands (`0xe4..=0xff`) come from
//! Nintendo's public `gbi.h`/`gs2dex.h` headers, public Fast3D/F3DEX/S2DEX
//! manuals, and `docs/MICROCODE-DENOMINATOR.md`.
//!
//! Clean-room & atomicity invariants:
//! - Microcode admission is strictly content-addressed by exact 4 KiB IMEM
//!   [`UcodeDigest`]; task headers or colliding opcodes never select a family.
//! - Display-list lowering is a pure, read-only pass over `rdram`. Any
//!   unadmitted digest, unsupported GBI opcode, or out-of-bounds read returns
//!   [`GraphicsHleOutcome::FallbackToLle`] with **zero** guest-visible
//!   mutations so `fn64-abi` transparently executes the task via cached-IMEM LLE.

use std::collections::HashMap;

pub use fn64_render::UcodeDigest;
use fn64_render::{DpFullSyncStatus, OsTask, UcodeId};
use fn64_render_ir::PhysicalAddress;
use fn64_runtime::{RdramAddr, RdramView, RSP_MEMORY_BANK_SIZE};

pub(crate) mod catalog;
pub(crate) mod execute;
pub(crate) mod gbi;
pub(crate) mod provenance;
pub(crate) mod s2dex;
#[cfg(test)]
mod tests;
pub(crate) mod widescreen;

pub use provenance::HleViewSample;
pub use widescreen::{
    classify_column_vector_projection, classify_row_vector_projection, PresentationWidescreenMode,
    WidescreenCanvasLayout, WidescreenProjectionClass,
};

/// Maximum GBI `G_DL` call-stack depth (matching standard N64 RSP 18-level stack).
const MAX_DL_CALL_DEPTH: usize = 18;
/// Deterministic upper bound on GBI commands lowered in one HLE task.
const MAX_GBI_COMMANDS_PER_TASK: usize = 1 << 16;

/// Strongly-typed graphics microcode family admitted for exact-digest HLE.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum KnownGraphicsUcode {
    Fast3D,
    F3dEx,
    F3dEx2,
    /// Legacy F3DEX-based S2DEX (`G_DL = 0x06`, `G_ENDDL = 0xb8`, `G_MOVEWORD = 0xbc`).
    S2dEx,
    /// Modern F3DEX2-based S2DEX2 (`G_DL = 0xde`, `G_ENDDL = 0xdf`, `G_MOVEWORD = 0xdb`).
    S2dEx2,
}

impl KnownGraphicsUcode {
    pub const fn ucode_id(self) -> UcodeId {
        match self {
            Self::Fast3D => UcodeId::Fast3d,
            Self::F3dEx => UcodeId::F3dex,
            Self::F3dEx2 => UcodeId::F3dex2,
            Self::S2dEx | Self::S2dEx2 => UcodeId::S2dex,
        }
    }

    const fn uses_f3dex2_encoding(self) -> bool {
        matches!(self, Self::F3dEx2 | Self::S2dEx2)
    }
}

/// Exact-digest admission catalog mapping complete 4 KiB IMEM SHA-256 digests
/// to [`KnownGraphicsUcode`].
#[derive(Clone, Debug, Default)]
pub struct GraphicsHleCatalog {
    entries: HashMap<UcodeDigest, KnownGraphicsUcode>,
}

impl GraphicsHleCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admits one exact 4 KiB IMEM SHA-256 digest for `ucode`.
    pub fn admit_digest(&mut self, digest: UcodeDigest, ucode: KnownGraphicsUcode) {
        if let Some(prev) = self.entries.get(&digest) {
            assert_eq!(
                *prev, ucode,
                "one IMEM digest {digest} cannot map to two graphics microcode families ({prev:?} vs {ucode:?})"
            );
            return;
        }
        self.entries.insert(digest, ucode);
    }

    /// Computes the exact SHA-256 digest of a complete 4 KiB IMEM image and admits it.
    pub fn admit_imem_text(
        &mut self,
        imem: &[u8; RSP_MEMORY_BANK_SIZE],
        ucode: KnownGraphicsUcode,
    ) -> UcodeDigest {
        let digest = UcodeDigest::from_text(imem);
        self.admit_digest(digest, ucode);
        digest
    }

    /// Looks up a previously computed [`UcodeDigest`].
    pub fn identify(&self, digest: UcodeDigest) -> Option<KnownGraphicsUcode> {
        self.entries.get(&digest).copied()
    }

    /// Hashes one complete 4 KiB IMEM bank and returns `(digest, Option<KnownGraphicsUcode>)`.
    pub fn identify_imem(
        &self,
        imem: &[u8; RSP_MEMORY_BANK_SIZE],
    ) -> (UcodeDigest, Option<KnownGraphicsUcode>) {
        let digest = UcodeDigest::from_text(imem);
        (digest, self.identify(digest))
    }

    /// Identifies a standard public Nintendo SDK graphics microcode profile
    /// (`Fast3D`, `F3DEX`, `F3DEX2`, `S2DEX`, `S2DEX2`) for **Presentation-only**
    /// shadow HLE observation without admitting it to guest-mutating execution.
    pub(crate) fn identify_presentation_ucode(
        &self,
        dmem: &[u8; RSP_MEMORY_BANK_SIZE],
        rdram: &[u8],
        task: &OsTask,
    ) -> Option<catalog::PresentationUcodeProfile> {
        catalog::identify_presentation_ucode(dmem, rdram, task)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Validated 4-bit N64 RSP segment index (`0..=15`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SegmentIndex(u8);

impl SegmentIndex {
    pub const fn try_new(raw: u8) -> Option<Self> {
        if raw < 16 {
            Some(Self(raw))
        } else {
            None
        }
    }

    pub const fn get(self) -> usize {
        self.0 as usize
    }
}

/// Raw 32-bit N64 segmented address (`bits 27..24` = segment, `bits 23..0` = offset).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SegmentedAddress(u32);

impl SegmentedAddress {
    pub const fn from_wire(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn segment(self) -> SegmentIndex {
        SegmentIndex(((self.0 >> 24) & 0x0f) as u8)
    }

    pub const fn offset(self) -> u32 {
        self.0 & 0x00ff_ffff
    }
}

/// 16-entry N64 RSP segment base table populated by `G_MOVEWORD(G_MW_SEGMENT)`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SegmentTable {
    bases: [u32; 16],
}

impl SegmentTable {
    pub fn set(&mut self, index: SegmentIndex, base: PhysicalAddress) {
        self.bases[index.get()] = base.get();
    }

    pub fn resolve(&self, addr: SegmentedAddress) -> Option<PhysicalAddress> {
        let phys = self.bases[addr.segment().get()].wrapping_add(addr.offset()) & 0x00ff_ffff;
        PhysicalAddress::try_new(phys).ok()
    }
}

/// Typed reason an HLE graphics task declined execution and fell back to LLE.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HleFallbackReason {
    /// Live IMEM digest is not in the exact-digest [`GraphicsHleCatalog`].
    UnadmittedDigest,
    /// Display list contained a GBI opcode not lowered in this HLE slice.
    UnsupportedGbiOpcode {
        ucode: KnownGraphicsUcode,
        opcode: u8,
    },
    /// Lowered RDP command stream contained an RDP opcode not handled by the
    /// HLE executor slice (fell back atomically before any RDRAM write).
    UnsupportedRdpOpcode { opcode: u8 },
    /// Display-list pointer or command read fell outside installed RDRAM.
    DisplayListOutOfBounds { pc: u32 },
    /// A colour image with fewer resident rows than the configured target
    /// height (#374). HLE draws clip to the key, so LLE plans the task and
    /// refuses any row past installed RDRAM by name.
    ColorTargetPastInstalledRdram { address: u32 },
    /// `G_DL` call depth exceeded the 18-level N64 RSP stack limit.
    CallStackOverflow,
    /// `G_MTX` modelview stack depth exceeded the 10-level N64 RSP stack limit.
    MatrixStackOverflow,
    /// `G_VTX` / `G_TRI*` ran before any `G_MOVEMEM(G_MV_VIEWPORT)` configured a viewport.
    UnconfiguredViewport,
    /// Raw-DPC coordinator has an unpublished completion pending; decline cleanly before executing.
    CoordinatorBusy,
    /// Display list exceeded the deterministic HLE command budget.
    InstructionBudgetExceeded,
    /// `G_TEXRECT` / `G_TEXRECTFLIP` was not followed by `G_RDPHALF_1` + `G_RDPHALF_2`.
    MalformedTexRectContinuation,
    /// Display list emitted zero executable RDP commands.
    EmptyDisplayList,
    /// `WgpuBackend::create()` has not configured a target height yet.
    UnconfiguredTargetExtent,
    /// Task-local staging exceeded the bounded HLE memory budget.
    StagingBudgetExceeded,
    /// Lowered RDP batch could not be executed cleanly by the isolated HLE
    /// rasterizer (fell back atomically before any guest-visible mutation).
    RasterExecutionRejected,
}

/// Typed outcome of attempting exact-digest Graphics HLE on one `M_GFXTASK`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GraphicsHleOutcome {
    /// Display list lowered cleanly and executed atomically onto RDRAM.
    Executed {
        ucode: KnownGraphicsUcode,
        rdp_words_emitted: usize,
        dp_full_sync: DpFullSyncStatus,
    },
    /// Display list lowered strictly read-only for Presentation-only 16:9 / 21:9
    /// widescreen, 120 Hz interpolation, or High-Precision geometry while guest
    /// RDRAM execution proceeded via bit-exact cached-IMEM LLE.
    PresentationObserved {
        ucode: KnownGraphicsUcode,
        rdp_words_emitted: usize,
    },
    /// Declined before any guest-visible mutation; caller must fall back to LLE.
    FallbackToLle {
        digest: UcodeDigest,
        reason: HleFallbackReason,
    },
}

/// Pure, validated raw-RDP command word stream lowered from an admitted GBI
/// display list.
#[derive(Clone, Debug, PartialEq)]
pub struct LoweredDisplayList {
    ucode: KnownGraphicsUcode,
    rdp_words: Vec<u32>,
    dp_full_sync: DpFullSyncStatus,
    active_3d_matrix_count: u32,
    provenance: Option<provenance::LoweredProvenance>,
    widescreen: Option<widescreen::LoweredWidescreenGeometry>,
}

impl LoweredDisplayList {
    pub const fn ucode(&self) -> KnownGraphicsUcode {
        self.ucode
    }

    pub fn rdp_words(&self) -> &[u32] {
        &self.rdp_words
    }

    pub const fn dp_full_sync(&self) -> DpFullSyncStatus {
        self.dp_full_sync
    }

    /// Count of 3D `G_MTX` loads in display lists that transformed 3D vertices
    /// (`G_VTX`). Returns `0` for `S2DEX`/`S2DEX2` and pure-2D `TexRect` lists.
    pub const fn active_3d_matrix_count(&self) -> u32 {
        self.active_3d_matrix_count
    }

    pub(crate) fn provenance(&self) -> Option<&provenance::LoweredProvenance> {
        self.provenance.as_ref()
    }

    pub(crate) fn widescreen(&self) -> Option<&widescreen::LoweredWidescreenGeometry> {
        self.widescreen.as_ref()
    }
}

fn read_rdram_u32(rdram: &[u8], addr: u32) -> Result<u32, HleFallbackReason> {
    let off = (addr & 0x00ff_ffff) as usize;
    if off % 4 != 0 || off + 4 > rdram.len() {
        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: addr });
    }
    Ok(RdramView::from_storage(rdram).read_u32(RdramAddr::from_offset(off as u32)))
}

/// Pure, read-only lowering of an admitted `Fast3D`/`F3DEX`/`F3DEX2`/`S2DEX`/`S2DEX2`
/// display list into raw big-endian RDP command words (`0x00..=0x3f` wire
/// opcodes matching `fn64-render-wgpu`'s raw-DPC decoder).
pub fn lower_display_list(
    ucode: KnownGraphicsUcode,
    rdram: &[u8],
    task: &OsTask,
) -> Result<LoweredDisplayList, HleFallbackReason> {
    lower_display_list_with_carry_in(ucode, rdram, task, crate::state::OtherMode::POWER_ON)
}

/// Same as [`lower_display_list`], seeding `G_SETOTHERMODE_L`/`H` shadow bits
/// from the backend's durable carry-in `OtherMode` register.
pub(crate) fn lower_display_list_with_carry_in(
    ucode: KnownGraphicsUcode,
    rdram: &[u8],
    task: &OsTask,
    initial_other_mode: crate::state::OtherMode,
) -> Result<LoweredDisplayList, HleFallbackReason> {
    lower_display_list_with_carry_in_and_provenance(ucode, rdram, task, initial_other_mode, None)
}

/// Same as [`lower_display_list_with_carry_in`], with an optional bounded
/// Presentation-only provenance observer. Passing `None` runs the exact
/// zero-overhead no-capture path.
pub(crate) fn lower_display_list_with_carry_in_and_provenance(
    ucode: KnownGraphicsUcode,
    rdram: &[u8],
    task: &OsTask,
    initial_other_mode: crate::state::OtherMode,
    observer: Option<provenance::HleProvenanceObserver>,
) -> Result<LoweredDisplayList, HleFallbackReason> {
    lower_display_list_with_presentation_hooks(
        ucode,
        rdram,
        task,
        initial_other_mode,
        observer,
        None,
    )
}

/// Same as [`lower_display_list_with_carry_in`], accepting optional
/// Presentation-only provenance and widescreen 3D geometry recorders. Passing
/// `(None, None)` runs the exact zero-overhead baseline path.
pub(crate) fn lower_display_list_with_presentation_hooks(
    ucode: KnownGraphicsUcode,
    rdram: &[u8],
    task: &OsTask,
    initial_other_mode: crate::state::OtherMode,
    observer: Option<provenance::HleProvenanceObserver>,
    widescreen: Option<widescreen::HleWidescreenRecorder>,
) -> Result<LoweredDisplayList, HleFallbackReason> {
    lower_display_list_inner(
        catalog::PresentationUcodeProfile::standard(ucode),
        false,
        rdram,
        task,
        initial_other_mode,
        observer,
        widescreen,
    )
}

/// Pure, read-only lowering for Presentation-only shadow observation of a
/// standard Nintendo SDK microcode profile (`Fast3D`/`F3DEX`/`F3DEX2`/`S2DEX`/`S2DEX2`).
pub(crate) fn lower_display_list_for_presentation(
    profile: catalog::PresentationUcodeProfile,
    rdram: &[u8],
    task: &OsTask,
    initial_other_mode: crate::state::OtherMode,
    observer: Option<provenance::HleProvenanceObserver>,
    widescreen: Option<widescreen::HleWidescreenRecorder>,
) -> Result<LoweredDisplayList, HleFallbackReason> {
    lower_display_list_inner(
        profile,
        true,
        rdram,
        task,
        initial_other_mode,
        observer,
        widescreen,
    )
}

fn lower_display_list_inner(
    initial_profile: catalog::PresentationUcodeProfile,
    presentation_only: bool,
    rdram: &[u8],
    task: &OsTask,
    initial_other_mode: crate::state::OtherMode,
    mut observer: Option<provenance::HleProvenanceObserver>,
    mut widescreen: Option<widescreen::HleWidescreenRecorder>,
) -> Result<LoweredDisplayList, HleFallbackReason> {
    let mut active_profile = initial_profile;
    let mut ucode = active_profile.ucode;
    let mut pc = task.data_ptr & 0x00ff_ffff;
    let mut segments = SegmentTable::default();
    let mut call_stack: Vec<u32> = Vec::with_capacity(MAX_DL_CALL_DEPTH);
    let mut rdp_words: Vec<u32> = Vec::new();
    let (mut other_mode_h, mut other_mode_l) =
        (initial_other_mode.high(), initial_other_mode.low());
    let mut rdp_half_1: Option<u32> = None;
    let mut reached_full_sync = false;
    let mut steps = 0usize;

    let mut gbi_state = if presentation_only {
        gbi::GbiGeometryState::new_for_presentation(active_profile)
    } else {
        gbi::GbiGeometryState::new(ucode)
    };
    let mut s2dex_state = s2dex::S2dexState::default();

    loop {
        if steps >= MAX_GBI_COMMANDS_PER_TASK {
            return Err(HleFallbackReason::InstructionBudgetExceeded);
        }
        steps += 1;

        let f3dex2 = ucode.uses_f3dex2_encoding();
        let op_dl: u8 = if f3dex2 { 0xde } else { 0x06 };
        let op_enddl: u8 = if f3dex2 { 0xdf } else { 0xb8 };
        let op_moveword: u8 = if f3dex2 { 0xdb } else { 0xbc };
        let op_setothermode_l: u8 = if f3dex2 { 0xe2 } else { 0xb9 };
        let op_setothermode_h: u8 = if f3dex2 { 0xe3 } else { 0xba };
        let op_rdphalf_1: u8 = if f3dex2 { 0xe1 } else { 0xb4 };
        let op_rdphalf_2: u8 = if f3dex2 { 0xf1 } else { 0xb3 };
        let op_load_ucode: u8 = if f3dex2 { 0xdd } else { 0xaf };

        let cmd_pc = pc;
        let w0 = read_rdram_u32(rdram, pc)?;
        let w1 = read_rdram_u32(rdram, pc.wrapping_add(4))?;
        pc = pc.wrapping_add(8);

        let opcode = (w0 >> 24) as u8;
        if let Some(obs) = observer.as_mut() {
            obs.on_command_site(cmd_pc, opcode);
        }

        if opcode == 0x00
            || (f3dex2 && opcode == 0xe0)
            || (!f3dex2 && opcode == 0xc0)
            || (presentation_only && f3dex2 && matches!(opcode, 0xd3 | 0xd5 | 0xd6))
            || (presentation_only && ucode == KnownGraphicsUcode::Fast3D && opcode == 0xb2)
        {
            // G_NOOP / G_SPNOOP (legacy: 0x00/0xc0; F3DEX2: 0x00/0xe0),
            // F3DEX2 G_SPECIAL_1..3 no-op markers (0xd3/0xd5/0xd6), and
            // legacy Fast3D G_RDPHALF_CONT (0xb2).
            continue;
        }
        // Notice: in F3DEX2 `0x06` is `G_TRI2` (not `G_DL`), while in legacy
        // Fast3D/F3DEX/S2DEX `0x06` is `G_DL`. Checking `op_dl` first is exact
        // because `op_dl` is `0xde` for F3DEX2/S2DEX2 and `0x06` for legacy.
        if opcode == op_enddl {
            if let Some(return_pc) = call_stack.pop() {
                if let Some(obs) = observer.as_mut() {
                    obs.on_dl_return();
                }
                pc = return_pc;
                continue;
            }
            break;
        }
        if opcode == op_dl {
            let push = match (w0 >> 16) & 0xff {
                0 => true,
                1 => false,
                _ => return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode }),
            };
            let Some(target) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
            };
            if push {
                if call_stack.len() >= MAX_DL_CALL_DEPTH {
                    return Err(HleFallbackReason::CallStackOverflow);
                }
                call_stack.push(pc);
            }
            if let Some(obs) = observer.as_mut() {
                obs.on_dl_call(push, cmd_pc, target.get());
            }
            pc = target.get();
            continue;
        }
        if presentation_only && opcode == op_load_ucode && ucode != KnownGraphicsUcode::Fast3D {
            // Mid-task G_LOAD_UCODE (F3DEX 0xaf / F3DEX2 0xdd): resolve data
            // address from latched G_RDPHALF_1 and switch profile cleanly.
            let Some(data_wire) = rdp_half_1 else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            };
            let data_phys = segments
                .resolve(SegmentedAddress::from_wire(data_wire))
                .map_or(data_wire & 0x00ff_ffff, PhysicalAddress::get);
            let data_bytes = (((w0 & 0xffff) + 1) as usize).max(0x800);
            let Some(next_profile) =
                catalog::classify_rdram_ucode_data(rdram, data_phys, data_bytes)
            else {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            };
            active_profile = next_profile;
            ucode = active_profile.ucode;
            gbi_state.switch_profile(active_profile);
            call_stack.clear();
            continue;
        }
        if opcode == op_moveword {
            match gbi::GbiMoveWordTarget::decode(ucode, w0, w1, opcode)? {
                gbi::GbiMoveWordTarget::Segment { index, base } => {
                    segments.set(index, base);
                }
                gbi::GbiMoveWordTarget::ClipRatio { edge, ratio } => {
                    gbi_state.set_clip_ratio(edge, ratio);
                    if let Some(obs) = observer.as_mut() {
                        obs.on_clip_ratio(gbi_state.clip_ratio());
                    }
                }
                gbi::GbiMoveWordTarget::NumLights(count) => {
                    gbi_state.set_directional_light_count(count);
                }
                gbi::GbiMoveWordTarget::LightColor { slot, rgb } => {
                    gbi_state.set_light_color(slot, rgb);
                }
                gbi::GbiMoveWordTarget::Fog(fog) => {
                    gbi_state.set_fog_factor(fog);
                }
                gbi::GbiMoveWordTarget::PerspNorm(scale) => {
                    gbi_state.set_persp_norm(scale);
                }
                gbi::GbiMoveWordTarget::ForceMtx => {
                    gbi_state.apply_force_mtx(opcode)?;
                }
                gbi::GbiMoveWordTarget::ModifyVtxPoint { slot, field, value } => {
                    gbi_state.modify_vertex(slot, field, value, opcode)?;
                }
            }
            continue;
        }
        if opcode == op_setothermode_l || opcode == op_setothermode_h {
            let (shift, len) = if f3dex2 {
                let len = (w0 & 0xff) + 1;
                let sft = (w0 >> 8) & 0xff;
                let Some(shift) = 32u32.checked_sub(len).and_then(|v| v.checked_sub(sft)) else {
                    return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
                };
                (shift, len)
            } else {
                ((w0 >> 8) & 0xff, w0 & 0xff)
            };
            if len == 0 || shift.saturating_add(len) > 32 {
                return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
            }
            let mask = if len == 32 {
                u32::MAX
            } else {
                ((1u32 << len) - 1) << shift
            };
            // Deliberately OR the full `w1` data word (matching hardware RSP,
            // MIT RT64, and `fn64-render-reference`): public `gbi.h` render
            // modes set `G_AC_DITHER` in bits 0..1 while `gDPSetRenderMode`
            // clears only bits 3..31.
            if opcode == op_setothermode_l {
                other_mode_l = (other_mode_l & !mask) | w1;
            } else {
                other_mode_h = (other_mode_h & !mask) | w1;
            }
            // Emit raw RDP SetOtherMode (0x2f)
            rdp_words.push((0x2fu32 << 24) | (other_mode_h & 0x00ff_ffff));
            rdp_words.push(other_mode_l);
            continue;
        }
        if opcode == 0xe4 || opcode == 0xe5 {
            // G_TEXRECT (0xe4 -> 0x24) / G_TEXRECTFLIP (0xe5 -> 0x25):
            // Supports both gSPTextureRectangle (G_RDPHALF_1 + G_RDPHALF_2)
            // and, in presentation-only mode, raw gDPTextureRectangle (single
            // 64-bit S/T + dSdX/dTdY continuation word, per public gbi.h).
            let next0 = read_rdram_u32(rdram, pc)?;
            let next1 = read_rdram_u32(rdram, pc.wrapping_add(4))?;
            let next0_op = (next0 >> 24) as u8;
            let rdp_op = u32::from(opcode & 0x3f);
            if next0_op == op_rdphalf_1 {
                let next2 = read_rdram_u32(rdram, pc.wrapping_add(8))?;
                let next3 = read_rdram_u32(rdram, pc.wrapping_add(12))?;
                if (next2 >> 24) as u8 != op_rdphalf_2
                    || (!presentation_only
                        && ((next0 & 0x00ff_ffff) != 0 || (next2 & 0x00ff_ffff) != 0))
                {
                    return Err(HleFallbackReason::MalformedTexRectContinuation);
                }
                pc = pc.wrapping_add(16);
                rdp_words.push((rdp_op << 24) | (w0 & 0x00ff_ffff));
                rdp_words.push(w1);
                rdp_words.push(next1);
                rdp_words.push(next3);
            } else if presentation_only && !f3dex2 && next0_op == 0xb3 {
                // Legacy Fast3D/F3DEX gSPTextureRectangle form (public gbi.h):
                // G_TEXRECT + G_RDPHALF_2 (0xb3, S/T in w1) + G_RDPHALF_CONT (0xb2, dSdX/dTdY in w1).
                let next2 = read_rdram_u32(rdram, pc.wrapping_add(8))?;
                let next3 = read_rdram_u32(rdram, pc.wrapping_add(12))?;
                if (next2 >> 24) as u8 != 0xb2 {
                    return Err(HleFallbackReason::MalformedTexRectContinuation);
                }
                pc = pc.wrapping_add(16);
                rdp_words.push((rdp_op << 24) | (w0 & 0x00ff_ffff));
                rdp_words.push(w1);
                rdp_words.push(next1);
                rdp_words.push(next3);
            } else if presentation_only {
                // Reject wrong-family or malformed G_RDPHALF_* wrappers.
                if matches!(next0_op, 0xb2 | 0xb3 | 0xb4 | 0xe1 | 0xf1) {
                    return Err(HleFallbackReason::MalformedTexRectContinuation);
                }
                pc = pc.wrapping_add(8);
                rdp_words.push((rdp_op << 24) | (w0 & 0x00ff_ffff));
                rdp_words.push(w1);
                rdp_words.push(next0);
                rdp_words.push(next1);
            } else {
                return Err(HleFallbackReason::MalformedTexRectContinuation);
            }
            continue;
        }
        if opcode == op_rdphalf_1 {
            // Public gbi.h: G_RDPHALF_1 latches the 32-bit target/data word
            // consumed by a subsequent G_BRANCH_Z / G_BRANCH_W / G_LOAD_UCODE.
            rdp_half_1 = Some(w1);
            continue;
        }
        if opcode == op_rdphalf_2 {
            // Standalone G_RDPHALF_2 (e.g. F3DEX2 0xf1) is not a direct RDP
            // command; decline cleanly to LLE.
            return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
        }
        if opcode >= 0xe6 {
            // Direct RDP pass-through commands (0xe6..=0xff -> raw RDP 0x26..=0x3f).
            let rdp_op = u32::from(opcode & 0x3f);
            let resolved_w1 = match opcode {
                0xef => {
                    // G_RDPSETOTHERMODE: keep running shadow in sync.
                    other_mode_h = w0 & 0x00ff_ffff;
                    other_mode_l = w1;
                    w1
                }
                0xe9 => {
                    // G_RDPFULLSYNC
                    reached_full_sync = true;
                    w1
                }
                0xfd..=0xff => {
                    // G_SETTIMG / G_SETZIMG / G_SETCIMG carry a segmented RDRAM address in w1.
                    let Some(phys) = segments.resolve(SegmentedAddress::from_wire(w1)) else {
                        return Err(HleFallbackReason::DisplayListOutOfBounds { pc: w1 });
                    };
                    phys.get()
                }
                _ => w1,
            };
            rdp_words.push((rdp_op << 24) | (w0 & 0x00ff_ffff));
            rdp_words.push(resolved_w1);
            continue;
        }

        // Dispatch S2DEX / S2DEX2 sprite & background commands.
        let is_copy_cycle = ((other_mode_h >> 20) & 0x3) == 2;
        if s2dex_state.handle_command(
            ucode,
            opcode,
            w0,
            w1,
            rdram,
            &segments,
            is_copy_cycle,
            &mut rdp_words,
        )? {
            continue;
        }

        // Dispatch Fast3D / F3DEX / F3DEX2 3D geometry commands.
        let texture_perspective = ((other_mode_h >> 19) & 0x1) != 0;
        match gbi_state.handle_command(
            opcode,
            w0,
            w1,
            rdram,
            &segments,
            texture_perspective,
            rdp_half_1,
            &mut rdp_words,
            observer.as_mut(),
            widescreen.as_mut(),
        )? {
            gbi::GbiCommandEffect::Continue => continue,
            gbi::GbiCommandEffect::BranchTo(target) => {
                pc = target;
                continue;
            }
            gbi::GbiCommandEffect::EndDisplayList => {
                if let Some(return_pc) = call_stack.pop() {
                    if let Some(obs) = observer.as_mut() {
                        obs.on_dl_return();
                    }
                    pc = return_pc;
                    continue;
                }
                break;
            }
            gbi::GbiCommandEffect::Unhandled => {}
        }

        // Any other GBI command falls back cleanly and atomically to cached-IMEM LLE.
        return Err(HleFallbackReason::UnsupportedGbiOpcode { ucode, opcode });
    }

    if rdp_words.is_empty() {
        return Err(HleFallbackReason::EmptyDisplayList);
    }

    let dp_full_sync = if reached_full_sync {
        DpFullSyncStatus::Reached
    } else {
        DpFullSyncStatus::NotReached
    };
    Ok(LoweredDisplayList {
        ucode: initial_profile.ucode,
        rdp_words,
        dp_full_sync,
        active_3d_matrix_count: gbi_state.active_3d_matrix_count(),
        provenance: observer.map(provenance::HleProvenanceObserver::finish),
        widescreen: widescreen.map(widescreen::HleWidescreenRecorder::finish),
    })
}
