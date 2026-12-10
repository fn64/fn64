//! Measured video hooks for the NWXE retail ROM identified by `ROM_SHA256`.
//! Its two fixed-aspect camera wrappers load the IEEE 754 bits for 4:3, then
//! call the floating-point projection builder at guest 0x80030B40. A third
//! caller supplies a dynamic aspect and keeps its original behavior.

use crate::video_config::CameraAspect;
use fn64_cpu_runtime::{Rdram, RecompContext, RecompFunc};

#[path = "wm2000_nwxe/hud.rs"]
mod hud;

pub const ROM_SHA256: &str = "cbd44033868d3747241f5028206056e64836d744c756b5c39dc7b3a446e8ce5b";

pub fn lookup(vram: u32) -> Option<RecompFunc> {
    match vram {
        0x8003_0b40 => Some(perspective),
        _ => hud::intercept(vram),
    }
}

fn fixed_camera(return_address: u32, aspect: u32) -> bool {
    matches!(return_address, 0x8000_d6c0 | 0x8000_d8b4) && aspect == (4.0f32 / 3.0).to_bits()
}

fn perspective(ctx: &mut RecompContext, ram: &mut Rdram<'_>) {
    let a3 = ctx.r(7);
    let shared_projection = ctx.r_u32(4) == 0x8005_aa40;
    let requested = crate::widescreen::requested_aspect();
    let applied = if shared_projection
        && fixed_camera(ctx.r_u32(31), a3 as u32)
        && requested != CameraAspect::Original
        && crate::widescreen::match_active()
    {
        requested
    } else {
        CameraAspect::Original
    };
    if applied != CameraAspect::Original {
        ctx.set_r32(7, applied.aspect_f32().to_bits() as i32);
    }
    crate::recompiled::func_80030B40(ctx, ram);
    if applied != CameraAspect::Original {
        // This revision's projection builder and its three callees preserve a3.
        ctx.set_r(7, a3);
    }
    if shared_projection {
        crate::widescreen::set_camera_aspect(applied);
    }
}

#[cfg(test)]
mod tests {
    use super::fixed_camera;

    #[test]
    fn only_the_two_fixed_four_three_calls_qualify() {
        let four_three = (4.0f32 / 3.0).to_bits();
        assert!(fixed_camera(0x8000_d6c0, four_three));
        assert!(fixed_camera(0x8000_d8b4, four_three));
        assert!(!fixed_camera(0x8000_db54, four_three));
        assert!(!fixed_camera(0x8000_d8b4, (16.0f32 / 9.0).to_bits()));
        assert!(!fixed_camera(0x8000_d8b4, (21.0f32 / 9.0).to_bits()));
    }
}
