use super::*;
use crate::{ingest_rom_payload, MAX_ROM_BYTES};

fn image() -> Vec<u8> {
    let mut data = vec![0; 128];
    data[..4].copy_from_slice(&crate::MAGIC_Z64);
    data
}

fn zip(name: &str) -> Vec<u8> {
    build_test_zip(&[(name, &image(), 0)]).unwrap()
}

#[test]
fn zip_requires_exactly_one_named_rom() {
    for name in [
        "image",
        "image.rom",
        "readme.txt",
        "nested.zip",
        "._copy.z64",
    ] {
        assert!(
            matches!(
                ingest_rom_payload(zip(name)),
                Err(RomIntakeError::ArchiveEmpty)
            ),
            "{name}"
        );
    }
    assert!(matches!(
        ingest_rom_payload(build_test_zip(&[]).unwrap()),
        Err(RomIntakeError::ArchiveEmpty)
    ));
    let duplicate =
        build_test_zip(&[("same.z64", &image(), 0), ("same.z64", &image(), 8)]).unwrap();
    assert!(matches!(
        ingest_rom_payload(duplicate),
        Err(RomIntakeError::AmbiguousArchive { .. })
    ));
}

#[test]
fn zip_checks_paths_even_for_ignored_files() {
    for name in [
        "../readme",
        "a/../b",
        "a\\..\\b",
        "/root",
        "a//b",
        "./b",
        "C:readme",
        "\\root",
        "._\0",
        "a\nb",
    ] {
        let bytes = build_test_zip(&[(name, b"", 0), ("copy.z64", &image(), 0)]).unwrap();
        assert!(
            matches!(
                ingest_rom_payload(bytes),
                Err(RomIntakeError::ArchiveCorrupt(_))
            ),
            "{name}"
        );
    }
}

fn directory(bytes: &[u8]) -> usize {
    read_u32_le(bytes, bytes.len() - 6).unwrap() as usize
}

#[test]
fn zip_rejects_corruption_encryption_unsupported_methods_links_and_split_files() {
    let bytes = zip("test.z64");
    let cd = directory(&bytes);
    let end = bytes.len() - 22;
    for len in 0..bytes.len() {
        assert!(
            ingest_rom_payload(bytes[..len].to_vec()).is_err(),
            "length {len}"
        );
    }
    for (offset, value) in [
        (cd + 8, 1),
        (cd + 8, 16),
        (cd + 8, 2),
        (cd + 10, 12),
        (cd + 34, 1),
        (cd + 41, 0xa0),
        (cd + 41, 0x10),
        (cd + 38, 8),
        (cd + 38, 16),
        (cd + 42, 1),
        (end + 4, 1),
        (end + 8, 2),
        (end + 10, 2),
        (end + 12, 2),
        (6, 1),
        (8, 8),
        (14, 0),
        (18, 127),
        (22, 127),
        (28, 1),
        (30, b'X'),
        (45, 1),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        assert!(
            matches!(
                ingest_rom_payload(bad),
                Err(RomIntakeError::ArchiveCorrupt(_))
            ),
            "offset {offset}"
        );
    }
    let mut utf = bytes.clone();
    utf[cd + 9] = 8;
    utf[cd + 46] = 0xff;
    utf[7] = 8;
    utf[30] = 0xff;
    assert!(ingest_rom_payload(utf).is_err());
    let nested = build_test_zip(&[("outer.z64", &bytes, 0)]).unwrap();
    assert!(ingest_rom_payload(nested).is_err());
}

#[test]
fn zip_descriptors_extras_and_comment_have_exact_boundaries() {
    let source = image();
    let original =
        build_test_zip_with_options(&[("folder (1)\\\u{e9} [!].Z64", &source, 8)], true, None).unwrap();
    let cd = directory(&original);
    let mut bad = original.clone();
    bad[cd - 1] ^= 1;
    assert!(ingest_rom_payload(bad).is_err());
    let mut unsigned = original.clone();
    unsigned.drain(cd - 16..cd - 12);
    let end = unsigned.len() - 22;
    unsigned[end + 16..end + 20].copy_from_slice(&((cd - 4) as u32).to_le_bytes());
    assert_eq!(ingest_rom_payload(unsigned).unwrap().bytes, source);
    let mut commented = original.clone();
    commented.truncate(commented.len() - 2);
    commented.extend_from_slice(&u16::MAX.to_le_bytes());
    commented.resize(commented.len() + 65535, 0);
    assert_eq!(ingest_rom_payload(commented).unwrap().bytes, source);
    for (id, size, valid) in [(0x5455u16, 1u16, true), (1, 1, false), (0x5455, 2, false)] {
        for local in [true, false] {
            let mut extra = original.clone();
            let field = [id.to_le_bytes().as_slice(), &size.to_le_bytes(), &[0]].concat();
            let len_at = if local { 28 } else { cd + 30 };
            extra[len_at..len_at + 2].copy_from_slice(&5u16.to_le_bytes());
            let off = if local {
                30 + read_u16_le(&extra, 26).unwrap() as usize
            } else {
                extra.len() - 22
            };
            extra.splice(off..off, field);
            let pos = extra.len() - if local { 6 } else { 10 };
            let new = read_u32_le(&extra, pos).unwrap() + 5;
            extra[pos..pos + 4].copy_from_slice(&new.to_le_bytes());
            assert_eq!(ingest_rom_payload(extra).is_ok(), valid);
        }
    }
}

#[test]
fn zip_deflate_requires_full_consumption_and_a_real_end_marker() {
    let bytes = build_test_zip(&[("test.z64", &image(), 8)]).unwrap();
    let cd = directory(&bytes);
    for delta in [-1i32, 1] {
        let mut bad = bytes.clone();
        if delta < 0 {
            bad.remove(cd - 1);
        } else {
            bad.insert(cd, 0);
        }
        let new_cd = cd.wrapping_add_signed(delta as isize);
        let compressed = read_u32_le(&bytes, 18).unwrap().wrapping_add_signed(delta);
        let end = bad.len() - 22;
        bad[end + 16..end + 20].copy_from_slice(&(new_cd as u32).to_le_bytes());
        bad[18..22].copy_from_slice(&compressed.to_le_bytes());
        bad[new_cd + 20..new_cd + 24].copy_from_slice(&compressed.to_le_bytes());
        assert!(matches!(
            ingest_rom_payload(bad),
            Err(RomIntakeError::ArchiveCorrupt(_))
        ));
    }
}

#[test]
fn zip_limits_names_components_records_and_ratio() {
    for over in [0, 1] {
        let valid = over == 0;
        for name in [
            format!("{}.z64", "a".repeat(NAME_LIMIT - 4 + over)),
            format!("{}a.z64", "a/".repeat(COMPONENT_LIMIT - 1 + over)),
        ] {
            assert_eq!(ingest_rom_payload(zip(&name)).is_ok(), valid);
        }
        let mut entries = vec![("notes", &[][..], 0); ROM_RECORD_LIMIT - 1 + over];
        let data = image();
        entries.push(("test.z64", &data, 0));
        assert_eq!(
            ingest_rom_payload(build_test_zip(&entries).unwrap()).is_ok(),
            valid
        );
        let mut bytes = build_test_zip(&[("test.z64", &data, 8)]).unwrap();
        let cd = directory(&bytes);
        let compressed = read_u32_le(&bytes, 18).unwrap();
        let size = compressed * 100 + over as u32;
        bytes[22..26].copy_from_slice(&size.to_le_bytes());
        bytes[cd + 24..cd + 28].copy_from_slice(&size.to_le_bytes());
        assert_eq!(select_zip_rom(&bytes).is_ok(), valid);
        bytes[cd + 20..cd + 24].fill(0);
        assert!(select_zip_rom(&bytes).is_err());
    }
    let bad = build_test_zip_with_options(
        &[("test.z64", &image(), 8)],
        false,
        Some(MAX_ROM_BYTES as u32 + 1),
    )
    .unwrap();
    assert!(matches!(
        ingest_rom_payload(bad),
        Err(RomIntakeError::ExceedsSizeLimit { .. })
    ));
    let bomb = build_test_zip(&[("test.z64", &vec![0; 1 << 20], 8)]).unwrap();
    assert!(matches!(
        ingest_rom_payload(bomb),
        Err(RomIntakeError::ArchiveCorrupt(_))
    ));
}

#[test]
fn zip_fingerprint_matches_launch_in_every_order_and_cancels_mid_stream() {
    use crate::fingerprint_rom_file;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sample.zip");
    let mut source = image();
    for i in 0..40000u32 {
        source.extend_from_slice(&i.wrapping_mul(2654435761).to_be_bytes());
    }
    let expected = crate::normalize_rom_bytes(source.clone()).unwrap();
    for (name, width) in [("game.z64", 1), ("game.v64", 2), ("game.n64", 4)] {
        let mut data = source.clone();
        data.chunks_exact_mut(width).for_each(<[u8]>::reverse);
        for method in [0, 8] {
            let bytes = build_test_zip(&[
                ("folder/", b"", 0),
                ("notes", b"!", 0),
                (name, &data, method),
            ])
            .unwrap();
            std::fs::write(&file, &bytes).unwrap();
            let fp = fingerprint_rom_file(&file, || false).unwrap().unwrap();
            assert_eq!(fp.header, source[..64]);
            assert_eq!(fp.sha256, expected.sha256);
            assert_eq!(fp.len, source.len());
            assert_eq!(
                fp.source_order,
                ingest_rom_payload(bytes.clone()).unwrap().source_order
            );
            let mut seen = 0;
            let stopped = std::cell::Cell::new(false);
            assert!(!stream_zip_rom(
                &bytes,
                || stopped.get(),
                |chunk| {
                    seen += chunk.len();
                    stopped.set(true);
                    Ok(())
                }
            )
            .unwrap());
            assert!((1..=CHUNK).contains(&seen));
            let calls = std::cell::Cell::new(0);
            assert!(fingerprint_rom_file(&file, || {
                calls.set(calls.get() + 1);
                calls.get() > 2
            })
            .unwrap()
            .is_none());
        }
    }
    let rom = dir.path().join("sample.rom");
    std::fs::write(&rom, &source).unwrap();
    assert_eq!(crate::ingest_rom_file(&rom).unwrap(), expected);
}

#[test]
fn partial_word_fingerprints_match_launch_for_raw_and_archived_images() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("game.z64");
    for magic in [crate::MAGIC_Z64, crate::MAGIC_V64, crate::MAGIC_N64] {
        let mut data = image();
        data[..4].copy_from_slice(&magic);
        for _ in 1..=3 {
            data.push(0x42);
            let archive = build_test_zip(&[("game.z64", &data, 8)]).unwrap();
            for bytes in [&data, &archive] {
                std::fs::write(&file, bytes).unwrap();
                let fingerprint = crate::fingerprint_rom_file(&file, || false);
                let launch = crate::ingest_rom_file(&file);
                if magic == crate::MAGIC_Z64 {
                    let fingerprint = fingerprint.unwrap().unwrap();
                    let launch = launch.unwrap();
                    assert_eq!(fingerprint.sha256, launch.sha256);
                    assert_eq!(fingerprint.len, launch.bytes.len());
                    assert_eq!(fingerprint.len, data.len().next_multiple_of(4));
                } else {
                    assert!(matches!(fingerprint, Err(RomIntakeError::NotWordAligned { .. })));
                    assert!(matches!(launch, Err(RomIntakeError::NotWordAligned { .. })));
                }
            }
        }
    }
}

#[test]
fn zip_container_member_and_total_limits_are_inclusive() {
    // Inspection need not expand ignored sidecars. Use the same record
    // declarations as a 128 MiB + 32 MiB archive with one short ROM.
    let mut bytes =
        build_test_zip(&[("r.z64", &image(), 0), ("a", b"", 8), ("b", b"", 8)]).unwrap();
    let cd = directory(&bytes);
    let end = bytes.len() - 22;
    let a = cd + 46 + 5;
    let b = a + 46 + 1;
    let first = read_u32_le(&bytes, a + 42).unwrap() as usize;
    let second = read_u32_le(&bytes, b + 42).unwrap() as usize;
    let padding = MAX_CONTAINER - bytes.len();
    let split = padding / 2;
    for (record, offset, extra, size) in [
        (a, first, split, MAX_ROM_BYTES),
        (b, second, padding - split, 32 * 1024 * 1024 - 128),
    ] {
        let compressed = read_u32_le(&bytes, record + 20).unwrap() + extra as u32;
        for pos in [record + 20, offset + 18] {
            bytes[pos..pos + 4].copy_from_slice(&compressed.to_le_bytes());
            bytes[pos + 4..pos + 8].copy_from_slice(&(size as u32).to_le_bytes());
        }
    }
    bytes[b + 42..b + 46].copy_from_slice(&((second + split) as u32).to_le_bytes());
    bytes[end + 16..end + 20].copy_from_slice(&((cd + padding) as u32).to_le_bytes());
    let mut raw = Vec::with_capacity(MAX_CONTAINER + 1);
    raw.extend_from_slice(&bytes[..second]);
    raw.resize(second + split, 0);
    raw.extend_from_slice(&bytes[second..cd]);
    raw.resize(cd + padding, 0);
    raw.extend_from_slice(&bytes[cd..]);
    assert_eq!(raw.len(), MAX_CONTAINER);
    assert_eq!(extract_zip_rom(&raw).unwrap(), image());
    raw[b + padding + 24] += 1;
    raw[second + split + 22] += 1;
    assert!(select_zip_rom(&raw)
        .err()
        .unwrap()
        .to_string()
        .contains("160 MiB"));
    raw.push(0);
    assert!(matches!(
        ingest_rom_payload(raw),
        Err(RomIntakeError::ExceedsSizeLimit {
            limit_bytes: MAX_CONTAINER,
            ..
        })
    ));
}

#[test]
fn zip_central_directory_limit_counts_comments() {
    let mut entries = vec![("x", &[][..], 0); 32];
    let data = image();
    entries.push(("sample.z64", &data, 0));
    let bytes = build_test_zip(&entries).unwrap();
    let cd = directory(&bytes);
    let end = bytes.len() - 22;
    for over in [0, 1] {
        let target = inspection::MAX_ZIP_CENTRAL_DIR_BYTES + over;
        let mut remaining = target - (end - cd);
        let mut raw = bytes[..cd].to_vec();
        let mut cursor = cd;
        for (name, _, _) in &entries {
            let size = remaining.min(65535);
            let offset = raw.len();
            raw.extend_from_slice(&bytes[cursor..cursor + 46 + name.len()]);
            raw[offset + 32..offset + 34].copy_from_slice(&(size as u16).to_le_bytes());
            raw.resize(raw.len() + size, 0);
            cursor += 46 + name.len();
            remaining -= size;
        }
        assert_eq!(remaining, 0);
        raw.extend_from_slice(&bytes[end..]);
        raw[cd + target + 12..cd + target + 16].copy_from_slice(&(target as u32).to_le_bytes());
        assert_eq!(ingest_rom_payload(raw).is_ok(), over == 0);
    }
}
