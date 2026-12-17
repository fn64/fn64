//! Source texels selected by RDP LoadTile and LoadBlock before DMA padding.
//! The reference renderer independently models the same spans in gbi/tmem.rs.

use core::num::NonZeroU16;

/// The hardware rule that makes a LoadTile or LoadBlock move no texels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TmemLoadNoOpRule {
    /// LoadTile integer high T is below integer low T.
    LoadTileEmptyRows,
    /// LoadTile 12-bit wrapped width is zero (integer high S is low S - 1).
    LoadTileZeroWidth,
    /// LoadBlock 12-bit wrapped texel count is zero (high S is low S - 1,
    /// or the span is exactly 4096).
    LoadBlockZeroTexels,
    /// LoadBlock texel count exceeds 2048.
    LoadBlockOverTexelLimit,
}

/// A nonempty transfer in integer texels. LoadBlock has one contiguous
/// source row even when DXT moves the destination to another row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TmemLoadSpan {
    s: u16,
    t: u16,
    width: NonZeroU16,
    rows: NonZeroU16,
}

impl TmemLoadSpan {
    /// LoadTile truncates each 10.2 coordinate before wrapping the
    /// inclusive S span to twelve bits. T does not wrap (#273).
    pub fn tile(sl: u16, tl: u16, sh: u16, th: u16) -> Result<Self, TmemLoadNoOpRule> {
        let [s, t, last_s, last_t] = [sl, tl, sh, th].map(|q| (q & 0xfff) >> 2);
        if last_t < t {
            return Err(TmemLoadNoOpRule::LoadTileEmptyRows);
        }
        let width = inclusive_width(s, last_s).ok_or(TmemLoadNoOpRule::LoadTileZeroWidth)?;
        let rows = NonZeroU16::new(last_t - t + 1).expect("ordered inclusive T range");
        Ok(Self { s, t, width, rows })
    }

    /// The caller has identified a LoadTile opcode.
    pub fn from_tile_words(w0: u32, w1: u32) -> Result<Self, TmemLoadNoOpRule> {
        Self::tile((w0 >> 12) as u16, w0 as u16, (w1 >> 12) as u16, w1 as u16)
    }

    /// LoadBlock uses integer S coordinates. Counts above 2048 move
    /// nothing, including inverted spans that wrap above that limit.
    pub fn block_texels(sl: u16, sh: u16) -> Result<NonZeroU16, TmemLoadNoOpRule> {
        let count = inclusive_width(sl, sh).ok_or(TmemLoadNoOpRule::LoadBlockZeroTexels)?;
        if count.get() > 2048 {
            return Err(TmemLoadNoOpRule::LoadBlockOverTexelLimit);
        }
        Ok(count)
    }

    /// The caller has identified a LoadBlock opcode. TL is a full
    /// twelve-bit row and the low bits of w1 are DXT, not a source T.
    pub fn from_block_words(w0: u32, w1: u32) -> Result<Self, TmemLoadNoOpRule> {
        let s = ((w0 >> 12) & 0xfff) as u16;
        Ok(Self {
            s,
            t: (w0 & 0xfff) as u16,
            width: Self::block_texels(s, (w1 >> 12) as u16)?,
            rows: NonZeroU16::MIN,
        })
    }

    pub const fn width(self) -> NonZeroU16 {
        self.width
    }

    pub const fn rows(self) -> NonZeroU16 {
        self.rows
    }

    pub const fn origin(self) -> (u32, u32) {
        (self.s as u32, self.t as u32)
    }
}

// paraLLEl-RDP 388d70f Renderer::load_tile, lines 3113–3128, as
// characterized by the raw-DPC load_span and reference renderer tests.
fn inclusive_width(low: u16, high: u16) -> Option<NonZeroU16> {
    NonZeroU16::new(high.wrapping_sub(low).wrapping_add(1) & 0x0fff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmem_span_block_matches_signed_modulo_for_all_integer_s_pairs() {
        for low in 0..4096i32 {
            for high in 0..4096i32 {
                let expected = (high - low + 1).rem_euclid(4096);
                let got = TmemLoadSpan::block_texels(low as u16, high as u16);
                match expected {
                    0 => assert_eq!(got, Err(TmemLoadNoOpRule::LoadBlockZeroTexels)),
                    1..=2048 => assert_eq!(i32::from(got.unwrap().get()), expected),
                    _ => assert_eq!(got, Err(TmemLoadNoOpRule::LoadBlockOverTexelLimit)),
                }
            }
        }
    }

    #[test]
    fn tmem_span_tile_truncates_before_wrapping_all_integer_s_pairs() {
        for low in 0..1024i32 {
            for high in 0..1024i32 {
                let expected = (high - low + 1).rem_euclid(4096);
                let span = TmemLoadSpan::tile((low * 4 + 3) as u16, 3, (high * 4) as u16, 0);
                if expected == 0 {
                    assert_eq!(span, Err(TmemLoadNoOpRule::LoadTileZeroWidth));
                } else {
                    let span = span.unwrap();
                    assert_eq!(i32::from(span.width().get()), expected);
                    assert_eq!(span.origin(), (low as u32, 0));
                    assert_eq!(span.rows().get(), 1);
                }
            }
        }
    }
}
