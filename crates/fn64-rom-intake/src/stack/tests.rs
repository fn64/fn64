use super::*;
use crate::{ingest_rom_payload, normalize_rom_bytes, MAGIC_Z64};
use crc32fast::Hasher as Crc32Hasher;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::Write;

fn make_z64(len: usize, seed: u8) -> Vec<u8> {
    let mut rom = vec![seed; len];
    rom[0..4].copy_from_slice(&MAGIC_Z64);
    rom[0x20..0x34].fill(b' ');
    rom[0x20..0x29].copy_from_slice(b"STACKTEST");
    rom
}

fn to_v64(z64: &[u8]) -> Vec<u8> {
    let mut out = z64.to_vec();
    for pair in out.as_chunks_mut::<2>().0 {
        pair.swap(0, 1);
    }
    out
}

fn to_n64(z64: &[u8]) -> Vec<u8> {
    let mut out = z64.to_vec();
    for word in out.as_chunks_mut::<4>().0 {
        word.reverse();
    }
    out
}

fn build_ips_single(offset: usize, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::from(&b"PATCH"[..]);
    out.push((offset >> 16) as u8);
    out.push((offset >> 8) as u8);
    out.push(offset as u8);
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(b"EOF");
    out
}

fn encode_bps_vlq(mut data: u64, out: &mut Vec<u8>) {
    loop {
        let x = (data & 0x7f) as u8;
        data >>= 7;
        if data == 0 {
            out.push(0x80 | x);
            break;
        }
        out.push(x);
        data -= 1;
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut h = Crc32Hasher::new();
    h.update(bytes);
    h.finalize()
}

fn build_bps_replace_at(source: &[u8], offset: usize, replacement: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut target = source.to_vec();
    target[offset..offset + replacement.len()].copy_from_slice(replacement);

    let mut out = Vec::from(&b"BPS1"[..]);
    encode_bps_vlq(source.len() as u64, &mut out);
    encode_bps_vlq(target.len() as u64, &mut out);
    encode_bps_vlq(0, &mut out);
    if offset > 0 {
        encode_bps_vlq((((offset - 1) as u64) << 2) | 0, &mut out); // SourceRead
    }
    encode_bps_vlq((((replacement.len() - 1) as u64) << 2) | 1, &mut out); // TargetRead
    out.extend_from_slice(replacement);
    let tail = source.len() - (offset + replacement.len());
    if tail > 0 {
        encode_bps_vlq((((tail - 1) as u64) << 2) | 0, &mut out); // SourceRead
    }
    out.extend_from_slice(&crc32(source).to_le_bytes());
    out.extend_from_slice(&crc32(&target).to_le_bytes());
    let patch_crc = crc32(&out);
    out.extend_from_slice(&patch_crc.to_le_bytes());
    (out, target)
}

fn encode_vcdiff_varint(mut v: u64, out: &mut Vec<u8>) {
    let mut buf = [0u8; 10];
    let mut n = 0usize;
    buf[n] = (v & 0x7F) as u8;
    n += 1;
    v >>= 7;
    while v > 0 {
        buf[n] = ((v & 0x7F) as u8) | 0x80;
        n += 1;
        v >>= 7;
    }
    while n > 0 {
        n -= 1;
        out.push(buf[n]);
    }
}

fn build_vcdiff_copy_prefix_replace_suffix(source: &[u8], suffix: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let prefix_len = source.len() - suffix.len();
    let mut target = source[..prefix_len].to_vec();
    target.extend_from_slice(suffix);

    // inst: COPY(0, SELF) size=prefix_len, then ADD(0) size=suffix.len()
    let mut inst = Vec::new();
    inst.push(19); // COPY size=0 mode=0 (SELF)
    encode_vcdiff_varint(prefix_len as u64, &mut inst);
    inst.push(1); // ADD size=0
    encode_vcdiff_varint(suffix.len() as u64, &mut inst);

    let addr = vec![0u8]; // SELF 0
    let data = suffix;

    let mut delta = Vec::new();
    encode_vcdiff_varint(target.len() as u64, &mut delta);
    delta.push(0); // delta_indicator = 0
    encode_vcdiff_varint(data.len() as u64, &mut delta);
    encode_vcdiff_varint(inst.len() as u64, &mut delta);
    encode_vcdiff_varint(addr.len() as u64, &mut delta);
    delta.extend_from_slice(data);
    delta.extend_from_slice(&inst);
    delta.extend_from_slice(&addr);

    let mut out = vec![0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x01]; // VCD_SOURCE
    encode_vcdiff_varint(source.len() as u64, &mut out);
    encode_vcdiff_varint(0, &mut out);
    encode_vcdiff_varint(delta.len() as u64, &mut out);
    out.extend_from_slice(&delta);
    (out, target)
}

#[test]
fn three_step_ips_bps_vcdiff_stack_succeeds_across_equivalent_inputs_and_rejects_reverse() {
    let base = make_z64(4096, 0x10);
    let base_sha = sha256_bytes(&base);

    // Step 1 (IPS): change byte at offset 64 (0x40) from 0x10 -> 0xA1.
    let ips_patch = build_ips_single(64, &[0xA1]);
    let mut after_step1 = base.clone();
    after_step1[64] = 0xA1;
    let step1_sha = sha256_bytes(&after_step1);

    // Step 2 (BPS): expects changed byte at offset 64 (source CRC binds it) and changes offset 128.
    let (bps_patch, after_step2) = build_bps_replace_at(&after_step1, 128, &[0xB2, 0xB3, 0xB4, 0xB5]);
    let step2_sha = sha256_bytes(&after_step2);

    // Step 3 (VCDIFF): copies prefix and replaces 16-byte suffix.
    let suffix = [0xCCu8; 16];
    let (vcdiff_patch, after_step3) = build_vcdiff_copy_prefix_replace_suffix(&after_step2, &suffix);
    let step3_sha = sha256_bytes(&after_step3);

    let steps = [
        PatchStackStep {
            format: PatchFormat::Ips,
            patch_bytes: &ips_patch,
            expected_patch_sha256: sha256_bytes(&ips_patch),
            expected_input_sha256: base_sha,
            expected_output_sha256: step1_sha,
        },
        PatchStackStep {
            format: PatchFormat::Bps,
            patch_bytes: &bps_patch,
            expected_patch_sha256: sha256_bytes(&bps_patch),
            expected_input_sha256: step1_sha,
            expected_output_sha256: step2_sha,
        },
        PatchStackStep {
            format: PatchFormat::Vcdiff,
            patch_bytes: &vcdiff_patch,
            expected_patch_sha256: sha256_bytes(&vcdiff_patch),
            expected_input_sha256: step2_sha,
            expected_output_sha256: step3_sha,
        },
    ];

    // Equivalent z64, v64, n64, and gzip-compressed source inputs produce identical B, D, receipts.
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&to_v64(&base)).unwrap();
    let gz_bytes = gz.finish().unwrap();

    for raw in [base.clone(), to_v64(&base), to_n64(&base), gz_bytes] {
        let normalized = ingest_rom_payload(raw).unwrap();
        let res = apply_patch_stack(
            &normalized,
            base_sha,
            step3_sha,
            &steps,
            PatchStackLimits::default(),
        )
        .unwrap();
        assert_eq!(res.source_sha256, base_sha);
        assert_eq!(res.final_sha256, step3_sha);
        assert_eq!(res.image.bytes, after_step3);
        assert_eq!(res.steps.len(), 3);
        assert_eq!(res.steps[0].format, PatchFormat::Ips);
        assert!(!res.steps[0].source_verified_by_patch);
        assert_eq!(res.steps[1].format, PatchFormat::Bps);
        assert!(res.steps[1].source_verified_by_patch);
        assert_eq!(res.steps[2].format, PatchFormat::Vcdiff);
        assert!(!res.steps[2].source_verified_by_patch);
    }

    // Reversed order (step 1 then step 0) fails at step 0 input precondition.
    let normalized = normalize_rom_bytes(base).unwrap();
    let reversed = [steps[1], steps[0], steps[2]];
    assert!(matches!(
        apply_patch_stack(
            &normalized,
            base_sha,
            step3_sha,
            &reversed,
            PatchStackLimits::default(),
        ),
        Err(PatchStackError::StepInputDigestMismatch { step_index: 0, .. })
    ));
}

#[test]
fn rejects_wrong_base_duplicate_patch_noop_swapped_magic_cycle_and_caps() {
    let base = make_z64(4096, 0x10);
    let base_img = normalize_rom_bytes(base.clone()).unwrap();
    let base_sha = sha256_bytes(&base);

    // 1. Wrong base fails before step 0 even for IPS.
    let mut wrong_base = base.clone();
    wrong_base[99] ^= 0xFF;
    let wrong_img = normalize_rom_bytes(wrong_base).unwrap();
    let ips1 = build_ips_single(64, &[0x22]);
    let mut after1 = base.clone();
    after1[64] = 0x22;
    let sha1 = sha256_bytes(&after1);
    let step1 = PatchStackStep {
        format: PatchFormat::Ips,
        patch_bytes: &ips1,
        expected_patch_sha256: sha256_bytes(&ips1),
        expected_input_sha256: base_sha,
        expected_output_sha256: sha1,
    };
    assert!(matches!(
        apply_patch_stack(&wrong_img, base_sha, sha1, &[step1], PatchStackLimits::default()),
        Err(PatchStackError::SourceDigestMismatch { .. })
    ));

    // 2. Duplicate patch digest rejected.
    let dup_step2 = PatchStackStep {
        format: PatchFormat::Ips,
        patch_bytes: &ips1,
        expected_patch_sha256: sha256_bytes(&ips1),
        expected_input_sha256: sha1,
        expected_output_sha256: sha1,
    };
    assert!(matches!(
        apply_patch_stack(
            &base_img,
            base_sha,
            sha1,
            &[step1, dup_step2],
            PatchStackLimits::default()
        ),
        Err(PatchStackError::DuplicatePatchDigest { step_index: 1, .. })
    ));

    // 3. Return to earlier image (A -> B -> A) rejected.
    let ips_revert = build_ips_single(64, &[0x10]);
    let revert_step = PatchStackStep {
        format: PatchFormat::Ips,
        patch_bytes: &ips_revert,
        expected_patch_sha256: sha256_bytes(&ips_revert),
        expected_input_sha256: sha1,
        expected_output_sha256: base_sha,
    };
    assert!(matches!(
        apply_patch_stack(
            &base_img,
            base_sha,
            base_sha,
            &[step1, revert_step],
            PatchStackLimits::default()
        ),
        Err(PatchStackError::ReturnedToEarlierImage { step_index: 1, .. })
    ));

    // 4. Swapped derived magic rejected.
    let swap_ips = build_ips_single(0, &[0x37, 0x80, 0x40, 0x12]);
    let swap_step = PatchStackStep {
        format: PatchFormat::Ips,
        patch_bytes: &swap_ips,
        expected_patch_sha256: sha256_bytes(&swap_ips),
        expected_input_sha256: base_sha,
        expected_output_sha256: [0xEE; 32],
    };
    assert!(matches!(
        apply_patch_stack(
            &base_img,
            base_sha,
            [0xEE; 32],
            &[swap_step],
            PatchStackLimits::default()
        ),
        Err(PatchStackError::StepApplyFailed {
            step_index: 0,
            source: PatchError::InvalidDerivedRom { .. }
        })
    ));

    // 5. Declared format vs magic mismatch rejected.
    let mismatch_step = PatchStackStep {
        format: PatchFormat::Bps, // actual bytes are IPS!
        ..step1
    };
    assert!(matches!(
        apply_patch_stack(
            &base_img,
            base_sha,
            sha1,
            &[mismatch_step],
            PatchStackLimits::default()
        ),
        Err(PatchStackError::FormatMismatch {
            step_index: 0,
            declared: PatchFormat::Bps,
            detected: PatchFormat::Ips
        })
    ));

    // 6. Empty stack requires source == final output.
    assert!(apply_patch_stack(
        &base_img,
        base_sha,
        base_sha,
        &[],
        PatchStackLimits::default()
    )
    .is_ok());
    assert!(matches!(
        apply_patch_stack(&base_img, base_sha, sha1, &[], PatchStackLimits::default()),
        Err(PatchStackError::EmptyStackOutputMismatch { .. })
    ));

    // 7. Cumulative output cap checked BEFORE decoding step expansion.
    assert!(matches!(
        apply_patch_stack(
            &base_img,
            base_sha,
            sha1,
            &[step1],
            PatchStackLimits {
                max_steps: 32,
                max_total_patch_bytes: 1024,
                max_total_output_bytes: 2048,
            }
        ),
        Err(PatchStackError::CumulativeOutputBytesExceeded { step_index: 0, .. })
    ));

    // 8. Step-by-step PatchStackRunner enforces remaining output budget on step 2
    //    before decoding step 2, and rejects oversized VCDIFF target windows early.
    let mut mid1_bytes = base_img.bytes.clone();
    mid1_bytes[64] = 0x99;
    let (vcdiff2, mid2) = build_vcdiff_copy_prefix_replace_suffix(&mid1_bytes, &[0x77, 0x88, 0x99, 0xAA]);
    let sha_mid2 = sha256_bytes(&mid2);
    let mut runner = PatchStackRunner::new(
        &base_img,
        base_sha,
        PatchStackLimits {
            max_steps: 32,
            max_total_patch_bytes: 1024 * 1024,
            max_total_output_bytes: base_img.bytes.len() as u64 + 1024,
        },
    )
    .unwrap();
    runner.apply_step(step1).unwrap();
    assert_eq!(runner.remaining_output_bytes(), 1024);
    let err = runner
        .apply_step(PatchStackStep {
            format: PatchFormat::Vcdiff,
            patch_bytes: &vcdiff2,
            expected_patch_sha256: sha256_bytes(&vcdiff2),
            expected_input_sha256: sha1,
            expected_output_sha256: sha_mid2,
        })
        .unwrap_err();
    assert!(
        matches!(
            err,
            PatchStackError::CumulativeOutputBytesExceeded { step_index: 1, .. }
        ),
        "expected pre-decode CumulativeOutputBytesExceeded on step 1, got {err:?}"
    );
}
