use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use fn64_render_wgpu::texture_pack::{
    compute_admitted_rt64_v5_hash, decode_tmem_tile, encode_rgba8_png, ForeignHashAlgorithm,
    ObservedOriginalTile, RomSha256, TextureHash, TexturePackConfig, TexturePackError,
    TileBindingParams, TmemGpuProjection,
};
use fn64_render_wgpu::PresentationGeometryControl;
use sha2::{Digest, Sha256};

use crate::zip_fixture::{build_zip, build_zip_custom};

use super::proof::{
    compute_pack_tree_sha256, confirm_import_preview, evaluate_rt64_database,
    preview_directory_import, preview_manual_pair_import, preview_nrm_bytes_import,
    preview_nrm_file_import, ImportRowStatus, ProofKind, TextureImportError,
};
use super::rice::{parse_rice_database_id, parse_rice_png_filename, RiceParseError};
use super::rt64::{
    parse_rt64_json, resolve_rt64_row_path, PackFileIndex, ResolvedAssetPath, Rt64ParseError,
};
use super::{decode_png_strict, preflight_png_strict};

fn rom_sha(ch: char) -> RomSha256 {
    RomSha256::try_new(ch.to_string().repeat(64)).unwrap()
}

fn rgba_png(w: u32, h: u32, pixels: &[u8]) -> Vec<u8> {
    encode_rgba8_png(w, h, pixels).unwrap()
}

fn solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut px = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        px.extend_from_slice(&rgba);
    }
    rgba_png(w, h, &px)
}

fn make_rgba16_tmem(tmem_word: u32, pixels_rgb5a1_be: &[u8]) -> TmemGpuProjection {
    let mut proj = TmemGpuProjection {
        bytes: [0u8; 4096],
        validity_words: [0u32; 128],
    };
    let offset = (tmem_word as usize) * 8;
    for (i, &b) in pixels_rgb5a1_be.iter().enumerate() {
        let addr = offset + i;
        proj.bytes[addr] = b;
        proj.validity_words[addr >> 5] |= 1 << (addr & 31);
    }
    proj
}

fn rgba16_tile(tmem_word: u32, line_words: u32, width: u32, height: u32) -> TileBindingParams {
    TileBindingParams {
        tmem_word_address: tmem_word,
        line_words,
        mask_s: 0,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 1,
        mask_t: 0,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 1,
        low_s: 0,
        low_t: 0,
        high_s: (width - 1) << 2,
        high_t: (height - 1) << 2,
        bound: 1,
        format: 0,
        pixel_size: 2,
        palette: 0,
        lut_mode: 0,
        reserved_zero: 0,
    }
}

#[test]
fn independent_k_derivation_2x1_vs_1x2_vs_4x2_and_exports_under_first_only() {
    let src_bytes: [u8; 8] = [255, 0, 0, 255, 0, 255, 0, 255]; // red then green opaque
    let repl_bytes: Vec<u8> = [0u8, 0, 255, 255].repeat(8); // 4x2 blue

    let derive_k = |w: u32, h: u32, rgba: &[u8]| -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"fn64.texture.v1\0");
        hasher.update(w.to_be_bytes());
        hasher.update(h.to_be_bytes());
        hasher.update(rgba);
        let full = hasher.finalize();
        full[..16].iter().map(|b| format!("{b:02x}")).collect()
    };

    let k_2x1 = TextureHash::from_rgba8(2, 1, &src_bytes).unwrap();
    let k_1x2 = TextureHash::from_rgba8(1, 2, &src_bytes).unwrap();
    let k_4x2 = TextureHash::from_rgba8(4, 2, &repl_bytes).unwrap();
    assert_eq!(k_2x1.to_hex(), derive_k(2, 1, &src_bytes));
    assert_eq!(k_1x2.to_hex(), derive_k(1, 2, &src_bytes));
    assert_eq!(k_4x2.to_hex(), derive_k(4, 2, &repl_bytes));
    assert_ne!(k_2x1, k_1x2);
    assert_ne!(k_2x1, k_4x2);
    assert_ne!(k_1x2, k_4x2);

    // Export replacement under first key only via manual pairing.
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('1');
    let control = PresentationGeometryControl::default();
    let cfg = TexturePackConfig::for_rom(&textures_root, &d);
    control.configure_texture_pack(cfg).unwrap();

    // Observe the 2x1 original for D.
    let orig_2x1 = fn64_render_wgpu::texture_pack::DecodedTexture::try_new(2, 1, src_bytes.to_vec())
        .unwrap();
    control.texture_pack().record_local_foreign_observation(
        &d,
        ForeignHashAlgorithm::Rt64,
        5,
        "0000000000000001".into(),
        ObservedOriginalTile::from_decoded(&orig_2x1),
    );

    let dump_path = tmp.path().join("dump_2x1.png");
    let repl_path = tmp.path().join("repl_4x2.png");
    fs::write(&dump_path, rgba_png(2, 1, &src_bytes)).unwrap();
    fs::write(&repl_path, rgba_png(4, 2, &repl_bytes)).unwrap();

    let start_gen = control.texture_pack().overrides_generation();
    let preview = preview_manual_pair_import(&dump_path, &repl_path, &d, &control, None).unwrap();
    assert_eq!(preview.counts.manual, 1);
    assert_eq!(preview.rows[0].status.target_key(), Some(k_2x1));
    // Preview must not create any imports directory.
    assert!(!textures_root.join(d.as_str()).join("imports").exists());

    let committed = confirm_import_preview(&preview, false, &textures_root, &control, None, None)
        .expect("manual pair commits cleanly");
    assert_eq!(control.texture_pack().overrides_generation(), start_gen + 1);
    assert!(committed.pack_dir.join(format!("{k_2x1}.png")).is_file());
    assert!(!committed.pack_dir.join(format!("{k_1x2}.png")).exists());
    assert!(!committed.pack_dir.join(format!("{k_4x2}.png")).exists());

    // Actual bound replacement loads and matches the 4x2 blue image.
    let loaded = control
        .texture_pack()
        .load_override(&k_2x1)
        .expect("override indexed")
        .expect("override decodes");
    assert_eq!((loaded.width(), loaded.height()), (4, 2));
    assert_eq!(loaded.mip_levels()[0], repl_bytes);
}

#[test]
fn ci4_same_indices_with_red_vs_blue_tlut_produce_distinct_keys() {
    let mut tmem_red = TmemGpuProjection {
        bytes: [0u8; 4096],
        validity_words: [0u32; 128],
    };
    let mut tmem_blue = tmem_red;
    // 16x1 CI4 tile (8 bytes = 1 word) at word 0: indices 0, 1 alternating (0x01 repeated).
    for i in 0..8 {
        tmem_red.bytes[i] = 0x01;
        tmem_red.validity_words[0] |= 1 << i;
        tmem_blue.bytes[i] = 0x01;
        tmem_blue.validity_words[0] |= 1 << i;
    }
    // TLUT at 0x800 (entry 0 = opaque white 0xFFFF; entry 1 = red 0xF801 vs blue 0x003F),
    // quadricated across 8 bytes per entry.
    let write_tlut = |proj: &mut TmemGpuProjection, idx: usize, val: u16| {
        let base = 0x800 + idx * 8;
        let be = val.to_be_bytes();
        for lane in 0..4 {
            proj.bytes[base + lane * 2] = be[0];
            proj.bytes[base + lane * 2 + 1] = be[1];
            let a0 = base + lane * 2;
            let a1 = a0 + 1;
            proj.validity_words[a0 >> 5] |= 1 << (a0 & 31);
            proj.validity_words[a1 >> 5] |= 1 << (a1 & 31);
        }
    };
    write_tlut(&mut tmem_red, 0, 0xFFFF);
    write_tlut(&mut tmem_red, 1, 0xF801);
    write_tlut(&mut tmem_blue, 0, 0xFFFF);
    write_tlut(&mut tmem_blue, 1, 0x003F);

    let tile = TileBindingParams {
        tmem_word_address: 0,
        line_words: 1,
        mask_s: 0,
        shift_s: 0,
        mode_s_mirror: 0,
        mode_s_clamp: 1,
        mask_t: 0,
        shift_t: 0,
        mode_t_mirror: 0,
        mode_t_clamp: 1,
        low_s: 0,
        low_t: 0,
        high_s: 15 << 2,
        high_t: 0,
        bound: 1,
        format: 2,     // ColorIndex
        pixel_size: 0, // Bits4
        palette: 0,
        lut_mode: 2, // RGBA16 TLUT
        reserved_zero: 0,
    };

    assert_eq!(
        compute_admitted_rt64_v5_hash(&tmem_red, tile)
            .unwrap()
            .to_hex(),
        "7473fb81d5b64373"
    );
    assert_eq!(
        compute_admitted_rt64_v5_hash(&tmem_blue, tile)
            .unwrap()
            .to_hex(),
        "510dd6babb76a346"
    );
    let (dec_red, _) = decode_tmem_tile(&tmem_red, tile).unwrap();
    let (dec_blue, _) = decode_tmem_tile(&tmem_blue, tile).unwrap();
    assert_ne!(
        TextureHash::from_decoded(&dec_red),
        TextureHash::from_decoded(&dec_blue)
    );

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("textures");
    let rom = rom_sha('b');
    let control = PresentationGeometryControl::default();
    control
        .configure_texture_pack(TexturePackConfig::for_rom(&root, &rom))
        .unwrap();
    let pack = control.texture_pack();
    pack.record_observed_tmem_tile(&tmem_red, tile);
    pack.record_observed_tmem_tile(&tmem_blue, tile);
    let db = br#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"},
        "textures":[{"hashes":{"rt64":"7473fb81d5b64373"},"path":"a.png"},
                    {"hashes":{"rt64":"510dd6babb76a346"},"path":"b.png"}]}"#;
    let archive = build_zip(&[
        (
            "mod.json",
            br#"{"id":"synth.palette","game_id":"SYNTH","version":"1"}"#,
            0,
        ),
        ("rt64.json", db, 8),
        ("a.png", &solid_png(32, 2, [7, 8, 9, 255]), 8),
        ("b.png", &solid_png(32, 2, [9, 8, 7, 255]), 8),
    ]);
    let path = tmp.path().join("palette.nrm");
    fs::write(&path, archive).unwrap();
    let preview = preview_nrm_file_import(&path, &rom, &control, None).unwrap();
    assert_eq!(preview.counts.proven, 2);
    let committed = confirm_import_preview(&preview, false, &root, &control, None, None).unwrap();
    assert_eq!(committed.report.matched.len(), 2);
    for (source, pixel) in [(&dec_red, [7, 8, 9, 255]), (&dec_blue, [9, 8, 7, 255])] {
        let image = pack
            .load_override(&TextureHash::from_decoded(source))
            .unwrap()
            .unwrap();
        assert_eq!(image.mip_levels()[0], pixel.repeat(64));
    }
}

#[test]
fn rt64_v5_proof_join_rice_ambiguity_conflict_and_version_rejections() {
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('2');
    let control = PresentationGeometryControl::default();
    let cfg = TexturePackConfig::for_rom(&textures_root, &d);
    control.configure_texture_pack(cfg).unwrap();

    // Admitted 4x1 RGBA16 tile observed at two TMEM offsets.
    let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let proj_a = make_rgba16_tmem(0, &raw_rgba16);
    let tile_a = rgba16_tile(0, 1, 4, 1);
    let rt64_v5 = compute_admitted_rt64_v5_hash(&proj_a, tile_a).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj_a, tile_a);

    // Second distinct original for conflicting RT64 vs Rice evidence.
    let other_orig = fn64_render_wgpu::texture_pack::DecodedTexture::try_new(
        2,
        1,
        vec![10, 20, 30, 255, 40, 50, 60, 255],
    )
    .unwrap();
    control.texture_pack().record_local_foreign_observation(
        &d,
        ForeignHashAlgorithm::Rice,
        1,
        "aaaaaaaa#0#2".into(),
        ObservedOriginalTile::from_decoded(&other_orig),
    );

    // 1. Wrong versions rejected cleanly.
    let wrong_ver = br#"{"configuration":{"configurationVersion":2,"hashVersion":5,"autoPath":"rt64"},"textures":[]}"#;
    assert!(matches!(
        parse_rt64_json(wrong_ver),
        Err(Rt64ParseError::Unsupported(_))
    ));
    let wrong_hash_ver = br#"{"configuration":{"configurationVersion":3,"hashVersion":4,"autoPath":"rt64"},"textures":[]}"#;
    assert!(matches!(
        parse_rt64_json(wrong_hash_ver),
        Err(Rt64ParseError::Unsupported(_))
    ));

    // 2. Pack with:
    // - row 0: proven RT64 v5 + Rice locator
    // - row 1: two paths for a Rice tuple -> Ambiguous
    // - row 2: conflicting RT64 vs Rice evidence -> Ambiguous
    // - row 3: unsupported shift ("half") -> Unsupported
    // - row 4: unobserved RT64 key -> Unmatched
    let pack_dir = tmp.path().join("rt64_pack");
    fs::create_dir_all(pack_dir.join("sub")).unwrap();
    let repl_png = solid_png(8, 2, [0, 200, 255, 255]);
    fs::write(pack_dir.join("GAME#11223344#0#2_all.png"), &repl_png).unwrap();
    fs::write(pack_dir.join("A#55667788#0#2_all.png"), &repl_png).unwrap();
    fs::write(pack_dir.join("sub/B#55667788#0#2_all.png"), &repl_png).unwrap();
    fs::write(pack_dir.join("conflict.png"), &repl_png).unwrap();
    fs::write(pack_dir.join("shifted.png"), &repl_png).unwrap();
    fs::write(pack_dir.join("unobserved.png"), &repl_png).unwrap();

    let rt64_json = format!(
        r#"{{
  "configuration": {{
    "configurationVersion": 3,
    "hashVersion": 5,
    "autoPath": "rice",
    "defaultOperation": "preload",
    "defaultShift": "none"
  }},
  "textures": [
    {{ "hashes": {{ "rt64": "{}", "rice": "11223344#0#2" }}, "path": "" }},
    {{ "hashes": {{ "rt64": "{}", "rice": "55667788#0#2" }}, "path": "" }},
    {{ "hashes": {{ "rt64": "{}", "rice": "aaaaaaaa#0#2" }}, "path": "conflict.png" }},
    {{ "hashes": {{ "rt64": "{}" }}, "path": "shifted.png", "shift": "half" }},
    {{ "hashes": {{ "rt64": "deadbeefcafebabe" }}, "path": "unobserved.png" }}
  ]
}}"#,
        rt64_v5.to_hex(),
        rt64_v5.to_hex(),
        rt64_v5.to_hex(),
        rt64_v5.to_hex(),
    );
    fs::write(pack_dir.join("rt64.json"), rt64_json).unwrap();

    let preview = preview_directory_import(&pack_dir, &d, &control, None).unwrap();
    assert_eq!(preview.counts.proven, 1);
    assert_eq!(preview.counts.ambiguous, 2);
    assert_eq!(preview.counts.unsupported, 1);
    assert_eq!(preview.counts.unmatched, 1);
    assert!(preview.requires_subset_approval);
    assert!(!preview.ignored_hints.is_empty());

    assert!(matches!(
        preview.rows[0].status,
        ImportRowStatus::Proven {
            proof_kind: ProofKind::Rt64V5WithRiceLocator { .. },
            ..
        }
    ));
    assert!(matches!(preview.rows[1].status, ImportRowStatus::Ambiguous { .. }));
    assert!(matches!(preview.rows[2].status, ImportRowStatus::Ambiguous { .. }));
    assert!(matches!(preview.rows[3].status, ImportRowStatus::Unsupported { .. }));
    assert!(matches!(preview.rows[4].status, ImportRowStatus::Unmatched { .. }));

    // Without subset approval, confirm is blocked.
    assert!(matches!(
        confirm_import_preview(&preview, false, &textures_root, &control, None, None),
        Err(TextureImportError::Blocked(_))
    ));
    // With explicit subset approval, ONLY the 1 proven row exports!
    let committed =
        confirm_import_preview(&preview, true, &textures_root, &control, None, None).unwrap();
    assert_eq!(committed.report.matched.len(), 1);
}

#[test]
fn replacement_only_forged_dump_palette_missing_and_coalesce_vs_conflict() {
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('3');
    let control = PresentationGeometryControl::default();
    control
        .configure_texture_pack(TexturePackConfig::for_rom(&textures_root, &d))
        .unwrap();

    // 1. Replacement-only PNG (no source proof) stays Unmatched.
    let dir_only_repl = tmp.path().join("only_repl");
    fs::create_dir_all(&dir_only_repl).unwrap();
    let repl_png = solid_png(4, 4, [1, 2, 3, 255]);
    fs::write(dir_only_repl.join("pretty_hd_wall.png"), &repl_png).unwrap();
    fs::write(dir_only_repl.join("LABEL#11223344#2#0_all.png"), &repl_png).unwrap(); // CI missing palette!
    let prev = preview_directory_import(&dir_only_repl, &d, &control, None).unwrap();
    assert_eq!(prev.counts.unmatched, 1);
    assert_eq!(prev.counts.unsupported, 1);
    assert_eq!(prev.counts.proven, 0);

    // 2. Forged dump (never observed for D) refused by manual pairing.
    let forged_dump = tmp.path().join("forged_dump.png");
    let repl_file = tmp.path().join("repl.png");
    fs::write(&forged_dump, solid_png(2, 2, [99, 88, 77, 255])).unwrap();
    fs::write(&repl_file, &repl_png).unwrap();
    let manual_forged =
        preview_manual_pair_import(&forged_dump, &repl_file, &d, &control, None).unwrap();
    assert_eq!(manual_forged.counts.manual, 0);
    assert_eq!(manual_forged.counts.unmatched, 1);

    // 3. Duplicate byte-identical mapping coalesces; conflicting replacement for same K -> Ambiguous.
    let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let proj = make_rgba16_tmem(0, &raw_rgba16);
    let tile = rgba16_tile(0, 1, 4, 1);
    let v5 = compute_admitted_rt64_v5_hash(&proj, tile).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj, tile);

    let dir_dup = tmp.path().join("dup_pack");
    fs::create_dir_all(&dir_dup).unwrap();
    fs::write(dir_dup.join("a.png"), &repl_png).unwrap();
    fs::write(dir_dup.join("b.png"), &repl_png).unwrap();
    let json_dup = format!(
        r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"a.png"}},{{"hashes":{{"rt64":"{}"}},"path":"b.png"}}]}}"#,
        v5.to_hex(),
        v5.to_hex()
    );
    fs::write(dir_dup.join("rt64.json"), json_dup).unwrap();
    let prev_dup = preview_directory_import(&dir_dup, &d, &control, None).unwrap();
    assert_eq!(prev_dup.counts.proven, 1);
    assert_eq!(prev_dup.counts.coalesced_duplicates, 1);

    // Now make b.png byte-different -> BOTH become Ambiguous (never last-wins!).
    fs::write(dir_dup.join("b.png"), solid_png(4, 4, [9, 8, 7, 255])).unwrap();
    let prev_conflict = preview_directory_import(&dir_dup, &d, &control, None).unwrap();
    assert_eq!(prev_conflict.counts.proven, 0);
    assert_eq!(prev_conflict.counts.ambiguous, 2);
}

#[test]
fn nrm_inspection_covers_manifest_only_mapped_png_mixed_code_and_hostile_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('4');
    let control = PresentationGeometryControl::default();
    control
        .configure_texture_pack(TexturePackConfig::for_rom(&textures_root, &d))
        .unwrap();

    let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let proj = make_rgba16_tmem(0, &raw_rgba16);
    let tile = rgba16_tile(0, 1, 4, 1);
    let v5 = compute_admitted_rt64_v5_hash(&proj, tile).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj, tile);

    // 1. Valid manifest-only .nrm -> inspection-only, 0 matches, unknown field reported not granted.
    let manifest_only = build_zip(&[(
        "mod.json",
        br#"{"id":"synth.pack","game_id":"SYNTH","version":"1.0.0","authors":["Author"],"extra_flag":true}"#,
        8,
    )]);
    let prev_mo =
        preview_nrm_bytes_import("manifest_only.nrm", manifest_only, &d, &control, None).unwrap();
    assert!(prev_mo.inspection_only);
    assert_eq!(prev_mo.counts.proven, 0);
    assert_eq!(
        prev_mo.nrm_manifest.as_ref().unwrap().unknown_fields,
        vec!["extra_flag".to_owned()]
    );

    // 2. Clean data-only .nrm with rt64.json + mapped PNG + thumb.png -> importable!
    let repl_png = solid_png(4, 4, [10, 200, 30, 255]);
    let thumb_png = solid_png(2, 2, [255, 255, 255, 255]);
    let rt64_json = format!(
        r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"tex.png"}}]}}"#,
        v5.to_hex()
    );
    let clean_nrm = build_zip(&[
        ("mod.json", br#"{"id":"synth.tex","game_id":"SYNTH","version":"1.0.0"}"#, 0),
        ("thumb.png", &thumb_png, 0),
        ("rt64.json", rt64_json.as_bytes(), 8),
        ("tex.png", &repl_png, 8),
    ]);
    let nrm_path = tmp.path().join("clean.nrm");
    fs::write(&nrm_path, &clean_nrm).unwrap();
    let prev_clean = preview_nrm_file_import(&nrm_path, &d, &control, None).unwrap();
    assert!(!prev_clean.inspection_only);
    assert_eq!(prev_clean.counts.proven, 1);
    assert!(prev_clean.nrm_thumbnail.is_some());
    let committed =
        confirm_import_preview(&prev_clean, false, &textures_root, &control, None, None).unwrap();
    assert_eq!(committed.report.matched.len(), 1);
    assert!(!committed.pack_dir.join("thumb.png").exists());

    // 3. Mixed .nrm with inert ELF + relocation table -> ENTIRE archive inspection-only, 0 imported!
    let mixed_nrm = build_zip(&[
        ("mod.json", br#"{"id":"synth.code","game_id":"SYNTH","version":"1.0.0"}"#, 0),
        ("rt64.json", rt64_json.as_bytes(), 0),
        ("tex.png", &repl_png, 0),
        ("mod.elf", b"\x7fELFsynthetic", 0),
        ("mod_syms.toml", b"sym = 0x80000000", 0),
    ]);
    let prev_mixed =
        preview_nrm_bytes_import("mixed.nrm", mixed_nrm, &d, &control, None).unwrap();
    assert!(prev_mixed.inspection_only);
    assert_eq!(prev_mixed.selected_importable_count(), 0);
    assert_eq!(prev_mixed.counts.unsupported, 2);

    // 4. Fake extension: ELF disguised as .png -> marked inspection-only!
    let fake_ext = build_zip(&[
        ("mod.json", br#"{"id":"synth.fake","game_id":"SYNTH","version":"1.0.0"}"#, 0),
        ("disguised.png", b"\x7fELFnotapng", 0),
    ]);
    let prev_fake = preview_nrm_bytes_import("fake.nrm", fake_ext, &d, &control, None).unwrap();
    assert!(prev_fake.inspection_only);
    assert_eq!(prev_fake.counts.unsupported, 1);

    // 5. Duplicate JSON key in mod.json rejected!
    let dup_key = build_zip(&[(
        "mod.json",
        br#"{"id":"a","id":"b","game_id":"SYNTH","version":"1.0.0"}"#,
        0,
    )]);
    assert!(preview_nrm_bytes_import("dup.nrm", dup_key, &d, &control, None).is_err());

    // 6. Traversal, symlink, local-name mismatch, CRC mismatch, nested ZIP, bomb -> all blocked!
    let traversal = build_zip(&[("../mod.json", b"{}", 0)]);
    assert!(preview_nrm_bytes_import("trav.nrm", traversal, &d, &control, None).is_err());

    let symlink = build_zip_custom(
        &[("mod.json", b"{}", 0), ("link.png", b"target", 0)],
        &["link.png"],
        None,
        None,
    );
    assert!(preview_nrm_bytes_import("sym.nrm", symlink, &d, &control, None).is_err());

    let mismatch = build_zip_custom(
        &[("mod.json", b"{}", 0)],
        &[],
        Some(("mod.json", "evil.json")),
        None,
    );
    assert!(preview_nrm_bytes_import("mismatch.nrm", mismatch, &d, &control, None).is_err());

    let bad_crc = build_zip_custom(
        &[("mod.json", b"{}", 0)],
        &[],
        None,
        Some(("mod.json", 0x1234_5678)),
    );
    assert!(preview_nrm_bytes_import("crc.nrm", bad_crc, &d, &control, None).is_err());

    let inner = build_zip(&[("x.txt", b"hi", 0)]);
    let nested = build_zip(&[("mod.json", b"{}", 0), ("inner.zip", &inner, 0)]);
    assert!(preview_nrm_bytes_import("nested.nrm", nested, &d, &control, None).is_err());

    let bomb_data = vec![0u8; 256 * 1024];
    let bomb = build_zip(&[("mod.json", b"{}", 0), ("bomb.png", &bomb_data, 8)]);
    assert!(preview_nrm_bytes_import("bomb.nrm", bomb, &d, &control, None).is_err());

    // 7. Trailing bytes after PNG IEND rejected!
    let mut trailing_png = repl_png.clone();
    trailing_png.extend_from_slice(b"trailing-garbage");
    assert!(preflight_png_strict(&trailing_png).is_err());
    assert!(decode_png_strict(&trailing_png).is_err());
}

#[test]
fn cancel_barrier_between_stage_and_swap_and_file_replacement_preserve_prior_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('5');
    let control = PresentationGeometryControl::default();
    let cfg = TexturePackConfig::for_rom(&textures_root, &d);
    control.configure_texture_pack(cfg).unwrap();

    let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let proj = make_rgba16_tmem(0, &raw_rgba16);
    let tile = rgba16_tile(0, 1, 4, 1);
    let v5 = compute_admitted_rt64_v5_hash(&proj, tile).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj, tile);

    let src_dir = tmp.path().join("src_pack");
    fs::create_dir_all(&src_dir).unwrap();
    let png_path = src_dir.join("tex.png");
    fs::write(&png_path, solid_png(4, 4, [10, 20, 30, 255])).unwrap();
    fs::write(
        src_dir.join("rt64.json"),
        format!(
            r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"tex.png"}}]}}"#,
            v5.to_hex()
        ),
    )
    .unwrap();

    let start_gen = control.texture_pack().overrides_generation();
    let preview = preview_directory_import(&src_dir, &d, &control, None).unwrap();

    // 1. Force cancellation between stage and swap using a barrier.
    let cancel = Arc::new(AtomicBool::new(false));
    let at_hook = Arc::new(Barrier::new(2));
    let released = Arc::new(Barrier::new(2));
    let cancel_w = Arc::clone(&cancel);
    let at_hook_w = Arc::clone(&at_hook);
    let released_w = Arc::clone(&released);
    let preview_w = preview.clone();
    let textures_root_w = textures_root.clone();
    let control_w = control.clone();
    let handle = std::thread::spawn(move || {
        let hook = move || {
            at_hook_w.wait();
            released_w.wait();
        };
        confirm_import_preview(
            &preview_w,
            false,
            &textures_root_w,
            &control_w,
            Some(&cancel_w),
            Some(&hook),
        )
    });
    at_hook.wait();
    cancel.store(true, Ordering::Release);
    released.wait();
    assert!(matches!(
        handle.join().unwrap(),
        Err(TextureImportError::Pack(TexturePackError::StagingCanceled))
    ));
    assert_eq!(control.texture_pack().overrides_generation(), start_gen);

    // 2. Replace the source file between preview and confirm -> refused, prior generation survives!
    fs::write(&png_path, solid_png(4, 4, [255, 0, 255, 255])).unwrap();
    assert!(matches!(
        confirm_import_preview(&preview, false, &textures_root, &control, None, None),
        Err(TextureImportError::SourceChanged(_))
    ));
    assert_eq!(control.texture_pack().overrides_generation(), start_gen);
}

#[test]
fn rice_grammar_and_canonical_tree_hash_vectors() {
    let parsed = parse_rice_png_filename("SYNTH_TITLE#00ABCDEF#2#0#12345678_all.png").unwrap();
    assert_eq!(parsed.label, "SYNTH_TITLE");
    assert_eq!(parsed.id.tex_crc, "00abcdef");
    assert_eq!(parsed.id.fmt, 2);
    assert_eq!(parsed.id.siz, 0);
    assert_eq!(parsed.id.pal_crc.as_deref(), Some("12345678"));
    assert_eq!(
        parse_rice_database_id("00ABCDEF#2#0#12345678").unwrap(),
        parsed.id
    );

    assert!(matches!(
        parse_rice_png_filename("SYNTH#00abcdef#0#2_a.png"),
        Err(RiceParseError::UnsupportedVariant { .. })
    ));
    assert!(matches!(
        parse_rice_png_filename("SYNTH#00abcdef#0#2_ciByRGBA.png"),
        Err(RiceParseError::UnsupportedVariant { .. })
    ));
    assert!(matches!(
        parse_rice_png_filename("#00abcdef#0#2_all.png"),
        Err(RiceParseError::InvalidGrammar { .. })
    ));

    // Canonical tree hash is order-independent (sorts by filename bytes).
    let a = ("00000000000000000000000000000001.png".to_owned(), 10u64, [1u8; 32]);
    let b = ("00000000000000000000000000000002.png".to_owned(), 20u64, [2u8; 32]);
    assert_eq!(
        compute_pack_tree_sha256(&[a.clone(), b.clone()]),
        compute_pack_tree_sha256(&[b, a])
    );
}

#[test]
fn large_rt64_json_parses_linearly_near_cap() {
    // Build a 6,000-row synthetic rt64.json (~460 KiB, including multi-byte
    // UTF-8 characters inside strings) and verify linear O(N) parsing.
    const ROW_COUNT: usize = 6_000;
    let mut json = String::with_capacity(ROW_COUNT * 80 + 128);
    json.push_str(
        r#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"},"textures":["#,
    );
    for i in 0..ROW_COUNT {
        if i > 0 {
            json.push(',');
        }
        // Include a valid non-ASCII UTF-8 character in every 500th path to
        // exercise the multi-byte char path without O(N^2) re-validation.
        let suffix = if i % 500 == 0 { "é" } else { "" };
        json.push_str(&format!(
            r#"{{"hashes":{{"rt64":"{i:016x}"}},"path":"t/row_{i}{suffix}.png"}}"#
        ));
    }
    json.push_str("]}");

    let start = std::time::Instant::now();
    let db = parse_rt64_json(json.as_bytes()).expect("6,000-row synthetic rt64.json parses");
    let elapsed = start.elapsed();
    assert_eq!(db.textures.len(), ROW_COUNT);
    assert_eq!(
        db.textures[0].raw_path.as_deref(),
        Some("t/row_0é.png")
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "strict JSON parser took {elapsed:?} for {ROW_COUNT} rows; expected linear time"
    );
}

#[test]
fn memoized_shared_asset_reads_and_counts_pixels_once() {
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('6');
    let control = PresentationGeometryControl::default();
    control
        .configure_texture_pack(TexturePackConfig::for_rom(&textures_root, &d))
        .unwrap();

    let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let proj = make_rgba16_tmem(0, &raw_rgba16);
    let tile = rgba16_tile(0, 1, 4, 1);
    let v5 = compute_admitted_rt64_v5_hash(&proj, tile).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj, tile);
    let obs = control.tile_observations_snapshot();

    // A 1024x1024 RGBA8 PNG has ~5.59 MiB expanded pixel footprint with mipmaps;
    // 200 unmemoized rows would claim ~1.12 GiB >> 512 MiB cap and trip Unsafe.
    const DUP_ROWS: usize = 200;
    let shared_png = solid_png(1024, 1024, [12, 34, 56, 255]);
    let mut json = String::from(
        r#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"},"textures":["#,
    );
    for i in 0..DUP_ROWS {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&format!(
            r#"{{"hashes":{{"rt64":"{}"}},"path":"shared.png"}}"#,
            v5.to_hex()
        ));
    }
    json.push_str("]}");

    let db = parse_rt64_json(json.as_bytes()).unwrap();
    let file_index = PackFileIndex::build(&["shared.png".to_owned()]);
    let read_count = AtomicUsize::new(0);
    let mut total_expanded = 0u64;
    let mut rows = Vec::new();
    evaluate_rt64_database(
        &db,
        &file_index,
        &d,
        &obs,
        None,
        &mut total_expanded,
        &mut rows,
        |_path| {
            read_count.fetch_add(1, Ordering::Relaxed);
            Ok((None, shared_png.clone()))
        },
    )
    .expect("memoized evaluation succeeds without tripping 512 MiB cap");

    assert_eq!(
        read_count.load(Ordering::Relaxed),
        1,
        "shared asset must be read/decoded/hashed exactly once"
    );
    assert!(
        total_expanded > 0 && total_expanded < 6 * 1024 * 1024,
        "shared 1024x1024 asset must count expanded pixels once, got {total_expanded}"
    );
    assert_eq!(rows.len(), DUP_ROWS);
    assert!(
        rows.iter()
            .all(|r| matches!(r.status, ImportRowStatus::Proven { .. })),
        "no row should spuriously trip Unsafe expanded-pixel cap"
    );

    // End-to-end directory preview coalesces all 200 identical rows cleanly.
    let pack_dir = tmp.path().join("shared_pack");
    fs::create_dir_all(&pack_dir).unwrap();
    fs::write(pack_dir.join("rt64.json"), &json).unwrap();
    fs::write(pack_dir.join("shared.png"), &shared_png).unwrap();
    let preview = preview_directory_import(&pack_dir, &d, &control, None).unwrap();
    assert_eq!(preview.counts.unsafe_count, 0);
    assert_eq!(preview.counts.proven, 1);
    assert_eq!(preview.counts.coalesced_duplicates, DUP_ROWS - 1);
}

#[test]
fn canceled_preview_aborts_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('7');
    let control = PresentationGeometryControl::default();
    control
        .configure_texture_pack(TexturePackConfig::for_rom(&textures_root, &d))
        .unwrap();

    let raw_rgba16: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let proj = make_rgba16_tmem(0, &raw_rgba16);
    let tile = rgba16_tile(0, 1, 4, 1);
    let v5 = compute_admitted_rt64_v5_hash(&proj, tile).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj, tile);
    let obs = control.tile_observations_snapshot();

    // 1. Pre-canceled flag cancels directory and .nrm previews immediately.
    let pre_cancel = AtomicBool::new(true);
    let pack_dir = tmp.path().join("pack");
    fs::create_dir_all(&pack_dir).unwrap();
    assert!(matches!(
        preview_directory_import(&pack_dir, &d, &control, Some(&pre_cancel)),
        Err(TextureImportError::Pack(TexturePackError::StagingCanceled))
    ));
    let nrm_bytes = build_zip(&[(
        "mod.json",
        br#"{"id":"synth.cancel","game_id":"SYNTH","version":"1.0.0"}"#,
        0,
    )]);
    assert!(matches!(
        preview_nrm_bytes_import("cancel.nrm", nrm_bytes, &d, &control, Some(&pre_cancel)),
        Err(TextureImportError::Pack(TexturePackError::StagingCanceled))
    ));

    // 2. Mid-loop cancellation during evaluate_rt64_database stops immediately
    // after the first asset without reading remaining rows.
    const ROW_COUNT: usize = 20;
    let mut json = String::from(
        r#"{"configuration":{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"},"textures":["#,
    );
    let mut files = Vec::with_capacity(ROW_COUNT);
    for i in 0..ROW_COUNT {
        if i > 0 {
            json.push(',');
        }
        let name = format!("tex_{i}.png");
        json.push_str(&format!(
            r#"{{"hashes":{{"rt64":"{}"}},"path":"{name}"}}"#,
            v5.to_hex()
        ));
        files.push(name);
    }
    json.push_str("]}");

    let db = parse_rt64_json(json.as_bytes()).unwrap();
    let file_index = PackFileIndex::build(&files);
    let small_png = solid_png(4, 4, [1, 2, 3, 255]);
    let mid_cancel = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    let mut total_expanded = 0u64;
    let mut rows = Vec::new();
    let res = evaluate_rt64_database(
        &db,
        &file_index,
        &d,
        &obs,
        Some(&mid_cancel),
        &mut total_expanded,
        &mut rows,
        |_path| {
            reads.fetch_add(1, Ordering::Relaxed);
            mid_cancel.store(true, Ordering::Release);
            Ok((None, small_png.clone()))
        },
    );
    assert!(matches!(
        res,
        Err(TextureImportError::Pack(TexturePackError::StagingCanceled))
    ));
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "canceled preview loop must stop before reading remaining assets"
    );
}

#[test]
fn rt64_relative_backslash_normalization_and_hostile_path_rejections() {
    let files = vec![
        "sub/tex.png".to_owned(),
        "sub/nested/tile.png".to_owned(),
        "sub/tile_01.png".to_owned(),
        "sub/tile_ktx.ktx2".to_owned(),
    ];
    let index = PackFileIndex::build(&files);

    // (a) Relative Windows backslash paths normalize cleanly to '/'.
    let valid_json = br#"{
        "configuration": {"configurationVersion": 3, "hashVersion": 5, "autoPath": "rt64"},
        "textures": [
            {"hashes": {"rt64": "0000000000000001"}, "path": "sub\\tex.png"},
            {"hashes": {"rt64": "0000000000000002"}, "path": "sub\\nested\\tile.png"},
            {"hashes": {"rt64": "0000000000000003"}, "path": "sub\\tile_01"},
            {"hashes": {"rt64": "0000000000000004"}, "path": "sub\\tile_ktx"}
        ]
    }"#;
    let db = parse_rt64_json(valid_json).unwrap();
    assert_eq!(
        resolve_rt64_row_path(&db, &db.textures[0], &index),
        ResolvedAssetPath::Matched("sub/tex.png".to_owned())
    );
    assert_eq!(
        resolve_rt64_row_path(&db, &db.textures[1], &index),
        ResolvedAssetPath::Matched("sub/nested/tile.png".to_owned())
    );
    assert_eq!(
        resolve_rt64_row_path(&db, &db.textures[2], &index),
        ResolvedAssetPath::Matched("sub/tile_01.png".to_owned())
    );
    assert_eq!(
        resolve_rt64_row_path(&db, &db.textures[3], &index),
        ResolvedAssetPath::Matched("sub/tile_ktx.ktx2".to_owned())
    );

    // (b) Hostile paths (UNC, leading slash/backslash, drive letter, traversal,
    // NTFS ADS colon, NUL byte, empty component, trailing dot/space) are ALL
    // strictly rejected as Unsafe.
    let hostile = [
        r"\\server\share\x.png",
        r"\abs.png",
        "/abs.png",
        r"C:\x.png",
        r"..\escape.png",
        r"sub\..\escape.png",
        "foo:bar.png",
        "sub/bad\0.png",
        r"sub\\double.png",
        r"sub\trailing.",
        r"sub\trailing ",
    ];
    for (idx, bad) in hostile.iter().enumerate() {
        let escaped = serde_json::to_string(bad).unwrap();
        let json = format!(
            r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{idx:016x}"}},"path":{escaped}}}]}}"#
        );
        let bad_db = parse_rt64_json(json.as_bytes()).unwrap();
        let resolved = resolve_rt64_row_path(&bad_db, &bad_db.textures[0], &index);
        assert!(
            matches!(resolved, ResolvedAssetPath::Unsafe(_)),
            "hostile path {bad:?} must be rejected as Unsafe, got {resolved:?}"
        );
    }
}

#[test]
fn rt64_extensionless_stem_probing_png_ktx2_and_symlink_fail_closed() {
    use fn64_render_wgpu::texture_pack::encode_ktx2_rgba8;

    let tmp = tempfile::tempdir().unwrap();
    let textures_root = tmp.path().join("textures");
    let d = rom_sha('8');
    let control = PresentationGeometryControl::default();
    control
        .configure_texture_pack(TexturePackConfig::for_rom(&textures_root, &d))
        .unwrap();

    // Observe two distinct admitted RT64 v5 tiles.
    let raw_a: [u8; 8] = [0xF8, 0x01, 0x07, 0xC1, 0x00, 0x3F, 0xFF, 0xFF];
    let raw_b: [u8; 8] = [0x00, 0x3F, 0xFF, 0xFF, 0xF8, 0x01, 0x07, 0xC1];
    let proj_a = make_rgba16_tmem(0, &raw_a);
    let proj_b = make_rgba16_tmem(0, &raw_b);
    let tile = rgba16_tile(0, 1, 4, 1);
    let v5_a = compute_admitted_rt64_v5_hash(&proj_a, tile).unwrap();
    let v5_b = compute_admitted_rt64_v5_hash(&proj_b, tile).unwrap();
    control.texture_pack().record_observed_tmem_tile(&proj_a, tile);
    control.texture_pack().record_observed_tmem_tile(&proj_b, tile);

    // Build a directory pack with Windows backslash PNG + extensionless PNG + extensionless KTX2.
    let pack_dir = tmp.path().join("community_pack");
    fs::create_dir_all(pack_dir.join("sub")).unwrap();
    let png_bytes = solid_png(4, 4, [11, 22, 33, 255]);
    let ktx2_bytes = encode_ktx2_rgba8(4, 4, &[&[44, 55, 66, 255].repeat(16)], true).unwrap();
    fs::write(pack_dir.join("sub/tile_01.png"), &png_bytes).unwrap();
    fs::write(pack_dir.join("sub/tile_02.ktx2"), &ktx2_bytes).unwrap();

    let rt64_json = format!(
        r#"{{
            "configuration": {{"configurationVersion": 3, "hashVersion": 5, "autoPath": "rt64"}},
            "textures": [
                {{"hashes": {{"rt64": "{}"}}, "path": "sub/tile_01"}},
                {{"hashes": {{"rt64": "{}"}}, "path": "sub\\tile_02"}}
            ]
        }}"#,
        v5_a.to_hex(),
        v5_b.to_hex(),
    );
    fs::write(pack_dir.join("rt64.json"), rt64_json).unwrap();

    let preview = preview_directory_import(&pack_dir, &d, &control, None).unwrap();
    assert_eq!(preview.counts.unsafe_count, 0);
    assert_eq!(preview.counts.proven, 2);
    assert_eq!(preview.rows[0].source_path, "sub/tile_01.png");
    assert_eq!(preview.rows[1].source_path, "sub/tile_02.ktx2");

    let committed =
        confirm_import_preview(&preview, false, &textures_root, &control, None, None).unwrap();
    assert_eq!(committed.report.matched.len(), 2);

    // Deterministic order: when both .png and .ktx2 exist for an extensionless
    // stem, .png is chosen first; missing stems remain Unmatched.
    let index = PackFileIndex::build(&[
        "sub/both.ktx2".to_owned(),
        "sub/both.png".to_owned(),
        "sub/only_ktx.ktx2".to_owned(),
    ]);
    let probe_db = parse_rt64_json(
        br#"{
            "configuration": {"configurationVersion": 3, "hashVersion": 5, "autoPath": "rt64"},
            "textures": [
                {"hashes": {"rt64": "0000000000000001"}, "path": "sub/both"},
                {"hashes": {"rt64": "0000000000000002"}, "path": "sub/only_ktx"},
                {"hashes": {"rt64": "0000000000000003"}, "path": "sub/missing"}
            ]
        }"#,
    )
    .unwrap();
    assert_eq!(
        resolve_rt64_row_path(&probe_db, &probe_db.textures[0], &index),
        ResolvedAssetPath::Matched("sub/both.png".to_owned())
    );
    assert_eq!(
        resolve_rt64_row_path(&probe_db, &probe_db.textures[1], &index),
        ResolvedAssetPath::Matched("sub/only_ktx.ktx2".to_owned())
    );
    assert!(matches!(
        resolve_rt64_row_path(&probe_db, &probe_db.textures[2], &index),
        ResolvedAssetPath::Unmatched(_)
    ));

    // Symlink target behind an extensionless stem fails closed (flagged Unsafe,
    // never matched or imported).
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_pack = tmp.path().join("sym_pack");
        fs::create_dir_all(sym_pack.join("sub")).unwrap();
        let outside = tmp.path().join("outside.png");
        fs::write(&outside, &png_bytes).unwrap();
        symlink(&outside, sym_pack.join("sub/tile_01.png")).unwrap();
        fs::write(
            sym_pack.join("rt64.json"),
            format!(
                r#"{{"configuration":{{"configurationVersion":3,"hashVersion":5,"autoPath":"rt64"}},"textures":[{{"hashes":{{"rt64":"{}"}},"path":"sub/tile_01"}}]}}"#,
                v5_a.to_hex()
            ),
        )
        .unwrap();
        let sym_preview = preview_directory_import(&sym_pack, &d, &control, None).unwrap();
        assert_eq!(sym_preview.counts.proven, 0);
        assert!(sym_preview.counts.unsafe_count >= 1);
        assert!(sym_preview.has_blocking_unsafe_or_malformed);
    }
}
