use super::*;

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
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

struct WindowSpec<'a> {
    indicator: u8,
    dict: Option<(usize, usize)>, // (len, pos)
    target_len: usize,
    delta_indicator: u8,
    adler32: Option<u32>,
    data: &'a [u8],
    inst: &'a [u8],
    addr: &'a [u8],
}

fn build_vcdiff(hdr_flags: u8, app_header: Option<&[u8]>, windows: &[WindowSpec<'_>]) -> Vec<u8> {
    let mut out = vec![0xD6, 0xC3, 0xC4, 0x00, hdr_flags];
    if let Some(app) = app_header {
        encode_varint(app.len() as u64, &mut out);
        out.extend_from_slice(app);
    }
    for w in windows {
        out.push(w.indicator);
        if let Some((len, pos)) = w.dict {
            encode_varint(len as u64, &mut out);
            encode_varint(pos as u64, &mut out);
        }
        let mut delta = Vec::new();
        encode_varint(w.target_len as u64, &mut delta);
        delta.push(w.delta_indicator);
        encode_varint(w.data.len() as u64, &mut delta);
        encode_varint(w.inst.len() as u64, &mut delta);
        encode_varint(w.addr.len() as u64, &mut delta);
        if let Some(csum) = w.adler32 {
            delta.extend_from_slice(&csum.to_be_bytes());
        }
        delta.extend_from_slice(w.data);
        delta.extend_from_slice(w.inst);
        delta.extend_from_slice(w.addr);

        encode_varint(delta.len() as u64, &mut out);
        out.extend_from_slice(&delta);
    }
    out
}

fn assert_vcdiff_err(res: Result<Vec<u8>, PatchError>, expected: VcdiffReason) -> VcdiffErrorDetail {
    match res {
        Err(PatchError::Vcdiff(detail)) => {
            assert_eq!(detail.reason, expected, "unexpected VCDIFF error: {detail:?}");
            detail
        }
        other => panic!("expected Vcdiff({expected:?}), got {other:?}"),
    }
}

#[test]
fn default_code_table_matches_rfc3284_section_5_6_boundaries() {
    let t = &DEFAULT_CODE_TABLE;
    // 0: RUN 0
    assert_eq!(t[0].first, HalfInstruction { kind: OpKind::Run, size: 0, mode: 0 });
    assert_eq!(t[0].second, HalfInstruction::NOOP);
    // 1..=18: ADD 0..=17
    assert_eq!(t[1].first, HalfInstruction { kind: OpKind::Add, size: 0, mode: 0 });
    assert_eq!(t[2].first, HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 });
    assert_eq!(t[18].first, HalfInstruction { kind: OpKind::Add, size: 17, mode: 0 });
    for i in 1..=18 {
        assert_eq!(t[i].second, HalfInstruction::NOOP);
    }
    // 19..=162: COPY 0, 4..=18 across modes 0..=8
    for mode in 0u8..9 {
        let base = 19 + usize::from(mode) * 16;
        assert_eq!(t[base].first, HalfInstruction { kind: OpKind::Copy, size: 0, mode });
        assert_eq!(t[base].second, HalfInstruction::NOOP);
        for off in 1..16 {
            assert_eq!(
                t[base + off].first,
                HalfInstruction { kind: OpKind::Copy, size: (off + 3) as u8, mode }
            );
            assert_eq!(t[base + off].second, HalfInstruction::NOOP);
        }
    }
    // 163..=234: ADD(1..=4) + COPY(4..=6) across modes 0..=5
    assert_eq!(t[163].first, HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 });
    assert_eq!(t[163].second, HalfInstruction { kind: OpKind::Copy, size: 4, mode: 0 });
    assert_eq!(t[165].first, HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 });
    assert_eq!(t[165].second, HalfInstruction { kind: OpKind::Copy, size: 6, mode: 0 });
    assert_eq!(t[174].first, HalfInstruction { kind: OpKind::Add, size: 4, mode: 0 });
    assert_eq!(t[174].second, HalfInstruction { kind: OpKind::Copy, size: 6, mode: 0 });
    assert_eq!(t[175].first, HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 });
    assert_eq!(t[175].second, HalfInstruction { kind: OpKind::Copy, size: 4, mode: 1 });
    assert_eq!(t[234].first, HalfInstruction { kind: OpKind::Add, size: 4, mode: 0 });
    assert_eq!(t[234].second, HalfInstruction { kind: OpKind::Copy, size: 6, mode: 5 });
    // 235..=246: ADD(1..=4) + COPY(4) across modes 6..=8
    assert_eq!(t[235].first, HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 });
    assert_eq!(t[235].second, HalfInstruction { kind: OpKind::Copy, size: 4, mode: 6 });
    assert_eq!(t[246].first, HalfInstruction { kind: OpKind::Add, size: 4, mode: 0 });
    assert_eq!(t[246].second, HalfInstruction { kind: OpKind::Copy, size: 4, mode: 8 });
    // 247..=255: COPY(4, mode) + ADD(1) across modes 0..=8
    for mode in 0u8..9 {
        let idx = 247 + usize::from(mode);
        assert_eq!(t[idx].first, HalfInstruction { kind: OpKind::Copy, size: 4, mode });
        assert_eq!(t[idx].second, HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 });
    }
}

#[test]
fn spec_minimal_probe_and_adler32_checksum_vector() {
    // Spec probe 1: flags=0, window_indicator=0, delta_len=7, target_len=1,
    // delta_ind=0, section lens (1,1,0), data='A', opcode=2 -> expect b"A".
    let patch_plain = vec![
        0xD6, 0xC3, 0xC4, 0x00, 0x00, // header
        0x00, // window indicator 0
        0x07, // delta length 7
        0x01, // target length 1
        0x00, // delta indicator 0
        0x01, 0x01, 0x00, // data, inst, addr lengths
        b'A', // data
        0x02, // opcode 2 = ADD 1
    ];
    assert_eq!(apply_vcdiff(b"", &patch_plain, 64).unwrap(), b"A");

    // Spec probe 2: repeat with window flag 4, delta_len=11, checksum 00 42 00 42.
    assert_eq!(adler32(b"A"), 0x0042_0042);
    let patch_csum = vec![
        0xD6, 0xC3, 0xC4, 0x00, 0x00, // header
        0x04, // window indicator 4 (VCD_ADLER32)
        0x0B, // delta length 11
        0x01, // target length 1
        0x00, // delta indicator 0
        0x01, 0x01, 0x00, // data, inst, addr lengths
        0x00, 0x42, 0x00, 0x42, // big-endian Adler-32 of "A"
        b'A', // data
        0x02, // opcode 2
    ];
    assert_eq!(apply_vcdiff(b"", &patch_csum, 64).unwrap(), b"A");

    // Flip one bit in checksum -> Adler32Mismatch.
    let mut bad_csum = patch_csum.clone();
    bad_csum[15] ^= 0x01;
    let detail = assert_vcdiff_err(apply_vcdiff(b"", &bad_csum, 64), VcdiffReason::Adler32Mismatch);
    assert_eq!(detail.window, Some(1));
    assert_eq!(detail.section, VcdiffSection::Checksum);
}

#[test]
fn rfc3284_section_3_self_overlapping_copy_and_app_header() {
    // RFC 3284 §3 example: "abcd" followed by COPY(len=12, addr=0 in target) -> "abcdabcdabcdabcd"
    let mut inst = Vec::new();
    inst.push(5); // ADD 4 ("abcd")
    inst.push(28); // COPY size=12, mode=0 (SELF): 19 is size=0, 20=4 .. 28=12
    assert_eq!(DEFAULT_CODE_TABLE[28].first, HalfInstruction { kind: OpKind::Copy, size: 12, mode: 0 });
    let addr = vec![0u8]; // SELF addr 0 (dict_len = 0, so target offset 0)
    let expected = b"abcdabcdabcdabcd";
    let patch = build_vcdiff(
        HDR_APPHEADER,
        Some(b"ignored-filename.bin\0opaque-meta"),
        &[WindowSpec {
            indicator: WIN_ADLER32,
            dict: None,
            target_len: expected.len(),
            delta_indicator: 0,
            adler32: Some(adler32(expected)),
            data: b"abcd",
            inst: &inst,
            addr: &addr,
        }],
    );
    let actual = apply_vcdiff(b"ignored-source", &patch, 1024).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn exercises_run_all_address_modes_pair_boundaries_prior_target_and_cache_reset() {
    let source = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz__";
    // Window 1: source dict [0..64], tests:
    // - RUN size=5 ('*') -> "*****"
    // - COPY(4, mode 0 SELF) addr=10 -> "ABCD" (near[0]=10, same[10]=10)
    // - COPY(4, mode 1 HERE) here=64+9=73, d=63 -> addr=10 -> "ABCD" (near[1]=10, same[10]=10)
    // - COPY(4, mode 2 NEAR0) d=4 -> addr=14 -> "EFGH" (near[2]=14, same[14]=14)
    // - COPY(4, mode 6 SAME0) b=14 -> addr=14 -> "EFGH" (near[3]=14, same[14]=14)
    // - ADD(2)+COPY(4, mode 2 NEAR0) opcode=190 (mode 2: base 187, add=2 -> +3 = 190): data="XY", d=0 -> addr=10 -> "XYABCD"
    // - COPY(4, mode 0 SELF)+ADD(1) opcode=247: addr=0 -> "0123", data="!" -> "0123!"
    assert_eq!(
        DEFAULT_CODE_TABLE[190],
        CodeTableEntry {
            first: HalfInstruction { kind: OpKind::Add, size: 2, mode: 0 },
            second: HalfInstruction { kind: OpKind::Copy, size: 4, mode: 2 },
        }
    );
    assert_eq!(
        DEFAULT_CODE_TABLE[247],
        CodeTableEntry {
            first: HalfInstruction { kind: OpKind::Copy, size: 4, mode: 0 },
            second: HalfInstruction { kind: OpKind::Add, size: 1, mode: 0 },
        }
    );

    let mut w1_data = Vec::new();
    let mut w1_inst = Vec::new();
    let mut w1_addr = Vec::new();
    // RUN 5 '*'
    w1_inst.push(0);
    w1_inst.push(5);
    w1_data.push(b'*');
    // COPY(4, SELF) addr=10 -> opcode 20
    w1_inst.push(20);
    w1_addr.push(10);
    // COPY(4, HERE) d=63 -> opcode 36 (35 + 1)
    w1_inst.push(36);
    w1_addr.push(63);
    // COPY(4, NEAR0) d=4 -> opcode 52 (51 + 1)
    w1_inst.push(52);
    w1_addr.push(4);
    // COPY(4, SAME0) b=14 -> opcode 116 (115 + 1)
    w1_inst.push(116);
    w1_addr.push(14);
    // ADD(2) + COPY(4, NEAR0) -> opcode 190
    w1_inst.push(190);
    w1_data.extend_from_slice(b"XY");
    w1_addr.push(0);
    // COPY(4, SELF) + ADD(1) -> opcode 247
    w1_inst.push(247);
    w1_addr.push(0);
    w1_data.push(b'!');

    let w1_expected = b"*****ABCDABCDEFGHEFGHXYABCD0123!";
    assert_eq!(w1_expected.len(), 32);

    // Window 2: VCD_TARGET dict over prior target [5..32] ("ABCDABCDEFGHEFGHXYABCD0123!"),
    // verify NEAR/SAME cache was reset to 0!
    // COPY(4, NEAR0) with d=0 must read addr=0 ("ABCD") because near[0] reset to 0!
    // COPY(4, SAME0) with b=0 must read addr=0 ("ABCD") because same[0] reset to 0!
    let w2_inst = [52u8, 116u8];
    let w2_addr = [0u8, 0u8];
    let w2_expected = b"ABCDABCD";

    let patch = build_vcdiff(
        0,
        None,
        &[
            WindowSpec {
                indicator: WIN_SOURCE | WIN_ADLER32,
                dict: Some((source.len(), 0)),
                target_len: w1_expected.len(),
                delta_indicator: 0,
                adler32: Some(adler32(w1_expected)),
                data: &w1_data,
                inst: &w1_inst,
                addr: &w1_addr,
            },
            WindowSpec {
                indicator: WIN_TARGET | WIN_ADLER32,
                dict: Some((27, 5)),
                target_len: w2_expected.len(),
                delta_indicator: 0,
                adler32: Some(adler32(w2_expected)),
                data: &[],
                inst: &w2_inst,
                addr: &w2_addr,
            },
        ],
    );

    let mut expected = Vec::new();
    expected.extend_from_slice(w1_expected);
    expected.extend_from_slice(w2_expected);
    assert_eq!(apply_vcdiff(source, &patch, 1024).unwrap(), expected);
}

#[test]
fn executes_all_256_default_opcodes_without_error() {
    // Provide a 64-byte source dictionary so every COPY(4..18) at addr=0 is valid.
    let source = vec![0x42u8; 64];
    for opcode in 0u8..=255 {
        let entry = DEFAULT_CODE_TABLE[usize::from(opcode)];
        let mut data = Vec::new();
        let mut inst = vec![opcode];
        let mut addr = Vec::new();
        let mut target_len = 0usize;

        for half in [entry.first, entry.second] {
            if half.kind == OpKind::Noop {
                continue;
            }
            let sz = if half.size == 0 {
                inst.push(4);
                4usize
            } else {
                usize::from(half.size)
            };
            target_len += sz;
            match half.kind {
                OpKind::Noop => unreachable!(),
                OpKind::Run => data.push(0x7Au8),
                OpKind::Add => data.extend(std::iter::repeat_n(0x55u8, sz)),
                OpKind::Copy => {
                    match half.mode {
                        0 => addr.push(0),         // SELF 0
                        1 => addr.push(32),        // HERE - 32 (leaves >= 32 bytes inside 64-byte dict)
                        2..=5 => addr.push(0),     // NEAR[slot] + 0 = 0
                        6..=8 => addr.push(0),     // SAME[bank*256 + 0] = 0
                        _ => unreachable!(),
                    }
                }
            }
        }
        let patch = build_vcdiff(
            0,
            None,
            &[WindowSpec {
                indicator: WIN_SOURCE,
                dict: Some((source.len(), 0)),
                target_len,
                delta_indicator: 0,
                adler32: None,
                data: &data,
                inst: &inst,
                addr: &addr,
            }],
        );
        let out = apply_vcdiff(&source, &patch, 1024)
            .unwrap_or_else(|e| panic!("opcode {opcode} failed: {e}"));
        assert_eq!(out.len(), target_len, "opcode {opcode} length");
    }
}

#[test]
fn rejects_unsupported_flags_versions_compression_and_truncations_at_every_byte() {
    // Unsupported version byte
    let bad_ver = [0xD6, 0xC3, 0xC4, 0x01, 0x00];
    assert_vcdiff_err(apply_vcdiff(b"", &bad_ver, 64), VcdiffReason::UnsupportedVersion);

    // Secondary compression flag (even with no windows)
    let sec_comp = [0xD6, 0xC3, 0xC4, 0x00, HDR_DECOMPRESS];
    assert_vcdiff_err(
        apply_vcdiff(b"", &sec_comp, 64),
        VcdiffReason::SecondaryCompressionUnsupported,
    );

    // Custom code table flag
    let custom_ct = [0xD6, 0xC3, 0xC4, 0x00, HDR_CODETABLE];
    assert_vcdiff_err(
        apply_vcdiff(b"", &custom_ct, 64),
        VcdiffReason::CustomCodeTableUnsupported,
    );

    // Reserved header bit
    let res_hdr = [0xD6, 0xC3, 0xC4, 0x00, 0x08];
    assert_vcdiff_err(apply_vcdiff(b"", &res_hdr, 64), VcdiffReason::ReservedHeaderBits);

    // Zero windows
    let no_win = [0xD6, 0xC3, 0xC4, 0x00, 0x00];
    assert_vcdiff_err(apply_vcdiff(b"", &no_win, 64), VcdiffReason::TooFewWindows);

    // Reserved window bit
    let res_win = [0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x08];
    assert_vcdiff_err(apply_vcdiff(b"", &res_win, 64), VcdiffReason::ReservedWindowBits);

    // Mutually exclusive VCD_SOURCE | VCD_TARGET
    let both_dict = [0xD6, 0xC3, 0xC4, 0x00, 0x00, WIN_SOURCE | WIN_TARGET];
    assert_vcdiff_err(
        apply_vcdiff(b"abcd", &both_dict, 64),
        VcdiffReason::MutuallyExclusiveWindowDictionary,
    );

    // Section compression nonzero delta indicator
    let sec_delta = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: DELTA_DATACOMP,
            adler32: None,
            data: b"A",
            inst: &[2],
            addr: &[],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &sec_delta, 64),
        VcdiffReason::SectionCompressionUnsupported,
    );

    // Reserved delta bit
    let res_delta = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: 0x10,
            adler32: None,
            data: b"A",
            inst: &[2],
            addr: &[],
        }],
    );
    assert_vcdiff_err(apply_vcdiff(b"", &res_delta, 64), VcdiffReason::ReservedDeltaBits);

    // Overlong base-128 integer (leading 0x80)
    let overlong = [0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x00, 0x80, 0x07];
    assert_vcdiff_err(
        apply_vcdiff(b"", &overlong, 64),
        VcdiffReason::InvalidIntegerOverlong,
    );

    // Overflowing base-128 integer (10 continuation bytes)
    let mut overflow = vec![0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x00];
    overflow.extend_from_slice(&[0xFF; 10]);
    overflow.push(0x01);
    assert_vcdiff_err(
        apply_vcdiff(b"", &overflow, 64),
        VcdiffReason::InvalidIntegerOverflow,
    );

    // Truncate valid checksummed+app-header patch at EVERY single byte offset.
    let valid = build_vcdiff(
        HDR_APPHEADER,
        Some(b"app"),
        &[WindowSpec {
            indicator: WIN_SOURCE | WIN_ADLER32,
            dict: Some((4, 0)),
            target_len: 4,
            delta_indicator: 0,
            adler32: Some(adler32(b"abcd")),
            data: &[],
            inst: &[20],
            addr: &[0],
        }],
    );
    assert_eq!(apply_vcdiff(b"abcd", &valid, 64).unwrap(), b"abcd");
    for cut in 0..valid.len() {
        let res = apply_vcdiff(b"abcd", &valid[..cut], 64);
        assert!(res.is_err(), "truncated at byte {cut} must fail");
    }
    // Partial next window (one trailing byte)
    let mut with_tail = valid.clone();
    with_tail.push(0x00);
    assert!(apply_vcdiff(b"abcd", &with_tail, 64).is_err());
}

#[test]
fn rejects_boundary_crossings_future_addresses_unused_operands_and_caps() {
    // 1. Copy crossing dictionary boundary (dict_len=4, addr=2, copy size=4 -> crosses into target)
    let cross_dict = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: WIN_SOURCE,
            dict: Some((4, 0)),
            target_len: 4,
            delta_indicator: 0,
            adler32: None,
            data: &[],
            inst: &[20], // COPY 4 SELF
            addr: &[2],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"abcd", &cross_dict, 64),
        VcdiffReason::CopyCrossesDictionaryBoundary,
    );

    // 2. Future/self-start address (addr == here)
    let self_start = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 4,
            delta_indicator: 0,
            adler32: None,
            data: &[],
            inst: &[20], // COPY 4 SELF
            addr: &[0],  // here=0 -> addr >= here!
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &self_start, 64),
        VcdiffReason::CopyAddressOutOfBounds,
    );

    // 3. Zero-progress instruction (ADD size=0 -> varint 0)
    let zero_prog = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: 0,
            adler32: None,
            data: b"A",
            inst: &[1, 0, 2],
            addr: &[],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &zero_prog, 64),
        VcdiffReason::ZeroProgressInstruction,
    );

    // 4. Unused data byte
    let unused_data = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: 0,
            adler32: None,
            data: b"AB",
            inst: &[2],
            addr: &[],
        }],
    );
    assert_vcdiff_err(apply_vcdiff(b"", &unused_data, 64), VcdiffReason::UnusedDataBytes);

    // 5. Unused address byte
    let unused_addr = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: 0,
            adler32: None,
            data: b"A",
            inst: &[2],
            addr: &[0],
        }],
    );
    assert_vcdiff_err(apply_vcdiff(b"", &unused_addr, 64), VcdiffReason::UnusedAddressBytes);

    // 6. Target window length mismatch (+1 / -1)
    let target_plus_1 = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 2,
            delta_indicator: 0,
            adler32: None,
            data: b"A",
            inst: &[2],
            addr: &[],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &target_plus_1, 64),
        VcdiffReason::TargetWindowLengthMismatch,
    );

    // 7. Delta length +/- 1
    let mut delta_plus_1 = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: 0,
            adler32: None,
            data: b"A",
            inst: &[2],
            addr: &[],
        }],
    );
    delta_plus_1[6] += 1;
    delta_plus_1.push(0x00);
    assert_vcdiff_err(
        apply_vcdiff(b"", &delta_plus_1, 64),
        VcdiffReason::DeltaLengthMismatch,
    );

    // 8. Cap checks: app header at cap vs over cap
    let at_app_cap = vec![0u8; MAX_VCDIFF_APP_HEADER_BYTES];
    let ok_app = build_vcdiff(
        HDR_APPHEADER,
        Some(&at_app_cap),
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 1,
            delta_indicator: 0,
            adler32: None,
            data: b"X",
            inst: &[2],
            addr: &[],
        }],
    );
    assert_eq!(apply_vcdiff(b"", &ok_app, 64).unwrap(), b"X");

    let mut over_app = vec![0xD6, 0xC3, 0xC4, 0x00, HDR_APPHEADER];
    encode_varint((MAX_VCDIFF_APP_HEADER_BYTES + 1) as u64, &mut over_app);
    assert_vcdiff_err(
        apply_vcdiff(b"", &over_app, 64),
        VcdiffReason::AppHeaderExceedsLimit,
    );

    // 9. Window count at cap (4096) vs over cap (4097)
    let win = WindowSpec {
        indicator: 0,
        dict: None,
        target_len: 1,
        delta_indicator: 0,
        adler32: None,
        data: b"Z",
        inst: &[2],
        addr: &[],
    };
    let mut many_wins = vec![0xD6, 0xC3, 0xC4, 0x00, 0x00];
    let single_win_bytes = &build_vcdiff(0, None, &[win])[5..];
    for _ in 0..MAX_VCDIFF_WINDOWS {
        many_wins.extend_from_slice(single_win_bytes);
    }
    let out = apply_vcdiff(b"", &many_wins, MAX_VCDIFF_WINDOWS).unwrap();
    assert_eq!(out.len(), MAX_VCDIFF_WINDOWS);

    many_wins.extend_from_slice(single_win_bytes);
    assert_vcdiff_err(
        apply_vcdiff(b"", &many_wins, MAX_VCDIFF_WINDOWS + 1),
        VcdiffReason::TooManyWindows,
    );

    // 10. Summed output exceeds caller cap
    let cap_fail = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 5,
            delta_indicator: 0,
            adler32: None,
            data: b"12345",
            inst: &[6],
            addr: &[],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &cap_fail, 4),
        VcdiffReason::SummedOutputExceedsLimit,
    );

    // 11. Target window exceeds 16 MiB cap (checked before allocating)
    let mut over_target_win = vec![0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x00];
    let mut delta = Vec::new();
    encode_varint((MAX_VCDIFF_TARGET_WINDOW_BYTES + 1) as u64, &mut delta);
    delta.extend_from_slice(&[0, 0, 0, 0]);
    encode_varint(delta.len() as u64, &mut over_target_win);
    over_target_win.extend_from_slice(&delta);
    assert_vcdiff_err(
        apply_vcdiff(b"", &over_target_win, MAX_ROM_BYTES),
        VcdiffReason::TargetWindowExceedsLimit,
    );

    // 12. Target window length 0 rejected
    let empty_target = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: 0,
            dict: None,
            target_len: 0,
            delta_indicator: 0,
            adler32: None,
            data: &[],
            inst: &[],
            addr: &[],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &empty_target, 64),
        VcdiffReason::TargetWindowEmpty,
    );

    // 13. Prior target dictionary out of bounds (forward reference)
    let bad_prior = build_vcdiff(
        0,
        None,
        &[WindowSpec {
            indicator: WIN_TARGET,
            dict: Some((1, 0)), // window 1 has 0 prior target bytes
            target_len: 1,
            delta_indicator: 0,
            adler32: None,
            data: b"A",
            inst: &[2],
            addr: &[],
        }],
    );
    assert_vcdiff_err(
        apply_vcdiff(b"", &bad_prior, 64),
        VcdiffReason::DictionarySegmentOutOfBounds,
    );

    // 14. Error text must never expose input bytes
    let secret = b"SECRET_PAYLOAD_9999";
    let bad_stream = [0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x80];
    let err = apply_vcdiff(secret, &bad_stream, 64).unwrap_err().to_string();
    assert!(!err.contains("SECRET_PAYLOAD"), "{err}");
}
