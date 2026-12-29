//! Host texture coordinates only. Split boundaries are half-open so adjacent
//! seats never share a texel, even after odd-width overscan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SoloScreenCrop {
    #[default]
    Off,
    Split2pTop,
    Split2pBottom,
    Split2pLeft,
    Split2pRight,
    QuadP1,
    QuadP2,
    QuadP3,
    QuadP4,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct CropSettings {
    pub mode: SoloScreenCrop,
    pub inset_px: u32,
}

impl CropSettings {
    /// Integer representation of the UV rectangle, used directly by textureLoad.
    pub fn bounds(self, source: (u32, u32)) -> [u32; 4] {
        use SoloScreenCrop::*;
        let (w, h) = (source.0.max(1), source.1.max(1));
        let (x, y) = (w.div_ceil(2), h.div_ceil(2));
        let (l, t, r, b) = match self.mode {
            Off => return [0, 0, w, h],
            Split2pTop => (0, 0, w, y),
            Split2pBottom => (0, y, w, h),
            Split2pLeft => (0, 0, x, h),
            Split2pRight => (x, 0, w, h),
            QuadP1 => (0, 0, x, y),
            QuadP2 => (x, 0, w, y),
            QuadP3 => (0, y, x, h),
            QuadP4 => (x, y, w, h),
        };
        let (l, t) = (l.min(w - 1), t.min(h - 1));
        let dx = self.inset_px.min((r - l - 1) / 2);
        let dy = self.inset_px.min((b - t - 1) / 2);
        [l + dx, t + dy, r - dx, b - dy]
    }

    pub fn uv(self, source: (u32, u32)) -> [f32; 4] {
        let [l, t, r, b] = self.bounds(source);
        let (w, h) = (source.0.max(1) as f32, source.1.max(1) as f32);
        [l as f32 / w, t as f32 / h, r as f32 / w, b as f32 / h]
    }
}

#[cfg(test)]
mod tests {
    use super::{CropSettings, SoloScreenCrop::*};
    #[test]
    fn crop_uv_and_clamped_texel_bounds() {
        for (mode, uv) in [
            (Off, [0., 0., 1., 1.]),
            (Split2pTop, [0., 0., 1., 0.5]),
            (Split2pBottom, [0., 0.5, 1., 1.]),
            (Split2pLeft, [0., 0., 0.5, 1.]),
            (Split2pRight, [0.5, 0., 1., 1.]),
            (QuadP1, [0., 0., 0.5, 0.5]),
            (QuadP2, [0.5, 0., 1., 0.5]),
            (QuadP3, [0., 0.5, 0.5, 1.]),
            (QuadP4, [0.5, 0.5, 1., 1.]),
        ] {
            assert_eq!(CropSettings { mode, inset_px: 0 }.uv((320, 240)), uv);
            for size in [(0, 0), (1, 1), (2, 3), (319, 237), (1280, 960)] {
                let [l, t, r, b] = CropSettings {
                    mode,
                    inset_px: u32::MAX,
                }
                .uv(size);
                assert!(0. <= l && l < r && r <= 1. && 0. <= t && t < b && b <= 1.);
            }
        }
        assert_eq!(
            CropSettings {
                mode: QuadP4,
                inset_px: 2
            }
            .bounds((319, 237)),
            [162, 121, 317, 235]
        );
        assert_eq!(
            CropSettings {
                mode: Off,
                inset_px: 2
            }
            .bounds((319, 237)),
            [0, 0, 319, 237]
        );
    }
}
