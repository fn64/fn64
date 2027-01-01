//! Comprehensive integration test suite for `fn64-save-format` (PR 1).
//!
//! Covers Spec R4 §7 items 2–8 and 10–12:
//! - Byte-identical round-trip for every frozen F26 fixture
//! - Schema lock against `schema/26.txt`
//! - Deliberate-change gate test (added field, reordered field, changed tag, changed range)
//! - Synthetic `v26 -> v27_test` migration (tested in unit tests + wire header check here)
//! - Timing compatibility decoupling (`T-CLOCK` adaptation + dev-switch refusal + gate check)
//! - Newer-version refusal (newer container & newer machine) with read-only byte/mtime identity
//! - Full R3 §11.1 damage matrix (every row!)
//! - Stream-preserving card edit (#1011) and allowlisted sanitized export (#1012)
//! - Removable legacy recovery (v1 `fn64stat`, v1 `fn64sta2`, v2 `fn64sta2`, v25 `fn64sta2`,
//!   unfinished EEPROM write, unsupported versions 3..=24)
//! - `disposition.toml` exhaustive coverage against `schema/v25_baseline_shape.txt`
//! - Zero-ROM cleanliness check verifying every non-zero RDRAM byte matches declared regions

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crc32fast::Hasher as Crc32;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use serde::Deserialize;

use fn64_save_format::codec::{SchemaWriter, WireCodec, WireDecodeError};
use fn64_save_format::container::{
    inspect_archive, inspect_path_readonly, raw_compressed_member_slice,
    rewrite_card_preserving_streams, sanitized_export, write_archive, ArchiveStatus,
    ContainerError, MediaItem, OptionalOutcome, SanitizedExportOptions, SaveArchiveBuilder,
};
use fn64_save_format::legacy::{
    recover_from_bytes, recover_from_path_readonly, recover_to_media_archive, CartridgeRecovery,
    LegacyRecoveryError, LegacyWrapper,
};
use fn64_save_format::manifest::{
    Card, Manifest, ManifestError, MediaKind, MAX_CARD_BYTES, MIMETYPE,
};
use fn64_save_format::migrate::{decode_any_machine, MachineDecodeError};
use fn64_save_format::timing::{
    verify_all_released_timing_rules_present, TimingCompatError, TimingResolution,
    CURRENT_DEFAULT_CLOCK, CURRENT_DEFAULT_RDP_POLICY,
};
use fn64_save_format::{v26, wire_enum, wire_struct};

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "fn64-save-format-test-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------
// 1. Schema lock & deliberate-change gate tests (R4 §7 items 3 & 4)
// ---------------------------------------------------------------------------

#[test]
fn generated_schema_matches_committed_schema_26_txt() {
    let committed = fs::read_to_string(crate_root().join("schema/26.txt"))
        .expect("committed schema/26.txt must exist");
    let generated = v26::schema_text();
    assert_eq!(
        generated, committed,
        "v26 codec schema drifted from committed schema/26.txt! Bump MACHINE_FORMAT, add an \
         upgrade step, and regenerate fixtures."
    );
}

#[test]
fn deliberate_change_gate_rejects_added_reordered_tag_and_range_mutations() {
    // Baseline small projection matching v26 ClocksSection + TvType.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct BaseClocks {
        sim_time: u64,
        cp0_count: u32,
        cp0_count_phase: u8,
        tv: BaseTv,
    }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum BaseTv {
        Pal,
        Ntsc,
        Mpal,
    }
    wire_enum!(BaseTv { 0 => Pal, 1 => Ntsc, 2 => Mpal });
    wire_struct!(BaseClocks {
        sim_time: u64 ["unit=master_cycles"],
        cp0_count: u32 ["unit=half_rate_ticks"],
        cp0_count_phase: u8 ["range=0..=1"],
        tv: BaseTv,
    });

    fn render_schema<T: WireCodec>() -> String {
        let mut w = SchemaWriter::new();
        T::write_schema_body(&mut w);
        w.into_string()
    }
    let baseline = render_schema::<BaseClocks>();

    // Mutation A: one added field.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct AddedField {
        sim_time: u64,
        cp0_count: u32,
        cp0_count_phase: u8,
        tv: BaseTv,
        extra_flag: bool,
    }
    wire_struct!(AddedField {
        sim_time: u64 ["unit=master_cycles"],
        cp0_count: u32 ["unit=half_rate_ticks"],
        cp0_count_phase: u8 ["range=0..=1"],
        tv: BaseTv,
        extra_flag: bool,
    });
    assert_ne!(
        render_schema::<AddedField>(),
        baseline,
        "adding a field must break the schema lock"
    );

    // Mutation B: one reordered field.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ReorderedField {
        cp0_count: u32,
        sim_time: u64,
        cp0_count_phase: u8,
        tv: BaseTv,
    }
    wire_struct!(ReorderedField {
        cp0_count: u32 ["unit=half_rate_ticks"],
        sim_time: u64 ["unit=master_cycles"],
        cp0_count_phase: u8 ["range=0..=1"],
        tv: BaseTv,
    });
    assert_ne!(
        render_schema::<ReorderedField>(),
        baseline,
        "reordering fields must break the schema lock"
    );

    // Mutation C: one changed enum tag.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ChangedTagTv {
        Pal,
        Ntsc,
        Mpal,
    }
    wire_enum!(ChangedTagTv { 0 => Pal, 1 => Ntsc, 9 => Mpal });
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ChangedTag {
        sim_time: u64,
        cp0_count: u32,
        cp0_count_phase: u8,
        tv: ChangedTagTv,
    }
    wire_struct!(ChangedTag {
        sim_time: u64 ["unit=master_cycles"],
        cp0_count: u32 ["unit=half_rate_ticks"],
        cp0_count_phase: u8 ["range=0..=1"],
        tv: ChangedTagTv,
    });
    assert_ne!(
        render_schema::<ChangedTag>(),
        baseline,
        "changing an enum tag must break the schema lock"
    );

    // Mutation D: one changed range metadata.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct ChangedRange {
        sim_time: u64,
        cp0_count: u32,
        cp0_count_phase: u8,
        tv: BaseTv,
    }
    wire_struct!(ChangedRange {
        sim_time: u64 ["unit=master_cycles"],
        cp0_count: u32 ["unit=half_rate_ticks"],
        cp0_count_phase: u8 ["range=0..=3"],
        tv: BaseTv,
    });
    assert_ne!(
        render_schema::<ChangedRange>(),
        baseline,
        "changing a field range must break the schema lock"
    );
}

// ---------------------------------------------------------------------------
// 2. Frozen synthetic fixtures: round-trip, zero-ROM cleanliness & digests
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct FixturesManifest {
    meta: FixturesMeta,
    fixtures: Vec<FixtureRecord>,
    legacy_fixtures: Vec<LegacyFixtureRecord>,
}

#[derive(Deserialize)]
struct FixturesMeta {
    synthetic_game_sha256: String,
    schema_26_sha256: String,
}

#[derive(Deserialize)]
struct FixtureRecord {
    path: String,
    kind: String,
    format: u32,
    sha256: String,
    rdram_nonzero_regions: Vec<[usize; 2]>,
}

#[derive(Deserialize)]
struct LegacyFixtureRecord {
    path: String,
    wrapper: String,
    format: u32,
    sha256: String,
    expected_cart_kind: String,
    expected_cart_sha256: String,
    expected_paks: Vec<ExpectedLegacyPak>,
}

#[derive(Deserialize)]
struct ExpectedLegacyPak {
    port: u8,
    banks: u8,
    active_bank: u8,
    sha256: String,
}

#[test]
fn frozen_fixtures_round_trip_byte_identically_and_contain_zero_rom_bytes() {
    let root = crate_root();
    let manifest_raw = fs::read_to_string(root.join("fixtures/fixtures_manifest.toml"))
        .expect("fixtures_manifest.toml");
    let manifest: FixturesManifest = toml::from_str(&manifest_raw).expect("parse fixtures manifest");

    let schema_bytes = fs::read(root.join("schema/26.txt")).expect("read schema/26.txt");
    assert_eq!(
        fn64_save_format::container::sha256_hex(&schema_bytes),
        manifest.meta.schema_26_sha256
    );

    for rec in &manifest.fixtures {
        let full_path = root.join(&rec.path);
        let bytes = fs::read(&full_path).expect("read fixture");
        assert_eq!(
            fn64_save_format::container::sha256_hex(&bytes),
            rec.sha256,
            "fixture digest mismatch for {}",
            rec.path
        );

        let inspected = inspect_archive(&bytes, Some(&manifest.meta.synthetic_game_sha256));
        match (rec.kind.as_str(), rec.format) {
            ("state", 26) => {
                assert_eq!(
                    inspected.status,
                    ArchiveStatus::ReadyState,
                    "fixture {} must load cleanly",
                    rec.path
                );
                let machine = inspected.machine.as_ref().expect("decoded v26 machine");

                // Verify byte-identical machine payload round-trip.
                let encoded_once = machine.encode_payload();
                let decoded_again = v26::Machine::decode_payload(&encoded_once)
                    .expect("re-decode v26 payload");
                decoded_again.validate().expect("re-validate");
                assert_eq!(decoded_again.encode_payload(), encoded_once);
                assert_eq!(*machine.as_ref(), decoded_again);

                // Verify byte-identical container round-trip.
                let m = inspected.manifest.as_ref().unwrap();
                let media_items = inspected
                    .recovered_media
                    .iter()
                    .map(|rm| MediaItem {
                        kind: rm.descriptor.kind,
                        port: rm.descriptor.port,
                        banks: rm.descriptor.banks,
                        active_bank: rm.descriptor.active_bank,
                        bytes: rm.bytes.clone(),
                    })
                    .collect();
                let rebuilt = write_archive(&SaveArchiveBuilder {
                    save_id: m.save_id.clone(),
                    revision: m.revision,
                    game_sha256: m.game.sha256.clone(),
                    media: media_items,
                    machine: Some(decoded_again),
                    session: m.session.clone(),
                    extension_bin: inspected.extension_bin.clone(),
                    card: match inspected.card {
                        OptionalOutcome::Present(c) => Some(c),
                        _ => None,
                    },
                    picture: match inspected.picture {
                        OptionalOutcome::Present(p) => Some(p),
                        _ => None,
                    },
                })
                .expect("re-encode fixture archive");
                assert_eq!(
                    rebuilt, bytes,
                    "container re-encode must be byte-identical for {}",
                    rec.path
                );

                // Zero-ROM check (R4 §7 item 12): every non-zero RDRAM byte must lie strictly
                // inside the generator's declared synthetic sentinel regions.
                let rdram = machine.rdram.bytes.as_slice();
                for (offset, &byte) in rdram.iter().enumerate() {
                    if byte != 0 {
                        let in_declared = rec
                            .rdram_nonzero_regions
                            .iter()
                            .any(|&[start, end]| offset >= start && offset < end);
                        assert!(
                            in_declared,
                            "unexpected non-zero RDRAM byte {byte:#04x} at {offset:#x} in {}",
                            rec.path
                        );
                    }
                }
            }
            ("media-only", 0) => {
                assert_eq!(inspected.status, ArchiveStatus::ReadyMediaOnly);
                assert!(inspected.machine.is_none());
                assert!(!inspected.recovered_media.is_empty());
            }
            ("state", 99) => {
                assert_eq!(
                    inspected.status,
                    ArchiveStatus::NeedsNewerMachine { found_format: 99 }
                );
                assert!(inspected.machine.is_none());
                assert_eq!(inspected.recovered_media.len(), 2);
                assert!(matches!(inspected.card, OptionalOutcome::Present(_)));
                assert!(matches!(inspected.picture, OptionalOutcome::Present(_)));
            }
            other => panic!("unexpected fixture record {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Timing compatibility decoupling (R4 §5.4, T-CLOCK)
// ---------------------------------------------------------------------------

#[test]
fn timing_compatibility_adapts_older_released_clock_and_refuses_non_default_dev_switch() {
    verify_all_released_timing_rules_present().expect("all released timing names must have rules");

    let bytes = fs::read(crate_root().join("fixtures/v26_older_clock.fn64save")).unwrap();
    let inspected = inspect_archive(&bytes, None);
    assert_eq!(inspected.status, ArchiveStatus::ReadyState);
    let mut machine = *inspected.machine.unwrap();
    assert_eq!(machine.timing.clock.as_str(), "block-v2");
    assert_eq!(machine.timing.predecessor, Some(0x0043_2021));
    let icache_before = machine.timing.icache_tags.clone();
    let dcache_before = machine.timing.dcache_tags.clone();

    // Non-default developer live switch MUST refuse mismatch.
    let err = machine
        .adapt_timing_for_live("issue-v2", CURRENT_DEFAULT_RDP_POLICY, true)
        .unwrap_err();
    assert!(matches!(err, TimingCompatError::NonDefaultLiveSwitch { .. }));
    assert_eq!(machine.timing.predecessor, Some(0x0043_2021));

    // Default live session adapts cleanly: keeps cache tags, resets predecessor to None.
    let resolution = machine
        .adapt_timing_for_live(CURRENT_DEFAULT_CLOCK, CURRENT_DEFAULT_RDP_POLICY, false)
        .expect("older released clock must adapt cleanly");
    assert!(matches!(
        resolution,
        TimingResolution::AdaptToCurrent {
            reset_predecessor: true,
            ..
        }
    ));
    assert_eq!(machine.timing.predecessor, None);
    assert_eq!(machine.timing.icache_tags, icache_before);
    assert_eq!(machine.timing.dcache_tags, dcache_before);
    assert_eq!(machine.timing.clock.as_str(), CURRENT_DEFAULT_CLOCK);
    assert_eq!(machine.timing.rdp_policy.as_str(), CURRENT_DEFAULT_RDP_POLICY);

    // Exact match after adaptation.
    let exact = machine
        .adapt_timing_for_live(CURRENT_DEFAULT_CLOCK, CURRENT_DEFAULT_RDP_POLICY, false)
        .unwrap();
    assert_eq!(exact, TimingResolution::Exact);
}

// ---------------------------------------------------------------------------
// 4. Newer-version refusal leaves file byte-identical & mtime unchanged (R4 §5.6)
// ---------------------------------------------------------------------------

#[test]
fn newer_machine_and_newer_container_refuse_cleanly_leaving_file_byte_identical() {
    let dir = TempDir::new("newer-refusal");

    // Case A: Newer machine format (v99) on disk.
    let src = fs::read(crate_root().join("fixtures/v99_future_machine.fn64save")).unwrap();
    let path_v99 = dir.path().join("future_machine.fn64save");
    fs::write(&path_v99, &src).unwrap();
    let meta_before = fs::metadata(&path_v99).unwrap();

    let inspected = inspect_path_readonly(&path_v99, None).unwrap();
    assert_eq!(
        inspected.status,
        ArchiveStatus::NeedsNewerMachine { found_format: 99 }
    );
    assert_eq!(
        inspected.user_message(),
        "Made with a newer fn64. Update fn64 to load it."
    );
    assert!(!inspected.can_load_state());
    assert_eq!(inspected.recovered_media.len(), 2);
    assert!(matches!(inspected.card, OptionalOutcome::Present(_)));
    assert!(matches!(inspected.picture, OptionalOutcome::Present(_)));

    let meta_after = fs::metadata(&path_v99).unwrap();
    assert_eq!(fs::read(&path_v99).unwrap(), src);
    assert_eq!(meta_before.len(), meta_after.len());
    assert_eq!(meta_before.modified().unwrap(), meta_after.modified().unwrap());

    // Case B: Newer container format (container = 99) on disk.
    let newer_container_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        (
            "manifest.json",
            br#"{"container":99,"kind":"state","future_only_field":true}"#,
            8,
        ),
    ]);
    let path_c99 = dir.path().join("future_container.fn64save");
    fs::write(&path_c99, &newer_container_zip).unwrap();
    let c_before = fs::metadata(&path_c99).unwrap();

    let c_inspected = inspect_path_readonly(&path_c99, None).unwrap();
    assert_eq!(
        c_inspected.status,
        ArchiveStatus::NeedsNewerContainer {
            found_container: 99
        }
    );
    assert_eq!(
        c_inspected.user_message(),
        "Made with a newer fn64. Update fn64 to load it."
    );
    assert!(c_inspected.recovered_media.is_empty());

    let c_after = fs::metadata(&path_c99).unwrap();
    assert_eq!(fs::read(&path_c99).unwrap(), newer_container_zip);
    assert_eq!(c_before.len(), c_after.len());
    assert_eq!(c_before.modified().unwrap(), c_after.modified().unwrap());

    // Direct machine decoder also returns typed NewerFormat error.
    let future_mach = [b"FN64MACH".as_slice(), &99u32.to_le_bytes()].concat();
    assert_eq!(
        decode_any_machine(&future_mach),
        Err(MachineDecodeError::NewerFormat {
            found: 99,
            supported: 26,
        })
    );
}

// ---------------------------------------------------------------------------
// 5. Complete R3 §11.1 Damage Matrix tests (every row!)
// ---------------------------------------------------------------------------

fn build_custom_zip(members: &[(&str, &[u8], u16)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data, method) in members {
        let off = out.len() as u32;
        let mut h = Crc32::new();
        h.update(data);
        let crc = h.finalize();
        let comp = if method == 0 {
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

#[test]
fn damage_matrix_covers_every_row_of_spec_r3_11_1() {
    let basic_bytes = fs::read(crate_root().join("fixtures/v26_state_basic.fn64save")).unwrap();
    let base = inspect_archive(&basic_bytes, None);
    assert_eq!(base.status, ArchiveStatus::ReadyState);
    let base_manifest = base.manifest.clone().unwrap();
    let base_manifest_raw = base_manifest.to_json_bytes().unwrap();
    let base_machine_raw = base.machine.as_ref().unwrap().encode_payload();
    let eeprom = base.recovered_media[0].bytes.clone();
    let pak1 = base.recovered_media[1].bytes.clone();
    let card_raw = match &base.card {
        OptionalOutcome::Present(c) => c.to_json_bytes().unwrap(),
        _ => panic!("expected card"),
    };
    let pic_raw = match &base.picture {
        OptionalOutcome::Present(p) => p.as_bytes().to_vec(),
        _ => panic!("expected picture"),
    };

    // Row 1a: Not a readable archive at all.
    let not_zip = inspect_archive(b"not a zip archive at all", None);
    assert!(matches!(not_zip.status, ArchiveStatus::Damaged(_)));
    assert!(not_zip.recovered_media.is_empty());

    // Row 1b: Torn machine.bin tail (truncated mid-machine.bin, destroying EOCD/CD) ->
    // Damaged for state load, YET both intact verified media ARE recovered!
    let truncated_tail = &basic_bytes[..basic_bytes.len() - 4096];
    let torn = inspect_archive(truncated_tail, None);
    assert!(matches!(torn.status, ArchiveStatus::Damaged(_)));
    assert!(!torn.can_load_state());
    assert_eq!(
        torn.recovered_media.len(),
        2,
        "torn machine tail must still recover both verified media"
    );
    assert_eq!(torn.recovered_media[0].bytes, eeprom);
    assert_eq!(torn.recovered_media[1].bytes, pak1);

    // Row 1c: Duplicate member name -> Damaged.
    let dup_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &base_manifest_raw, 8),
        ("media/cart.eep", &eeprom, 8),
        ("media/cart.eep", &eeprom, 8),
    ]);
    let dup = inspect_archive(&dup_zip, None);
    assert!(matches!(dup.status, ArchiveStatus::Damaged(_)));
    assert!(dup.recovered_media.is_empty());

    // Row 1d: Trailing suffix garbage after EOCD -> Damaged, verified media still recovered.
    let mut with_suffix = basic_bytes.clone();
    with_suffix.extend_from_slice(b"TRAILING_JUNK");
    let suffix_res = inspect_archive(&with_suffix, None);
    assert!(matches!(suffix_res.status, ArchiveStatus::Damaged(_)));
    assert_eq!(suffix_res.recovered_media.len(), 2);

    // Row 1e: Central directory disagrees with local file header -> Damaged.
    let mut cd_mismatch = basic_bytes.clone();
    // Locate the last Central Directory Header (`PK\x01\x02`) and flip its CRC-32 byte (+16).
    let last_cdh = cd_mismatch
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .expect("archive must have central directory header");
    cd_mismatch[last_cdh + 16] ^= 0xFF;
    let cd_res = inspect_archive(&cd_mismatch, None);
    assert!(matches!(cd_res.status, ArchiveStatus::Damaged(_)));

    // Row 2: Fixed member `mimetype` invalid -> Damaged for load, verified media recovered.
    let bad_mime_zip = build_custom_zip(&[
        ("mimetype", b"application/octet-stream", 0),
        ("manifest.json", &base_manifest_raw, 8),
        ("media/cart.eep", &eeprom, 8),
        ("media/pak1.mpk", &pak1, 8),
        ("card.json", &card_raw, 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &base_machine_raw, 8),
    ]);
    let bad_mime = inspect_archive(&bad_mime_zip, None);
    assert!(matches!(bad_mime.status, ArchiveStatus::Damaged(_)));
    assert_eq!(bad_mime.recovered_media.len(), 2);

    // Row 3: Extra undeclared member -> Damaged for load, verified media recovered.
    let extra_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &base_manifest_raw, 8),
        ("media/cart.eep", &eeprom, 8),
        ("media/pak1.mpk", &pak1, 8),
        ("card.json", &card_raw, 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &base_machine_raw, 8),
        ("sneaky.txt", b"unexpected", 0),
    ]);
    let extra_res = inspect_archive(&extra_zip, None);
    assert!(matches!(extra_res.status, ArchiveStatus::Damaged(_)));
    assert_eq!(extra_res.recovered_media.len(), 2);

    // Row 5: Corrupt optional member (`card.json` damaged) -> placeholder ONLY for card;
    // state load AND media recovery STILL SUCCEED!
    let bad_card_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &base_manifest_raw, 8),
        ("media/cart.eep", &eeprom, 8),
        ("media/pak1.mpk", &pak1, 8),
        ("card.json", b"{corrupt json", 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &base_machine_raw, 8),
    ]);
    let bad_card = inspect_archive(&bad_card_zip, None);
    assert_eq!(
        bad_card.status,
        ArchiveStatus::ReadyState,
        "damaged optional card.json must NOT prevent loading state"
    );
    assert!(matches!(bad_card.card, OptionalOutcome::Damaged(_)));
    assert!(matches!(bad_card.picture, OptionalOutcome::Present(_)));
    assert_eq!(bad_card.recovered_media.len(), 2);

    // Row 6: Corrupt `machine.bin` (SHA-256 mismatch) -> Damaged, verified media recovered.
    let mut bad_mach = base_machine_raw.clone();
    bad_mach[20] ^= 0x55;
    let bad_mach_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &base_manifest_raw, 8),
        ("media/cart.eep", &eeprom, 8),
        ("media/pak1.mpk", &pak1, 8),
        ("card.json", &card_raw, 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &bad_mach, 8),
    ]);
    let bad_mach_res = inspect_archive(&bad_mach_zip, None);
    assert!(matches!(bad_mach_res.status, ArchiveStatus::Damaged(_)));
    assert_eq!(bad_mach_res.recovered_media.len(), 2);

    // Row 8: Machine decodes cleanly with matching SHA-256, but fails validation (`gprs[0] != 0`) ->
    // `InvalidMachine`, verified media still recovered!
    let mut invalid_machine = (*base.machine.as_ref().unwrap()).clone();
    invalid_machine.cpu.gprs[0] = 42;
    let invalid_raw = invalid_machine.encode_payload();
    let mut invalid_manifest = base_manifest.clone();
    invalid_manifest.machine.as_mut().unwrap().size = invalid_raw.len() as u64;
    invalid_manifest.machine.as_mut().unwrap().sha256 =
        fn64_save_format::container::sha256_hex(&invalid_raw);
    let invalid_manifest_raw = invalid_manifest.to_json_bytes().unwrap();
    let invalid_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &invalid_manifest_raw, 8),
        ("media/cart.eep", &eeprom, 8),
        ("media/pak1.mpk", &pak1, 8),
        ("card.json", &card_raw, 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &invalid_raw, 8),
    ]);
    let invalid_res = inspect_archive(&invalid_zip, None);
    assert!(matches!(invalid_res.status, ArchiveStatus::InvalidMachine(_)));
    assert_eq!(invalid_res.recovered_media.len(), 2);

    // Row 9: One medium (`media/cart.eep`) fails its hash -> Damaged for load,
    // OTHER intact medium (`media/pak1.mpk`) individually recovered!
    let mut bad_eep = eeprom.clone();
    bad_eep[0] ^= 0xFF;
    let one_bad_med_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &base_manifest_raw, 8),
        ("media/cart.eep", &bad_eep, 8),
        ("media/pak1.mpk", &pak1, 8),
        ("card.json", &card_raw, 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &base_machine_raw, 8),
    ]);
    let one_bad_res = inspect_archive(&one_bad_med_zip, None);
    assert!(matches!(one_bad_res.status, ArchiveStatus::Damaged(_)));
    assert_eq!(one_bad_res.failed_media, vec!["media/cart.eep".to_owned()]);
    assert_eq!(one_bad_res.recovered_media.len(), 1);
    assert_eq!(one_bad_res.recovered_media[0].descriptor.name, "media/pak1.mpk");

    // Row 10: Media-only file with no valid medium -> Damaged, no recovery.
    let media_only_bytes = fs::read(crate_root().join("fixtures/v26_media_only.fn64save")).unwrap();
    let mo = inspect_archive(&media_only_bytes, None);
    let mo_manifest_raw = mo.manifest.unwrap().to_json_bytes().unwrap();
    let bad_mo_zip = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &mo_manifest_raw, 8),
    ]);
    let bad_mo = inspect_archive(&bad_mo_zip, None);
    assert!(matches!(bad_mo.status, ArchiveStatus::Damaged(_)));
    assert!(bad_mo.recovered_media.is_empty());

    // Row 11: Game identity differs -> DifferentGame (not damage; media recoverable).
    let wrong_game = inspect_archive(
        &basic_bytes,
        Some("0000000000000000000000000000000000000000000000000000000000000000"),
    );
    assert!(matches!(
        wrong_game.status,
        ArchiveStatus::DifferentGame { .. }
    ));
    assert_eq!(wrong_game.recovered_media.len(), 2);
}

#[test]
fn strict_json_rejects_duplicate_keys_and_overlong_card_refuses_without_truncating() {
    let dup_manifest = br#"{"container":1,"container":1}"#;
    assert_eq!(
        Manifest::parse_json(dup_manifest),
        Err(ManifestError::DuplicateKey("container".into()))
    );

    let dup_card = br#"{"title":"a","\u0074itle":"b"}"#;
    assert_eq!(
        Card::parse_json(dup_card),
        Err(ManifestError::DuplicateKey("title".into()))
    );

    let huge_card = Card {
        title: Some("A".repeat(MAX_CARD_BYTES + 100)),
        ..Card::default()
    };
    assert!(matches!(
        huge_card.to_json_bytes(),
        Err(ManifestError::SizeExceedsLimit { .. })
    ));
}

#[test]
fn card_edit_copies_machine_and_media_compressed_streams_byte_for_byte() {
    let original = fs::read(crate_root().join("fixtures/v26_state_rich.fn64save")).unwrap();
    let updated_card = Card {
        title: Some("Edited Title (#1011)".into()),
        note: Some("Updated player note without touching machine.bin bytes.".into()),
        saved_at_ms: Some(1_798_761_999_000),
        play_time_s: Some(3600),
        request_instant: None,
        capture_instant: None,
        overshoot_delta: None,
    };

    let edited = rewrite_card_preserving_streams(&original, Some(&updated_card))
        .expect("card rewrite must succeed");

    for preserved in ["machine.bin", "media/cart.fla", "media/pak2.mpk", "extension.bin", "picture.rgba"] {
        assert_eq!(
            raw_compressed_member_slice(&edited, preserved),
            raw_compressed_member_slice(&original, preserved),
            "compressed stream for {preserved} must be copied byte-for-byte"
        );
    }

    let inspected = inspect_archive(&edited, None);
    assert_eq!(inspected.status, ArchiveStatus::ReadyState);
    assert_eq!(inspected.manifest.unwrap().revision, 4);
    assert_eq!(inspected.card, OptionalOutcome::Present(updated_card));
}

#[test]
fn sanitized_export_enforces_allowlist_and_refuses_incoherent_state_subset() {
    let rich = fs::read(crate_root().join("fixtures/v26_state_rich.fn64save")).unwrap();

    // State export cannot drop a medium without breaking machine coherence.
    let mut only_one = BTreeSet::new();
    only_one.insert("media/cart.fla".to_owned());
    let refused = sanitized_export(
        &rich,
        &SanitizedExportOptions {
            new_save_id: "export-refused".into(),
            include_title: false,
            include_note: false,
            include_saved_at: false,
            include_play_time: false,
            include_picture: false,
            include_machine: true,
            selected_media: Some(only_one.clone()),
        },
    );
    assert!(matches!(refused, Err(ContainerError::ExportRefused(_))));

    // Media-only allowlisted export with title only, no note, no timestamps, no picture.
    let media_export = sanitized_export(
        &rich,
        &SanitizedExportOptions {
            new_save_id: "export-roster-0001".into(),
            include_title: true,
            include_note: false,
            include_saved_at: false,
            include_play_time: false,
            include_picture: false,
            include_machine: false,
            selected_media: Some(only_one),
        },
    )
    .expect("media-only sanitized export");

    let inspected = inspect_archive(&media_export, None);
    assert_eq!(inspected.status, ArchiveStatus::ReadyMediaOnly);
    assert_eq!(inspected.manifest.as_ref().unwrap().save_id, "export-roster-0001");
    assert_eq!(inspected.manifest.as_ref().unwrap().revision, 1);
    assert_eq!(inspected.recovered_media.len(), 1);
    assert_eq!(inspected.recovered_media[0].descriptor.name, "media/cart.fla");
    assert_eq!(inspected.picture, OptionalOutcome::Absent);
    assert_eq!(
        inspected.card,
        OptionalOutcome::Present(Card {
            title: Some("Synthetic Rich Fixture".into()),
            ..Card::default()
        })
    );
}

// ---------------------------------------------------------------------------
// 6. Legacy development-save recovery tests (R4 §6 & §7 item 10)
// ---------------------------------------------------------------------------

#[test]
fn legacy_fixtures_recover_exact_media_without_modifying_source_files() {
    let root = crate_root();
    let manifest_raw = fs::read_to_string(root.join("fixtures/fixtures_manifest.toml")).unwrap();
    let manifest: FixturesManifest = toml::from_str(&manifest_raw).unwrap();
    let dir = TempDir::new("legacy-readonly");

    for rec in &manifest.legacy_fixtures {
        let src_bytes = fs::read(root.join(&rec.path)).expect("read legacy fixture");
        assert_eq!(
            fn64_save_format::container::sha256_hex(&src_bytes),
            rec.sha256,
            "legacy fixture digest mismatch for {}",
            rec.path
        );

        // Copy to temp dir and verify read-only recovery leaves bytes + mtime untouched.
        let tmp_file = dir
            .path()
            .join(Path::new(&rec.path).file_name().unwrap());
        fs::write(&tmp_file, &src_bytes).unwrap();
        let meta_before = fs::metadata(&tmp_file).unwrap();

        let report = recover_from_path_readonly(&tmp_file).expect("legacy recovery must succeed");
        let meta_after = fs::metadata(&tmp_file).unwrap();
        assert_eq!(fs::read(&tmp_file).unwrap(), src_bytes);
        assert_eq!(meta_before.len(), meta_after.len());
        assert_eq!(meta_before.modified().unwrap(), meta_after.modified().unwrap());

        assert_eq!(report.format_version, rec.format);
        let expected_wrapper = match rec.wrapper.as_str() {
            "fn64stat" => LegacyWrapper::Fn64Stat,
            "fn64sta2" => LegacyWrapper::Fn64Sta2,
            other => panic!("unknown wrapper {other}"),
        };
        assert_eq!(report.wrapper, expected_wrapper);

        match rec.expected_cart_kind.as_str() {
            "unfinished-eeprom" => {
                assert_eq!(report.cartridge, CartridgeRecovery::UnfinishedEepromWrite);
            }
            kind_str => {
                let expected_kind = match kind_str {
                    "eeprom-4k" => MediaKind::Eeprom4k,
                    "eeprom-16k" => MediaKind::Eeprom16k,
                    "sram-256k" => MediaKind::Sram256k,
                    "flash-1m" => MediaKind::Flash1m,
                    other => panic!("unknown cart kind {other}"),
                };
                match &report.cartridge {
                    CartridgeRecovery::Recovered { kind, bytes } => {
                        assert_eq!(*kind, expected_kind);
                        assert_eq!(
                            fn64_save_format::container::sha256_hex(bytes),
                            rec.expected_cart_sha256
                        );
                    }
                    other => panic!("expected recovered cartridge for {}, got {other:?}", rec.path),
                }
            }
        }

        assert_eq!(report.controller_paks.len(), rec.expected_paks.len());
        for (actual, expected) in report.controller_paks.iter().zip(&rec.expected_paks) {
            assert_eq!(actual.port, expected.port);
            assert_eq!(actual.banks, expected.banks);
            assert_eq!(actual.active_bank, expected.active_bank);
            assert_eq!(
                fn64_save_format::container::sha256_hex(&actual.bytes),
                expected.sha256
            );
        }

        // Convert recovered media into a verified media-only `.fn64save` archive.
        let (_, recovered_archive) =
            recover_to_media_archive(&src_bytes, format!("recovered-v{}", rec.format), None)
                .expect("package recovered media");
        let check = inspect_archive(&recovered_archive, Some(&manifest.meta.synthetic_game_sha256));
        assert_eq!(check.status, ArchiveStatus::ReadyMediaOnly);
    }

    // Unsupported legacy versions (3..=24 and 26) must be refused cleanly.
    for unsupported in [3u32, 10, 24, 26] {
        let mut fake = b"fn64stat".to_vec();
        fake.extend_from_slice(&unsupported.to_le_bytes());
        fake.extend_from_slice(&[0u8; 32]); // rom sha
        let empty = [0u8; 0];
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&empty).unwrap();
        let comp = enc.finish().unwrap();
        let sha: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&comp).into();
        fake.extend_from_slice(&sha);
        fake.extend_from_slice(&comp);
        assert_eq!(
            recover_from_bytes(&fake),
            Err(LegacyRecoveryError::UnsupportedVersion { found: unsupported })
        );
    }
}

// ---------------------------------------------------------------------------
// 7. `disposition.toml` exhaustive coverage test (R4 §5.3 & §7 item 11)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct DispositionFile {
    fields: Vec<DispositionEntry>,
}

#[derive(Deserialize)]
struct DispositionEntry {
    v25_path: String,
    disposition: String,
    v26_target: Option<String>,
    predicate: Option<String>,
}

#[test]
fn disposition_covers_every_v25_field_exactly_once() {
    let root = crate_root();
    let baseline_text = fs::read_to_string(root.join("schema/v25_baseline_shape.txt"))
        .expect("v25_baseline_shape.txt");
    let baseline_paths: Vec<String> = baseline_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect();

    let mut baseline_set = BTreeSet::new();
    for path in &baseline_paths {
        assert!(
            baseline_set.insert(path.clone()),
            "duplicate path in v25_baseline_shape.txt: {path}"
        );
    }

    let disp_raw =
        fs::read_to_string(root.join("disposition.toml")).expect("disposition.toml");
    let disp: DispositionFile = toml::from_str(&disp_raw).expect("parse disposition.toml");

    let valid_predicates: BTreeSet<&str> = [
        "Q-CLOCK",
        "Q-CPU",
        "Q-SP",
        "Q-DP",
        "Q-PI",
        "Q-SI",
        "Q-SAVE",
        "Q-EV",
        "Q-HOST",
        "eligibility",
        "derived",
    ]
    .into_iter()
    .collect();

    let mut seen = BTreeMap::<String, usize>::new();
    for entry in &disp.fields {
        *seen.entry(entry.v25_path.clone()).or_insert(0) += 1;
        match entry.disposition.as_str() {
            "keep" | "residual" => {
                let target = entry.v26_target.as_deref().unwrap_or("");
                assert!(
                    !target.is_empty(),
                    "kept/residual field '{}' must declare non-empty v26_target",
                    entry.v25_path
                );
            }
            "exclude" => {
                let pred = entry.predicate.as_deref().unwrap_or("");
                assert!(
                    valid_predicates.contains(pred),
                    "excluded field '{}' must name a valid predicate term, got '{pred}'",
                    entry.v25_path
                );
            }
            other => panic!("invalid disposition '{other}' for {}", entry.v25_path),
        }
    }

    for (path, count) in &seen {
        assert_eq!(*count, 1, "v25 path '{path}' appeared {count} times in disposition.toml");
        assert!(
            baseline_set.contains(path),
            "disposition.toml lists unknown v25 path '{path}'"
        );
    }
    for path in &baseline_set {
        assert!(
            seen.contains_key(path),
            "v25 baseline path '{path}' is missing from disposition.toml"
        );
    }
}

// ---------------------------------------------------------------------------
// 8. Wire decoder truncation & huge-length guards
// ---------------------------------------------------------------------------

#[test]
fn wire_decoder_rejects_huge_lengths_and_prefix_truncations_without_panicking() {
    let valid_payload = v26::Machine::minimal_valid().encode_payload();

    // Every header/early-prefix truncation fails cleanly.
    for len in 0..256 {
        assert!(
            v26::Machine::decode_payload(&valid_payload[..len]).is_err(),
            "prefix of len {len} should fail"
        );
    }

    // Trailing byte rejected.
    let mut extra = valid_payload.clone();
    extra.push(0x00);
    assert_eq!(
        v26::Machine::decode_payload(&extra),
        Err(WireDecodeError::TrailingBytes(1))
    );

    // Crafted u32::MAX ASCII length in timing.clock fails before allocation.
    let mut huge = [b"FN64MACH".as_slice(), &26u32.to_le_bytes()].concat();
    huge.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        v26::Machine::decode_payload(&huge),
        Err(WireDecodeError::LengthExceedsLimit { .. })
    ));
}

// ---------------------------------------------------------------------------
// 9. R2 regression tests: B1 lineages min-size, B2 16 MiB RDP bus layout,
//    32 MiB & 64-entry writer caps, and unknown-manifest-key card rewrite
// ---------------------------------------------------------------------------

#[test]
fn rendererless_round_trip_with_rsp_task_lineages_none_and_some() {
    use fn64_save_format::codec::BoundedVec;
    use fn64_save_format::v26::{
        OsTaskHeader, RspTaskLineageEntry, RspTaskLineagePhase, TaskMicrocodeDataIdentity,
    };

    let make_entry = |key: u32, with_identity: bool| RspTaskLineageEntry {
        key,
        admission_generation: u64::from(key),
        original_header: OsTaskHeader::default(),
        data_identity: with_identity.then_some(TaskMicrocodeDataIdentity {
            addr: 0x0000_5000 + key,
            size: 512,
            sha256: [0x42; 32],
        }),
        phase: RspTaskLineagePhase::ResumeAuthorized,
    };

    let cases: &[(&str, Vec<RspTaskLineageEntry>)] = &[
        ("1_none", vec![make_entry(0x1000, false)]),
        ("1_some", vec![make_entry(0x1000, true)]),
        ("2_none_none", vec![make_entry(0x1000, false), make_entry(0x2000, false)]),
        ("2_none_some", vec![make_entry(0x1000, false), make_entry(0x2000, true)]),
        ("2_some_some", vec![make_entry(0x1000, true), make_entry(0x2000, true)]),
    ];

    for (label, lineages) in cases {
        let mut machine = v26::Machine::minimal_valid();
        // Renderer-less save: `renderer_present = false`, `renderer = None`, `renderer_residual = None`.
        assert!(!machine.rdp.renderer_present);
        assert!(machine.residual.renderer_residual.is_none());
        machine.residual.rsp_task_lineages = BoundedVec(lineages.clone());
        machine.validate().unwrap_or_else(|e| panic!("case {label} validate: {e}"));

        let payload = machine.encode_payload();
        let decoded = v26::Machine::decode_payload(&payload)
            .unwrap_or_else(|e| panic!("case {label} decode: {e}"));
        assert_eq!(decoded, machine, "case {label} payload round-trip");

        let archive = write_archive(&SaveArchiveBuilder {
            save_id: format!("r2-b1-{label}"),
            revision: 1,
            game_sha256: "a".repeat(64),
            media: Vec::new(),
            machine: Some(machine.clone()),
            session: None,
            extension_bin: None,
            card: None,
            picture: None,
        })
        .unwrap_or_else(|e| panic!("case {label} write_archive: {e}"));

        let inspected = inspect_archive(&archive, None);
        assert_eq!(
            inspected.status,
            ArchiveStatus::ReadyState,
            "case {label} archive must load cleanly as ReadyState"
        );
        assert_eq!(inspected.machine.as_deref(), Some(&machine));
    }
}

fn empty_rdp_renderer() -> v26::RdpRendererState {
    use fn64_save_format::codec::FixedBytes;
    v26::RdpRendererState {
        other_mode_high: 0,
        other_mode_low: 0,
        color_image: None,
        z_image: None,
        fill_color: None,
        env_color: 0,
        prim_color: v26::PrimColor::default(),
        blend_color: 0,
        fog_color: 0,
        convert: None,
        key_r: None,
        key_gb: None,
        prim_depth: None,
        combine_low: 0,
        combine_high: 0,
        scissor: None,
        texture_image: None,
        tiles: [v26::TileKeptState::default(); 8],
        tmem_bytes: FixedBytes::zeroed(),
    }
}

#[test]
fn rdp_image_addresses_accept_16_mib_bus_layout_while_packet_and_hidden_stay_8_mib() {
    use fn64_save_format::v26::{
        ColorImage, HiddenRdpMemory, ImageFormat, PhysicalAddress, PixelSize,
        RendererResidual, TextureImage, ZImage,
    };

    let mut machine = v26::Machine::minimal_valid();
    machine.rdp.renderer_present = true;
    machine.residual.renderer_residual = Some(Box::new(RendererResidual::default()));
    let mut renderer = empty_rdp_renderer();
    renderer.color_image = Some(ColorImage {
        format: ImageFormat::Rgba,
        size: PixelSize::Bits16,
        width: 320,
        address: PhysicalAddress {
            layout_bytes: v26::RDP_BUS_LAYOUT_MAX_BYTES,
            address: 0x00A0_0000,
        },
    });
    renderer.z_image = Some(ZImage {
        address: PhysicalAddress {
            layout_bytes: v26::RDP_BUS_LAYOUT_MAX_BYTES,
            address: 0x00B0_0000,
        },
    });
    renderer.texture_image = Some(TextureImage {
        format: ImageFormat::Rgba,
        size: PixelSize::Bits16,
        width: 64,
        address: PhysicalAddress {
            layout_bytes: v26::RDP_BUS_LAYOUT_MAX_BYTES,
            address: 0x00C0_0000,
        },
        packet_layout_bytes: v26::RDRAM_BYTES as u32,
    });
    machine.rdp.renderer = Some(Box::new(renderer));

    // 16 MiB RDP bus layout accepted for color_image, z_image, and texture_image.
    machine.validate().expect("16 MiB RDP bus layout must validate");
    let raw = machine.encode_payload();
    let decoded = v26::Machine::decode_payload(&raw).expect("decode 16 MiB layout");
    decoded.validate().expect("decoded 16 MiB layout validates");

    // > 16 MiB still rejected for RDP image addresses.
    let mut over_16 = machine.clone();
    over_16.rdp.renderer.as_mut().unwrap().texture_image.as_mut().unwrap().address.layout_bytes =
        v26::RDP_BUS_LAYOUT_MAX_BYTES + 1;
    assert!(matches!(
        over_16.validate(),
        Err(v26::ValidationError::Range { field: "rdp.texture_image.address", .. })
    ));

    // packet_layout_bytes remains capped at 8 MiB.
    let mut over_pkt = machine.clone();
    over_pkt.rdp.renderer.as_mut().unwrap().texture_image.as_mut().unwrap().packet_layout_bytes =
        v26::RDRAM_BYTES as u32 + 1;
    assert!(matches!(
        over_pkt.validate(),
        Err(v26::ValidationError::Range {
            field: "rdp.texture_image.packet_layout_bytes",
            ..
        })
    ));

    // hidden.memory.layout_bytes remains capped at 8 MiB.
    let mut over_hidden = machine;
    over_hidden.hidden.memory_present = true;
    over_hidden.hidden.memory = Some(HiddenRdpMemory {
        layout_bytes: v26::RDP_BUS_LAYOUT_MAX_BYTES,
        coverage_pages: Default::default(),
    });
    assert!(matches!(
        over_hidden.validate(),
        Err(v26::ValidationError::Range { field: "hidden.memory.layout_bytes", .. })
    ));
}

#[test]
fn validate_and_write_archive_reject_oversized_machine_and_rsp_boot_images_without_panic() {
    use fn64_save_format::codec::{BoundedBytes, BoundedVec};
    use fn64_save_format::v26::{
        DepthSurface, HiddenCoveragePage, HiddenRdpMemory, RendererResidual,
        RspBootImageEntry,
    };

    // 1. 65 RSP boot images (> MAX_RSP_BOOT_IMAGES = 64) rejected cleanly without panicking.
    let mut too_many_boots = v26::Machine::minimal_valid();
    too_many_boots.residual.rsp_boot_images = BoundedVec(
        (0u32..65)
            .map(|k| RspBootImageEntry {
                key: k + 1,
                bytes: BoundedBytes(vec![0xAA; 4]),
            })
            .collect(),
    );
    assert!(matches!(
        too_many_boots.validate(),
        Err(v26::ValidationError::Range { field: "residual.rsp_boot_images", .. })
    ));
    assert!(matches!(
        write_archive(&SaveArchiveBuilder {
            save_id: "too-many-boots".into(),
            revision: 1,
            game_sha256: "b".repeat(64),
            media: Vec::new(),
            machine: Some(too_many_boots),
            session: None,
            extension_bin: None,
            card: None,
            picture: None,
        }),
        Err(ContainerError::Validation(_))
    ));

    // 2. Oversized individual RSP boot image (> 4096 bytes) rejected cleanly.
    let mut big_boot = v26::Machine::minimal_valid();
    big_boot.residual.rsp_boot_images = BoundedVec(vec![RspBootImageEntry {
        key: 1,
        bytes: BoundedBytes(vec![0xBB; v26::MAX_RSP_BOOT_IMAGE_BYTES as usize + 1]),
    }]);
    assert!(matches!(
        big_boot.validate(),
        Err(v26::ValidationError::Range { field: "residual.rsp_boot_images.bytes", .. })
    ));

    // 3. Machine whose combined RDRAM (8 MiB) + hidden coverage (1024 pages = 16 MiB) +
    //    depth surface (2.5M cells = 10 MiB) exceeds the reader's 32 MiB cap is rejected
    //    by BOTH validate() and write_archive() cleanly without writing an unreadable file.
    let mut huge_machine = v26::Machine::minimal_valid();
    huge_machine.rdp.renderer_present = true;
    huge_machine.rdp.renderer = Some(Box::new(empty_rdp_renderer()));
    huge_machine.hidden.memory_present = true;
    let pages: Vec<HiddenCoveragePage> = (0u32..1024)
        .map(|idx| HiddenCoveragePage {
            page_index: idx,
            slots: Box::new([0u32; v26::HIDDEN_COVERAGE_PAGE_SLOTS]),
        })
        .collect();
    huge_machine.hidden.memory = Some(HiddenRdpMemory {
        layout_bytes: v26::RDRAM_BYTES as u32,
        coverage_pages: BoundedVec(pages),
    });
    huge_machine.residual.renderer_residual = Some(Box::new(RendererResidual {
        depth_surfaces: BoundedVec(vec![DepthSurface {
            address: 0x0010_0000,
            width: 2500,
            height: 1000,
            packed_cells: BoundedVec(vec![0u32; 2_500_000]),
        }]),
        ..RendererResidual::default()
    }));
    assert!(
        huge_machine.encoded_payload_len() > v26::MAX_MACHINE_PAYLOAD_BYTES,
        "test machine must exceed 32 MiB cap"
    );
    assert!(matches!(
        huge_machine.validate(),
        Err(v26::ValidationError::Range { field: "machine.encoded_bytes", .. })
    ));
    assert!(matches!(
        write_archive(&SaveArchiveBuilder {
            save_id: "huge-machine".into(),
            revision: 1,
            game_sha256: "c".repeat(64),
            media: Vec::new(),
            machine: Some(huge_machine),
            session: None,
            extension_bin: None,
            card: None,
            picture: None,
        }),
        Err(ContainerError::Validation(_))
    ));
}

#[test]
fn card_rewrite_preserves_unknown_manifest_keys_while_sanitized_export_strips_them() {
    let basic_bytes =
        fs::read(crate_root().join("fixtures/v26_state_basic.fn64save")).unwrap();
    let inspected = inspect_archive(&basic_bytes, None);
    assert_eq!(inspected.status, ArchiveStatus::ReadyState);

    // Rebuild an archive identical to basic_bytes except with unknown forward-compat
    // top-level and nested keys injected into `manifest.json`.
    let orig_manifest = inspected.manifest.unwrap();
    let mut raw_val = serde_json::to_value(&orig_manifest).unwrap();
    raw_val.as_object_mut().unwrap().insert(
        "future_top_level".into(),
        serde_json::json!({ "feature": "v2", "flags": [1, 2, 3] }),
    );
    raw_val["machine"]
        .as_object_mut()
        .unwrap()
        .insert("future_machine_hint".into(), serde_json::json!("keep-me"));
    let extended_manifest = serde_json::to_vec_pretty(&raw_val).unwrap();

    let machine_raw = inspected.machine.unwrap().encode_payload();
    let eeprom = &inspected.recovered_media[0].bytes;
    let pak1 = &inspected.recovered_media[1].bytes;
    let card_raw = match inspected.card {
        OptionalOutcome::Present(c) => c.to_json_bytes().unwrap(),
        _ => panic!("expected card"),
    };
    let pic_raw = match inspected.picture {
        OptionalOutcome::Present(p) => p.into_bytes(),
        _ => panic!("expected picture"),
    };

    let archive_with_unknown = build_custom_zip(&[
        ("mimetype", MIMETYPE.as_bytes(), 0),
        ("manifest.json", &extended_manifest, 8),
        ("media/cart.eep", eeprom, 8),
        ("media/pak1.mpk", pak1, 8),
        ("card.json", &card_raw, 8),
        ("picture.rgba", &pic_raw, 8),
        ("machine.bin", &machine_raw, 8),
    ]);

    let before_machine_stream =
        raw_compressed_member_slice(&archive_with_unknown, "machine.bin").unwrap();

    let edited = rewrite_card_preserving_streams(
        &archive_with_unknown,
        Some(&Card {
            title: Some("Edited Forward-Compat Card".into()),
            note: Some("Unknown manifest keys must survive".into()),
            saved_at_ms: Some(1_798_761_600_000),
            play_time_s: Some(99),
            request_instant: None,
            capture_instant: None,
            overshoot_delta: None,
        }),
    )
    .expect("card rewrite succeeds");

    // Compressed machine stream copied byte-for-byte.
    let after_machine_stream = raw_compressed_member_slice(&edited, "machine.bin").unwrap();
    assert_eq!(before_machine_stream, after_machine_stream);

    // Extract raw `manifest.json` from edited archive and verify unknown keys survived!
    let edited_manifest_comp = raw_compressed_member_slice(&edited, "manifest.json").unwrap();
    let mut edited_manifest_raw = Vec::new();
    flate2::read::DeflateDecoder::new(edited_manifest_comp)
        .read_to_end(&mut edited_manifest_raw)
        .unwrap();
    let edited_val: serde_json::Value = serde_json::from_slice(&edited_manifest_raw).unwrap();
    assert_eq!(
        edited_val["future_top_level"],
        serde_json::json!({ "feature": "v2", "flags": [1, 2, 3] }),
        "card rewrite must preserve unknown top-level manifest keys"
    );
    assert_eq!(
        edited_val["machine"]["future_machine_hint"],
        serde_json::json!("keep-me"),
        "card rewrite must preserve unknown nested manifest keys"
    );
    assert_eq!(edited_val["revision"], serde_json::json!(orig_manifest.revision + 1));

    // Meanwhile sanitized_export (#1012) MUST strip unknown keys via the allowlist!
    let exported = sanitized_export(
        &edited,
        &SanitizedExportOptions {
            new_save_id: "sanitized-strip-unknown".into(),
            include_machine: true,
            selected_media: None,
            include_picture: false,
            include_title: false,
            include_note: false,
            include_saved_at: false,
            include_play_time: false,
        },
    )
    .expect("sanitized export succeeds");
    let exp_manifest_comp = raw_compressed_member_slice(&exported, "manifest.json").unwrap();
    let mut exp_manifest_raw = Vec::new();
    flate2::read::DeflateDecoder::new(exp_manifest_comp)
        .read_to_end(&mut exp_manifest_raw)
        .unwrap();
    let exp_val: serde_json::Value = serde_json::from_slice(&exp_manifest_raw).unwrap();
    assert!(exp_val.get("future_top_level").is_none());
    assert!(exp_val["machine"].get("future_machine_hint").is_none());
}
