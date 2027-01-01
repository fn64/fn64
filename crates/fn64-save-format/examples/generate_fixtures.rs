//! Deterministic generator for `crates/fn64-save-format/schema/26.txt` and all
//! purely synthetic frozen fixtures in `crates/fn64-save-format/fixtures/`.
//!
//! ZERO commercial ROM bytes, titles, or hashes exist anywhere in this generator
//! or its outputs. Every non-zero RDRAM byte belongs to explicitly declared
//! synthetic sentinel regions verified by `tests/save_format.rs`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};

use fn64_save_format::codec::{BoundedAscii, BoundedBytes, BoundedVec, FixedBools, FixedBytes};
use fn64_save_format::container::{
    sha256_hex, write_archive, MediaItem, SaveArchiveBuilder,
};
use fn64_save_format::manifest::{
    Card, ExtensionCheckpointRef, GameIdentity, MachineDescriptor, Manifest, MediaKind,
    ModProfilePolicy, OptionalDescriptor, Picture, SaveKind, SessionPolicy, CONTAINER_FORMAT,
    CONTROLLER_PAK_BANK_BYTES, EXTENSION_CHECKPOINT_BYTES, MIMETYPE, PICTURE_RGBA_BYTES,
};
use fn64_save_format::v26::{
    self, AccessoryLink, AiDmaRequest, CartridgeChipKind, ColorImage, ControllerPakMeta,
    DepthSurface, HiddenCoveragePage, HiddenRdpMemory, ImageFormat, LoadedRspTask, OsTaskHeader,
    PendingAi, PhysicalAddress, PixelSize, PortAccessory, PortEntry, PortState, PrimColor,
    PrimDepth, RdpRendererState, RdpScissorRect, RendererResidual, RspBootImageEntry,
    RspOverlayRegisters, RspRegisters, RspTaskLineageEntry, RspTaskLineagePhase, SetConvertState,
    SetKeyGbState, SetKeyRState, SoleThreadRef, SwapAccessory, TaskMicrocodeDataIdentity,
    TextureImage, TileAddressMode, TileDescriptor, TileKeptState, TileSize, TlbEntry,
};

/// Synthetic normalized game digest (SHA-256 of `"fn64-synthetic-test-cartridge-v1"`).
fn synthetic_game_sha256() -> String {
    sha256_hex(b"fn64-synthetic-test-cartridge-v1")
}

fn synthetic_game_sha256_bytes() -> [u8; 32] {
    Sha256::digest(b"fn64-synthetic-test-cartridge-v1").into()
}

fn synthetic_pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(((i * 31) ^ (i >> 3)) as u8))
        .collect()
}

fn synthetic_picture() -> Picture {
    let mut rgba = vec![0u8; PICTURE_RGBA_BYTES];
    for y in 0..120usize {
        for x in 0..160usize {
            let idx = (y * 160 + x) * 4;
            rgba[idx] = ((x * 255) / 159) as u8;
            rgba[idx + 1] = ((y * 255) / 119) as u8;
            rgba[idx + 2] = ((x ^ y) & 0xFF) as u8;
            rgba[idx + 3] = 0xFF;
        }
    }
    Picture::try_new(rgba).expect("valid 160x120 RGBA picture")
}

fn build_v26_basic_archive() -> Vec<u8> {
    let mut machine = v26::Machine::minimal_valid();
    machine.cart.chip_kind = CartridgeChipKind::Eeprom4k;
    machine.ports.ports[0] = PortEntry {
        accessory: PortAccessory {
            state: PortState::StandardControllerControllerPak,
            link: AccessoryLink::Wired,
            unlocked: false,
            motor_on: false,
        },
        pak: Some(ControllerPakMeta {
            bank_count: 1,
            active_bank: 0,
        }),
    };

    let eeprom = MediaItem::cartridge(MediaKind::Eeprom4k, synthetic_pattern(0x11, 512)).unwrap();
    let pak1 = MediaItem::controller_pak(1, 1, 0, synthetic_pattern(0x22, CONTROLLER_PAK_BANK_BYTES))
        .unwrap();

    let builder = SaveArchiveBuilder {
        save_id: "synthetic-v26-basic-0001".into(),
        revision: 1,
        game_sha256: synthetic_game_sha256(),
        media: vec![eeprom, pak1],
        machine: Some(machine),
        session: None,
        extension_bin: None,
        card: Some(Card {
            title: Some("Synthetic Basic Fixture".into()),
            note: Some("Deterministic F26 test fixture with EEPROM-4K and Port 1 Pak.".into()),
            saved_at_ms: Some(1_798_761_600_000),
            play_time_s: Some(42),
            request_instant: Some(1_562_400),
            capture_instant: Some(1_562_500),
            overshoot_delta: Some(100),
        }),
        picture: Some(synthetic_picture()),
    };
    write_archive(&builder).expect("build basic v26 archive")
}

fn build_v26_rich_archive() -> Vec<u8> {
    let mut machine = v26::Machine::minimal_valid();
    // Synthetic RDRAM regions: 0x1000..0x1010 (base sentinel) + 0x2000..0x2040 (rich sentinel).
    machine.rdram.bytes.as_mut_slice()[0x2000..0x2040].copy_from_slice(&synthetic_pattern(0x5A, 64));

    machine.timing.predecessor = Some(0x2408_0001);
    machine.timing.icache_tags[0] = 0x8000_1000;
    machine.timing.dcache_tags[0] = 0x8000_2000;

    // CPU: WideTransfer PC, FCSR with bit 23 set, LLbit set, TLB entry 0 populated.
    machine.cpu.pc = 0x8000_2000;
    machine.cpu.wide_pc = Some(0xFFFF_FFFF_8000_2000);
    machine.cpu.gprs[1] = 0x1234_5678_9ABC_DEF0;
    machine.cpu.physical_fgrs[0] = 0x3FF0_0000_0000_0000;
    machine.cpu.fcsr = 1 << 23;
    machine.cpu.ll_bit = true;
    machine.cpu.cop0_wired = 4;
    machine.cpu.cop0_random_phase = 19;
    machine.cpu.tlb_entries[0] = TlbEntry {
        page_mask: 0x0000_6000,
        entry_hi: 0x0000_0000_7000_0001,
        entry_lo0: 0x0000_0017,
        entry_lo1: 0x0000_0057,
    };

    // Dormant AI slot (CONTROL off, nonzero len, started_at == deadline <= now, 0 AI events)
    // plus armed VI event!
    machine.rcp.ai_control = 0;
    machine.rcp.ai_bitrate = 15;
    machine.rcp.current_ai = Some(PendingAi {
        paused_remaining: Some(4096),
        id: 1,
        token: 99, // Dormant placeholder token is inert.
        request: AiDmaRequest {
            dram_addr: 0x0010_0000,
            len: 2048,
            sample_rate_hz: 32_000,
        },
        started_at: 1_500_000,
        deadline: 1_500_000,
    });
    machine.residual.next_ai_dma_id = 2;

    // RSP Exact register image + overlay registers + boot image + lineage.
    let mut rsp_regs = RspRegisters::default();
    rsp_regs.gprs[2] = 0xDEAD_BEEF;
    rsp_regs.vu.regs[0] = [1, -2, 3, -4, 5, -6, 7, -8];
    rsp_regs.vu.acc_hi_mid[0] = -123_456;
    rsp_regs.vu.div_in = 0x1234;
    rsp_regs.vu.div_in_loaded = true;
    rsp_regs.vu.div_out = 0x5678;
    machine.rsp.interpreter = v26::RspInterpreter::Exact {
        registers: Box::new(rsp_regs),
    };
    machine.residual.rsp_rdram_read_epoch = Some(7);
    machine.residual.rsp_overlay_registers = Some(RspOverlayRegisters::default());
    machine.residual.rsp_boot_images = BoundedVec(vec![RspBootImageEntry {
        key: 0x0000_1000,
        bytes: BoundedBytes(vec![0xAA, 0xBB, 0xCC, 0xDD]),
    }]);
    machine.residual.loaded_rsp_task = Some(LoadedRspTask {
        task_addr: 0x0000_4000,
        admission_generation: 3,
        header: OsTaskHeader::default(),
        resumed_data_identity: None,
    });
    machine.residual.rsp_task_lineages = BoundedVec(vec![RspTaskLineageEntry {
        key: 0x0000_4000,
        admission_generation: 3,
        original_header: OsTaskHeader::default(),
        data_identity: Some(TaskMicrocodeDataIdentity {
            addr: 0x0000_5000,
            size: 512,
            sha256: [0x3C; 32],
        }),
        phase: RspTaskLineagePhase::ResumeAuthorized,
    }]);
    machine.residual.separate_fpc_csr = Some(0x0100_0000);
    machine.residual.continuing = SoleThreadRef::SoleThread;

    // Renderer attached with reserved ImageFormat::Reserved6 (R3 §8.1 C13) + hidden coverage + depth surface.
    let mut tiles = [TileKeptState::default(); 8];
    tiles[0] = TileKeptState {
        descriptor: Some(TileDescriptor {
            format: ImageFormat::Reserved6,
            size: PixelSize::Bits16,
            line_words: 8,
            tmem_word: 64,
            palette: 2,
            t: TileAddressMode {
                mirror: true,
                clamp: false,
            },
            mask_t: 5,
            shift_t: 0,
            s: TileAddressMode {
                mirror: false,
                clamp: true,
            },
            mask_s: 5,
            shift_s: 1,
        }),
        size: Some(TileSize {
            low_s: 0,
            low_t: 0,
            high_s: 124,
            high_t: 124,
        }),
    };
    let mut tmem_bytes = FixedBytes::zeroed();
    tmem_bytes.as_mut_slice()[0..16].copy_from_slice(&synthetic_pattern(0x77, 16));
    machine.rdp.work_drawing[0] = Some([0xEF00_0000, 0x0000_0001]);
    machine.rdp.renderer_present = true;
    machine.rdp.renderer = Some(Box::new(RdpRendererState {
        other_mode_high: 0x0008_0000,
        other_mode_low: 0x0000_4000,
        color_image: Some(ColorImage {
            format: ImageFormat::Rgba,
            size: PixelSize::Bits16,
            width: 320,
            address: PhysicalAddress {
                layout_bytes: v26::RDRAM_BYTES as u32,
                address: 0x0010_0000,
            },
        }),
        z_image: Some(v26::ZImage {
            address: PhysicalAddress {
                layout_bytes: v26::RDRAM_BYTES as u32,
                address: 0x0020_0000,
            },
        }),
        fill_color: Some(0x0001_0001),
        env_color: 0xFFFF_FFFF,
        prim_color: PrimColor {
            lod_frac: 12,
            lod_min: 1,
            color: 0x8080_80FF,
        },
        blend_color: 0x1020_3040,
        fog_color: 0x0102_0304,
        convert: Some(SetConvertState {
            k0: 175,
            k1: 43,
            k2: 89,
            k3: 222,
            k4: 114,
            k5: 42,
        }),
        key_r: Some(SetKeyRState {
            width_r: 16,
            center_r: 128,
            scale_r: 4,
        }),
        key_gb: Some(SetKeyGbState {
            width_g: 16,
            width_b: 16,
            center_g: 64,
            scale_g: 2,
            center_b: 192,
            scale_b: 8,
        }),
        prim_depth: Some(PrimDepth { z: 0x1234, dz: 0x0008 }),
        combine_low: 0x1122_3344,
        combine_high: 0x5566_7788,
        scissor: Some(RdpScissorRect {
            upper_left_x: 0,
            upper_left_y: 0,
            lower_right_x: 1280,
            lower_right_y: 960,
            mode: 0,
        }),
        texture_image: Some(TextureImage {
            format: ImageFormat::Reserved7,
            size: PixelSize::Bits16,
            width: 32,
            address: PhysicalAddress {
                layout_bytes: v26::RDRAM_BYTES as u32,
                address: 0x0008_0000,
            },
            packet_layout_bytes: v26::RDRAM_BYTES as u32,
        }),
        tiles,
        tmem_bytes,
    }));

    // Hidden coverage page 0 + depth surface.
    let mut cov_slots = Box::new([0u32; v26::HIDDEN_COVERAGE_PAGE_SLOTS]);
    cov_slots[0] = 0x0003_F801;
    machine.hidden.memory_present = true;
    machine.hidden.memory = Some(HiddenRdpMemory {
        layout_bytes: v26::RDRAM_BYTES as u32,
        coverage_pages: BoundedVec(vec![HiddenCoveragePage {
            page_index: 0,
            slots: cov_slots,
        }]),
    });

    let mut tmem_valid = FixedBools::zeroed();
    tmem_valid.0[0] = true;
    machine.residual.renderer_residual = Some(Box::new(RendererResidual {
        tile_last_load_epochs: [Some(1), None, None, None, None, None, None, None],
        tmem_next_load_epoch: 2,
        tmem_armed_load_sync: Some(1),
        tmem_valid,
        tmem_last_load_epoch: Some(1),
        target_rows: BoundedVec(vec![(0x0010_0000, 320, 240)]),
        depth_surfaces: BoundedVec(vec![DepthSurface {
            address: 0x0020_0000,
            width: 4,
            height: 2,
            packed_cells: BoundedVec(vec![0x0040_0010; 8]),
        }]),
        host_target_height: Some(240),
    }));

    // Flash1m + Port 2 (2-bank pak, active bank 1) + Port 3 swapped RumblePak.
    machine.cart.chip_kind = CartridgeChipKind::Flash1m;
    machine.ports.ports[1] = PortEntry {
        accessory: PortAccessory {
            state: PortState::StandardControllerControllerPak,
            link: AccessoryLink::Identified { motor_ready: false },
            unlocked: false,
            motor_on: false,
        },
        pak: Some(ControllerPakMeta {
            bank_count: 2,
            active_bank: 1,
        }),
    };
    machine.ports.ports[2] = PortEntry {
        accessory: PortAccessory {
            state: PortState::StandardControllerRumblePak,
            link: AccessoryLink::Removed {
                insert: SwapAccessory::RumblePak,
                since: 1_400_000,
            },
            unlocked: true,
            motor_on: false,
        },
        pak: None,
    };

    let flash = MediaItem::cartridge(MediaKind::Flash1m, synthetic_pattern(0x33, 128 * 1024)).unwrap();
    let pak2 = MediaItem::controller_pak(
        2,
        2,
        1,
        synthetic_pattern(0x44, 2 * CONTROLLER_PAK_BANK_BYTES),
    )
    .unwrap();
    let ext_bin = synthetic_pattern(0xEE, EXTENSION_CHECKPOINT_BYTES);

    let session = SessionPolicy {
        memory_rules_digest: Some(sha256_hex(b"synthetic-memory-rules-v1")),
        memory_rules_fired_sequences: vec![1, 4, 9],
        mod_profile: Some(ModProfilePolicy {
            receipt_sha256: sha256_hex(b"synthetic-mod-receipt-v1"),
            simulation_policy_sha256: sha256_hex(b"synthetic-sim-policy-v1"),
        }),
        extension_checkpoint: Some(ExtensionCheckpointRef {
            size: EXTENSION_CHECKPOINT_BYTES as u64,
            sha256: sha256_hex(&ext_bin),
        }),
    };

    let builder = SaveArchiveBuilder {
        save_id: "synthetic-v26-rich-0002".into(),
        revision: 3,
        game_sha256: synthetic_game_sha256(),
        media: vec![flash, pak2],
        machine: Some(machine),
        session: Some(session),
        extension_bin: Some(ext_bin),
        card: Some(Card {
            title: Some("Synthetic Rich Fixture".into()),
            note: Some("Exercises renderer, reserved image tags 6/7, dormant AI, Flash1M, 2-bank Pak, and extension.bin.".into()),
            saved_at_ms: Some(1_798_761_660_000),
            play_time_s: Some(3600),
            request_instant: Some(1_562_450),
            capture_instant: Some(1_562_500),
            overshoot_delta: Some(50),
        }),
        picture: Some(synthetic_picture()),
    };
    write_archive(&builder).expect("build rich v26 archive")
}

fn build_v26_media_only_archive() -> Vec<u8> {
    let sram = MediaItem::cartridge(MediaKind::Sram256k, synthetic_pattern(0x66, 32 * 1024)).unwrap();
    let pak1 = MediaItem::controller_pak(1, 1, 0, synthetic_pattern(0x77, CONTROLLER_PAK_BANK_BYTES))
        .unwrap();
    let pak4 = MediaItem::controller_pak(4, 1, 0, synthetic_pattern(0x88, CONTROLLER_PAK_BANK_BYTES))
        .unwrap();
    let builder = SaveArchiveBuilder {
        save_id: "synthetic-v26-media-only-0003".into(),
        revision: 1,
        game_sha256: synthetic_game_sha256(),
        media: vec![sram, pak1, pak4],
        machine: None,
        session: None,
        extension_bin: None,
        card: Some(Card {
            title: Some("Synthetic Media-Only Backup".into()),
            note: Some("Portable in-game SRAM + Ports 1 & 4 Controller Paks.".into()),
            saved_at_ms: Some(1_798_761_720_000),
            play_time_s: None,
            request_instant: None,
            capture_instant: None,
            overshoot_delta: None,
        }),
        picture: None,
    };
    write_archive(&builder).expect("build media-only archive")
}

fn build_v26_older_clock_archive() -> Vec<u8> {
    let mut machine = v26::Machine::minimal_valid();
    machine.timing.clock = BoundedAscii::try_new("block-v2").unwrap();
    machine.timing.rdp_policy =
        BoundedAscii::try_new("fn64.rdp-retirement.compatibility.v2").unwrap();
    machine.timing.predecessor = Some(0x0043_2021);
    machine.timing.icache_tags[3] = 0x8000_3000;
    machine.timing.dcache_tags[3] = 0x8000_4000;
    machine.cart.chip_kind = CartridgeChipKind::Eeprom4k;

    let eeprom = MediaItem::cartridge(MediaKind::Eeprom4k, synthetic_pattern(0x99, 512)).unwrap();
    let builder = SaveArchiveBuilder {
        save_id: "synthetic-v26-older-clock-0004".into(),
        revision: 1,
        game_sha256: synthetic_game_sha256(),
        media: vec![eeprom],
        machine: Some(machine),
        session: None,
        extension_bin: None,
        card: Some(Card {
            title: Some("Synthetic Older-Clock Fixture (T-CLOCK)".into()),
            note: None,
            saved_at_ms: Some(1_798_761_780_000),
            play_time_s: Some(12),
            request_instant: None,
            capture_instant: None,
            overshoot_delta: None,
        }),
        picture: None,
    };
    write_archive(&builder).expect("build older-clock archive")
}

/// Build a container-1 archive claiming future `machine.format = 99` with intact
/// verified cartridge + pak media + card + picture (Spec R4 §5.6 & §7 item 7).
fn build_v99_future_machine_archive() -> Vec<u8> {
    use crc32fast::Hasher as Crc32;
    use flate2::write::DeflateEncoder;

    let future_machine = [b"FN64MACH".as_slice(), &99u32.to_le_bytes(), b"FUTURE_BODY"].concat();
    let eeprom_bytes = synthetic_pattern(0xA1, 512);
    let pak_bytes = synthetic_pattern(0xB2, CONTROLLER_PAK_BANK_BYTES);
    let card = Card {
        title: Some("Future Format 99 Save".into()),
        note: Some("Media and card remain readable on older builds.".into()),
        saved_at_ms: Some(1_798_761_840_000),
        play_time_s: Some(99),
        request_instant: None,
        capture_instant: None,
        overshoot_delta: None,
    };
    let card_bytes = card.to_json_bytes().unwrap();
    let pic = synthetic_picture();
    let pic_bytes = pic.as_bytes().to_vec();

    let eeprom_item = MediaItem::cartridge(MediaKind::Eeprom4k, eeprom_bytes.clone()).unwrap();
    let pak_item = MediaItem::controller_pak(1, 1, 0, pak_bytes.clone()).unwrap();
    let manifest = Manifest {
        container: CONTAINER_FORMAT,
        kind: SaveKind::State,
        save_id: "synthetic-v99-future-0005".into(),
        revision: 1,
        game: GameIdentity {
            sha256: synthetic_game_sha256(),
        },
        media: vec![eeprom_item.descriptor(), pak_item.descriptor()],
        machine: Some(MachineDescriptor {
            format: 99,
            size: future_machine.len() as u64,
            sha256: sha256_hex(&future_machine),
        }),
        session: None,
        optional: vec![
            OptionalDescriptor {
                name: "card.json".into(),
                size: card_bytes.len() as u64,
                sha256: sha256_hex(&card_bytes),
            },
            OptionalDescriptor {
                name: "picture.rgba".into(),
                size: pic_bytes.len() as u64,
                sha256: sha256_hex(&pic_bytes),
            },
        ],
    };
    let manifest_bytes = manifest.to_json_bytes().unwrap();

    // Minimal deterministic ZIP writer matching container format 1.
    let members: Vec<(&str, &[u8], u16)> = vec![
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &manifest_bytes, 8),
        ("media/cart.eep", &eeprom_bytes, 8),
        ("media/pak1.mpk", &pak_bytes, 8),
        ("card.json", &card_bytes, 8),
        ("picture.rgba", &pic_bytes, 8),
        ("machine.bin", &future_machine, 8),
    ];

    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, data, method) in &members {
        let off = out.len() as u32;
        let mut h = Crc32::new();
        h.update(data);
        let crc = h.finalize();
        let comp = if *method == 0 {
            data.to_vec()
        } else {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        };
        let n = name.as_bytes();
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x0021u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(n.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(n);
        out.extend_from_slice(&comp);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0x0021u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(n.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(n);
    }
    let cd_off = out.len() as u32;
    let cd_len = cd.len() as u32;
    let count = members.len() as u16;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

// ---------------------------------------------------------------------------
// Synthetic legacy `.fn64state` fixture encoders (matching exact byte layouts
// of commits ef8d212c8, 926b1ecf3, a589d3876, and ea58d5163).
// ---------------------------------------------------------------------------

fn encode_legacy_v1_v2_payload(
    cart_bytes: Option<&[u8]>,
    paks: [Option<(u8, u8, &[u8])>; 4],
    pending_eeprom: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    // 1. SavedRunner (v1/v2)
    out.extend_from_slice(&[0u8; 32 * 20]); // SavedTlb
    out.extend_from_slice(&[0u8; 32 * 8 + 8 + 8 + 32 * 8]); // gprs, hi, lo, fgrs
    out.push(0); // fpu_cond
    out.extend_from_slice(&0u32.to_le_bytes()); // fcsr
    out.push(0); // ll_reservation = None
    out.extend_from_slice(&0u64.to_le_bytes()); // cop0_count + cop0_compare
    out.push(0); // cop0_count_write = None
    out.push(0); // cop0_compare_write = None
    out.push(0); // cop0_cond
    out.extend_from_slice(&[0u8; 4 * 4 + 8 + 4 + 8 + 5 * 4 + 8 + 6 * 4]); // cop0_status..os_interrupt_mask
    out.push(0); // thread_return_pc = None
    out.extend_from_slice(&0x8000_1000u32.to_le_bytes()); // pc
    out.push(0); // shared_tlb = None
    out.extend_from_slice(&512u64.to_le_bytes()); // icache_tags len
    out.extend_from_slice(&[0u8; 512 * 4]);

    // 2. ExecutorState (v1/v2)
    out.push(0); // continuing = None
    out.push(0); // continuing_interrupts_masked
    out.push(0); // last_resumed_thread = None
    out.extend_from_slice(&[0u8; 8 + 8 + 4 + 1 + 4]); // sim_time..cp0_compare
    out.push(0); // cp0_timer_pending
    out.extend_from_slice(&1u32.to_le_bytes()); // thread
    out.push(0); // rcp_interrupt_mask
    // ViState (all None/false/0)
    out.extend_from_slice(&[0u8; 2 + 1 + 2 + 4 + 1 + 1 + 1 + 1 + 1 + 1 + 2 + 8 + 1 + 8]);
    out.push(0); // retrace = None
    // controller_paks: [Option<ControllerPakState>; 4]
    for slot in paks {
        match slot {
            None => out.push(0),
            Some((banks, active_bank, bytes)) => {
                out.push(1);
                out.push(banks);
                out.push(active_bank);
                out.extend_from_slice(bytes);
            }
        }
    }

    // 3. DeviceFabricState (v1/v2)
    out.extend_from_slice(&[0u8; 8 + 4 + 4 + 4]); // now, pi_dram_addr, pi_cart_addr, pi_status
    out.push(0); // cart_write = None
    out.extend_from_slice(&[0u8; 8]); // mi_pending, mi_mask
    out.extend_from_slice(&[0u8; 6]); // mi_interrupt_occurrences all None
    out.extend_from_slice(&[0u8; 8]); // pi_domain1, pi_domain2
    out.push(0); // pending_pi = None
    out.extend_from_slice(&[0u8; 16]); // ai regs
    out.push(0); // current_ai = None
    out.push(0); // queued_ai = None
    out.push(0); // ai_dma_address_carry
    out.extend_from_slice(&1u64.to_le_bytes()); // next_ai_dma_id
    out.extend_from_slice(&[0u8; 32]); // dpc
    out.push(0); // stalled_dpc = None
    out.extend_from_slice(&0u64.to_le_bytes()); // pending_dpc_retirements empty
    out.extend_from_slice(&0u32.to_le_bytes()); // si_dram_addr
    out.push(0); // si_dma_error
    out.push(0); // pending_si = None
    out.extend_from_slice(&[0u8; 64]); // pif_ram
    out.push(0); // pif_latch
    out.extend_from_slice(&[0u8; 4096 + 4096 + 8]); // rsp_memory
    out.extend_from_slice(&[0u8; 2 + 4 * 5]); // sp_mem_addr(2), sp_dram_addr..sp_pc
    out.push(0); // sp_semaphore
    out.push(0); // active_sp_dma = None
    out.push(0); // queued_sp_dma = None
    out.extend_from_slice(&[0u8; 14 * 4]); // vi_registers
    out.push(0); // tv_type = None
    out.push(0); // vi_field_interval = None
    out.extend_from_slice(&0u64.to_le_bytes()); // vi_epoch
    out.push(0); // pending_vi = None
    out.push(0); // pending_sp = None
    out.push(0); // pending_dp = None
    out.extend_from_slice(&0u64.to_le_bytes()); // events empty
    out.extend_from_slice(&1u64.to_le_bytes()); // next_event_sequence
    // CartridgeSaveState (v1/v2)
    match cart_bytes {
        None => out.push(0),
        Some(raw) => {
            out.push(1);
            out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
            out.extend_from_slice(raw);
        }
    }
    if pending_eeprom {
        out.push(1);
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&[0xEE; 8]);
        out.extend_from_slice(&12345u64.to_le_bytes());
    } else {
        out.push(0);
    }
    // Tail bytes representing host/rsp_phase/mmio/renderer/rdram (ignored by recovery).
    out.extend_from_slice(b"LEGACY_TAIL_IGNORED");
    out
}

fn encode_legacy_v25_payload(
    cart_bytes: Option<&[u8]>,
    paks: [Option<(u8, u8, &[u8])>; 4],
    pending_eeprom: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    // 1. SavedRunner (v25)
    out.extend_from_slice(&[0u8; 32 * 20]); // SavedTlb
    out.extend_from_slice(&[0u8; 32 * 8 + 8 + 8 + 32 * 8]); // gprs, hi, lo, fgrs
    out.push(0); // fpu_cond
    out.extend_from_slice(&0u32.to_le_bytes()); // fcsr
    out.push(0); // ll_bit
    out.extend_from_slice(&0u64.to_le_bytes()); // cop0_count + cop0_compare
    out.push(0); // cop0_count_write = None
    out.push(0); // cop0_compare_write = None
    out.push(0); // cop0_cond
    out.extend_from_slice(&[0u8; 4 * 2 + 8 * 5 + 4 * 5 + 8 + 4 * 7 + 8 * 2]); // cop0_status..cop2_latch
    out.push(0); // wide_pc = None
    out.extend_from_slice(&0u32.to_le_bytes()); // os_interrupt_mask
    out.push(0); // thread_return_pc = None
    out.extend_from_slice(&0x8000_1000u32.to_le_bytes()); // pc
    out.push(0); // shared_tlb = None
    let clock = b"block-v3";
    out.extend_from_slice(&(clock.len() as u64).to_le_bytes());
    out.extend_from_slice(clock);
    out.extend_from_slice(&512u64.to_le_bytes());
    out.extend_from_slice(&[0u8; 512 * 4]); // icache_tags
    out.extend_from_slice(&512u64.to_le_bytes());
    out.extend_from_slice(&[0u8; 512 * 4]); // dcache_tags
    out.push(0); // predecessor = None
    out.push(0); // exact_caches = None

    // 2. ExecutorState (v25)
    out.push(0); // continuing = None
    out.push(0); // continuing_interrupts_masked
    out.push(0); // last_resumed_thread = None
    out.extend_from_slice(&[0u8; 8 + 8 + 4 + 1 + 4]); // sim_time..cp0_compare
    out.push(0); // cp0_timer_pending
    out.extend_from_slice(&1u32.to_le_bytes()); // thread
    out.push(0); // rcp_interrupt_mask
    // ViState (all None/false/0)
    out.extend_from_slice(&[0u8; 2 + 1 + 2 + 4 + 1 + 1 + 1 + 1 + 1 + 1 + 2 + 8 + 1 + 8]);
    out.push(0); // retrace = None
    // accessories: [PortAccessory; 4] (state=0, link=Wired(0), unlocked=0, motor_on=0)
    for _ in 0..4 {
        out.extend_from_slice(&[0, 0, 0, 0]);
    }
    // controller_paks: [Option<ControllerPakState>; 4]
    for slot in paks {
        match slot {
            None => out.push(0),
            Some((banks, active_bank, bytes)) => {
                out.push(1);
                out.push(banks);
                out.push(active_bank);
                out.extend_from_slice(bytes);
            }
        }
    }

    // 3. DeviceFabricState (v25)
    out.extend_from_slice(&[0u8; 8 + 4 + 4 + 4]); // now, pi regs
    out.push(0); // cart_write = None
    out.extend_from_slice(&[0u8; 8]); // mi_pending, mi_mask
    out.extend_from_slice(&[0u8; 6]); // mi_interrupt_occurrences all None
    out.extend_from_slice(&[0u8; 8]); // pi_domain1, pi_domain2
    out.push(0); // pending_pi = None
    out.extend_from_slice(&0u64.to_le_bytes()); // completed_rom_to_rdram_dmas
    out.extend_from_slice(&[0u8; 16]); // ai regs
    out.push(0); // current_ai = None
    out.push(0); // queued_ai = None
    out.push(0); // ai_dma_address_carry
    out.extend_from_slice(&1u64.to_le_bytes()); // next_ai_dma_id
    out.extend_from_slice(&[0u8; 32]); // dpc
    out.push(0); // stalled_dpc = None
    out.extend_from_slice(&0u64.to_le_bytes()); // pending_dpc_retirements empty
    out.extend_from_slice(&0u64.to_le_bytes()); // pending_dpc_publications empty
    out.extend_from_slice(&0u32.to_le_bytes()); // si_dram_addr
    out.extend_from_slice(&[0u8; 8 + 1 + 1 + 512 + 1 + 512]); // diagnostics
    out.extend_from_slice(&[0u8; 2 + 4]); // si_word_addr, si_word_data
    out.push(0); // si_dma_error
    out.push(0); // pending_si = None
    out.extend_from_slice(&[0u8; 64]); // pif_ram
    out.push(0); // pif_latch
    out.extend_from_slice(&[0u8; 4096 + 4096 + 8]); // rsp_memory
    out.extend_from_slice(&[0u8; 2 + 4 + 10 + 4 + 4]); // sp_mem_addr..sp_pc
    out.push(0); // sp_semaphore
    out.push(0); // active_sp_dma = None
    out.push(0); // queued_sp_dma = None
    out.extend_from_slice(&[0u8; 14 * 4]); // vi_registers
    out.push(0); // tv_type = None
    out.push(0); // vi_field_interval = None
    out.extend_from_slice(&0u64.to_le_bytes()); // vi_epoch
    out.push(0); // pending_vi = None
    out.push(0); // pending_sp = None
    out.push(0); // sp_yield_response = RunsToCompletion
    out.push(0); // sp_full_sync = None
    out.push(0); // pending_dp = None
    out.extend_from_slice(&0u64.to_le_bytes()); // events empty
    out.extend_from_slice(&1u64.to_le_bytes()); // next_event_sequence
    // CartridgeSaveState (v25)
    match cart_bytes {
        None => out.push(0),
        Some(raw) => {
            out.push(1);
            out.extend_from_slice(&(raw.len() as u64).to_le_bytes());
            out.extend_from_slice(raw);
        }
    }
    out.extend_from_slice(&[0u8; 128]); // pi_buffer
    out.extend_from_slice(&0u32.to_le_bytes()); // pi_bus_latch
    if pending_eeprom {
        out.push(1);
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&[0xEE; 8]);
        out.extend_from_slice(&12345u64.to_le_bytes());
    } else {
        out.push(0);
    }
    out.extend_from_slice(b"LEGACY_V25_TAIL_IGNORED");
    out
}

fn wrap_fn64stat(version: u32, rom_sha: [u8; 32], payload: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(payload).unwrap();
    let compressed = enc.finish().unwrap();
    [
        b"fn64stat".as_slice(),
        &version.to_le_bytes(),
        &rom_sha,
        &Sha256::digest(&compressed),
        &compressed,
    ]
    .concat()
}

fn wrap_fn64sta2(version: u32, rom_sha: [u8; 32], payload: &[u8]) -> Vec<u8> {
    let meta = vec![1u8, 0u8]; // META_FORMAT_VERSION=1, flags=0
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(payload).unwrap();
    let compressed = enc.finish().unwrap();
    [
        b"fn64sta2".as_slice(),
        &version.to_le_bytes(),
        &rom_sha,
        &Sha256::digest(&meta),
        &(meta.len() as u32).to_le_bytes(),
        &meta,
        &Sha256::digest(&compressed),
        &compressed,
    ]
    .concat()
}

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let schema_dir = root.join("schema");
    let fixtures_dir = root.join("fixtures");
    let legacy_dir = fixtures_dir.join("legacy");
    fs::create_dir_all(&schema_dir).unwrap();
    fs::create_dir_all(&legacy_dir).unwrap();

    // 1. Write schema/26.txt directly from the codec.
    let schema = v26::schema_text();
    fs::write(schema_dir.join("26.txt"), &schema).unwrap();

    // 2. Write synthetic F26 fixtures.
    let basic = build_v26_basic_archive();
    let rich = build_v26_rich_archive();
    let media_only = build_v26_media_only_archive();
    let older_clock = build_v26_older_clock_archive();
    let future_v99 = build_v99_future_machine_archive();

    fs::write(fixtures_dir.join("v26_state_basic.fn64save"), &basic).unwrap();
    fs::write(fixtures_dir.join("v26_state_rich.fn64save"), &rich).unwrap();
    fs::write(fixtures_dir.join("v26_media_only.fn64save"), &media_only).unwrap();
    fs::write(fixtures_dir.join("v26_older_clock.fn64save"), &older_clock).unwrap();
    fs::write(fixtures_dir.join("v99_future_machine.fn64save"), &future_v99).unwrap();

    // 3. Write synthetic legacy dev-save fixtures (exact layouts of v1/v2/v25).
    let rom = synthetic_game_sha256_bytes();
    let leg_eep16 = synthetic_pattern(0x12, 2048);
    let leg_sram = synthetic_pattern(0x34, 32 * 1024);
    let leg_flash = synthetic_pattern(0x56, 128 * 1024);
    let leg_eep4 = synthetic_pattern(0x78, 512);
    let leg_pak_a = synthetic_pattern(0x9A, CONTROLLER_PAK_BANK_BYTES);
    let leg_pak_b = synthetic_pattern(0xBC, 2 * CONTROLLER_PAK_BANK_BYTES);
    let leg_pak_c = synthetic_pattern(0xDE, CONTROLLER_PAK_BANK_BYTES);
    let leg_pak_d = synthetic_pattern(0xF0, CONTROLLER_PAK_BANK_BYTES);

    let leg_v1_stat = wrap_fn64stat(
        1,
        rom,
        &encode_legacy_v1_v2_payload(
            Some(&leg_eep16),
            [Some((1, 0, &leg_pak_a)), Some((2, 1, &leg_pak_b)), None, None],
            false,
        ),
    );
    let leg_v1_sta2 = wrap_fn64sta2(
        1,
        rom,
        &encode_legacy_v1_v2_payload(
            Some(&leg_sram),
            [Some((1, 0, &leg_pak_a)), None, Some((1, 0, &leg_pak_c)), None],
            false,
        ),
    );
    let leg_v2_sta2 = wrap_fn64sta2(
        2,
        rom,
        &encode_legacy_v1_v2_payload(
            Some(&leg_flash),
            [None, Some((2, 0, &leg_pak_b)), None, Some((1, 0, &leg_pak_d))],
            false,
        ),
    );
    let leg_v25_sta2 = wrap_fn64sta2(
        25,
        rom,
        &encode_legacy_v25_payload(
            Some(&leg_eep4),
            [Some((1, 0, &leg_pak_a)), Some((1, 0, &leg_pak_c)), None, None],
            false,
        ),
    );
    let leg_v25_unfinished = wrap_fn64sta2(
        25,
        rom,
        &encode_legacy_v25_payload(
            Some(&leg_eep4),
            [Some((1, 0, &leg_pak_a)), None, None, None],
            true,
        ),
    );

    fs::write(legacy_dir.join("v1_fn64stat.fn64state"), &leg_v1_stat).unwrap();
    fs::write(legacy_dir.join("v1_fn64sta2.fn64state"), &leg_v1_sta2).unwrap();
    fs::write(legacy_dir.join("v2_fn64sta2.fn64state"), &leg_v2_sta2).unwrap();
    fs::write(legacy_dir.join("v25_fn64sta2.fn64state"), &leg_v25_sta2).unwrap();
    fs::write(
        legacy_dir.join("v25_unfinished_eeprom.fn64state"),
        &leg_v25_unfinished,
    )
    .unwrap();

    // 4. Write fixtures_manifest.toml with exact SHA-256 digests and expected media hashes.
    let manifest_toml = format!(
        r#"# Generated by `cargo run -p fn64-save-format --example generate_fixtures`.
# Purely synthetic fixtures: ZERO commercial ROM bytes, titles, or hashes.

[meta]
generator = "crates/fn64-save-format/examples/generate_fixtures.rs"
synthetic_game_sha256 = "{game}"
schema_26_sha256 = "{schema_sha}"

[[fixtures]]
path = "fixtures/v26_state_basic.fn64save"
kind = "state"
format = 26
sha256 = "{basic_sha}"
rdram_nonzero_regions = [[0x1000, 0x1010]]

[[fixtures]]
path = "fixtures/v26_state_rich.fn64save"
kind = "state"
format = 26
sha256 = "{rich_sha}"
rdram_nonzero_regions = [[0x1000, 0x1010], [0x2000, 0x2040]]

[[fixtures]]
path = "fixtures/v26_media_only.fn64save"
kind = "media-only"
format = 0
sha256 = "{media_sha}"
rdram_nonzero_regions = []

[[fixtures]]
path = "fixtures/v26_older_clock.fn64save"
kind = "state"
format = 26
sha256 = "{older_sha}"
rdram_nonzero_regions = [[0x1000, 0x1010]]

[[fixtures]]
path = "fixtures/v99_future_machine.fn64save"
kind = "state"
format = 99
sha256 = "{future_sha}"
rdram_nonzero_regions = []

[[legacy_fixtures]]
path = "fixtures/legacy/v1_fn64stat.fn64state"
reference_commit = "ef8d212c8"
wrapper = "fn64stat"
format = 1
sha256 = "{leg_v1_stat_sha}"
expected_cart_kind = "eeprom-16k"
expected_cart_sha256 = "{leg_eep16_sha}"
expected_paks = [
    {{ port = 1, banks = 1, active_bank = 0, sha256 = "{leg_pak_a_sha}" }},
    {{ port = 2, banks = 2, active_bank = 1, sha256 = "{leg_pak_b_sha}" }},
]

[[legacy_fixtures]]
path = "fixtures/legacy/v1_fn64sta2.fn64state"
reference_commit = "926b1ecf3"
wrapper = "fn64sta2"
format = 1
sha256 = "{leg_v1_sta2_sha}"
expected_cart_kind = "sram-256k"
expected_cart_sha256 = "{leg_sram_sha}"
expected_paks = [
    {{ port = 1, banks = 1, active_bank = 0, sha256 = "{leg_pak_a_sha}" }},
    {{ port = 3, banks = 1, active_bank = 0, sha256 = "{leg_pak_c_sha}" }},
]

[[legacy_fixtures]]
path = "fixtures/legacy/v2_fn64sta2.fn64state"
reference_commit = "a589d3876"
wrapper = "fn64sta2"
format = 2
sha256 = "{leg_v2_sta2_sha}"
expected_cart_kind = "flash-1m"
expected_cart_sha256 = "{leg_flash_sha}"
expected_paks = [
    {{ port = 2, banks = 2, active_bank = 0, sha256 = "{leg_pak_b_sha}" }},
    {{ port = 4, banks = 1, active_bank = 0, sha256 = "{leg_pak_d_sha}" }},
]

[[legacy_fixtures]]
path = "fixtures/legacy/v25_fn64sta2.fn64state"
reference_commit = "ea58d5163"
wrapper = "fn64sta2"
format = 25
sha256 = "{leg_v25_sta2_sha}"
expected_cart_kind = "eeprom-4k"
expected_cart_sha256 = "{leg_eep4_sha}"
expected_paks = [
    {{ port = 1, banks = 1, active_bank = 0, sha256 = "{leg_pak_a_sha}" }},
    {{ port = 2, banks = 1, active_bank = 0, sha256 = "{leg_pak_c_sha}" }},
]

[[legacy_fixtures]]
path = "fixtures/legacy/v25_unfinished_eeprom.fn64state"
reference_commit = "ea58d5163"
wrapper = "fn64sta2"
format = 25
sha256 = "{leg_v25_unfin_sha}"
expected_cart_kind = "unfinished-eeprom"
expected_cart_sha256 = ""
expected_paks = [
    {{ port = 1, banks = 1, active_bank = 0, sha256 = "{leg_pak_a_sha}" }},
]
"#,
        game = synthetic_game_sha256(),
        schema_sha = sha256_hex(schema.as_bytes()),
        basic_sha = sha256_hex(&basic),
        rich_sha = sha256_hex(&rich),
        media_sha = sha256_hex(&media_only),
        older_sha = sha256_hex(&older_clock),
        future_sha = sha256_hex(&future_v99),
        leg_v1_stat_sha = sha256_hex(&leg_v1_stat),
        leg_v1_sta2_sha = sha256_hex(&leg_v1_sta2),
        leg_v2_sta2_sha = sha256_hex(&leg_v2_sta2),
        leg_v25_sta2_sha = sha256_hex(&leg_v25_sta2),
        leg_v25_unfin_sha = sha256_hex(&leg_v25_unfinished),
        leg_eep16_sha = sha256_hex(&leg_eep16),
        leg_sram_sha = sha256_hex(&leg_sram),
        leg_flash_sha = sha256_hex(&leg_flash),
        leg_eep4_sha = sha256_hex(&leg_eep4),
        leg_pak_a_sha = sha256_hex(&leg_pak_a),
        leg_pak_b_sha = sha256_hex(&leg_pak_b),
        leg_pak_c_sha = sha256_hex(&leg_pak_c),
        leg_pak_d_sha = sha256_hex(&leg_pak_d),
    );
    fs::write(fixtures_dir.join("fixtures_manifest.toml"), manifest_toml).unwrap();
    println!("Generated schema/26.txt and all synthetic fixtures cleanly.");
}
