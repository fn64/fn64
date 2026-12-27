//! Counts the drawing work in a raw RDP command stream, and what the
//! work-based retirement policy charges for it.
//!
//! [`crate::RdpRetirementPolicyId::WorkV3`] charges it. `fn64-abi` can also
//! record it beside the live charge: `FN64_RDP_COST_SHADOW`.
//!
//! [`RdpWorkWalker`] keeps the RDP state that decides how much a primitive
//! draws, so one walker must see every command stream of a session in order.
//! It visits rows, never pixels, and uses integers only. [`RdpWork`] holds
//! counts without prices. [`RdpWorkModel`] holds the prices, which are policy
//! and not silicon timing: `docs/HARDWARE-AMBIGUITY.md`, "Work-based RDP cost".
//!
//! Sources: SGI *RDP Command Summary* Tables 11 and 12 for the command fields
//! and the edge walk; Pro64 Programming Manual chapters 12 and 15 for the
//! cycle types and mode bits; `fn64-render-reference/src/raster` for how each
//! cycle type rounds rectangle and scissor edges.

use fn64_render_ir::TmemLoadSpan;

use crate::{raw_rdp_command_width, RawRdpScan, RdpCpuCycles, RenderError};

const TRIANGLE_FIRST: u32 = 0x08;
const TRIANGLE_LAST: u32 = 0x0f;
const TEXTURE_RECTANGLE: u32 = 0x24;
const TEXTURE_RECTANGLE_FLIP: u32 = 0x25;
const SYNC_LOAD: u32 = 0x26;
const SYNC_TILE: u32 = 0x28;
const SYNC_FULL: u32 = 0x29;
const SET_SCISSOR: u32 = 0x2d;
const SET_OTHER_MODES: u32 = 0x2f;
const LOAD_TLUT: u32 = 0x30;
const LOAD_BLOCK: u32 = 0x33;
const LOAD_TILE: u32 = 0x34;
const FILL_RECTANGLE: u32 = 0x36;
const SET_TEXTURE_IMAGE: u32 = 0x3d;
const SET_COLOR_IMAGE: u32 = 0x3f;

/// S15.16 edge values evaluated at an eighth of a line carry this scale.
const SUBPIXEL: i64 = 8 << 16;
/// Copy cycle moves four pixels a clock.
const COPY_PIXELS_PER_CLOCK: u64 = 4;
/// Fill cycle writes 64 bits a clock.
const FILL_BITS_PER_CLOCK: u64 = 64;
/// The transfer rate [`RdpWork::load_transfer_clocks`] is rounded at. A sweep
/// of this rate can start from [`RdpWork::load_bytes`].
const LOAD_BYTES_PER_CLOCK: u64 = 4;

/// Work in one or more command streams, before any price.
///
/// Pixels are candidates inside the scissor: none is dropped for failing a
/// depth, alpha or coverage test.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdpWork {
    /// 64-bit command words fetched.
    pub command_words: u64,
    pub triangles: u64,
    pub rectangles: u64,
    /// Rows with at least one pixel, over all primitives and cycle types.
    pub rows: u64,
    pub one_cycle_pixels: u64,
    pub two_cycle_pixels: u64,
    pub copy_pixels: u64,
    /// Clocks for `copy_pixels`, rounded up on each row.
    pub copy_clocks: u64,
    pub fill_pixels: u64,
    /// Clocks for `fill_pixels`, rounded up on each row.
    pub fill_clocks: u64,
    /// One- and two-cycle pixels drawn with Z compare on.
    pub z_compare_pixels: u64,
    /// One- and two-cycle pixels drawn with Z update on.
    pub z_update_pixels: u64,
    /// One- and two-cycle pixels drawn with color image read on.
    pub image_read_pixels: u64,
    /// One- and two-cycle pixels drawn with forced blending and no image read.
    pub force_blend_pixels: u64,
    /// Primitives that drew a row in 1PRIMITIVE mode.
    pub atomic_primitives: u64,
    pub loads: u64,
    /// Source bytes of every load, repeats included.
    pub load_bytes: u64,
    /// Clocks for `load_bytes`, rounded up on each load.
    pub load_transfer_clocks: u64,
    /// Load, pipe and tile syncs.
    pub syncs: u64,
    pub full_syncs: u64,
    /// Draws and loads that used state no command had set yet. Their size is
    /// unknown, so only their setup is counted.
    pub unsized_commands: u64,
}

impl RdpWork {
    #[must_use]
    pub fn merge(self, other: Self) -> Self {
        Self {
            command_words: self.command_words.saturating_add(other.command_words),
            triangles: self.triangles.saturating_add(other.triangles),
            rectangles: self.rectangles.saturating_add(other.rectangles),
            rows: self.rows.saturating_add(other.rows),
            one_cycle_pixels: self.one_cycle_pixels.saturating_add(other.one_cycle_pixels),
            two_cycle_pixels: self.two_cycle_pixels.saturating_add(other.two_cycle_pixels),
            copy_pixels: self.copy_pixels.saturating_add(other.copy_pixels),
            copy_clocks: self.copy_clocks.saturating_add(other.copy_clocks),
            fill_pixels: self.fill_pixels.saturating_add(other.fill_pixels),
            fill_clocks: self.fill_clocks.saturating_add(other.fill_clocks),
            z_compare_pixels: self.z_compare_pixels.saturating_add(other.z_compare_pixels),
            z_update_pixels: self.z_update_pixels.saturating_add(other.z_update_pixels),
            image_read_pixels: self
                .image_read_pixels
                .saturating_add(other.image_read_pixels),
            force_blend_pixels: self
                .force_blend_pixels
                .saturating_add(other.force_blend_pixels),
            atomic_primitives: self
                .atomic_primitives
                .saturating_add(other.atomic_primitives),
            loads: self.loads.saturating_add(other.loads),
            load_bytes: self.load_bytes.saturating_add(other.load_bytes),
            load_transfer_clocks: self
                .load_transfer_clocks
                .saturating_add(other.load_transfer_clocks),
            syncs: self.syncs.saturating_add(other.syncs),
            full_syncs: self.full_syncs.saturating_add(other.full_syncs),
            unsized_commands: self.unsized_commands.saturating_add(other.unsized_commands),
        }
    }
}

/// Prices for [`RdpWork`] in half RDP clocks, the finest step any price uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RdpWorkModel {
    one_cycle_pixel: u64,
    two_cycle_pixel: u64,
    /// For each of Z compare, Z update and image read, per pixel.
    memory_access: u64,
    row: u64,
    triangle: u64,
    atomic_primitive: u64,
    command_word: u64,
    load: u64,
    sync: u64,
    full_sync: u64,
}

impl RdpWorkModel {
    /// The #1142 costs. Frozen: a retune is a new constant and a new
    /// [`crate::RdpRetirementPolicyId`].
    pub const WORK_V3: Self = Self {
        one_cycle_pixel: 2,
        two_cycle_pixel: 4,
        memory_access: 1,
        row: 16,
        triangle: 32,
        atomic_primitive: 70,
        command_word: 2,
        load: 16,
        sync: 16,
        full_sync: 64,
    };

    /// Each term's share of the cost of `work`.
    pub fn terms(&self, work: &RdpWork) -> RdpWorkTerms {
        let price = |count: u64, half_clocks: u64| u128::from(count) * u128::from(half_clocks);
        RdpWorkTerms {
            pixels: price(work.one_cycle_pixels, self.one_cycle_pixel)
                + price(work.two_cycle_pixels, self.two_cycle_pixel)
                + price(work.copy_clocks, 2)
                + price(work.fill_clocks, 2),
            memory: price(work.z_compare_pixels, self.memory_access)
                + price(work.z_update_pixels, self.memory_access)
                + price(work.image_read_pixels, self.memory_access),
            rows: price(work.rows, self.row),
            triangles: price(work.triangles, self.triangle),
            atomic_primitives: price(work.atomic_primitives, self.atomic_primitive),
            command_words: price(work.command_words, self.command_word),
            loads: price(work.loads, self.load) + price(work.load_transfer_clocks, 2),
            syncs: price(work.syncs, self.sync) + price(work.full_syncs, self.full_sync),
        }
    }
}

/// The parts of one cost, in half RDP clocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdpWorkTerms {
    pub pixels: u128,
    pub memory: u128,
    pub rows: u128,
    pub triangles: u128,
    pub atomic_primitives: u128,
    pub command_words: u128,
    pub loads: u128,
    pub syncs: u128,
}

impl RdpWorkTerms {
    /// Every term with its name, in a fixed order.
    pub fn named(&self) -> [(&'static str, u128); 8] {
        [
            ("pixels", self.pixels),
            ("memory", self.memory),
            ("rows", self.rows),
            ("triangles", self.triangles),
            ("atomic_primitives", self.atomic_primitives),
            ("command_words", self.command_words),
            ("loads", self.loads),
            ("syncs", self.syncs),
        ]
    }

    pub fn half_clocks(&self) -> u128 {
        self.named()
            .iter()
            .map(|(_, half_clocks)| half_clocks)
            .sum()
    }

    /// The whole cost in CPU cycles, rounded up once. RDP clocks convert at
    /// 3:2, so half clocks convert at 3:4. A cost past `u64::MAX` stays there.
    pub fn cpu_cycles(&self) -> RdpCpuCycles {
        let cycles = (self.half_clocks() * 3).div_ceil(4);
        RdpCpuCycles::new(u64::try_from(cycles).unwrap_or(u64::MAX))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CycleType {
    One,
    Two,
    Copy,
    Fill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Modes {
    cycle: CycleType,
    atomic: bool,
    z_compare: bool,
    z_update: bool,
    image_read: bool,
    force_blend: bool,
}

impl Modes {
    fn decode([w0, w1]: [u32; 2]) -> Self {
        Self {
            cycle: match (w0 >> 20) & 3 {
                0 => CycleType::One,
                1 => CycleType::Two,
                2 => CycleType::Copy,
                _ => CycleType::Fill,
            },
            atomic: w0 & (1 << 23) != 0,
            z_compare: w1 & 0x10 != 0,
            z_update: w1 & 0x20 != 0,
            image_read: w1 & 0x40 != 0,
            force_blend: w1 & 0x4000 != 0,
        }
    }
}

/// `SetScissor` in 10.2 coordinates, with the row parity it keeps if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scissor {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
    parity: Option<u32>,
}

impl Scissor {
    fn decode([w0, w1]: [u32; 2]) -> Self {
        Self {
            left: (w0 >> 12) & 0xfff,
            top: w0 & 0xfff,
            right: (w1 >> 12) & 0xfff,
            bottom: w1 & 0xfff,
            parity: (w1 & (1 << 25) != 0).then_some((w1 >> 24) & 1),
        }
    }

    fn keeps(self, row: u32) -> bool {
        self.parity.is_none_or(|parity| row & 1 == parity)
    }

    /// How many of the lines `first..end` the scissor keeps.
    fn kept_rows(self, first: u32, end: u32) -> u64 {
        let rows = end.saturating_sub(first);
        u64::from(match self.parity {
            None => rows,
            Some(parity) if first & 1 == parity => rows.div_ceil(2),
            Some(_) => rows / 2,
        })
    }
}

/// Bits per pixel of a two-bit image size field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TexelBits(u64);

impl TexelBits {
    fn decode([w0, _]: [u32; 2]) -> Self {
        Self(4 << ((w0 >> 19) & 3))
    }
}

/// Walks command streams in order and carries drawing state between them.
///
/// The state is the last command of each kind that sets some, as raw words, so
/// a save state or a peer digest can hold it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdpWorkWalker {
    pub other_modes: Option<[u32; 2]>,
    pub scissor: Option<[u32; 2]>,
    pub color_image: Option<[u32; 2]>,
    pub texture_image: Option<[u32; 2]>,
}

impl RdpWorkWalker {
    /// The state in a fixed order: modes, scissor, color image, texture image.
    pub const fn registers(&self) -> [Option<[u32; 2]>; 4] {
        [
            self.other_modes,
            self.scissor,
            self.color_image,
            self.texture_image,
        ]
    }

    /// The inverse of [`Self::registers`].
    pub const fn from_registers(
        [other_modes, scissor, color_image, texture_image]: [Option<[u32; 2]>; 4],
    ) -> Self {
        Self {
            other_modes,
            scissor,
            color_image,
            texture_image,
        }
    }

    /// A walker that has seen no command.
    pub const fn new() -> Self {
        Self::from_registers([None; 4])
    }

    /// Count the whole commands in `words`.
    ///
    /// A cut last command is reported and not counted, and it changes no
    /// state. Once its other bytes arrive, pass it again from its first word,
    /// as `fn64-abi` does for a parked command.
    pub fn walk(&mut self, words: &[u32]) -> Result<RawRdpScan<RdpWork, usize>, RenderError> {
        self.walk_with(words, |_, _, _| {})
    }

    pub(crate) fn walk_with(
        &mut self,
        words: &[u32],
        mut observed: impl FnMut(usize, u8, &RdpWork),
    ) -> Result<RawRdpScan<RdpWork, usize>, RenderError> {
        let byte_len = size_of_val(words);
        let mut work = RdpWork::default();
        let mut index = 0;
        while index < words.len() {
            let wire_opcode = (words[index] >> 24) as u8;
            let width = raw_rdp_command_width(wire_opcode).ok_or_else(|| RenderError::Backend {
                backend: "rdp-work-walk",
                reason: format!(
                    "raw RDP wire byte {wire_opcode:#04x} at byte {:#x} has no public command width",
                    index * size_of::<u32>()
                ),
            })?;
            let end = index + width as usize / size_of::<u32>();
            let Some(command) = words.get(index..end) else {
                let command_start = index * size_of::<u32>();
                return Ok(RawRdpScan::Incomplete {
                    complete_prefix: work,
                    command_start,
                    bytes_required: width,
                    bytes_available: (byte_len - command_start) as u32,
                });
            };
            work.command_words += u64::from(width / 8);
            self.command(command, &mut work);
            observed(index * size_of::<u32>(), wire_opcode, &work);
            index = end;
        }
        Ok(RawRdpScan::Complete(work))
    }

    pub(crate) const fn color_image_words(&self) -> Option<[u32; 2]> {
        self.color_image
    }

    fn command(&mut self, command: &[u32], work: &mut RdpWork) {
        let (w0, w1) = (command[0], command[1]);
        match (w0 >> 24) & 0x3f {
            TRIANGLE_FIRST..=TRIANGLE_LAST => {
                work.triangles += 1;
                self.draw(work, |state, modes, scissor, work| {
                    state.triangle_rows(command, modes, scissor, work)
                });
            }
            TEXTURE_RECTANGLE | TEXTURE_RECTANGLE_FLIP | FILL_RECTANGLE => {
                work.rectangles += 1;
                self.draw(work, |state, modes, scissor, work| {
                    let (width, rows) = rectangle_extent(w0, w1, modes.cycle, scissor);
                    state.rows(modes, width, rows, work)
                });
            }
            SYNC_LOAD..=SYNC_TILE => work.syncs += 1,
            SYNC_FULL => work.full_syncs += 1,
            SET_SCISSOR => self.scissor = Some([w0, w1]),
            SET_OTHER_MODES => self.other_modes = Some([w0, w1]),
            SET_TEXTURE_IMAGE => self.texture_image = Some([w0, w1]),
            SET_COLOR_IMAGE => self.color_image = Some([w0, w1]),
            LOAD_TLUT => self.load(work, |_| palette_bytes(w0, w1)),
            LOAD_BLOCK => self.load(work, |texel| {
                span_bytes(TmemLoadSpan::from_block_words(w0, w1), texel)
            }),
            LOAD_TILE => self.load(work, |texel| {
                span_bytes(TmemLoadSpan::from_tile_words(w0, w1), texel)
            }),
            _ => {}
        }
    }

    /// Run `count` for one primitive if its state is known, then add what a
    /// nonempty primitive costs in 1PRIMITIVE mode.
    fn draw(
        &self,
        work: &mut RdpWork,
        count: impl FnOnce(&Self, Modes, Scissor, &mut RdpWork) -> Option<()>,
    ) {
        let rows_before = work.rows;
        let modes = self.other_modes.map(Modes::decode);
        let scissor = self.scissor.map(Scissor::decode);
        let counted = match (modes, scissor) {
            (Some(modes), Some(scissor)) => count(self, modes, scissor, work).map(|()| modes),
            _ => None,
        };
        match counted {
            Some(modes) if modes.atomic && work.rows > rows_before => work.atomic_primitives += 1,
            Some(_) => {}
            None => work.unsized_commands += 1,
        }
    }

    /// Add `rows` rows of `width` pixels each. `None` if fill cycle has no
    /// color image to size its pixels.
    fn rows(&self, modes: Modes, width: u64, rows: u64, work: &mut RdpWork) -> Option<()> {
        if width == 0 || rows == 0 {
            return Some(());
        }
        let pixels = width * rows;
        match modes.cycle {
            CycleType::Fill => {
                let TexelBits(bits) = self.color_image.map(TexelBits::decode)?;
                work.fill_pixels += pixels;
                work.fill_clocks += (width * bits).div_ceil(FILL_BITS_PER_CLOCK) * rows;
            }
            CycleType::Copy => {
                work.copy_pixels += pixels;
                work.copy_clocks += width.div_ceil(COPY_PIXELS_PER_CLOCK) * rows;
            }
            CycleType::One | CycleType::Two => {
                *match modes.cycle {
                    CycleType::Two => &mut work.two_cycle_pixels,
                    _ => &mut work.one_cycle_pixels,
                } += pixels;
                work.z_compare_pixels += pixels * u64::from(modes.z_compare);
                work.z_update_pixels += pixels * u64::from(modes.z_update);
                work.image_read_pixels += pixels * u64::from(modes.image_read);
                work.force_blend_pixels +=
                    pixels * u64::from(modes.force_blend && !modes.image_read);
            }
        }
        work.rows += rows;
        Some(())
    }

    fn triangle_rows(
        &self,
        command: &[u32],
        modes: Modes,
        scissor: Scissor,
        work: &mut RdpWork,
    ) -> Option<()> {
        let edges = TriangleEdges::decode(command);
        let top = edges.yh.max(scissor.top as i32);
        let bottom = edges.yl.min(scissor.bottom as i32);
        if top >= bottom {
            return Some(());
        }
        // The scissor keeps `top` at zero or below the 10.2 limit.
        for row in (top >> 2)..=((bottom - 1) >> 2) {
            if !scissor.keeps(row as u32) {
                continue;
            }
            let first = top.max(row * 4);
            let end = bottom.min(row * 4 + 4);
            let width = edges.width_at(first + end, scissor);
            self.rows(modes, width, 1, work)?;
        }
        Some(())
    }

    fn load(&self, work: &mut RdpWork, bytes: impl FnOnce(TexelBits) -> u64) {
        work.loads += 1;
        let Some(texel) = self.texture_image.map(TexelBits::decode) else {
            work.unsized_commands += 1;
            return;
        };
        let bytes = bytes(texel);
        work.load_bytes += bytes;
        work.load_transfer_clocks += bytes.div_ceil(LOAD_BYTES_PER_CLOCK);
    }
}

/// The edge words every triangle starts with. Y is S11.2, X and slopes S15.16.
struct TriangleEdges {
    left_major: bool,
    yl: i32,
    ym: i32,
    yh: i32,
    xl: i64,
    dxldy: i64,
    xh: i64,
    dxhdy: i64,
    xm: i64,
    dxmdy: i64,
}

impl TriangleEdges {
    fn decode(command: &[u32]) -> Self {
        let y = |field: u32| ((field << 18) as i32) >> 18;
        let x = |index: usize| i64::from(command[index] as i32);
        Self {
            left_major: command[0] & (1 << 23) != 0,
            yl: y(command[0]),
            ym: y(command[1] >> 16),
            yh: y(command[1]),
            xl: x(2),
            dxldy: x(3),
            xh: x(4),
            dxhdy: x(5),
            xm: x(6),
            dxmdy: x(7),
        }
    }

    /// Pixels between the edges at `y`, given in eighths of a line, inside the
    /// scissor's columns.
    ///
    /// Command Summary Table 12: XH and XM apply at the line above YH, and XL
    /// at YM.
    fn width_at(&self, y: i32, scissor: Scissor) -> u64 {
        let from_high = i64::from(y - 2 * (self.yh & !3));
        let from_middle = i64::from(y - 2 * self.ym);
        let major = self.xh * 8 + self.dxhdy * from_high;
        let minor = if from_middle < 0 {
            self.xm * 8 + self.dxmdy * from_high
        } else {
            self.xl * 8 + self.dxldy * from_middle
        };
        let (left, right) = if self.left_major {
            (major, minor)
        } else {
            (minor, major)
        };
        let quarter = SUBPIXEL / 4;
        let left = left.max(i64::from(scissor.left) * quarter);
        let right = right.min(i64::from(scissor.right) * quarter);
        ((right - left).max(0) as u64).div_ceil(SUBPIXEL as u64)
    }
}

/// Columns and rows a rectangle draws. The rounding is the reference
/// rasterizer's: `draw_fill_rectangle`, `draw_copy_texture_rectangle` and
/// `draw_texture_rectangle`.
fn rectangle_extent(w0: u32, w1: u32, cycle: CycleType, scissor: Scissor) -> (u64, u64) {
    let floor = |q: u32| q >> 2;
    let ceil = |q: u32| (q + 3) >> 2;
    let centre = |q: u32| (q + 1) >> 2;
    let clip = |low: u32, high: u32, clip_low: u32, clip_high: u32| {
        let (first, end) = match cycle {
            CycleType::Fill => (ceil(low), floor(high) + 1),
            CycleType::Copy => (floor(low), floor(high) + 1),
            CycleType::One | CycleType::Two => (centre(low), centre(high)),
        };
        let (clip_first, clip_end) = match cycle {
            CycleType::Copy => (floor(clip_low), floor(clip_high)),
            _ => (centre(clip_low), centre(clip_high)),
        };
        (first.max(clip_first), end.min(clip_end))
    };
    let (left, right) = clip(
        (w1 >> 12) & 0xfff,
        (w0 >> 12) & 0xfff,
        scissor.left,
        scissor.right,
    );
    let (top, bottom) = clip(w1 & 0xfff, w0 & 0xfff, scissor.top, scissor.bottom);
    (
        u64::from(right.saturating_sub(left)),
        scissor.kept_rows(top, bottom),
    )
}

/// Bytes read for a tile or block. A load that moves nothing reads nothing.
fn span_bytes<E>(span: Result<TmemLoadSpan, E>, TexelBits(bits): TexelBits) -> u64 {
    span.map_or(0, |span| {
        (u64::from(span.width().get()) * bits).div_ceil(8) * u64::from(span.rows().get())
    })
}

/// Bytes read for a palette: two for each entry, however many TMEM copies the
/// load then makes.
fn palette_bytes(w0: u32, w1: u32) -> u64 {
    let entries = |low: u32, high: u32| {
        u64::from(((high & 0xfff) >> 2) + 1).saturating_sub(u64::from((low & 0xfff) >> 2))
    };
    2 * entries(w0 >> 12, w1 >> 12) * entries(w0, w1)
}

#[cfg(test)]
mod tests;
