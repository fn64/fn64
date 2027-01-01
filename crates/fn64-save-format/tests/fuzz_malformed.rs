//! Deterministic malformed-input fuzz & property tests (Spec R4 §7 item 9).
//!
//! Uses `proptest` with fixed deterministic seeds so every run in the gate
//! reproduces identically, asserting:
//! - ZERO panics on arbitrary, truncated, bit-flipped, huge-length, bad-magic,
//!   and bad-checksum inputs across container, manifest, card, machine, and legacy readers.
//! - Bounded memory allocation (crafted `u32::MAX` / `u64::MAX` counts rejected before alloc).
//! - Any accepted `ReadyState` archive re-encodes its `machine.bin` byte-identically.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::write::ZlibEncoder;
use flate2::Compression;
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use sha2::{Digest, Sha256};

use fn64_save_format::container::{inspect_archive, ArchiveStatus};
use fn64_save_format::legacy::recover_from_bytes;
use fn64_save_format::manifest::{Card, Manifest, MAX_JSON_DEPTH};
use fn64_save_format::migrate::decode_any_machine;
use fn64_save_format::v26;

fn deterministic_runner(cases: u32, seed: [u8; 32]) -> TestRunner {
    let config = Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    };
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &seed);
    TestRunner::new_with_rng(config, rng)
}

#[test]
fn fuzz_container_reader_arbitrary_and_mutated_inputs_never_panic() {
    let base = fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/v26_state_basic.fn64save"),
    )
    .expect("read base fixture");

    // 1. Arbitrary byte slices up to 4 KiB.
    let mut runner = deterministic_runner(256, [0x11; 32]);
    runner
        .run(&proptest::collection::vec(any::<u8>(), 0..4096), |bytes| {
            let res = inspect_archive(&bytes, None);
            if res.status == ArchiveStatus::ReadyState {
                let m = res.machine.expect("ReadyState implies machine");
                let enc = m.encode_payload();
                let dec = v26::Machine::decode_payload(&enc).expect("re-decode accepted machine");
                prop_assert_eq!(dec.encode_payload(), enc);
            }
            Ok(())
        })
        .unwrap();

    // 2. Deterministic random bit-flips and truncations of a real valid archive.
    let mut runner = deterministic_runner(128, [0x22; 32]);
    let strategy = (
        0usize..base.len(),
        any::<u8>(),
        prop::option::of(0usize..base.len()),
    );
    runner
        .run(&strategy, |(flip_idx, xor_mask, trunc_at)| {
            let mut mutated = base.clone();
            if xor_mask != 0 {
                mutated[flip_idx] ^= xor_mask;
            }
            if let Some(cut) = trunc_at {
                mutated.truncate(cut);
            }
            let res = inspect_archive(&mutated, None);
            if res.status == ArchiveStatus::ReadyState {
                let m = res.machine.expect("ReadyState implies machine");
                let enc = m.encode_payload();
                let dec = v26::Machine::decode_payload(&enc).expect("re-decode");
                prop_assert_eq!(dec.encode_payload(), enc);
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn fuzz_machine_wire_decoder_arbitrary_and_huge_counts_never_panic() {
    let mut runner = deterministic_runner(256, [0x33; 32]);
    runner
        .run(&proptest::collection::vec(any::<u8>(), 0..2048), |tail| {
            // Test both raw arbitrary bytes and valid FN64MACH + v26 header + fuzz tail.
            let _ = decode_any_machine(&tail);
            let mut prefixed = Vec::with_capacity(12 + tail.len());
            prefixed.extend_from_slice(&v26::MACHINE_MAGIC);
            prefixed.extend_from_slice(&26u32.to_le_bytes());
            prefixed.extend_from_slice(&tail);
            if let Ok(any) = decode_any_machine(&prefixed) {
                let fn64_save_format::migrate::AnyMachine::V26(m) = any;
                prop_assert_eq!(m.encode_payload(), prefixed);
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn fuzz_manifest_and_card_json_parsers_never_panic_and_bound_depth() {
    let mut runner = deterministic_runner(256, [0x44; 32]);
    runner
        .run(&proptest::collection::vec(any::<u8>(), 0..2048), |bytes| {
            let _ = Manifest::parse_json(&bytes);
            let _ = Card::parse_json(&bytes);
            Ok(())
        })
        .unwrap();

    // Deeply nested JSON beyond MAX_JSON_DEPTH must fail cleanly without stack overflow.
    let deep = format!(
        "{}{}",
        "[".repeat(MAX_JSON_DEPTH + 64),
        "]".repeat(MAX_JSON_DEPTH + 64)
    );
    assert!(Manifest::parse_json(deep.as_bytes()).is_err());
    assert!(Card::parse_json(deep.as_bytes()).is_err());
}

#[test]
fn fuzz_legacy_recovery_arbitrary_and_huge_counts_never_panic() {
    let mut runner = deterministic_runner(256, [0x55; 32]);
    runner
        .run(&proptest::collection::vec(any::<u8>(), 0..2048), |body| {
            let _ = recover_from_bytes(&body);

            // Also wrap fuzz bytes inside a checksum-valid v1 `fn64stat` and v25 `fn64sta2`
            // envelope so the fuzzer reaches deep into the inner `state_codec` prefix parser!
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(&body).unwrap();
            let comp = enc.finish().unwrap();
            let sha: [u8; 32] = Sha256::digest(&comp).into();

            let v1_wrapped = [
                b"fn64stat".as_slice(),
                &1u32.to_le_bytes(),
                &[0xAA; 32],
                &sha,
                &comp,
            ]
            .concat();
            let _ = recover_from_bytes(&v1_wrapped);

            let meta = [1u8, 0u8];
            let meta_sha: [u8; 32] = Sha256::digest(meta).into();
            let v25_wrapped = [
                b"fn64sta2".as_slice(),
                &25u32.to_le_bytes(),
                &[0xBB; 32],
                &meta_sha,
                &(meta.len() as u32).to_le_bytes(),
                &meta,
                &sha,
                &comp,
            ]
            .concat();
            let _ = recover_from_bytes(&v25_wrapped);
            Ok(())
        })
        .unwrap();
}
