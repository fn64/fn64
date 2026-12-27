use super::*;
use crate::cfg::build_cfg;

pub(super) const BASE: u32 = 0x8000_4000;
const PI: u32 = BASE + 0x1000;
const WAIT: u32 = PI + 0x80;
pub(super) const SLOT: u32 = 0x8020_0000;

pub(super) fn image<'a>(words: &'a [u32], cfg: &'a Cfg) -> Image<'a> {
    Image {
        base: BASE,
        words,
        cfg,
        calls: cfg.direct_calls.iter().copied().collect(),
        pi: PI,
        recv: WAIT,
        rom_len: 0x8000,
    }
}
pub(super) fn cfg(words: &[u32]) -> Cfg {
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    build_cfg("fixture", &bytes, BASE, &[BASE])
}
pub(super) fn jal(target: u32) -> u32 {
    0x0c00_0000 | ((target >> 2) & 0x03ff_ffff)
}
fn loader() -> Vec<u32> {
    vec![
        0x27bd_ffe0,
        0xafbf_001c, // frame
        0x2407_2000,
        0x1080_0006,
        0x2408_0010,
        0x2402_0001,
        0x1482_000e,
        0x2407_2000,
        0x2407_3000,
        0x2408_0020, // second mode
        0x3c09_8020,
        0x3c10_8003,
        0xafa9_0010,
        0xafa8_0014,
        0x2406_0000,
        jal(PI),
        0xafb0_0018,
        0x0200_2021,
        0x2405_0000,
        jal(WAIT),
        0x2406_0001,
        0x8fbf_001c,
        0x03e0_0008,
        0x27bd_0020,
    ]
}

#[test]
fn finite_pi_mode_order_keeps_correlated_arguments_and_wait() {
    let words = loader();
    let graph = cfg(&words);
    let boot = image(&words, &graph);
    let a = Transfer {
        device: 0x2000,
        dest: SLOT,
        len: 16,
    };
    let b = Transfer {
        device: 0x3000,
        dest: SLOT,
        len: 32,
    };
    for modes in [[1, 0], [0, 1]] {
        for i in modes {
            assert_eq!(single(&boot, BASE, i), Some(Some([a, b][i as usize])))
        }
    }
    assert_eq!(single(&boot, BASE, 2), Some(None));
    for (i, change) in [
        (20, 0x2406_0000),
        (17, 0x2404_0004),
        (14, 0x2406_0001),
        (16, 0),
    ] {
        let mut broken = words.clone();
        broken[i] = change;
        assert!(single(&image(&broken, &cfg(&broken)), BASE, 1).is_none());
    }
}

fn captured(bytes: Vec<u8>) -> BootCaptureBankV1 {
    BootCaptureBankV1 {
        bank: "capture".into(),
        va_start: SLOT - 8,
        va_end: SLOT - 8 + bytes.len() as u32,
        physical_start: (SLOT & 0x1fff_ffff) - 8,
        bytes_sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes,
        generation: 0,
        seed_roots: vec![SLOT - 8, SLOT + 4],
    }
}

#[test]
fn finite_pi_catalog_selects_complete_images_and_keeps_prefix() {
    use crate::dense_aot_pack::{build_dense_aot_pack_v1, DenseAotGenerationInput};
    use crate::generation_topology::build_generation_topology_with_boot_captures_v1;
    use crate::runtime_generation_catalog::build_backed_dense_generation_catalog_with_boot_captures_v1;
    use fn64_cpu_runtime::GuestPc;
    let mut bytes = vec![0; 0x4000];
    bytes[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
    bytes[8..12].copy_from_slice(&BASE.to_be_bytes());
    bytes[0x2000..0x2010].fill(7);
    bytes[0x3000..0x3020].fill(8);
    let rom = crate::normalize(&bytes).unwrap();
    let mut captures = vec![captured([vec![9; 8], vec![7; 16]].concat())];
    let a = Transfer {
        device: 0x2000,
        dest: SLOT,
        len: 16,
    };
    let b = Transfer {
        device: 0x3000,
        dest: SLOT,
        len: 32,
    };
    let (key, i) = replacement(&rom, &captures, &[b, a]).unwrap();
    assert_eq!(replacement(&rom, &captures, &[a, b]), Some((key, i)));
    for bad in [
        Transfer {
            dest: SLOT + 4,
            ..b
        },
        Transfer { len: 0, ..b },
        Transfer {
            device: 0x0500_1000,
            ..b
        },
        Transfer {
            device: 0x3ff0,
            ..b
        },
    ] {
        assert!(replacement(&rom, &captures, &[a, bad]).is_none());
    }
    split_capture(&mut captures, i, key.va_start);
    assert_eq!(captures[0].bytes, [9; 8]);
    assert_eq!(captures[0].seed_roots, [SLOT - 8]);
    assert_eq!(captures[1].seed_roots, [SLOT + 4]);
    let recipe = flat_overlay_recipe_for_candidate(&rom, key).unwrap();
    let pack = build_dense_aot_pack_v1(
        &rom,
        &[
            DenseAotGenerationInput {
                name: "boot",
                source_rom_start: 0x1000,
                source_rom_end: 0x1100,
                load_start: BASE,
                text_start: BASE,
                text_end: BASE + 256,
                data_start: BASE + 256,
                data_end: BASE + 256,
                bss_start: BASE + 256,
                bss_end: BASE + 256,
            },
            DenseAotGenerationInput::from(("replacement", &recipe)),
        ],
    )
    .unwrap();
    let topology = build_generation_topology_with_boot_captures_v1(
        &rom,
        &pack,
        "boot",
        b"fixture",
        &[recipe],
        &captures,
    )
    .unwrap();
    let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
        &rom, &pack, &topology, &captures,
    )
    .unwrap();
    let pc = GuestPc::new(SLOT + 4);
    let pa = SLOT & 0x1fff_ffff;
    let old = catalog.activate_for_fetch_with_physical(pc, |_| 7).unwrap();
    catalog.invalidate_physical_write(pa, pa + 8).unwrap();
    assert!(catalog
        .activate_for_fetch_with_physical(pc, |p| if p < pa + 8 { 8 } else { 7 })
        .is_err());
    catalog.invalidate_physical_write(pa + 8, pa + 32).unwrap();
    let new = catalog.activate_for_fetch_with_physical(pc, |_| 8).unwrap();
    assert_ne!(old.generation, new.generation);
    assert_eq!(new.generation.get(), pack.generations[1].bank_id);
    assert!(catalog
        .activate_for_fetch_with_physical(GuestPc::new(SLOT - 8), |_| 9)
        .is_ok());
    catalog.invalidate_physical_write(pa, pa + 16).unwrap();
    assert_eq!(
        catalog
            .activate_for_fetch_with_physical(pc, |p| if p < pa + 16 { 7 } else { 8 })
            .unwrap()
            .generation,
        old.generation
    );
    assert!(catalog
        .activate_for_fetch_with_physical(GuestPc::new(SLOT + 20), |p| if p < pa + 16 {
            7
        } else {
            8
        })
        .is_err());
}

#[test]
fn finite_pi_pointer_list_bounds_and_order() {
    let mut words = vec![0; 40];
    words[..3].copy_from_slice(&[SLOT, 1, BASE + 16]);
    words[4..8].copy_from_slice(&[2, BASE + 32, 0, 0]);
    words[8..10].copy_from_slice(&[BASE + 64, BASE + 96]);
    words[16..24].copy_from_slice(&[0, 0x2000, 0x2011, SLOT, SLOT + 24, SLOT, SLOT, 0]);
    words[24..32].copy_from_slice(&[
        0,
        0x4000,
        0x4030,
        SLOT + 24,
        SLOT + 80,
        SLOT + 24,
        SLOT + 24,
        0,
    ]);
    let graph = cfg(&[0x03e0_0008, 0]);
    let valid = |w: &[u32]| lists::row(&image(w, &graph), BASE, 0).is_some();
    assert!(valid(&words));
    assert!(!valid(&words[..31]));
    assert!(!valid(&words[..7]));
    for (index, change) in [
        (4, 0),
        (4, u32::MAX),
        (8, BASE + 3),
        (9, BASE + 64),
        (18, 0x1fff),
        (20, SLOT + 17),
        (27, SLOT + 16),
        (27, SLOT + 32),
        (30, SLOT + 28),
        (31, 0xffff_ffff),
    ] {
        let mut altered = words.clone();
        altered[index] = change;
        assert!(!valid(&altered), "field {index}");
    }
}

pub(super) fn chunk_loader() -> Vec<u32> {
    let mut words = vec![
        0x27bd_ff80,
        0xafbf_007c,
        0x0080_8021,
        0x00a0_8821,
        0x30c8_0001,
        0x00c8_9021,
        0x0206_a021,
        0x1100_0002,
        0,
        0x9295_0000, // preserve odd byte
        0x27b3_0038,
        0x0260_2021,
        0x27a5_0050,
        jal(BASE + 256),
        0x2406_0001,
        0x2e48_0011,
        0x1500_0002,
        0x0240_b021,
        0x2416_0010, // min(remaining,16)
        0x0220_3821,
        0x2406_0000,
        0xafb0_0010,
        0xafb6_0014,
        jal(PI),
        0xafb3_0018,
        0x0260_2021,
        0x2405_0000,
        jal(WAIT),
        0x2406_0001,
        0x0216_8021,
        0x0256_9023,
        0x1640_ffef,
        0x0236_8821,
        0x3288_0001,
        0x1100_0002,
        0,
        0xa295_0000,
        0x8fbf_007c,
        0x03e0_0008,
        0x27bd_0080,
    ];
    words.resize(64, 0);
    words.extend([
        0x3c02_8000,
        0x2442_1000,
        0xac82_0000,
        0xac82_0004,
        0xac80_0008,
        0xac80_000c,
        0xac86_0010,
        0x03e0_0008,
        0xac85_0014,
    ]);
    words
}

#[test]
fn finite_pi_short_final_chunk_odd_restore_and_cursor_steps() {
    let words = chunk_loader();
    let valid = |w: &[u32], len| {
        lists::chunked(
            &image(w, &cfg(w)),
            BASE,
            Transfer {
                dest: SLOT,
                device: 0x2000,
                len,
            },
        )
        .is_some()
    };
    for n in [2, 16, 32, 38, 39] {
        assert!(valid(&words, n), "len {n}")
    }
    for i in [22, 24, 28, 29, 30, 32, 36] {
        let mut altered = words.clone();
        altered[i] = 0;
        assert!(!valid(&altered, 37), "word {i}");
    }
}

#[test]
fn finite_pi_only_resolved_switch_arms_supply_arguments() {
    use crate::cfg::build_cfg_with_indirect;
    let entry = BASE + 40;
    let mut words = vec![
        0x0100_0008,
        0, // jr t0
        jal(entry),
        0x2404_0001,
        0x03e0_0008,
        0,
        jal(entry),
        0x0000_2021,
        0x03e0_0008,
        0,
    ];
    words.extend(loader());
    let sets = |w: &[u32], arms| {
        let bytes: Vec<_> = w.iter().flat_map(|w| w.to_be_bytes()).collect();
        let graph = build_cfg_with_indirect(
            "fixture",
            &bytes,
            BASE,
            &[BASE],
            &BTreeMap::from([(BASE, arms)]),
        );
        switch_sets(&image(w, &graph))
    };
    let arms = vec![BASE + 8, BASE + 24];
    let groups = sets(&words, arms.clone());
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0]
            .1
            .iter()
            .map(|w| (w.device, w.len))
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([(0x2000, 16), (0x3000, 32)])
    );
    assert!(sets(&words, vec![BASE + 8]).is_empty());
    words[3] = 0x8fa4_0010;
    assert!(sets(&words, arms).is_empty());
}
