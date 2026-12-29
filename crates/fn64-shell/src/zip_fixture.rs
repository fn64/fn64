fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Minimal raw DEFLATE encoder for test fixtures: emits uncompressed RFC 1951
/// stored blocks for small payloads, or a single fixed-Huffman RLE zero-bomb
/// when `data` is a large all-zero slice (so ratio > 100:1 bomb tests work with
/// zero extra crate dependencies in `fn64-shell`).
fn deflate_for_test(data: &[u8]) -> Vec<u8> {
    if data.len() >= 1024 && data.iter().all(|&b| b == 0) {
        // Fixed-Huffman DEFLATE (BFINAL=1, BTYPE=01) emitting literal 0x00
        // followed by repeated length-258 distance-1 matches.
        let mut bits = Vec::<u8>::new();
        let mut cur = 0u32;
        let mut nbits = 0u32;
        let push_bits = |bits: &mut Vec<u8>, cur: &mut u32, nbits: &mut u32, val: u32, len: u32| {
            *cur |= val << *nbits;
            *nbits += len;
            while *nbits >= 8 {
                bits.push((*cur & 0xFF) as u8);
                *cur >>= 8;
                *nbits -= 8;
            }
        };
        let push_rev = |bits: &mut Vec<u8>, cur: &mut u32, nbits: &mut u32, val: u32, len: u32| {
            let mut rev = 0u32;
            for i in 0..len {
                rev = (rev << 1) | ((val >> i) & 1);
            }
            push_bits(bits, cur, nbits, rev, len);
        };
        push_bits(&mut bits, &mut cur, &mut nbits, 1, 1); // BFINAL = 1
        push_bits(&mut bits, &mut cur, &mut nbits, 1, 2); // BTYPE = 01 (fixed Huffman)
                                                          // Literal 0x00 -> code 00110000 (8 bits, 0x30)
        push_rev(&mut bits, &mut cur, &mut nbits, 0x30, 8);
        let mut rem = data.len() - 1;
        while rem >= 258 {
            // Length 258 -> symbol 285 -> 8-bit code 11000101 (0xC5), 0 extra bits
            push_rev(&mut bits, &mut cur, &mut nbits, 0xC5, 8);
            // Distance 1 -> 5-bit code 00000
            push_bits(&mut bits, &mut cur, &mut nbits, 0, 5);
            rem -= 258;
        }
        for _ in 0..rem {
            push_rev(&mut bits, &mut cur, &mut nbits, 0x30, 8);
        }
        // End-of-block symbol 256 -> 7-bit code 0000000
        push_bits(&mut bits, &mut cur, &mut nbits, 0, 7);
        if nbits > 0 {
            bits.push((cur & 0xFF) as u8);
        }
        return bits;
    }

    // Standard RFC 1951 stored deflate blocks (BTYPE=00).
    let mut out = Vec::new();
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(65535).collect()
    };
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_final = if idx + 1 == chunks.len() { 1u8 } else { 0u8 };
        out.push(is_final);
        let len = chunk.len() as u16;
        let nlen = !len;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

pub(crate) fn build_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
    build_zip_custom(entries, &[], None, None)
}

pub(crate) fn build_zip_custom(
    entries: &[(&str, &[u8], u16)],
    symlink_names: &[&str],
    local_name_override: Option<(&str, &str)>,
    crc_override: Option<(&str, u32)>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data, method) in entries {
        let crc32 = crc_override
            .and_then(|(n, c)| (n == name).then_some(c))
            .unwrap_or_else(|| ieee_crc32(data));
        let compressed = match method {
            0 => data.to_vec(),
            8 => deflate_for_test(data),
            _ => unreachable!(),
        };
        let local_off = out.len() as u32;
        let local_name = local_name_override
            .and_then(|(n, ov)| (n == name).then_some(ov))
            .unwrap_or(name)
            .as_bytes();
        let cd_name = name.as_bytes();
        let ext_attrs: u32 = if symlink_names.contains(&name) {
            (0o120777u32) << 16
        } else if name.ends_with('/') {
            (0o040755u32) << 16
        } else {
            (0o100644u32) << 16
        };

        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(local_name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(local_name);
        out.extend_from_slice(&compressed);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc32.to_le_bytes());
        cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(cd_name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&ext_attrs.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(cd_name);
    }
    let cd_off = out.len() as u32;
    let cd_len = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_len.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
