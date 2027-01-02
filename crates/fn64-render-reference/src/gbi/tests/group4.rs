// The split module trees feed names through use-super glob chains; rustc
// accepts these imports at check time yet its fix pass calls them unused,
// and removing them breaks the build (pattern-bound constants, glob-fed
// children). Suppressed until the trees are normalized to single-source
// imports; see the file-split PR notes.
#![allow(unused_imports)]

#![allow(
    clippy::excessive_precision,
    clippy::identity_op,
    clippy::needless_range_loop
)]
use super::support::*;
use crate::gbi::*;
use crate::gbi::wire::*;
use crate::gbi::types::*;
use crate::gbi::matrix::*;
use crate::gbi::tmem::*;
use crate::gbi::state::*;
use crate::gbi::entries::*;
use crate::gbi::stream::*;
use crate::gbi::geometry::*;
use fn64_render::{
    GeometryUcodeProfile, MicrocodeDataImageIdentity, RenderError, TaskAdmissionGeneration,
    TaskAdmissionSource, UcodeId,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write as _};
use fn64_render::{F3dzex2Variant, TaskAdmissionUcode};

#[test]
fn light_vertex_modelview_rotates_light_into_local_space() {
    // computeDirLight brings the light dir into local space via the
    // modelview. With a 90° rotation about Y, a light along +X ends up
    // along the axis a +Z-facing normal is lit by. Concretely: rotate the
    // world +X light so it aligns with the vertex normal's frame, giving
    // full N·L where an unrotated dot would give 0.
    let mut st = lit_state();
    st.lights.num_dir = 1;
    st.lights.ambient = [0.0, 0.0, 0.0];
    st.lights.dir[0] = DirLight {
        dir: [1.0, 0.0, 0.0], // light along world +X
        col: [1.0, 1.0, 1.0],
    };
    // modelview that rotates +X -> +Z under rotate_dir (row-major,
    // column-vector): out.z = m[2][0]*x. Set m[2][0]=1, m[0][0]=0.
    let mut mv = identity();
    mv[0][0] = 0.0;
    mv[2][0] = 1.0;
    mv[2][2] = 0.0;
    st.modelview = mv;
    // Normal along +Z now sees the rotated light head-on.
    let c = light_vertex(&st, [0.0, 0.0, 1.0]);
    assert_eq!(c, [255, 255, 255]);
    // Sanity: WITHOUT the rotation (identity), the +X light and +Z normal
    // are orthogonal -> no diffuse.
    st.modelview = identity();
    let c0 = light_vertex(&st, [0.0, 0.0, 1.0]);
    assert_eq!(c0, [0, 0, 0]);
}

// --- Near-plane culling (the "fan from a point" fix) ----------------


#[test]
fn behind_near_plane_flags_nonpositive_w() {
    assert!(behind_near_plane(&vtx_w(-1.0)), "w<0 is behind camera");
    assert!(
        behind_near_plane(&vtx_w(0.0)),
        "w==0 is on the camera plane"
    );
    assert!(!behind_near_plane(&vtx_w(1.0)), "w>0 is in front");
}


#[test]
fn resolve_tri_drops_triangle_with_a_behind_camera_vertex() {
    // Fail-against-bug: a triangle with one vertex at w<=0 is the "fan
    // from a point" artifact (projecting it flings it across the screen).
    // resolve_tri must DROP it, not emit a giant wrong-side polygon.
    let mut cache = [Vertex::default(); 64];
    cache[0] = vtx_w(1.0);
    cache[1] = vtx_w(1.0);
    cache[2] = vtx_w(-0.5); // behind the near plane
    assert!(
        resolve_tri(
            &cache,
            [0, 1, 2],
            CullMode::None,
            None,
            OtherMode::default(),
            CombinerState::default(),
            BlenderState::default(),
        )
        .is_none(),
        "triangle touching a behind-camera vertex must be dropped"
    );
    // All three in front -> kept.
    cache[2] = vtx_w(2.0);
    assert!(resolve_tri(
        &cache,
        [0, 1, 2],
        CullMode::None,
        None,
        OtherMode::default(),
        CombinerState::default(),
        BlenderState::default(),
    )
    .is_some());
}

// --- Texture sampling (priority 4) ----------------------------------


#[test]
fn yuyv_pairs_decode_to_shared_chroma_and_distinct_luma() {
    let mut rdram = vec![0u8; 0x200];
    for (index, value) in [16, 128, 235, 128].into_iter().enumerate() {
        wr_u8(&mut rdram, 0x100 + index, value);
    }
    let mut tex = TexState {
        timg_addr: 0x100,
        timg_width: 2,
        ..TexState::default()
    };
    tex.tiles[0].fmt = G_IM_FMT_YUV;
    tex.tiles[0].siz = G_IM_SIZ_16B;
    tex.tiles[0].lrs = 4;
    let texture = decode_current_texture(&rdram, &tex, &[0; 16], 0, TextureLoad::Block);
    assert_eq!(&texture.texels[..4], &[16, 128, 128, 255]);
    assert_eq!(&texture.texels[4..8], &[235, 128, 128, 255]);
}


#[test]
#[should_panic(expected = "texture tile 0 uses unsupported format 1 size 1")]
fn direct_texture_oracle_traps_instead_of_falling_back_to_flat_shading() {
    let mut tex = TexState::default();
    tex.tiles[0].fmt = G_IM_FMT_YUV;
    tex.tiles[0].siz = G_IM_SIZ_8B;
    let _ = decode_current_texture(&[0; 16], &tex, &[0; 16], 0, TextureLoad::Block);
}


#[test]
fn texture_conversion_modes_execute_point_filter_and_filter_convert() {
    // Public gbi.h G_CV_K0..G_CV_K5 values when explicitly programmed.
    let convert = ConvertState {
        coefficients: [175, -43, -89, 222, 114, 42],
    };
    assert_eq!(
        convert.convert_texel([100, 128, 128, 255]),
        [100, 100, 100, 255]
    );
    assert_eq!(
        convert.convert_texel([100, 255, 255, 255]),
        [255, 0, 255, 255]
    );

    let texture = Texture {
        format: G_IM_FMT_YUV,
        size: G_IM_SIZ_16B,
        width: 2,
        height: 1,
        texels: std::rc::Rc::new(vec![20, 128, 128, 255, 220, 128, 128, 255]),
        clamp_s: true,
        clamp_t: true,
        mirror_s: false,
        mirror_t: false,
        mask_s: 0,
        mask_t: 0,
        shift_s: 0,
        shift_t: 0,
        origin_s: 0.0,
        origin_t: 0.0,
        tmem: None,
        lod: None,
    };
    let base = OtherMode::default().raw_high() & !(7 << 9);
    let conv = OtherMode::from_raw(base, 0, 0);
    let filtconv = OtherMode::from_raw(base | (5 << 9) | (3 << 12), 0, 0);
    let filt = OtherMode::from_raw(base | (6 << 9) | (3 << 12), 0, 0);
    assert_eq!(texture.sample_rdp(0.75, 0.0, conv, convert).unwrap()[0], 20);
    assert_eq!(texture.sample_rdp(0.5, 0.0, filtconv, convert).unwrap()[0], 120);
    assert_eq!(texture.sample_rdp(0.5, 0.0, filt, convert).unwrap()[0], 120);
}


#[test]
fn lod_selection_matches_public_mip_detail_and_sharpen_tables() {
    let snapshot = TextureLodSnapshot {
        tiles: std::array::from_fn(|_| None),
        primitive_tile: 2,
        max_level: 3,
    };
    let base = OtherMode::default().raw_high() & !((1 << 16) | (3 << 17));
    let mode = |detail: u32| OtherMode::from_raw(base | (1 << 16) | (detail << 17), 0, 0);
    let derivatives = |lod: f32| TextureDerivatives {
        dsdx: lod,
        ..TextureDerivatives::default()
    };

    assert_eq!(
        Texture::lod_selection(&snapshot, derivatives(7.5), mode(0), 0).unwrap(),
        TextureLodSelection {
            tile0: 4,
            tile1: 5,
            fraction: 0.875,
        }
    );
    assert_eq!(
        Texture::lod_selection(&snapshot, derivatives(0.25), mode(0), 0).unwrap(),
        TextureLodSelection {
            tile0: 2,
            tile1: 2,
            fraction: 0.25,
        }
    );
    let detail = Texture::lod_selection(&snapshot, derivatives(0.25), mode(2), 128).unwrap();
    assert_eq!((detail.tile0, detail.tile1), (2, 3));
    assert!((detail.fraction - 128.0 / 255.0).abs() < f32::EPSILON);
    assert_eq!(
        Texture::lod_selection(&snapshot, derivatives(0.5), mode(1), 0).unwrap(),
        TextureLodSelection {
            tile0: 2,
            tile1: 3,
            fraction: -0.5,
        }
    );
    assert_eq!(
        Texture::lod_selection(&snapshot, derivatives(2.5), mode(2), 0).unwrap(),
        TextureLodSelection {
            tile0: 4,
            tile1: 5,
            fraction: 0.25,
        }
    );
}


#[test]
fn missing_texel1_never_aliases_texel0() {
    let result = checker_2x2(true).sample_rdp_pair(
        None,
        TextureSampleRequest {
            s: 0.0,
            t: 0.0,
            derivatives: TextureDerivatives::default(),
            other_mode: OtherMode::default(),
            convert: ConvertState::default(),
            min_level: 0,
            require_texel1: true,
        },
    );
    assert_eq!(
        refusal(result),
        "RDP combiner selected TEXEL1 without a decoded tile+1 image"
    );
}


#[test]
fn unused_texel1_does_not_sample_the_adjacent_tile() {
    let tile0 = checker_2x2(true);
    let mut invalid_tile1 = checker_2x2(true);
    invalid_tile1.texels = std::rc::Rc::new(Vec::new());
    let mut tiles = std::array::from_fn(|_| None);
    tiles[0] = Some(tile0.clone());
    tiles[1] = Some(invalid_tile1);
    let texture = tile0.with_lod_snapshot(tiles, 0, 0);

    let (texel0, texel1, fraction) = texture.sample_rdp_pair(
        None,
        TextureSampleRequest {
            s: 0.0,
            t: 0.0,
            derivatives: TextureDerivatives::default(),
            other_mode: OtherMode::default(),
            convert: ConvertState::default(),
            min_level: 0,
            require_texel1: false,
        },
    ).unwrap();
    assert_eq!(texel1, texel0);
    assert_eq!(fraction, 0.0);
}


#[test]
fn missing_lod_selected_tile_is_refused_by_index() {
    let tile0 = checker_2x2(true);
    let mut tiles = std::array::from_fn(|_| None);
    tiles[0] = Some(tile0.clone());
    let texture = tile0.with_lod_snapshot(tiles, 0, 2);
    let high = (OtherMode::default().raw_high() & !(1 << 16)) | (1 << 16);
    let result = texture.sample_rdp_pair(
        None,
        TextureSampleRequest {
            s: 0.0,
            t: 0.0,
            derivatives: TextureDerivatives {
                dsdx: 2.5,
                ..TextureDerivatives::default()
            },
            other_mode: OtherMode::from_raw(high, 0, 0),
            convert: ConvertState::default(),
            min_level: 0,
            require_texel1: false,
        },
    );
    assert_eq!(
        refusal(result),
        "RDP LOD selected tile 1 without a decoded G_LOADBLOCK/G_LOADTILE image"
    );
}


#[test]
fn texture_and_primitive_commands_retain_lod_limits() {
    let mut rdram = vec![0u8; 0x1020];
    wr_cmd(
        &mut rdram,
        0x1000,
        ((G_TEXTURE as u32) << 24) | (5 << 11) | (3 << 8) | 2,
        0xffff_ffff,
    );
    wr_cmd(
        &mut rdram,
        0x1008,
        ((G_SETPRIMCOLOR as u32) << 24) | (0x80 << 8) | 0x40,
        0x0102_0304,
    );
    wr_cmd(&mut rdram, 0x1010, (G_ENDDL as u32) << 24, 0);

    let state = decode_display_list_f3dex2_state(&rdram, 0x1000).unwrap();
    assert!(state.tex.tex_enabled);
    assert_eq!((state.tex.tex_tile, state.tex.tex_max_level), (3, 5));
    assert_eq!(state.combiner.min_lod_level, 0x80);
    assert_eq!(state.combiner.prim_lod_fraction, 0x40);
}


#[test]
fn texture_samples_the_right_texel() {
    let tex = checker_2x2(true);
    // Each integer texel coordinate lands on its own texel (nearest).
    assert_eq!(tex.sample(0.0, 0.0).unwrap(), [255, 0, 0, 255]); // TL red
    assert_eq!(tex.sample(1.0, 0.0).unwrap(), [0, 255, 0, 255]); // TR green
    assert_eq!(tex.sample(0.0, 1.0).unwrap(), [0, 0, 255, 255]); // BL blue
    assert_eq!(tex.sample(1.0, 1.0).unwrap(), [255, 255, 255, 255]); // BR white

    // Fractional coords floor to the containing texel.
    assert_eq!(tex.sample(0.9, 0.1).unwrap(), [255, 0, 0, 255]); // floor -> (0,0) red
}


#[test]
fn texture_sample_floor_addressing() {
    let tex = checker_2x2(true);
    // (1.5, 0.9) floors to (1, 0) = green.
    assert_eq!(tex.sample(1.5, 0.9).unwrap(), [0, 255, 0, 255]);
    // (0.2, 1.7) floors to (0, 1) = blue.
    assert_eq!(tex.sample(0.2, 1.7).unwrap(), [0, 0, 255, 255]);
}


#[test]
fn texture_filter_matches_public_point_average_and_triangular_rules() {
    let texture = Texture {
        format: 0,
        size: 2,
        width: 2,
        height: 2,
        texels: std::rc::Rc::new(vec![
            0, 0, 0, 0, // c00
            100, 100, 100, 100, // c10
            200, 200, 200, 200, // c01
            255, 255, 255, 255, // c11
        ]),
        clamp_s: true,
        clamp_t: true,
        mirror_s: false,
        mirror_t: false,
        mask_s: 0,
        mask_t: 0,
        shift_s: 0,
        shift_t: 0,
        origin_s: 0.0,
        origin_t: 0.0,
        tmem: None,
        lod: None,
    };

    assert_eq!(
        texture.sample_filtered(0.75, 0.75, TextureFilter::Point).unwrap(),
        [0; 4]
    );
    assert_eq!(
        texture.sample_filtered(0.5, 0.5, TextureFilter::Average).unwrap(),
        [139; 4]
    );
    assert_eq!(
        texture.sample_filtered(0.25, 0.25, TextureFilter::Bilinear).unwrap(),
        [75; 4],
        "upper triangle must interpolate c00/c10/c01"
    );
    assert_eq!(
        texture.sample_filtered(0.75, 0.75, TextureFilter::Bilinear).unwrap(),
        [203; 4],
        "lower triangle must interpolate c11/c01/c10"
    );
}


#[test]
fn texture_s10_5_coordinate_sweep_covers_every_grid_value_and_tile_shift() {
    for raw in i16::MIN..=i16::MAX {
        let coordinate = TextureCoordinateS10_5::from_texels_bounded(f32::from(raw) / 32.0).unwrap();
        assert_eq!(coordinate.0, raw);
        assert_eq!(coordinate.shifted(0).texel(), i64::from(raw).div_euclid(32));
        assert_eq!(
            coordinate.shifted(0).fraction(),
            i64::from(raw).rem_euclid(32)
        );
        for encoded in 0..=15 {
            let expected = match encoded {
                0 => i64::from(raw),
                1..=10 => i64::from(raw) >> encoded,
                11..=15 => i64::from(raw) * (1_i64 << (16 - encoded)),
                _ => unreachable!(),
            };
            assert_eq!(
                coordinate.shifted(encoded).0,
                expected,
                "raw={raw} shift={encoded}"
            );
        }
    }

    // A non-finite coordinate has no valid register value and is refused.
    assert_eq!(
        refusal(TextureCoordinateS10_5::from_texels_bounded(f32::NAN)),
        "non-finite coordinate reached RDP texture sampler"
    );
    // Finite coordinates outside the nominal -1024..+1023.99 window do NOT
    // trap: the hardware coordinate register is fixed-width and overflows
    // modularly (wrapped/tiled surfaces address beyond the window every
    // frame), with the per-tile clamp/mirror/wrap addressing resolving the
    // final texel. Verify the modular wrap into the S10.5 register width.
    // 1024.0 texels == 0x8000 in S10.5 -> wraps to i16::MIN.
    assert_eq!(
        TextureCoordinateS10_5::from_texels_bounded(1024.0).unwrap().0,
        i16::MIN
    );
    // Just below -1024 wraps one 1/32-texel cell down from i16::MIN, i.e.
    // to i16::MAX.
    assert_eq!(
        TextureCoordinateS10_5::from_texels_bounded(-1024.0 - 1.0 / 32.0).unwrap().0,
        i16::MAX
    );
    // The window endpoints themselves are exact and unchanged.
    assert_eq!(
        TextureCoordinateS10_5::from_texels_bounded(-1024.0).unwrap().0,
        i16::MIN
    );
    assert_eq!(
        TextureCoordinateS10_5::from_texels_bounded(1024.0 - 1.0 / 32.0).unwrap().0,
        i16::MAX
    );
}


#[test]
fn texture_fixed_s10_5_filter_sweeps_both_triangle_halves_without_float_drift() {
    let mut lower_half = 0usize;
    let mut upper_half = 0usize;
    for seed in 0..=255u16 {
        let values = [
            seed as u8,
            seed.wrapping_mul(73).wrapping_add(19) as u8,
            seed.wrapping_mul(151).wrapping_add(41) as u8,
            seed.wrapping_mul(211).wrapping_add(97) as u8,
        ];
        let samples = values.map(|value| [value; 4]);
        for sf in 0..32i64 {
            for tf in 0..32i64 {
                let [c00, c10, c01, c11] = values.map(f32::from);
                let sf_float = sf as f32 / 32.0;
                let tf_float = tf as f32 / 32.0;
                let expected = if sf + tf <= 32 {
                    lower_half += 1;
                    c00 + sf_float * (c10 - c00) + tf_float * (c01 - c00)
                } else {
                    upper_half += 1;
                    c11 + (1.0 - sf_float) * (c01 - c11) + (1.0 - tf_float) * (c10 - c11)
                }
                .round()
                .clamp(0.0, 255.0) as u8;
                assert_eq!(
                    filter_three_nearest_s10_5(sf, tf, |x, y| Ok(samples[(2 * y + x) as usize]))
                        .unwrap(),
                    [expected; 4],
                    "seed={seed} sf={sf}/32 tf={tf}/32"
                );
            }
        }
    }
    assert_eq!((lower_half, upper_half), (143_104, 119_040));
}


#[test]
fn texture_fixed_s10_5_negative_half_texel_observes_wrap_mirror_and_clamp_boundaries() {
    let mut texture = indexed_texture(4);
    texture.mask_s = 2;
    texture.clamp_s = false;
    texture.texels = std::rc::Rc::new(
        [0u8, 64, 128, 255]
            .into_iter()
            .flat_map(|value| [value; 4])
            .collect(),
    );

    assert_eq!(texture.sample(-1.0 / 32.0, 0.0).unwrap(), [255; 4]);
    assert_eq!(
        texture.sample_filtered(1.0 / 64.0, 0.0, TextureFilter::Bilinear).unwrap(),
        [0; 4],
        "bounded host conversion floors a positive sub-grid fraction to S10.5 zero"
    );
    assert_eq!(
        texture.sample_filtered(-1.0 / 64.0, 0.0, TextureFilter::Bilinear).unwrap(),
        [8; 4],
        "bounded host conversion floors a negative sub-grid fraction to -1/32"
    );
    assert_eq!(
        texture.sample_filtered(-0.5, 0.0, TextureFilter::Bilinear).unwrap(),
        [128; 4],
        "wrapped -1/2 selects texels 3 and 0 at equal S10.5 weights"
    );
    texture.mirror_s = true;
    assert_eq!(texture.sample(-1.0 / 32.0, 0.0).unwrap(), [0; 4]);
    texture.clamp_s = true;
    assert_eq!(
        texture.sample_filtered(-0.5, 0.0, TextureFilter::Bilinear).unwrap(),
        [0; 4]
    );

    for raw in -96..=96i16 {
        let coordinate = TextureCoordinateS10_5(raw);
        for shift in 0..=15 {
            let shifted = coordinate.shifted(shift).texel();
            for mask in 0..=15 {
                for clamp in [false, true] {
                    for mirror in [false, true] {
                        let clamped = if mask == 0 || clamp {
                            shifted.clamp(0, 36)
                        } else {
                            shifted
                        };
                        let expected = if mask == 0 {
                            clamped as u32
                        } else {
                            let low_mask = (1_i64 << mask) - 1;
                            if mirror && clamped & (1_i64 << mask) != 0 {
                                ((!clamped) & low_mask) as u32
                            } else {
                                (clamped & low_mask) as u32
                            }
                        };
                        assert_eq!(
                            texture_axis_address(
                                shifted,
                                37,
                                clamp,
                                mirror,
                                mask,
                                TextureAddressMode::Programmed,
                            ),
                            expected,
                            "raw={raw} shift={shift} mask={mask} clamp={clamp} mirror={mirror}"
                        );
                    }
                }
            }
        }
    }
}


#[test]
fn texture_shift_precedes_fractional_tile_origin_subtraction() {
    let mut texture = indexed_texture(8);
    texture.clamp_s = true;
    texture.origin_s = 0.5;

    texture.shift_s = 1;
    assert_eq!(
        texture.sample(6.5, 0.0).unwrap()[0],
        2,
        "right shift first gives 6.5/2-0.5=2.75; subtract-first would select 3"
    );

    texture.shift_s = 15;
    assert_eq!(
        texture.sample(1.25, 0.0).unwrap()[0],
        2,
        "left shift first gives 1.25*2-0.5=2; subtract-first would select 1"
    );
}


#[test]
fn texture_clamp_vs_wrap_addressing() {
    let clamp = checker_2x2(true);
    // Out-of-range clamps to the edge texel.
    assert_eq!(clamp.sample(5.0, 0.0).unwrap(), [0, 255, 0, 255]); // clamp to x=1 green
    assert_eq!(clamp.sample(-3.0, 1.0).unwrap(), [0, 0, 255, 255]); // clamp to x=0 blue

    let wrap = checker_2x2(false);
    // Wrap repeats: s=2 -> texel 0, s=3 -> texel 1, s=-1 -> texel 1.
    assert_eq!(wrap.sample(2.0, 0.0).unwrap(), [255, 0, 0, 255]); // (0,0) red
    assert_eq!(wrap.sample(3.0, 0.0).unwrap(), [0, 255, 0, 255]); // (1,0) green
    assert_eq!(wrap.sample(-1.0, 0.0).unwrap(), [0, 255, 0, 255]); // wraps to (1,0)
}


#[test]
fn copy_clamp_axis_sweep_matches_public_bypass_then_wrap_mirror_equation() {
    const DIMENSION: u32 = 37;
    for mode in [TextureAddressMode::Programmed, TextureAddressMode::Copy] {
        for mask in 0..=15u8 {
            for clamp in [false, true] {
                for mirror in [false, true] {
                    for input in -1024..=1023i64 {
                        let clamps =
                            mode == TextureAddressMode::Programmed && (mask == 0 || clamp);
                        let coordinate = if clamps {
                            input.clamp(0, i64::from(DIMENSION) - 1)
                        } else {
                            input
                        };
                        let expected = if mask == 0 {
                            coordinate as u32
                        } else {
                            let low_mask = (1_i64 << mask) - 1;
                            if mirror && coordinate & (1_i64 << mask) != 0 {
                                ((!coordinate) & low_mask) as u32
                            } else {
                                (coordinate & low_mask) as u32
                            }
                        };
                        assert_eq!(
                            texture_axis_address(input, DIMENSION, clamp, mirror, mask, mode,),
                            expected,
                            "mode={mode:?} coordinate={input} mask={mask} clamp={clamp} mirror={mirror}"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(
        texture_axis_address(99, 0, true, true, 15, TextureAddressMode::Copy),
        0
    );
}


#[test]
fn texture_mask_mirror_and_clamp_follow_public_coordinate_sequences() {
    let mut texture = indexed_texture(4);
    texture.mask_s = 2;
    assert_eq!(
        (0..8)
            .map(|s| texture.sample(s as f32, 0.0).unwrap()[0])
            .collect::<Vec<_>>(),
        [0, 1, 2, 3, 0, 1, 2, 3]
    );

    texture.mirror_s = true;
    assert_eq!(
        (0..8)
            .map(|s| texture.sample(s as f32, 0.0).unwrap()[0])
            .collect::<Vec<_>>(),
        [0, 1, 2, 3, 3, 2, 1, 0],
        "Programming Manual Chapter 13 mask=2 mirror sequence"
    );

    let mut clamp_after_one_mirror = indexed_texture(12);
    clamp_after_one_mirror.mask_s = 2;
    clamp_after_one_mirror.mirror_s = true;
    clamp_after_one_mirror.clamp_s = true;
    assert_eq!(
        (8..16)
            .map(|s| clamp_after_one_mirror.sample(s as f32, 0.0).unwrap()[0])
            .collect::<Vec<_>>(),
        [0, 1, 2, 3, 3, 3, 3, 3],
        "clamp must freeze the input at SH before mirror/mask addressing"
    );
}


#[test]
fn texture_shift_decodes_public_right_and_left_ranges() {
    let mut texture = indexed_texture(64);
    texture.clamp_s = true;
    texture.shift_s = 1;
    assert_eq!(texture.sample(6.0, 0.0).unwrap()[0], 3);
    texture.shift_s = 11;
    assert_eq!(texture.sample(1.0, 0.0).unwrap()[0], 32);
    texture.shift_s = 15;
    assert_eq!(texture.sample(3.0, 0.0).unwrap()[0], 6);
}


#[test]
fn set_tile_retains_all_public_address_fields_and_existing_extent() {
    let mut tile = Tile {
        uls: 4,
        ult: 8,
        lrs: 12,
        lrt: 16,
        ..Default::default()
    };
    let w0 = (G_IM_FMT_CI as u32) << 21 | (G_IM_SIZ_8B as u32) << 19 | 0x155 << 9 | 0x12a;
    let w1 = 7 << 24 | 9 << 20 | 3 << 18 | 5 << 14 | 12 << 10 | 1 << 8 | 4 << 4 | 15;
    apply_set_tile(&mut tile, w0, w1);

    assert_eq!(tile.fmt, G_IM_FMT_CI);
    assert_eq!(tile.siz, G_IM_SIZ_8B);
    assert_eq!(tile.line, 0x155);
    assert_eq!(tile.tmem, 0x12a);
    assert_eq!(tile.palette, 9);
    assert!(tile.clamp_t && tile.mirror_t);
    assert!(!tile.clamp_s && tile.mirror_s);
    assert_eq!((tile.mask_s, tile.mask_t), (4, 5));
    assert_eq!((tile.shift_s, tile.shift_t), (15, 12));
    assert_eq!((tile.uls, tile.ult, tile.lrs, tile.lrt), (4, 8, 12, 16));
}


#[test]
fn rgba5551_expands_high_bits() {
    // Pure red (R5=0x1F) -> R8=0xFF; alpha bit set -> 0xFF.
    assert_eq!(rgba5551_to_rgba8888(0xF801), [255, 0, 0, 255]);
    // Pure green (G5=0x1F at bits 6..10).
    assert_eq!(rgba5551_to_rgba8888(0x07C1), [0, 255, 0, 255]);
    // Black, alpha 0.
    assert_eq!(rgba5551_to_rgba8888(0x0000), [0, 0, 0, 0]);
}


#[test]
fn color_image_layout_classifies_exactly_the_public_memory_interfaces() {
    let image = |format, size| ColorImage {
        format,
        size,
        width: 1,
        address: 0,
    };
    assert_eq!(
        image(ColorImage::CI_FORMAT, ColorImage::BITS_8).layout(),
        Some(ColorImageLayout::Index8)
    );
    assert_eq!(
        image(4, ColorImage::BITS_8).layout(),
        Some(ColorImageLayout::Index8),
        "the public 8-bit memory interface is selected by size"
    );
    assert_eq!(
        image(ColorImage::RGBA_FORMAT, ColorImage::BITS_16).layout(),
        Some(ColorImageLayout::Rgba16)
    );
    assert_eq!(
        image(ColorImage::RGBA_FORMAT, ColorImage::BITS_32).layout(),
        Some(ColorImageLayout::Rgba32)
    );
    for (format, size) in [(1, 2), (2, 2), (3, 3), (0, 0)] {
        assert_eq!(
            image(format, size).layout(),
            None,
            "format={format} size={size}"
        );
    }
}


#[test]
fn color_image_transition_matrix_admits_every_public_pair() {
    let image = |layout| ColorImage {
        format: match layout {
            ColorImageLayout::Index8 => ColorImage::CI_FORMAT,
            ColorImageLayout::Rgba16 | ColorImageLayout::Rgba32 => ColorImage::RGBA_FORMAT,
        },
        size: match layout {
            ColorImageLayout::Index8 => ColorImage::BITS_8,
            ColorImageLayout::Rgba16 => ColorImage::BITS_16,
            ColorImageLayout::Rgba32 => ColorImage::BITS_32,
        },
        width: 4,
        address: 0,
    };

    for from in ColorImageLayout::ALL {
        for to in ColorImageLayout::ALL {
            assert_eq!(
                image(from).transition_to(image(to)).unwrap(),
                ColorImageLayoutTransition { from, to }
            );
        }
    }
}


#[test]
fn color_image_transition_refuses_an_unsupported_destination() {
    let result = ColorImage {
        format: ColorImage::RGBA_FORMAT,
        size: ColorImage::BITS_16,
        width: 1,
        address: 0,
    }
    .transition_to(ColorImage {
        format: ColorImage::CI_FORMAT,
        size: ColorImage::BITS_16,
        width: 1,
        address: 0,
    });
    assert_eq!(
        refusal(result),
        "unsupported destination color-image layout: format=2 size=2"
    );
}


#[test]
fn load_tlut_count_uses_all_ten_wire_bits() {
    // Public gbi.h encodes `count - 1` directly, without quarter-texel
    // scaling. Discarding the low two bits turns the normal 256-entry CI8
    // palette into 64 entries.
    assert_eq!(load_tlut_span(0, 255 << 14, 1).unwrap(), (0, 256));
    assert_eq!(load_tlut_span(0, 1023 << 14, 1).unwrap(), (0, 1024));
    assert_eq!(load_tlut_span(0, 15 << 14, 1).unwrap(), (0, 16));
    assert_eq!(load_tlut_span(568 << 14, 583 << 14, 1).unwrap(), (568, 16));
    assert_eq!(load_tlut_span(1023 << 14, 1023 << 14, 1).unwrap(), (1023, 1));
    assert_eq!(load_tlut_span(3 << 14 | 5 << 2, 18 << 14 | 5 << 2, 13).unwrap(), (68, 16));
}

#[test]
fn load_tlut_rejects_an_inverted_palette() {
    let error = load_tlut_span(5 << 14, 4 << 14, 1).unwrap_err();
    assert!(error.to_string().contains("G_LOADTLUT reversed S span"));
}


#[test]
fn tmem_storage_matches_public_odd_row_and_rgba32_bank_layouts() {
    let mut storage = Tmem::default();
    let rgba16 = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(rgba16, 0, 0, false, G_IM_SIZ_16B, 0x1122);
    storage.write_texel(rgba16, 0, 1, true, G_IM_SIZ_16B, 0x3344);
    assert_eq!(&storage.bytes[0..2], &[0x11, 0x22]);
    // Row 1 logical byte 8 is exchanged into the upper 32-bit long.
    assert_eq!(&storage.bytes[12..14], &[0x33, 0x44]);
    assert_eq!(storage.read_texel(rgba16, 0, 0, G_IM_SIZ_16B).unwrap(), 0x1122);
    assert_eq!(storage.read_texel(rgba16, 0, 1, G_IM_SIZ_16B).unwrap(), 0x3344);

    let mut storage = Tmem::default();
    let rgba32 = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(rgba32, 0, 0, false, G_IM_SIZ_32B, 0x1122_3344);
    storage.write_texel(rgba32, 0, 1, true, G_IM_SIZ_32B, 0x5566_7788);
    assert_eq!(&storage.bytes[0..2], &[0x11, 0x22]);
    assert_eq!(
        &storage.bytes[TMEM_HALF_BYTES..TMEM_HALF_BYTES + 2],
        &[0x33, 0x44]
    );
    assert_eq!(&storage.bytes[12..14], &[0x55, 0x66]);
    assert_eq!(
        &storage.bytes[TMEM_HALF_BYTES + 12..TMEM_HALF_BYTES + 14],
        &[0x77, 0x88]
    );
    assert_eq!(storage.read_texel(rgba32, 0, 0, G_IM_SIZ_32B).unwrap(), 0x1122_3344);
    assert_eq!(storage.read_texel(rgba32, 0, 1, G_IM_SIZ_32B).unwrap(), 0x5566_7788);

    let mut storage = Tmem::default();
    let i4 = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_4B,
        line: 1,
        ..Default::default()
    };
    for x in 0..16 {
        storage.write_texel(i4, x, 1, true, G_IM_SIZ_4B, x as u32);
    }
    // On an odd row, texels 0..7 occupy the second 32-bit long and
    // texels 8..15 occupy the first, as in Manual Figure 13.8.3.
    assert_eq!(&storage.bytes[8..12], &[0x89, 0xab, 0xcd, 0xef]);
    assert_eq!(&storage.bytes[12..16], &[0x01, 0x23, 0x45, 0x67]);
}


// The read_byte diagnostic context is a lazy `FnOnce() -> String`, so on a
// valid TMEM read (the per-texel hot path) the context is never formatted.
#[test]
fn read_byte_context_closure_is_not_evaluated_on_a_valid_read() {
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    // Initialize the byte so the read is valid.
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_16B, 0x1122);
    let evaluated = std::cell::Cell::new(false);
    let byte = storage.read_byte(0, false, 0xff, || {
        evaluated.set(true);
        "should-not-be-built".to_string()
    }).unwrap();
    assert_eq!(byte, 0x11);
    assert!(
        !evaluated.get(),
        "diagnostic context must not be formatted on a valid read"
    );
}


#[test]
fn lazy_context_preserves_exact_uninitialized_read_diagnostics() {
    let storage = Tmem::default();
    assert_eq!(
        refusal(storage.read_byte(0, false, 0xff, || "diag-marker-42".to_owned())),
        "diag-marker-42 reads uninitialized TMEM bits at byte 0x000: 0x00 of 0xff loaded"
    );

    let tile = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    assert_eq!(
        refusal(storage.read_texel(tile, 3, 0, G_IM_SIZ_16B)),
        "tile at TMEM word 0 texel (3, 0) reads uninitialized TMEM bits at byte 0x006: 0x00 of 0xff loaded"
    );
    assert_eq!(
        refusal(storage.read_tlut(7, 2)),
        "TLUT index 7 reads uninitialized TMEM bits at byte 0x838: 0x00 of 0xff loaded"
    );

    let yuv = TmemTexture::new(
        std::rc::Rc::new(Tmem::default()),
        Tile {
            fmt: G_IM_FMT_YUV,
            siz: G_IM_SIZ_16B,
            line: 1,
            tmem: 3,
            ..Default::default()
        },
        0,
    );
    assert_eq!(
        refusal(yuv.sample(2, 4)),
        "YUV tile at TMEM word 3 texel (2, 4) reads uninitialized TMEM bits at byte 0x03a: 0x00 of 0xff loaded"
    );
}


#[test]
fn lazy_context_preserves_all_read_texel_values() {
    let mut storage = Tmem::default();
    let i4 = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_4B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(i4, 0, 0, false, G_IM_SIZ_4B, 0x0a);
    storage.write_texel(i4, 1, 0, false, G_IM_SIZ_4B, 0x05);
    assert_eq!(storage.read_texel(i4, 0, 0, G_IM_SIZ_4B).unwrap(), 0x0a);
    assert_eq!(storage.read_texel(i4, 1, 0, G_IM_SIZ_4B).unwrap(), 0x05);

    let mut storage = Tmem::default();
    let i8 = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_8B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(i8, 0, 0, false, G_IM_SIZ_8B, 0xab);
    assert_eq!(storage.read_texel(i8, 0, 0, G_IM_SIZ_8B).unwrap(), 0xab);

    let mut storage = Tmem::default();
    let rgba16 = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(rgba16, 0, 0, false, G_IM_SIZ_16B, 0xBEEF);
    storage.write_texel(rgba16, 1, 0, false, G_IM_SIZ_16B, 0xF00D);
    assert_eq!(storage.read_texel(rgba16, 0, 0, G_IM_SIZ_16B).unwrap(), 0xBEEF);
    assert_eq!(storage.read_texel(rgba16, 1, 0, G_IM_SIZ_16B).unwrap(), 0xF00D);

    let mut storage = Tmem::default();
    let rgba32 = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(rgba32, 0, 0, false, G_IM_SIZ_32B, 0x0123_4567);
    assert_eq!(storage.read_texel(rgba32, 0, 0, G_IM_SIZ_32B).unwrap(), 0x0123_4567);
}


#[test]
fn yuv_tmem_splits_chroma_low_and_luma_high() {
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_YUV,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    storage.write_yuv_pair(tile, 0, 0, false, [0x10, 0x20, 0x30, 0x40]).unwrap();
    assert_eq!(&storage.bytes[0..2], &[0x20, 0x40]);
    assert_eq!(
        &storage.bytes[TMEM_HALF_BYTES..TMEM_HALF_BYTES + 2],
        &[0x10, 0x30]
    );
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 0);
    assert_eq!(texture.sample(0, 0).unwrap(), [0x10, 0x20, 0x40, 255]);
    assert_eq!(texture.sample(1, 0).unwrap(), [0x30, 0x20, 0x40, 255]);
}

#[test]
fn load_and_render_tiles_share_snapshotted_tmem_beyond_extent() {
    let base = 0x100usize;
    let source = [0xf801u16, 0x07c1, 0x003f, 0xffff];
    let mut rdram = vec![0; base + 16];
    for (index, value) in source.into_iter().enumerate() {
        let [hi, lo] = value.to_be_bytes();
        wr_u8(&mut rdram, base + index * 2, hi);
        wr_u8(&mut rdram, base + index * 2 + 1, lo);
    }
    let mut tex = TexState {
        timg_addr: base as u32,
        timg_fmt: G_IM_FMT_RGBA,
        timg_siz: G_IM_SIZ_16B,
        timg_width: 4,
        ..Default::default()
    };
    tex.tiles[7] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        ..Default::default()
    };
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        7,
        u32::from(G_LOADBLOCK) << 24,
        (7 << 24) | (3 << 12),
    )
    .unwrap();
    // A separate render tile reinterprets the same TMEM word. Its active
    // clamp extent is only two texels, but mask=2 deliberately addresses
    // all four loaded texels.
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        mask_s: 2,
        lrs: 4,
        ..Default::default()
    };
    let texture = bind_texture_set(&tex, 0, 0, 0).expect("render tile must bind TMEM");
    assert_eq!(texture.sample(0.0, 0.0).unwrap(), [255, 0, 0, 255]);
    assert_eq!(texture.sample(3.0, 0.0).unwrap(), [255, 255, 255, 255]);

    std::rc::Rc::make_mut(&mut tex.tmem).write_texel(
        tex.tiles[0],
        0,
        0,
        false,
        G_IM_SIZ_16B,
        0x003f,
    );
    assert_eq!(
        texture.sample(0.0, 0.0).unwrap(),
        [255, 0, 0, 255],
        "a later TMEM load must not mutate an emitted primitive"
    );
    let reloaded = bind_texture_set(&tex, 0, 0, 0).expect("reloaded tile must bind");
    assert_eq!(reloaded.sample(0.0, 0.0).unwrap(), [0, 0, 255, 255]);
}


#[test]
fn wrapped_tile_accepts_an_origin_above_its_unused_clamp_bound() {
    let mut tex = TexState::default();
    tex.tiles[1] = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_8B,
        line: 1,
        mask_t: 5,
        ult: 0x0ffd,
        lrt: 0,
        ..Default::default()
    };
    // Odd-row exchange follows the tile-relative row, not ult, so row 0 is
    // even whatever the origin.
    std::rc::Rc::make_mut(&mut tex.tmem).write_texel(
        tex.tiles[1],
        0,
        0,
        false,
        G_IM_SIZ_8B,
        0x7f,
    );

    let texture = texture_for_tile(&tex, 1, 0, &tex.tmem)
        .expect("wrap mask, not unused clamp bounds, defines tile validity");
    assert_eq!(texture.height, 32);
    assert_eq!(texture.sample(0.0, 0.0).unwrap(), [0x7f; 4]);
}


#[test]
fn texel1_gap_reversed_clamp_extent_is_invalid_without_eager_unsigned_subtraction() {
    let mut tex = TexState::default();
    tex.tiles[1] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        clamp_s: true,
        uls: 4,
        lrs: 0,
        ..Default::default()
    };
    std::rc::Rc::make_mut(&mut tex.tmem).write_texel(
        tex.tiles[1],
        0,
        0,
        false,
        G_IM_SIZ_16B,
        0xf801,
    );

    assert!(
        texture_for_tile(&tex, 1, 0, &tex.tmem).is_none(),
        "a reversed clamped extent is not a bindable tile"
    );
}


#[test]
fn ci4_samples_quadricated_tlut_at_palette_bank_address() {
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_CI,
        siz: G_IM_SIZ_4B,
        palette: 2,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_4B, 1);
    storage.write_tlut(256, 0x21, 0xf801).unwrap();
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 2);
    assert_eq!(texture.sample(0, 0).unwrap(), [255, 0, 0, 255]);
}


#[test]
fn i16_uses_both_bytes_without_a_tlut_and_the_high_index_with_one() {
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_16B,
        palette: 0xf,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_16B, 0x12f0);
    storage.write_tlut(256, 0x12, 0xf801).unwrap();
    let storage = std::rc::Rc::new(storage);
    let indexed = TmemTexture::new(storage.clone(), tile, 2);
    assert_eq!(indexed.sample(0, 0).unwrap(), [255, 0, 0, 255]);
    let direct = TmemTexture::new(storage, tile, 0);
    assert_eq!(direct.sample(0, 0).unwrap(), [0x12, 0xf0, 0x12, 0xf0]);
}


#[test]
fn tlut_disabled_ci16_samples_its_two_bytes_as_iaia() {
    // Expected bytes are the texel's own two bytes in RT64 `sampleTMEMI16`
    // / paraLLEl-RDP `.xyxy` order, placed by hand.
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_CI,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_16B, 0x12f0);
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 0);
    assert_eq!(texture.sample(0, 0).unwrap(), [0x12, 0xf0, 0x12, 0xf0]);
}


#[test]
fn tlut_mode_palettizes_eight_bit_texels_regardless_of_tile_format() {
    // EN_TLUT is a pipeline mode, not a tile-format property: WM2000's
    // title scene draws its full-screen CI8 logo image through a render
    // tile DECLARED IA8 with G_TT_RGBA16 enabled, and hardware still
    // palettizes every 8-bit texel through high TMEM. A previous
    // revision keyed the TLUT lookup on the tile's CI format and decoded
    // these texels as literal IA8 -- wrong colors, wrong alpha.
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_IA,
        siz: G_IM_SIZ_8B,
        line: 9,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_8B, 0x42);
    storage.write_tlut(256, 0x42, 0xf801).unwrap();
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 2);
    assert_eq!(texture.sample(0, 0).unwrap(), [255, 0, 0, 255]);
}


#[test]
fn tlut_mode_palettizes_sixteen_bit_texels_through_the_high_byte() {
    // Measured on WM2000: at gfx task #6146 of the attract loop the game
    // rasterizes a shade+texture triangle whose primitive tile is
    // `fmt: 0 (RGBA), siz: 2 (16b), line: 9, tmem: 0, palette: 0` while
    // OtherMode still latches `G_TT_RGBA16` (texture_lut == 2) from the
    // preceding palettized work. The reference renderer refused that
    // combination outright; hardware does not.
    //
    // n64brew's RDP pipeline page: "If tlut_en is set in othermodes the
    // final texel will be sourced from a palette and the tile format is
    // ignored ... the tile size is otherwise ignored." Size therefore
    // selects only which byte becomes the index. RT64's `sampleTMEM`
    // (`shaders/TextureDecoder.hlsli:174-188`) and paraLLEl-RDP's
    // `sample_texel_ci32_tlut` (`shaders/texture.h:201-216`) independently
    // agree that byte is the one at the unincremented address -- the high
    // byte of the big-endian 16-bit texel.
    //
    // The texel below is 0x42FF. Only 0x42 may reach the palette; a
    // decoder that took the low byte would look up 0xFF, and one that took
    // the whole 16-bit word would index out of the 256-entry TLUT and trip
    // `tlut_color`'s assert. Both wrong answers are distinguishable here
    // because the two bytes differ and only 0x42 is populated.
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 9,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_16B, 0x42ff);
    storage.write_tlut(256, 0x42, 0xf801).unwrap();
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 2);
    assert_eq!(texture.sample(0, 0).unwrap(), [255, 0, 0, 255]);
}

#[test]
fn tlut_mode_sixteen_bit_ignores_the_low_byte_and_the_declared_format() {
    // The companion to the test above, separating the two claims it makes
    // jointly. Every tile format sampling the same 16-bit texel must
    // produce the same palette color -- the format really is ignored --
    // and swapping ONLY the low byte must not change it. Written as two
    // sweeps rather than one case so a decoder that happened to be right
    // for RGBA but wrong for CI cannot pass.
    for fmt in [G_IM_FMT_RGBA, G_IM_FMT_CI, G_IM_FMT_IA, G_IM_FMT_I] {
        for low in [0x00u16, 0x7f, 0xff] {
            let mut storage = Tmem::default();
            let tile = Tile {
                fmt,
                siz: G_IM_SIZ_16B,
                line: 9,
                ..Default::default()
            };
            storage.write_texel(tile, 0, 0, false, G_IM_SIZ_16B, 0x4200 | u32::from(low));
            storage.write_tlut(256, 0x42, 0xf801).unwrap();
            let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 2);
            assert_eq!(
                texture.sample(0, 0).unwrap(),
                [255, 0, 0, 255],
                "fmt {fmt} with low byte {low:#04x} must palettize through index 0x42"
            );
        }
    }
}

#[test]
fn tlut_mode_sixteen_bit_honors_the_ia16_palette_mode() {
    // The index selection is orthogonal to how the fetched entry decodes.
    // `texture_lut == 3` is `G_TT_IA16`, so the same 0x42 index must come
    // back through `ia16_to_rgba8888` rather than RGBA5551.
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 9,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_16B, 0x42ff);
    storage.write_tlut(256, 0x42, 0x807f).unwrap();
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 3);
    assert_eq!(texture.sample(0, 0).unwrap(), [0x80, 0x80, 0x80, 0x7f]);
}

#[test]
fn tlut_mode_still_refuses_thirty_two_bit_texels() {
    // The 32-bit index byte would have to be re-derived against the RGBA32
    // low/high bank split, and no title in this corpus reaches it. The
    // refusal stays loud rather than being widened on the 16-bit
    // precedent -- a wrong texel here would silently corrupt every
    // downstream measurement.
    let mut storage = Tmem::default();
    let tile = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: 9,
        ..Default::default()
    };
    storage.write_texel(tile, 0, 0, false, G_IM_SIZ_32B, 0x42ff_1234);
    storage.write_tlut(256, 0x42, 0xf801).unwrap();
    let texture = TmemTexture::new(std::rc::Rc::new(storage), tile, 2);
    let result = texture.sample(0, 0);
    assert_eq!(
        refusal(result),
        "texture-LUT sampling of a 0-coded 3b tile at TMEM word 0 is unsupported"
    );
}

#[test]
fn load_tile_uses_settimg_stride_and_tile_coordinate_origin() {
    // A synthetic 4x2 CI8 source. Load the rightmost two texels of row 1
    // as a 2x1 tile whose render coordinates begin at (2, 1).
    let base = 0x100usize;
    let mut rdram = vec![0u8; base + 12];
    for (i, index) in (0u8..8).enumerate() {
        wr_u8(&mut rdram, base + i, index);
    }
    let mut tlut = vec![[0, 0, 0, 255]; 8];
    tlut[6] = [60, 61, 62, 255];
    tlut[7] = [70, 71, 72, 255];
    let mut tex = TexState {
        timg_addr: base as u32,
        timg_width: 4,
        tlut,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_CI,
        siz: G_IM_SIZ_8B,
        uls: 2 * 4,
        ult: 4,
        lrs: 3 * 4,
        lrt: 4,
        clamp_s: true,
        clamp_t: true,
        ..Default::default()
    };

    let decoded = decode_current_texture(
        &rdram,
        &tex,
        &[0; 16],
        0,
        TextureLoad::Tile {
            source_x: 2,
            source_y: 1,
        },
    );

    assert_eq!(
        decoded.texels.as_slice(),
        &[60, 61, 62, 255, 70, 71, 72, 255]
    );
    assert_eq!(decoded.sample(2.0, 1.0).unwrap(), [60, 61, 62, 255]);
    assert_eq!(decoded.sample(3.0, 1.0).unwrap(), [70, 71, 72, 255]);
}

#[test]
fn load_tile_preserves_equal_fractional_bounds_as_subtexel_origin() {
    let base = 0x100usize;
    // The load moves a whole 8-texel DMA word from texel 1: bytes 1..=8.
    let mut rdram = vec![0u8; base + 16];
    for (index, value) in [10, 20, 30, 40].into_iter().enumerate() {
        wr_u8(&mut rdram, base + index, value);
    }
    let mut tex = TexState {
        timg_addr: base as u32,
        timg_fmt: G_IM_FMT_I,
        timg_siz: G_IM_SIZ_8B,
        timg_width: 4,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_8B,
        line: 1,
        clamp_s: true,
        clamp_t: true,
        ..Default::default()
    };

    // Load source texels 1..=2 with a quarter-texel S origin and a
    // half-texel T origin. Table 7 retains the fractions in tile state;
    // equal low/high fractions select the same integer source span.
    load_tile_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        (u32::from(G_LOADTILE) << 24) | (5 << 12) | 2,
        (9 << 12) | 2,
    )
    .unwrap();
    let texture = bind_texture_set(&tex, 0, 0, 0).expect("fractional tile must bind");
    assert_eq!(texture.origin_s, 1.25);
    assert_eq!(texture.origin_t, 0.5);
    assert_eq!(texture.sample(1.25, 0.5).unwrap(), [20, 20, 20, 20]);
    assert_eq!(texture.sample(2.25, 0.5).unwrap(), [30, 30, 30, 30]);
}

#[test]
fn load_tile_unequal_fractional_edges_select_integer_span_and_retain_bounds() {
    let mut tex = TexState {
        timg_addr: 0,
        timg_fmt: G_IM_FMT_I,
        timg_siz: G_IM_SIZ_8B,
        timg_width: 1,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_8B,
        line: 1,
        ..Default::default()
    };
    load_tile_into_tmem(
        &[0x7f; 8],
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADTILE) << 24,
        2 << 12,
    )
    .unwrap();
    assert_eq!((tex.tiles[0].uls, tex.tiles[0].lrs), (0, 2));
    let texture = bind_texture_set(&tex, 0, 0, 0).expect("fractional tile must bind");
    assert_eq!(texture.sample(0.0, 0.0).unwrap(), [0x7f; 4]);
}

#[test]
fn load_tile_uses_rgba32_load_tile_for_split_storage() {
    let base = 0x100usize;
    let mut rdram = vec![0u8; base + 12];
    for (index, value) in [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80]
        .into_iter()
        .enumerate()
    {
        wr_u8(&mut rdram, base + index, value);
    }
    let mut tex = TexState {
        timg_addr: base as u32,
        timg_fmt: G_IM_FMT_RGBA,
        timg_siz: G_IM_SIZ_32B,
        timg_width: 2,
        ..Default::default()
    };
    tex.tiles[7] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: 1,
        ..Default::default()
    };
    load_tile_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        7,
        u32::from(G_LOADTILE) << 24,
        (7 << 24) | (4 << 12),
    )
    .unwrap();
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: 1,
        lrs: 4,
        ..Default::default()
    };
    let texture = bind_texture_set(&tex, 0, 0, 0).expect("RGBA32 tile must bind");
    assert_eq!(texture.sample(0.0, 0.0).unwrap(), [0x10, 0x20, 0x30, 0x40]);
    assert_eq!(texture.sample(1.0, 0.0).unwrap(), [0x50, 0x60, 0x70, 0x80]);
}


#[test]
fn load_block_counts_source_sized_texels_with_mismatched_load_tile() {
    // Five 32-bit texels require three DMA words. The second overwrites
    // the first, and the unpaired third includes the sixth texel as padding.
    let mut rdram = [0; 24];
    for i in 0..24 {
        wr_u8(&mut rdram, i, i as u8);
    }
    let mut tex = TexState {
        timg_siz: G_IM_SIZ_32B,
        timg_width: 5,
        ..Default::default()
    };
    tex.tiles[7] = Tile {
        siz: G_IM_SIZ_16B,
        tmem: 511,
        ..Default::default()
    };
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        7,
        u32::from(G_LOADBLOCK) << 24,
        (7 << 24) | (4 << 12) | 0x3ff,
    )
    .unwrap();
    assert_eq!(&tex.tmem.bytes[4088..], &[8, 9, 10, 11, 12, 13, 14, 15]);
    assert_eq!(&tex.tmem.bytes[..8], &[16, 17, 18, 19, 20, 21, 22, 23]);
    assert!(tex.tmem.valid[8..4088].iter().all(|&mask| mask == 0));
    assert_eq!((tex.tiles[7].lrs, tex.tiles[7].lrt), (4, 0x3ff));
}

#[test]
fn rgba32_image_through_sixteen_bit_load_tile_restarts_mirroring_each_row() {
    let mut rdram = [0; 96];
    for i in 0..96 {
        wr_u8(&mut rdram, i, i as u8);
    }
    let mut tex = TexState {
        timg_siz: G_IM_SIZ_32B,
        timg_width: 8,
        ..Default::default()
    };
    tex.tiles[7] = Tile {
        siz: G_IM_SIZ_16B,
        line: 3,
        ..Default::default()
    };
    // S=1..5 at T=1..2. Source rows start at 36 and 68. Each row
    // drops its first word and swaps the two longs only on transfer row 1.
    load_tile_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        7,
        (u32::from(G_LOADTILE) << 24) | (4 << 12) | 4,
        (7 << 24) | (20 << 12) | 8,
    )
    .unwrap();
    assert_eq!(
        &tex.tmem.bytes[..16],
        &[44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59],
    );
    assert_eq!(
        &tex.tmem.bytes[24..40],
        &[80, 81, 82, 83, 76, 77, 78, 79, 88, 89, 90, 91, 84, 85, 86, 87],
    );
    assert_eq!(&tex.tmem.valid[16..24], &[0; 8]);
    assert!(tex.tmem.valid[40..].iter().all(|&mask| mask == 0));
}

#[test]
fn rgba32_mirrored_load_checks_the_padded_last_row_before_writing() {
    let mut tex = TexState {
        timg_siz: G_IM_SIZ_32B,
        timg_width: 5,
        ..Default::default()
    };
    tex.tiles[7] = Tile {
        siz: G_IM_SIZ_16B,
        line: 2,
        lrs: 99,
        ..Default::default()
    };
    // Two five-texel rows fit in 40 bytes, but their last DMA word
    // extends through byte 43. No partial load or bounds update may land.
    let error = load_tile_into_tmem(
        &[0; 40],
        &mut tex,
        &[0; 16],
        7,
        u32::from(G_LOADTILE) << 24,
        (7 << 24) | (16 << 12) | 4,
    )
    .unwrap_err();
    assert!(error.to_string().contains("G_LOADTILE source texel 10 exceeds RDRAM"), "{error}");
    assert!(!tex.tmem.is_initialized());
    assert_eq!(tex.tiles[7].lrs, 99);
}

#[test]
fn rgba32_block_through_sixteen_bit_tile_keeps_advancing_dxt_outside_mirrored_rows() {
    let mut tex = TexState {
        timg_siz: G_IM_SIZ_32B,
        timg_width: 5,
        ..Default::default()
    };
    tex.tiles[7].siz = G_IM_SIZ_16B;
    // The third DMA word is the first to advance T. Pin the existing
    // reference-only split until this pairing has an agreed row model.
    load_block_into_tmem(
        &[0x55; 24],
        &mut tex,
        &[0; 16],
        7,
        u32::from(G_LOADBLOCK) << 24,
        (7 << 24) | (4 << 12) | 0x400,
    )
    .unwrap();
    assert_eq!(&tex.tmem.valid[2048..2056], &[0xff; 8]);
    assert_eq!(&tex.tmem.valid[2060..2064], &[0xff; 4]);
}

/// Past the first source word, an RGBA32 block must keep packing four
/// bytes per half per source word (paraLLEl-RDP `update_tmem_32`, RT64
/// `tmemAdvance = 0x4`) so the two-bytes-per-texel reader finds every
/// texel. DXT `0x200` makes rows 1 and 3 take the odd-row exchange.
#[test]
fn rgba32_load_block_packs_every_source_word_into_contiguous_half_slots() {
    const WIDTH: usize = 8;
    const HEIGHT: usize = 4;
    let base = 0x100usize;
    let texel = |index: usize| -> [u8; 4] {
        [index as u8, 0x40 | index as u8, 0x80 | index as u8, 0xc0 | index as u8]
    };
    let mut rdram = vec![0u8; base + WIDTH * HEIGHT * 4];
    for index in 0..WIDTH * HEIGHT {
        for (byte, value) in texel(index).into_iter().enumerate() {
            wr_u8(&mut rdram, base + index * 4 + byte, value);
        }
    }
    let mut tex = TexState {
        timg_addr: base as u32,
        timg_fmt: G_IM_FMT_RGBA,
        timg_siz: G_IM_SIZ_32B,
        timg_width: WIDTH as u16,
        ..Default::default()
    };
    tex.tiles[7] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        ..Default::default()
    };
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        7,
        u32::from(G_LOADBLOCK) << 24,
        (7 << 24) | (((WIDTH * HEIGHT - 1) as u32) << 12) | 0x200,
    )
    .unwrap();
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: (WIDTH * 2 / 8) as u16,
        lrs: ((WIDTH - 1) * 4) as u16,
        lrt: ((HEIGHT - 1) * 4) as u16,
        ..Default::default()
    };
    let texture = bind_texture_set(&tex, 0, 0, 0).expect("RGBA32 block must bind");
    for t in 0..HEIGHT {
        for s in 0..WIDTH {
            assert_eq!(
                texture.sample(s as f32, t as f32).unwrap(),
                texel(t * WIDTH + s),
                "texel ({s}, {t})"
            );
        }
    }
}

#[test]
fn decode_rgba16_covers_low_channels_and_alpha_edges() {
    // 0x0001 = opaque black; 0xffff = opaque white; 0x0842 has the
    // lowest nonzero R/G/B codes and clear alpha. This catches both a
    // dropped 1-bit alpha and incorrect 5-to-8 scaling at the low edge.
    assert_texture_row(
        &[0x00, 0x01, 0xff, 0xff, 0x08, 0x42],
        3,
        G_IM_FMT_RGBA,
        G_IM_SIZ_16B,
        0,
        Vec::new(),
        &[0, 0, 0, 255, 255, 255, 255, 255, 8, 8, 8, 0],
    );
}


#[test]
fn decode_rgba8_uses_observed_hardware_i8_alias() {
    // Fail-against-bug: this pair previously fell through to None and
    // left the surface flat. RT64 records that hardware samples it as I8.
    assert_texture_row(
        &[0x24, 0xdb],
        2,
        G_IM_FMT_RGBA,
        G_IM_SIZ_8B,
        0,
        Vec::new(),
        &[0x24, 0x24, 0x24, 0x24, 0xdb, 0xdb, 0xdb, 0xdb],
    );
}


#[test]
fn decode_rgba4_uses_observed_hardware_i4_alias() {
    // Fail-against-bug and live-OoT case: RGBA4 was one of the `_ =>
    // None` combinations, so every such tile remained flat-shaded.
    assert_texture_row(
        &[0x39],
        2,
        G_IM_FMT_RGBA,
        G_IM_SIZ_4B,
        0,
        Vec::new(),
        &[0x33, 0x33, 0x33, 0x33, 0x99, 0x99, 0x99, 0x99],
    );
}


#[test]
fn decode_ia8_splits_four_bit_intensity_and_alpha() {
    assert_texture_row(
        &[0x1e, 0xf0],
        2,
        G_IM_FMT_IA,
        G_IM_SIZ_8B,
        0,
        Vec::new(),
        &[0x11, 0x11, 0x11, 0xee, 0xff, 0xff, 0xff, 0x00],
    );
}


#[test]
fn decode_ia4_is_three_bit_intensity_plus_one_bit_alpha() {
    // Fail-against-bug: the old shared I4/IA4 arm expanded the whole
    // nibble into every channel. In particular 0x1 became translucent
    // dark gray and 0xe became opaque light gray. IA4 requires those to
    // be opaque black and transparent white respectively.
    assert_texture_row(
        &[0x1e, 0xa7],
        4,
        G_IM_FMT_IA,
        G_IM_SIZ_4B,
        0,
        Vec::new(),
        &[
            0, 0, 0, 255, // 0x1: I=0, A=1
            255, 255, 255, 0, // 0xe: I=7, A=0
            182, 182, 182, 0, // 0xa: I=5, A=0
            109, 109, 109, 255, // 0x7: I=3, A=1
        ],
    );
}


#[test]
fn decode_i8_replicates_intensity_into_rgba() {
    assert_texture_row(
        &[0x00, 0x7f, 0xff],
        3,
        G_IM_FMT_I,
        G_IM_SIZ_8B,
        0,
        Vec::new(),
        &[0, 0, 0, 0, 0x7f, 0x7f, 0x7f, 0x7f, 0xff, 0xff, 0xff, 0xff],
    );
}


/// #273: an I8 4x4 image at RDRAM 0 bound to tile 0 at TMEM 0 with a
/// prior real 4x4 load, so a no-op's untouched TMEM and tile size are
/// distinguishable from any write.
fn loaded_i8_tex(rdram: &mut [u8], width: u16) -> TexState {
    for index in 0..rdram.len() {
        wr_u8(rdram, index, (index as u8).wrapping_mul(7).wrapping_add(1));
    }
    let mut tex = TexState {
        timg_addr: 0,
        timg_fmt: G_IM_FMT_I,
        timg_siz: G_IM_SIZ_8B,
        timg_width: width,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_I,
        siz: G_IM_SIZ_8B,
        line: 1,
        ..Default::default()
    };
    load_tile_into_tmem(
        rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADTILE) << 24,
        (3 << 2) << 12 | (3 << 2),
    )
    .unwrap();
    tex
}


#[test]
fn load_tile_and_block_no_op_spans_leave_tmem_and_tile_size_untouched() {
    let mut rdram = vec![0u8; 0x100];
    let tex = loaded_i8_tex(&mut rdram, 4);
    let tile_before = tex.tiles[0];
    for (label, opcode, w0, w1) in [
        // Integer high T below integer low T.
        ("load-tile-inverted-t", G_LOADTILE, 3 << 2, (3 << 2) << 12 | (2 << 2)),
        // ((3 - 4) + 1) & 0xfff == 0.
        ("load-tile-zero-width", G_LOADTILE, (4 << 2) << 12, (3 << 2) << 12),
        // (4 - 5 + 1) & 0xfff == 0.
        ("load-block-zero-count", G_LOADBLOCK, 5 << 12, 4 << 12),
        // (0 - 5 + 1) & 0xfff == 4092 > 2048.
        ("load-block-inverted-over-2048", G_LOADBLOCK, 5 << 12, 0),
        // 2049 texels.
        ("load-block-2049-texels", G_LOADBLOCK, 0, 2048 << 12),
    ] {
        let mut after = tex.clone();
        let w0 = u32::from(opcode) << 24 | w0;
        if opcode == G_LOADTILE {
            load_tile_into_tmem(&rdram, &mut after, &[0; 16], 0, w0, w1).unwrap();
        } else {
            load_block_into_tmem(&rdram, &mut after, &[0; 16], 0, w0, w1).unwrap();
        }
        assert!(*after.tmem == *tex.tmem, "[{label}] TMEM must be unchanged");
        assert_eq!(after.tiles[0], tile_before, "[{label}] tile size must be unchanged");
    }
}


#[test]
fn load_tile_inverted_s_wraps_to_a_real_3074_texel_row() {
    // Integer S 1023 down to 0: ((0 - 1023) + 1) & 0xfff == 3074 texels
    // read from texel 1023 onward. 3074 I8 bytes fit 4 KiB TMEM unwrapped.
    let mut rdram = vec![0u8; 0x1010];
    let mut tex = loaded_i8_tex(&mut rdram, 1024);
    load_tile_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADTILE) << 24 | (1023 << 2) << 12,
        0,
    )
    .unwrap();
    for x in [0usize, 1, 2047, 3073] {
        assert_eq!(
            tex.tmem.bytes[Tmem::physical_byte(x, false)],
            read_u8(&rdram, 1023 + x),
            "TMEM byte {x} holds source texel {}",
            1023 + x
        );
    }
    assert_eq!(
        (tex.tiles[0].uls, tex.tiles[0].lrs),
        (1023 << 2, 0),
        "a real wrapped load latches its raw inverted bounds"
    );
}


#[test]
fn load_block_large_inversion_wraps_to_a_real_count() {
    // (0 - 2100 + 1) & 0xfff == 1997 texels from texel 2100 onward. The
    // setup 4x4 load spans four 4096-texel rows.
    let mut rdram = vec![0u8; 0x4010];
    let mut tex = loaded_i8_tex(&mut rdram, 4096);
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADBLOCK) << 24 | 2100 << 12,
        0,
    )
    .unwrap();
    for x in [0usize, 1996] {
        assert_eq!(
            tex.tmem.bytes[Tmem::physical_byte(x, false)],
            read_u8(&rdram, 2100 + x),
            "TMEM byte {x} holds source texel {}",
            2100 + x
        );
    }
    assert_eq!((tex.tiles[0].uls, tex.tiles[0].lrs), (2100, 0));
}

#[test]
fn wrapped_loads_transfer_the_final_dma_word_whole() {
    // LoadTile: 3074 I8 texels from texel 1023 is 3074 logical bytes, but
    // the DMA moves 385 whole words: TMEM bytes 3074..3080 hold the six
    // RDRAM bytes after the row (paraLLEl-RDP `load_tile_iteration`
    // rounds an 8-bit row to 8 texels).
    let mut rdram = vec![0u8; 0x1010];
    let mut tex = loaded_i8_tex(&mut rdram, 1024);
    load_tile_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADTILE) << 24 | (1023 << 2) << 12,
        0,
    )
    .unwrap();
    for x in 3074..3080 {
        let address = Tmem::physical_byte(x, false);
        assert_eq!(tex.tmem.valid[address], u8::MAX, "LoadTile tail byte {x} is written");
        assert_eq!(tex.tmem.bytes[address], read_u8(&rdram, 1023 + x));
    }

    // LoadBlock: 1997 I8 texels from texel 2100 is 250 words, 2000 bytes.
    let mut rdram = vec![0u8; 0x4010];
    let mut tex = loaded_i8_tex(&mut rdram, 4096);
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADBLOCK) << 24 | 2100 << 12,
        0,
    )
    .unwrap();
    for x in 1997..2000 {
        let address = Tmem::physical_byte(x, false);
        assert_eq!(tex.tmem.valid[address], u8::MAX, "LoadBlock tail byte {x} is written");
        assert_eq!(tex.tmem.bytes[address], read_u8(&rdram, 2100 + x));
    }
}

#[test]
fn load_block_with_odd_tl_writes_unexchanged_and_reads_back_through_a_zero_origin_tile() {
    // sl 4093, sh 0: ((0 - 4093) + 1) & 0xfff == 4 RGBA16 texels, one DMA
    // word, from texel 1 * 4 + 4093. The block's first word is transfer
    // row 0 whatever TL is, so it lands unexchanged (paraLLEl-RDP
    // `tmem_update.comp` 375-380, 446).
    let mut rdram = vec![0u8; 0x2010];
    for index in 0..rdram.len() {
        wr_u8(&mut rdram, index, (index as u8).wrapping_mul(13).wrapping_add(3));
    }
    let mut tex = TexState {
        timg_addr: 0,
        timg_fmt: G_IM_FMT_RGBA,
        timg_siz: G_IM_SIZ_16B,
        timg_width: 4,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        ..Default::default()
    };
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADBLOCK) << 24 | 4093 << 12 | 1,
        0,
    )
    .unwrap();
    let source = (4 + 4093) * 2;
    for byte in 0..8 {
        assert_eq!(
            tex.tmem.bytes[byte],
            read_u8(&rdram, source + byte),
            "TMEM byte {byte} is source byte {byte}, not its exchanged partner"
        );
    }
    let render = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        ..Default::default()
    };
    for x in 0..4 {
        assert_eq!(
            tex.tmem.read_texel(render, x, 0, G_IM_SIZ_16B).unwrap(),
            u32::from(read_u16(&rdram, source + x * 2)),
            "render tile row 0 texel {x}"
        );
    }
}

#[test]
fn rgba32_load_tile_rows_past_low_tmem_wrap_inside_their_bank() {
    // tmem 255, line 1, 32-bit: row 0 starts at byte 2040 and row 1 at
    // 2048, the end of the low half. S 1023 down to 0 wraps to 3074
    // texels, 6148 bytes a half a row, so each row laps its 2 KiB half and
    // row 1 finally overwrites all of both halves.
    let mut rdram = vec![0u8; 0x5010];
    for index in 0..rdram.len() {
        wr_u8(&mut rdram, index, (index as u8).wrapping_mul(29).wrapping_add(5));
    }
    let mut tex = TexState {
        timg_addr: 0,
        timg_fmt: G_IM_FMT_RGBA,
        timg_siz: G_IM_SIZ_32B,
        timg_width: 1024,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        line: 1,
        tmem: 255,
        ..Default::default()
    };
    load_tile_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADTILE) << 24 | (1023 << 2) << 12,
        1 << 2,
    )
    .unwrap();
    // Independent placement model: texel x of row r puts its R,G at
    // low-half byte (255*8 + r*8 + x*2) mod 2 KiB, exchanged by 4 on odd
    // rows, and its B,A at the same offset in the high half; the last
    // writer wins.
    let mut expected = [None::<u8>; 4096];
    for row in 0..2usize {
        for x in 0..3074usize {
            let offset = ((255 * 8 + row * 8 + x * 2) & 2047) ^ if row & 1 != 0 { 4 } else { 0 };
            let source = (row * 1024 + 1023 + x) * 4;
            for lane in 0..2 {
                expected[offset + lane] = Some(read_u8(&rdram, source + lane));
                expected[2048 + offset + lane] = Some(read_u8(&rdram, source + 2 + lane));
            }
        }
    }
    for (address, expected) in expected.iter().enumerate() {
        let expected = expected.expect("row 1 covers every byte of both halves");
        assert_eq!(tex.tmem.valid[address], u8::MAX, "byte {address:#05x} is written");
        assert_eq!(tex.tmem.bytes[address], expected, "byte {address:#05x}");
    }
    // Row 1's last texel, 3073, is the final writer of low bytes 6..8.
    assert_eq!(
        tex.tmem.bytes[6..8],
        [read_u8(&rdram, 5120 * 4), read_u8(&rdram, 5120 * 4 + 1)]
    );
}

#[test]
fn rgba32_load_block_past_1024_texels_lands_only_its_first_1024() {
    // sl 3071 down to sh 0: ((0 - 3071) + 1) & 0xfff == 1026 RGBA32
    // texels. paraLLEl-RDP `update_tmem_32` fills slot k from block texel
    // k & 0x3ff, so texels 1024 and 1025 never overwrite texels 0 and 1.
    // Every source texel is distinct, so a last-writer model would differ.
    let first = 3071usize;
    let mut rdram = vec![0u8; (first + 1026) * 4 + 16];
    for texel in 0..rdram.len() / 4 {
        let [high, low] = (texel as u16).to_be_bytes();
        for (lane, value) in [high, low, !high, !low].into_iter().enumerate() {
            wr_u8(&mut rdram, texel * 4 + lane, value);
        }
    }
    let mut tex = TexState {
        timg_addr: 0,
        timg_fmt: G_IM_FMT_RGBA,
        timg_siz: G_IM_SIZ_32B,
        timg_width: 4096,
        ..Default::default()
    };
    tex.tiles[0] = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_32B,
        ..Default::default()
    };
    load_block_into_tmem(
        &rdram,
        &mut tex,
        &[0; 16],
        0,
        u32::from(G_LOADBLOCK) << 24 | (first as u32) << 12,
        0,
    )
    .unwrap();
    for k in [0usize, 1, 2, 1022, 1023] {
        let source = (first + k) * 4;
        assert_eq!(
            tex.tmem.bytes[k * 2..k * 2 + 2],
            [read_u8(&rdram, source), read_u8(&rdram, source + 1)],
            "low-half slot of block texel {k}"
        );
        assert_eq!(
            tex.tmem.bytes[2048 + k * 2..2048 + k * 2 + 2],
            [read_u8(&rdram, source + 2), read_u8(&rdram, source + 3)],
            "high-half slot of block texel {k}"
        );
    }
}

/// A strided LoadBlock lands only the words whose destination, relative to
/// the tile base, stays inside TMEM. paraLLEl-RDP `update_tmem_16` and
/// `update_tmem_32` gather each unit from the source word that targets it
/// without wrapping, so later words never overwrite earlier ones.
#[test]
fn strided_load_block_drops_words_whose_destination_passes_tmem_end() {
    // Texel k's bytes are k's 16-bit index and its complement, so every
    // texel is distinct.
    let mut rdram = vec![0u8; 0x4000];
    for texel in 0..rdram.len() / 4 {
        let [high, low] = (texel as u16).to_be_bytes();
        for (lane, value) in [high, low, !high, !low].into_iter().enumerate() {
            wr_u8(&mut rdram, texel * 4 + lane, value);
        }
    }
    let load = |siz: u8, texels: u32| {
        let mut tex = TexState {
            timg_addr: 0,
            timg_fmt: G_IM_FMT_RGBA,
            timg_siz: siz,
            timg_width: 4096,
            ..Default::default()
        };
        tex.tiles[0] = Tile {
            fmt: G_IM_FMT_RGBA,
            siz,
            line: 1,
            ..Default::default()
        };
        load_block_into_tmem(
            &rdram,
            &mut tex,
            &[0; 16],
            0,
            u32::from(G_LOADBLOCK) << 24,
            (texels - 1) << 12 | 0x800,
        )
        .unwrap();
        tex
    };

    // RGBA32, 1,026 texels: word X (texels 2X, 2X+1) targets slot 3X, so
    // words 0..=170 land. Word 171 would wrap onto slot 0, and words 172
    // and 343 onto slot 4, which no landed word writes.
    let split = load(G_IM_SIZ_32B, 1026);
    for k in 0..2 {
        assert_eq!(
            split.tmem.bytes[k * 2..k * 2 + 2],
            [read_u8(&rdram, k * 4), read_u8(&rdram, k * 4 + 1)],
            "low-half slot 0 holds texel {k}"
        );
        assert_eq!(
            split.tmem.bytes[2048 + k * 2..2048 + k * 2 + 2],
            [read_u8(&rdram, k * 4 + 2), read_u8(&rdram, k * 4 + 3)],
            "high-half slot 0 holds texel {k}"
        );
    }
    assert_eq!(split.tmem.valid[16..20], [0; 4], "low-half slot 4");
    assert_eq!(split.tmem.valid[2048 + 16..2048 + 20], [0; 4], "high-half slot 4");

    // RGBA16, 1,200 texels: word X targets word 2X, so words 0..=255 land,
    // and word 256 (texels 1024..=1027) does not wrap onto word 0.
    let linear = load(G_IM_SIZ_16B, 1200);
    let first_word: Vec<u8> = (0..8).map(|byte| read_u8(&rdram, byte)).collect();
    assert_eq!(linear.tmem.bytes[0..8], first_word[..], "word 0");
}

// Bit order is c00, c10, c01, c11. The mask is wider than the loaded
// texels so an unwritten neighbor cannot alias a valid one through clamp.
fn sparse_rgba16_cell(written: u8) -> Texture {
    let mut tex = TexState::default();
    let tile = Tile {
        fmt: G_IM_FMT_RGBA,
        siz: G_IM_SIZ_16B,
        line: 1,
        mask_s: 8,
        mask_t: 8,
        lrs: 4,
        lrt: 4,
        ..Default::default()
    };
    tex.tiles[0] = tile;
    for (i, rgba) in [0xf801, 0x07c1, 0x003f, 0xffff].into_iter().enumerate() {
        if written & (1 << i) != 0 {
            std::rc::Rc::make_mut(&mut tex.tmem)
                .write_texel(tile, i % 2, i / 2, i >= 2, tile.siz, rgba);
        }
    }
    texture_for_tile(&tex, 0, 0, &tex.tmem).unwrap()
}

#[test]
fn bilinear_tmem_ignores_unwritten_corners_outside_the_selected_triangle() {
    for (written, fraction, expected) in [
        (0b0111, 0.25, [128, 64, 64, 255]),
        (0b1110, 0.75, [128, 191, 191, 255]),
    ] {
        assert_eq!(
            sparse_rgba16_cell(written).sample_filtered(fraction, fraction, TextureFilter::Bilinear).unwrap(),
            expected,
        );
    }
}

#[test]
fn bilinear_tmem_ignores_zero_weights_on_axes_and_diagonal() {
    for (written, s, t, expected) in [
        (0b0001, 0.0, 0.0, [255, 0, 0, 255]),
        (0b0010, 1.0, 0.0, [0, 255, 0, 255]),
        (0b1000, 1.0, 1.0, [255; 4]),
        (0b0011, 0.5, 0.0, [128, 128, 0, 255]),
        (0b0101, 0.0, 0.5, [128, 0, 128, 255]),
        (0b0110, 0.25, 0.75, [0, 64, 191, 255]),
    ] {
        assert_eq!(
            sparse_rgba16_cell(written).sample_filtered(s, t, TextureFilter::Bilinear).unwrap(),
            expected,
            "s={s} t={t}",
        );
    }
}

#[test]
fn bilinear_tmem_visits_each_contributing_corner_once_across_the_fraction_grid() {
    for sf in 0..32 {
        for tf in 0..32 {
            let mut reads = [0; 4];
            filter_three_nearest_s10_5(sf, tf, |x, y| {
                reads[(2 * y + x) as usize] += 1;
                Ok([0; 4])
            }).unwrap();
            let expected = [sf + tf < 32, sf > 0, tf > 0, sf + tf > 32];
            assert_eq!(reads, expected.map(u8::from), "sf={sf} tf={tf}");
        }
    }
}

#[test]
fn filtered_tmem_requires_every_contributing_corner() {
    let step = 1.0 / 32.0;
    for (missing, s, t) in [
        (0, 0.5, 0.5 - step),
        (1, step, 0.0),
        (2, 0.0, step),
        (3, 0.5, 0.5 + step),
    ] {
        let texture = sparse_rgba16_cell(0b1111 ^ (1 << missing));
        for filter in [TextureFilter::Bilinear, TextureFilter::Average] {
            let error = refusal(texture.sample_filtered(s, t, filter));
            assert!(error.contains("reads uninitialized TMEM bits"), "{error}");
        }
    }
}

#[test]
fn texrect_lod_detail_fraction_follows_the_quantized_neighbor() {
    let texture = checker_2x2(true).with_lod_snapshot(std::array::from_fn(|_| None), 7, 0);
    let step = 1023.0 / 1024.0;
    let at = |s| {
        texture.texrect_lod_selection(
            TextureSampleRequest {
                s,
                t: 0.0,
                derivatives: TextureDerivatives { dsdx: step, ..TextureDerivatives::default() },
                other_mode: OtherMode::from_raw((1 << 16) | (2 << 17), 0, 0),
                convert: ConvertState::default(),
                min_level: 0,
                require_texel1: true,
            },
            (s + step, 0.0),
            (s, 0.0),
        ).unwrap()
    };
    assert_eq!(at(0.0), TextureLodSelection { tile0: 7, tile1: 0, fraction: 31.0 / 32.0 });
    assert_eq!(at(step), TextureLodSelection { tile0: 0, tile1: 0, fraction: 0.0 });
}
