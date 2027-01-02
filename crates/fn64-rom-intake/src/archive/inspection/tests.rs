use super::*;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use std::io::Write;

#[derive(Clone)]
struct SyntheticZipEntry<'a> {
    name: &'a str,
    data: &'a [u8],
    method: u16,
    flags: u16,
    version_made_by: u16,
    external_attrs: u32,
    local_extra: Option<&'a [u8]>,
    extra: &'a [u8],
    comment: &'a [u8],
    local_name_override: Option<&'a str>,
    crc_override: Option<u32>,
    uncomp_override: Option<u32>,
}

impl<'a> SyntheticZipEntry<'a> {
    fn stored(name: &'a str, data: &'a [u8]) -> Self {
        Self {
            name,
            data,
            method: ZIP_METHOD_STORED,
            flags: 0,
            version_made_by: (3u16 << 8) | 20,
            external_attrs: (0o100644u32) << 16,
            local_extra: None,
            extra: &[],
            comment: &[],
            local_name_override: None,
            crc_override: None,
            uncomp_override: None,
        }
    }

    fn deflated(name: &'a str, data: &'a [u8]) -> Self {
        let mut e = Self::stored(name, data);
        e.method = ZIP_METHOD_DEFLATE;
        e
    }
}

fn build_synthetic_zip(entries: &[SyntheticZipEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for entry in entries {
        let mut crc = Crc32Hasher::new();
        crc.update(entry.data);
        let crc32 = entry.crc_override.unwrap_or_else(|| crc.finalize());
        let compressed = match entry.method {
            ZIP_METHOD_STORED => entry.data.to_vec(),
            ZIP_METHOD_DEFLATE => {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(entry.data).unwrap();
                enc.finish().unwrap()
            }
            _ => entry.data.to_vec(),
        };
        let declared_uncomp = entry.uncomp_override.unwrap_or(entry.data.len() as u32);
        let local_off = out.len() as u32;
        let local_name = entry.local_name_override.unwrap_or(entry.name).as_bytes();
        let cd_name = entry.name.as_bytes();

        out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&entry.flags.to_le_bytes());
        out.extend_from_slice(&entry.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&declared_uncomp.to_le_bytes());
        out.extend_from_slice(&(local_name.len() as u16).to_le_bytes());
        let local_extra = entry.local_extra.unwrap_or(entry.extra);
        out.extend_from_slice(&(local_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(local_name);
        out.extend_from_slice(local_extra);
        out.extend_from_slice(&compressed);

        cd.extend_from_slice(&ZIP_CENTRAL_DIR_SIG.to_le_bytes());
        cd.extend_from_slice(&entry.version_made_by.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&entry.flags.to_le_bytes());
        cd.extend_from_slice(&entry.method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc32.to_le_bytes());
        cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&declared_uncomp.to_le_bytes());
        cd.extend_from_slice(&(cd_name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(entry.extra.len() as u16).to_le_bytes());
        cd.extend_from_slice(&(entry.comment.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&entry.external_attrs.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(cd_name);
        cd.extend_from_slice(entry.extra);
        cd.extend_from_slice(entry.comment);
    }
    let cd_off = out.len() as u32;
    let cd_len = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn accepts_valid_stored_and_deflated_members_with_m3_hash_filenames() {
    let dir_entry = SyntheticZipEntry {
        name: "textures/",
        data: b"",
        method: ZIP_METHOD_STORED,
        flags: 0,
        version_made_by: (3u16 << 8) | 20,
        external_attrs: (0o040755u32) << 16,
        local_extra: None,
        extra: &[],
        comment: &[],
        local_name_override: None,
        crc_override: None,
        uncomp_override: None,
    };
    let manifest = SyntheticZipEntry::stored("mod.json", br#"{"id":"demo"}"#);
    let rice_png = SyntheticZipEntry::deflated(
        "textures/SYNTH#01234567#0#2_all.png",
        b"synthetic png body repeated repeated repeated",
    );
    let zip = build_synthetic_zip(&[dir_entry, manifest, rice_png]);

    let archive = BoundedZipArchive::from_bytes(zip, ZipInspectionLimits::default()).unwrap();
    assert_eq!(archive.members().len(), 3);
    assert!(archive.members()[0].is_dir);
    assert_eq!(
        archive.read_member_bytes(1, 1024).unwrap(),
        br#"{"id":"demo"}"#
    );
    assert_eq!(
        archive.read_member_bytes(2, 1024).unwrap(),
        b"synthetic png body repeated repeated repeated"
    );
}

#[test]
fn rejects_traversal_backslash_windows_device_and_case_collision() {
    let traversal = build_synthetic_zip(&[SyntheticZipEntry::stored("../escape.png", b"x")]);
    assert!(matches!(
        BoundedZipArchive::from_bytes(traversal, ZipInspectionLimits::default()),
        Err(ZipInspectionError::UnsafePath { .. })
    ));

    let backslash = build_synthetic_zip(&[SyntheticZipEntry::stored(r"dir\file.png", b"x")]);
    assert!(matches!(
        BoundedZipArchive::from_bytes(backslash, ZipInspectionLimits::default()),
        Err(ZipInspectionError::UnsafePath { .. })
    ));

    let win_dev = build_synthetic_zip(&[SyntheticZipEntry::stored("textures/CON.png", b"x")]);
    assert!(matches!(
        BoundedZipArchive::from_bytes(win_dev, ZipInspectionLimits::default()),
        Err(ZipInspectionError::UnsafePath { .. })
    ));

    let collision = build_synthetic_zip(&[
        SyntheticZipEntry::stored("Mod.json", b"{}"),
        SyntheticZipEntry::stored("mod.json", b"{}"),
    ]);
    assert!(matches!(
        BoundedZipArchive::from_bytes(collision, ZipInspectionLimits::default()),
        Err(ZipInspectionError::DuplicateOrCaseCollision { .. })
    ));
}

#[test]
fn rejects_symlink_extra_field_encryption_data_descriptor_and_local_name_mismatch() {
    let mut symlink = SyntheticZipEntry::stored("link.png", b"/etc/passwd");
    symlink.external_attrs = (0o120777u32) << 16;
    assert!(matches!(
        BoundedZipArchive::from_bytes(build_synthetic_zip(&[symlink]), ZipInspectionLimits::default()),
        Err(ZipInspectionError::SymlinkEntry { .. })
    ));

    let mut extra = SyntheticZipEntry::stored("mod.json", b"{}");
    extra.extra = &[1, 2, 3, 4];
    assert!(matches!(
        BoundedZipArchive::from_bytes(build_synthetic_zip(&[extra]), ZipInspectionLimits::default()),
        Err(ZipInspectionError::ExtraFieldOrCommentUnsupported { .. })
    ));

    let mut enc = SyntheticZipEntry::stored("mod.json", b"{}");
    enc.flags = 0x0001;
    assert!(matches!(
        BoundedZipArchive::from_bytes(build_synthetic_zip(&[enc]), ZipInspectionLimits::default()),
        Err(ZipInspectionError::EncryptedEntry { .. })
    ));

    let mut dd = SyntheticZipEntry::stored("mod.json", b"{}");
    dd.flags = 0x0008;
    assert!(matches!(
        BoundedZipArchive::from_bytes(build_synthetic_zip(&[dd]), ZipInspectionLimits::default()),
        Err(ZipInspectionError::DataDescriptorUnsupported { .. })
    ));

    let mut mismatch = SyntheticZipEntry::stored("mod.json", b"{}");
    mismatch.local_name_override = Some("alt.json");
    assert!(matches!(
        BoundedZipArchive::from_bytes(
            build_synthetic_zip(&[mismatch]),
            ZipInspectionLimits::default()
        ),
        Err(ZipInspectionError::HeaderMismatch { .. })
    ));
}

#[test]
fn rejects_overlapping_extents_hidden_payload_crc_mismatch_nested_zip_and_bomb() {
    // 1. Overlapping extents: two central directory records pointing at the same local header offset 0.
    let mut overlap = build_synthetic_zip(&[
        SyntheticZipEntry::stored("a.png", b"hello"),
        SyntheticZipEntry::stored("b.png", b"hello"),
    ]);
    // Patch second CD entry's local_header_offset to 0 (matching first entry) and local name?
    // Wait: both names must match their local headers to reach extent overlap if names differ;
    // easier: create two distinct entries then point second CD local offset inside first payload
    // or verify overlap check directly via a valid local header placed inside first entry's data!
    let inner_lfh = build_synthetic_zip(&[SyntheticZipEntry::stored("b.png", b"x")]);
    // First entry stores bytes whose tail starts with a valid LFH for "b.png" (fake overlap).
    let lfh_b_len = 30 + 5 + 1;
    let payload_a = inner_lfh[..lfh_b_len].to_vec();
    let mut overlap_raw = Vec::new();
    let mut cd = Vec::new();
    // Entry A at offset 0
    let crc_a = {
        let mut h = Crc32Hasher::new();
        h.update(&payload_a);
        h.finalize()
    };
    let name_a = b"a.bin";
    overlap_raw.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
    overlap_raw.extend_from_slice(&20u16.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(&crc_a.to_le_bytes());
    overlap_raw.extend_from_slice(&(payload_a.len() as u32).to_le_bytes());
    overlap_raw.extend_from_slice(&(payload_a.len() as u32).to_le_bytes());
    overlap_raw.extend_from_slice(&(name_a.len() as u16).to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(name_a);
    let inner_off = overlap_raw.len() as u32;
    overlap_raw.extend_from_slice(&payload_a);

    // CD A
    cd.extend_from_slice(&ZIP_CENTRAL_DIR_SIG.to_le_bytes());
    cd.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&crc_a.to_le_bytes());
    cd.extend_from_slice(&(payload_a.len() as u32).to_le_bytes());
    cd.extend_from_slice(&(payload_a.len() as u32).to_le_bytes());
    cd.extend_from_slice(&(name_a.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&((0o100644u32) << 16).to_le_bytes());
    cd.extend_from_slice(&0u32.to_le_bytes());
    cd.extend_from_slice(name_a);

    // CD B pointing to inner_off inside A's payload!
    let crc_b = {
        let mut h = Crc32Hasher::new();
        h.update(b"x");
        h.finalize()
    };
    let name_b = b"b.png";
    cd.extend_from_slice(&ZIP_CENTRAL_DIR_SIG.to_le_bytes());
    cd.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
    cd.extend_from_slice(&20u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&crc_b.to_le_bytes());
    cd.extend_from_slice(&1u32.to_le_bytes());
    cd.extend_from_slice(&1u32.to_le_bytes());
    cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes());
    cd.extend_from_slice(&((0o100644u32) << 16).to_le_bytes());
    cd.extend_from_slice(&inner_off.to_le_bytes());
    cd.extend_from_slice(name_b);

    let cd_off = overlap_raw.len() as u32;
    let cd_len = cd.len() as u32;
    overlap_raw.extend_from_slice(&cd);
    overlap_raw.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    overlap_raw.extend_from_slice(&2u16.to_le_bytes());
    overlap_raw.extend_from_slice(&2u16.to_le_bytes());
    overlap_raw.extend_from_slice(&cd_len.to_le_bytes());
    overlap_raw.extend_from_slice(&cd_off.to_le_bytes());
    overlap_raw.extend_from_slice(&0u16.to_le_bytes());
    assert!(matches!(
        BoundedZipArchive::from_bytes(overlap_raw, ZipInspectionLimits::default()),
        Err(ZipInspectionError::OverlappingExtents { .. })
    ));

    // 2. Trailing hidden payload after EOCD.
    overlap.extend_from_slice(b"hidden");
    assert!(matches!(
        BoundedZipArchive::from_bytes(overlap, ZipInspectionLimits::default()),
        Err(ZipInspectionError::MissingExactEocd { .. })
    ));

    // 3. CRC mismatch rejected before exposing bytes.
    let mut bad_crc = SyntheticZipEntry::stored("mod.json", b"{}");
    bad_crc.crc_override = Some(0xDEAD_BEEF);
    let crc_arch =
        BoundedZipArchive::from_bytes(build_synthetic_zip(&[bad_crc]), ZipInspectionLimits::default())
            .unwrap();
    assert!(matches!(
        crc_arch.read_member_bytes(0, 1024),
        Err(ZipInspectionError::CrcMismatch { .. })
    ));

    // 4. Nested ZIP by extension and by fake extension (magic).
    let inner_zip = build_synthetic_zip(&[SyntheticZipEntry::stored("mod.json", b"{}")]);
    let nested_ext = build_synthetic_zip(&[SyntheticZipEntry::stored("nested.zip", &inner_zip)]);
    assert!(matches!(
        BoundedZipArchive::from_bytes(nested_ext, ZipInspectionLimits::default()),
        Err(ZipInspectionError::NestedArchive { .. })
    ));
    let nested_fake = build_synthetic_zip(&[SyntheticZipEntry::stored("disguised.png", &inner_zip)]);
    let fake_arch = BoundedZipArchive::from_bytes(nested_fake, ZipInspectionLimits::default()).unwrap();
    assert!(matches!(
        fake_arch.read_member_bytes(0, 1024 * 1024),
        Err(ZipInspectionError::NestedArchive { .. })
    ));

    // 5. Zip bomb exceeding 100:1 expansion ratio.
    let zeros = vec![0u8; 256 * 1024];
    let bomb = build_synthetic_zip(&[SyntheticZipEntry::deflated("bomb.png", &zeros)]);
    assert!(matches!(
        BoundedZipArchive::from_bytes(bomb, ZipInspectionLimits::default()),
        Err(ZipInspectionError::ExpansionRatioExceeded { .. })
    ));

    // 6. Forged small uncompressed_size hiding a larger deflate stream stops at sentinel.
    let big = vec![b'A'; 4096];
    let mut forged = SyntheticZipEntry::deflated("forged.png", &big);
    forged.uncomp_override = Some(16);
    let forged_arch = BoundedZipArchive::from_bytes(
        build_synthetic_zip(&[forged]),
        ZipInspectionLimits::default(),
    )
    .unwrap();
    assert!(matches!(
        forged_arch.read_member_bytes(0, 1024),
        Err(ZipInspectionError::MemberTooLarge { .. })
    ));
}

#[test]
fn nrm_accepts_infozip_metadata_and_exact_text_comments() {
    let mut dir = SyntheticZipEntry::stored("textures/", b"");
    dir.external_attrs = (0o040755u32 << 16) | 0x10;
    let mut png = SyntheticZipEntry::deflated("textures/sample.png", b"sample");
    for member in [&mut dir, &mut png] {
        member.extra = &[
            0x55, 0x54, 5, 0, 3, 1, 2, 3, 4, 0x75, 0x78, 11, 0, 1, 4, 1, 0, 0, 0, 4, 0, 0, 0, 0,
        ];
        member.local_extra = Some(&[
            0x55, 0x54, 9, 0, 3, 1, 2, 3, 4, 5, 6, 7, 8, 0x75, 0x78, 11, 0, 1, 4, 1, 0, 0, 0, 4, 0,
            0, 0, 0,
        ]);
        member.comment = b"ordinary member";
    }
    let mut zip = build_synthetic_zip(&[dir, png]);
    let len = zip.len();
    zip[len - 2..].copy_from_slice(&4u16.to_le_bytes());
    zip.extend_from_slice(b"pack");
    let archive =
        BoundedZipArchive::from_bytes(zip.clone(), ZipInspectionLimits::default()).unwrap();
    assert!(archive.members()[0].is_dir);
    assert_eq!(archive.read_member_bytes(1, 64).unwrap(), b"sample");
    zip.push(0);
    assert!(BoundedZipArchive::from_bytes(zip, ZipInspectionLimits::default()).is_err());
}

#[test]
fn nrm_rejects_unknown_malformed_or_repeated_metadata_in_either_header() {
    for bad in [
        &[0x55, 0x54, 9, 0, 3, 1, 2, 3, 4][..],
        &[0x55, 0x54, 1, 0, 8],
        &[0x55, 0x54, 1, 0, 0, 0x55, 0x54, 1, 0, 0],
        &[0x75, 0x78, 4, 0, 1, 1, 0, 8],
        &[0x75, 0x78, 5, 0, 1, 8, 0, 1, 0],
        &[1, 0, 0, 0],
        &[0x75, 0x70, 1, 0, 1],
        &[0x6e, 0x75, 1, 0, 0],
        &[0x0a, 0, 0, 0],
        &[1, 0, 0],
    ] {
        for (local, central) in [(bad, &[][..]), (&[][..], bad)] {
            let mut entry = SyntheticZipEntry::stored("mod.json", b"{}");
            entry.extra = central;
            entry.local_extra = Some(local);
            assert!(
                matches!(
                    BoundedZipArchive::from_bytes(
                        build_synthetic_zip(&[entry]),
                        ZipInspectionLimits::default()
                    ),
                    Err(ZipInspectionError::ExtraFieldOrCommentUnsupported { .. })
                ),
                "{local:?} {central:?}"
            );
        }
    }
    let mut entry = SyntheticZipEntry::stored("mod.json", b"{}");
    entry.comment = b"PK\x03\x04";
    assert!(BoundedZipArchive::from_bytes(
        build_synthetic_zip(&[entry]),
        ZipInspectionLimits::default()
    )
    .is_err());
    let mut zip = build_synthetic_zip(&[]);
    zip[20..].copy_from_slice(&22u16.to_le_bytes());
    zip.extend(build_synthetic_zip(&[]));
    assert!(BoundedZipArchive::from_bytes(zip, ZipInspectionLimits::default()).is_err());
}

#[test]
fn malformed_zip_rejects_truncation_and_invalid_record_bounds() -> Result<(), ZipInspectionError> {
    let zip = build_synthetic_zip(&[SyntheticZipEntry::stored("a", b"sample")]);
    let limits = ZipInspectionLimits::default();
    let parse = |bytes| BoundedZipArchive::from_bytes(bytes, limits);
    let eocd = exact_eocd(&zip)?;
    let central = eocd - 46 - 1;
    for len in 0..zip.len() {
        assert!(exact_eocd(&zip[..len]).is_err());
        assert!(parse(zip[..len].to_vec()).is_err(), "prefix {len}");
    }
    // Keep the end record consistent so truncations reach each inner parser.
    for (start, end, field) in [(0, central, eocd + 16), (central, eocd, eocd + 12)] {
        for len in 0..end - start {
            let mut truncated = zip.clone();
            truncated[field..field + 4].copy_from_slice(&(len as u32).to_le_bytes());
            truncated.drain(start + len..end);
            assert!(parse(truncated).is_err(), "record at {start}, length {len}");
        }
    }
    for offset in [0, central, eocd] {
        let mut corrupt = zip.clone();
        corrupt[offset] ^= 1;
        assert!(parse(corrupt).is_err(), "signature {offset}");
    }
    for offset in [26, 28, central + 28, central + 30, central + 32, eocd + 10] {
        let mut corrupt = zip.clone();
        corrupt[offset..offset + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(parse(corrupt).is_err(), "length {offset}");
    }
    let mut bad_crc = zip.clone();
    bad_crc[31] ^= 1;
    assert!(matches!(
        parse(bad_crc)?.read_member_bytes(0, 6),
        Err(ZipInspectionError::CrcMismatch { .. })
    ));
    let archive = parse(zip)?;
    assert!(matches!(
        archive.read_member_bytes(usize::MAX, 6),
        Err(ZipInspectionError::InvalidMemberIndex { .. })
    ));
    assert_eq!(archive.read_member_bytes(0, 6)?, b"sample");
    Ok(())
}
