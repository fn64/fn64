//! Pure-Rust `.ico` to Win32 32-bit `.res` resource encoder.
//!
//! Used by `build.rs` when targeting Windows so `fn64.exe` embeds the
//! canonical multi-size icon (`RT_ICON` type 3 + `RT_GROUP_ICON` type 14)
//! without adding external build-dependency crates.
//!
//! Format references:
//! - Microsoft PE/Win32 Resource File Formats (32-bit `.res` `RESOURCEHEADER`
//!   with 32-byte empty header and DWORD-aligned records).
//! - Microsoft Win32 Icons (`ICONDIR`, `ICONDIRENTRY`, `GRPICONDIR`,
//!   `GRPICONDIRENTRY`, `BITMAPINFOHEADER`).

pub const RT_ICON: u16 = 3;
pub const RT_GROUP_ICON: u16 = 14;
pub const ICON_GROUP_ID: u16 = 1;
pub const LANG_EN_US: u16 = 0x0409;
/// `MOVEABLE | DISCARDABLE` (standard `rc.exe` / `llvm-rc` `RT_ICON` flags).
pub const RT_ICON_MEMORY_FLAGS: u16 = 0x1010;
/// `MOVEABLE | PURE | DISCARDABLE` (standard `rc.exe` / `llvm-rc` `RT_GROUP_ICON` flags).
pub const RT_GROUP_ICON_MEMORY_FLAGS: u16 = 0x1030;

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
const RES_ORDINAL_HEADER_SIZE: u32 = 32;

/// 32-byte empty header that marks a Win32 32-bit `.res` file.
const EMPTY_RES_HEADER: [u8; 32] = [
    0x00, 0x00, 0x00, 0x00, // DataSize = 0
    0x20, 0x00, 0x00, 0x00, // HeaderSize = 32
    0xFF, 0xFF, 0x00, 0x00, // TYPE = ordinal 0
    0xFF, 0xFF, 0x00, 0x00, // NAME = ordinal 0
    0x00, 0x00, 0x00, 0x00, // DataVersion = 0
    0x00, 0x00, // MemoryFlags = 0
    0x00, 0x00, // LanguageId = 0
    0x00, 0x00, 0x00, 0x00, // Version = 0
    0x00, 0x00, 0x00, 0x00, // Characteristics = 0
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcoFrame<'a> {
    pub width: u8,
    pub height: u8,
    pub color_count: u8,
    pub planes: u16,
    pub bit_count: u16,
    pub data: &'a [u8],
}

impl IcoFrame<'_> {
    pub fn pixel_width(&self) -> u16 {
        if self.width == 0 {
            256
        } else {
            u16::from(self.width)
        }
    }

    pub fn pixel_height(&self) -> u16 {
        if self.height == 0 {
            256
        } else {
            u16::from(self.height)
        }
    }

    pub fn is_png(&self) -> bool {
        self.data.starts_with(&PNG_SIGNATURE)
    }
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| format!("unexpected EOF reading u16 at offset {offset}"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("unexpected EOF reading u32 at offset {offset}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Result<i32, String> {
    Ok(read_u32_le(bytes, offset)? as i32)
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("unexpected EOF reading u32 BE at offset {offset}"))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn validate_frame_payload(frame: &IcoFrame<'_>, index: usize) -> Result<(), String> {
    let w = frame.pixel_width();
    let h = frame.pixel_height();
    if frame.is_png() {
        if frame.data.len() < 33 {
            return Err(format!("ICO frame {index}: truncated PNG payload"));
        }
        let ihdr_len = read_u32_be(frame.data, 8)?;
        if ihdr_len != 13 || &frame.data[12..16] != b"IHDR" {
            return Err(format!("ICO frame {index}: PNG missing IHDR header"));
        }
        let png_w = read_u32_be(frame.data, 16)?;
        let png_h = read_u32_be(frame.data, 20)?;
        if png_w != u32::from(w) || png_h != u32::from(h) {
            return Err(format!(
                "ICO frame {index}: PNG dimensions {png_w}x{png_h} disagree with directory {w}x{h}"
            ));
        }
        return Ok(());
    }

    if frame.data.len() < 40 {
        return Err(format!("ICO frame {index}: truncated DIB BITMAPINFOHEADER"));
    }
    let bi_size = read_u32_le(frame.data, 0)?;
    let bi_width = read_i32_le(frame.data, 4)?;
    let bi_height = read_i32_le(frame.data, 8)?;
    let bi_planes = read_u16_le(frame.data, 12)?;
    let bi_bit_count = read_u16_le(frame.data, 14)?;
    if bi_size != 40 {
        return Err(format!(
            "ICO frame {index}: expected 40-byte BITMAPINFOHEADER, got {bi_size}"
        ));
    }
    if bi_width != i32::from(w) || bi_height != i32::from(h) * 2 {
        return Err(format!(
            "ICO frame {index}: DIB dimensions {bi_width}x{bi_height} disagree with directory {w}x{h} (expected height {})",
            i32::from(h) * 2
        ));
    }
    if bi_planes != 1 || bi_bit_count == 0 {
        return Err(format!(
            "ICO frame {index}: invalid DIB planes={bi_planes} bit_count={bi_bit_count}"
        ));
    }
    Ok(())
}

pub fn parse_ico(ico: &[u8]) -> Result<Vec<IcoFrame<'_>>, String> {
    if ico.len() < 6 {
        return Err(format!(
            "ICO too short: expected at least 6 bytes, got {}",
            ico.len()
        ));
    }
    let reserved = read_u16_le(ico, 0)?;
    let icon_type = read_u16_le(ico, 2)?;
    let count = read_u16_le(ico, 4)?;
    if reserved != 0 {
        return Err(format!("ICO idReserved must be 0, got {reserved}"));
    }
    if icon_type != 1 {
        return Err(format!("ICO idType must be 1 (icon), got {icon_type}"));
    }
    if count == 0 {
        return Err("ICO contains zero icon entries".to_owned());
    }

    let dir_end = 6usize
        .checked_add(usize::from(count) * 16)
        .ok_or_else(|| "ICO directory size overflow".to_owned())?;
    if dir_end > ico.len() {
        return Err(format!(
            "ICO directory truncated: need {dir_end} bytes for {count} entries, got {}",
            ico.len()
        ));
    }

    let mut frames = Vec::with_capacity(usize::from(count));
    for index in 0..usize::from(count) {
        let base = 6 + index * 16;
        let width = ico[base];
        let height = ico[base + 1];
        let color_count = ico[base + 2];
        let entry_reserved = ico[base + 3];
        let planes = read_u16_le(ico, base + 4)?;
        let bit_count = read_u16_le(ico, base + 6)?;
        let bytes_in_res = read_u32_le(ico, base + 8)? as usize;
        let image_offset = read_u32_le(ico, base + 12)? as usize;

        if entry_reserved != 0 {
            return Err(format!(
                "ICO entry {index}: bReserved must be 0, got {entry_reserved}"
            ));
        }
        if bytes_in_res == 0 {
            return Err(format!("ICO entry {index}: empty payload"));
        }
        if image_offset < dir_end {
            return Err(format!(
                "ICO entry {index}: image offset {image_offset} overlaps directory (ends at {dir_end})"
            ));
        }
        let image_end = image_offset
            .checked_add(bytes_in_res)
            .ok_or_else(|| format!("ICO entry {index}: offset + size overflow"))?;
        let data = ico.get(image_offset..image_end).ok_or_else(|| {
            format!(
                "ICO entry {index}: payload {image_offset}..{image_end} exceeds file length {}",
                ico.len()
            )
        })?;

        let frame = IcoFrame {
            width,
            height,
            color_count,
            planes,
            bit_count,
            data,
        };
        validate_frame_payload(&frame, index)?;
        frames.push(frame);
    }

    Ok(frames)
}

fn write_res_entry(
    out: &mut Vec<u8>,
    type_id: u16,
    name_id: u16,
    memory_flags: u16,
    data: &[u8],
) -> Result<(), String> {
    assert_eq!(
        out.len() % 4,
        0,
        "Win32 .res resource entries must begin on a DWORD boundary"
    );
    let data_size = u32::try_from(data.len()).map_err(|_| {
        format!(
            "resource payload too large for 32-bit .res: {} bytes",
            data.len()
        )
    })?;

    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&RES_ORDINAL_HEADER_SIZE.to_le_bytes());
    // Ordinal TYPE and NAME are each encoded as [0xFFFF, ordinal].
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes());
    out.extend_from_slice(&LANG_EN_US.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);

    let pad = (4 - (data.len() % 4)) % 4;
    out.resize(out.len() + pad, 0);
    Ok(())
}

/// Encode a validated `.ico` blob into a Win32 32-bit `.res` binary containing
/// `RT_ICON` entries (IDs `1..=N`) and one `RT_GROUP_ICON` entry (ID `1`).
pub fn encode_ico_to_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    let frames = parse_ico(ico)?;
    let count = u16::try_from(frames.len())
        .map_err(|_| format!("ICO frame count {} exceeds u16::MAX", frames.len()))?;

    let mut out = Vec::with_capacity(ico.len() + (frames.len() + 2) * 36);
    out.extend_from_slice(&EMPTY_RES_HEADER);

    let mut group = Vec::with_capacity(6 + frames.len() * 14);
    group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group.extend_from_slice(&1u16.to_le_bytes()); // idType = icon
    group.extend_from_slice(&count.to_le_bytes());

    for (index, frame) in frames.iter().enumerate() {
        let icon_id =
            u16::try_from(index + 1).map_err(|_| "RT_ICON resource ID overflow".to_owned())?;
        write_res_entry(&mut out, RT_ICON, icon_id, RT_ICON_MEMORY_FLAGS, frame.data)?;

        let bytes_in_res = u32::try_from(frame.data.len())
            .map_err(|_| format!("ICO frame {index} exceeds u32::MAX bytes"))?;
        group.push(frame.width);
        group.push(frame.height);
        group.push(frame.color_count);
        group.push(0); // bReserved
        group.extend_from_slice(&frame.planes.to_le_bytes());
        group.extend_from_slice(&frame.bit_count.to_le_bytes());
        group.extend_from_slice(&bytes_in_res.to_le_bytes());
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_entry(
        &mut out,
        RT_GROUP_ICON,
        ICON_GROUP_ID,
        RT_GROUP_ICON_MEMORY_FLAGS,
        &group,
    )?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANONICAL_ICO: &[u8] = include_bytes!("assets/fn64-app-icon.ico");

    #[derive(Debug, PartialEq, Eq)]
    struct ResEntry<'a> {
        type_id: u16,
        name_id: u16,
        memory_flags: u16,
        language_id: u16,
        data: &'a [u8],
    }

    #[derive(Debug, PartialEq, Eq)]
    struct GroupIconEntry {
        width: u8,
        height: u8,
        color_count: u8,
        planes: u16,
        bit_count: u16,
        bytes_in_res: u32,
        n_id: u16,
    }

    fn parse_res(res: &[u8]) -> Result<Vec<ResEntry<'_>>, String> {
        if res.len() < EMPTY_RES_HEADER.len() {
            return Err("RES shorter than 32-byte empty header".to_owned());
        }
        if res[..32] != EMPTY_RES_HEADER {
            return Err("RES missing canonical 32-byte empty header".to_owned());
        }
        if res.len() % 4 != 0 {
            return Err(format!(
                "RES total length {} is not DWORD-aligned",
                res.len()
            ));
        }

        let mut entries = Vec::new();
        let mut pos = 32usize;
        while pos < res.len() {
            if pos % 4 != 0 {
                return Err(format!("RES entry at {pos} is not DWORD-aligned"));
            }
            let data_size = read_u32_le(res, pos)? as usize;
            let header_size = read_u32_le(res, pos + 4)?;
            if header_size != RES_ORDINAL_HEADER_SIZE {
                return Err(format!(
                    "expected 32-byte ordinal RESOURCEHEADER at {pos}, got {header_size}"
                ));
            }
            let type_marker = read_u16_le(res, pos + 8)?;
            let type_id = read_u16_le(res, pos + 10)?;
            let name_marker = read_u16_le(res, pos + 12)?;
            let name_id = read_u16_le(res, pos + 14)?;
            if type_marker != 0xFFFF || name_marker != 0xFFFF {
                return Err(format!(
                    "expected ordinal TYPE/NAME markers at {pos}, got {type_marker:#x}/{name_marker:#x}"
                ));
            }
            let data_version = read_u32_le(res, pos + 16)?;
            let memory_flags = read_u16_le(res, pos + 20)?;
            let language_id = read_u16_le(res, pos + 22)?;
            let version = read_u32_le(res, pos + 24)?;
            let characteristics = read_u32_le(res, pos + 28)?;
            if data_version != 0 || version != 0 || characteristics != 0 {
                return Err(format!(
                    "unexpected nonzero version/characteristics at {pos}"
                ));
            }

            let data_start = pos + 32;
            let data_end = data_start
                .checked_add(data_size)
                .ok_or_else(|| "RES data_end overflow".to_owned())?;
            let data = res
                .get(data_start..data_end)
                .ok_or_else(|| format!("RES payload {data_start}..{data_end} truncated"))?;
            let pad = (4 - (data_size % 4)) % 4;
            let pad_bytes = res
                .get(data_end..data_end + pad)
                .ok_or_else(|| "RES trailing padding truncated".to_owned())?;
            if pad_bytes.iter().any(|&b| b != 0) {
                return Err("RES DWORD padding contains non-zero bytes".to_owned());
            }

            entries.push(ResEntry {
                type_id,
                name_id,
                memory_flags,
                language_id,
                data,
            });
            pos = data_end + pad;
        }
        Ok(entries)
    }

    fn parse_group_icon(data: &[u8]) -> Result<Vec<GroupIconEntry>, String> {
        if data.len() < 6 {
            return Err("GRPICONDIR truncated".to_owned());
        }
        if read_u16_le(data, 0)? != 0 || read_u16_le(data, 2)? != 1 {
            return Err("invalid GRPICONDIR magic".to_owned());
        }
        let count = usize::from(read_u16_le(data, 4)?);
        let expected_len = 6 + count * 14;
        if data.len() != expected_len {
            return Err(format!(
                "GRPICONDIR length mismatch: expected {expected_len}, got {}",
                data.len()
            ));
        }
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            let base = 6 + index * 14;
            if data[base + 3] != 0 {
                return Err("GRPICONDIRENTRY bReserved must be 0".to_owned());
            }
            out.push(GroupIconEntry {
                width: data[base],
                height: data[base + 1],
                color_count: data[base + 2],
                planes: read_u16_le(data, base + 4)?,
                bit_count: read_u16_le(data, base + 6)?,
                bytes_in_res: read_u32_le(data, base + 8)?,
                n_id: read_u16_le(data, base + 12)?,
            });
        }
        Ok(out)
    }

    fn synthetic_png_frame(width: u32, height: u32, extra_bytes: usize) -> Vec<u8> {
        let mut png = Vec::with_capacity(33 + extra_bytes);
        png.extend_from_slice(&PNG_SIGNATURE);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]); // RGBA8
        png.extend_from_slice(&0u32.to_be_bytes()); // dummy CRC for synthetic frame
        png.resize(png.len() + extra_bytes, 0xAA);
        png
    }

    fn synthetic_ico(frames: &[(u8, u8, Vec<u8>)]) -> Vec<u8> {
        let mut ico = Vec::new();
        ico.extend_from_slice(&0u16.to_le_bytes());
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&(frames.len() as u16).to_le_bytes());
        let mut offset = 6 + frames.len() * 16;
        for (w, h, data) in frames {
            ico.push(*w);
            ico.push(*h);
            ico.push(0);
            ico.push(0);
            ico.extend_from_slice(&1u16.to_le_bytes());
            ico.extend_from_slice(&32u16.to_le_bytes());
            ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
            ico.extend_from_slice(&(offset as u32).to_le_bytes());
            offset += data.len();
        }
        for (_, _, data) in frames {
            ico.extend_from_slice(data);
        }
        ico
    }

    #[test]
    fn canonical_windows_icon_ico_and_res_round_trip() {
        let frames = parse_ico(CANONICAL_ICO).expect("canonical fn64-app-icon.ico must parse");
        let dims: Vec<(u16, u16)> = frames
            .iter()
            .map(|f| (f.pixel_width(), f.pixel_height()))
            .collect();
        assert_eq!(
            dims,
            vec![
                (16, 16),
                (24, 24),
                (32, 32),
                (48, 48),
                (64, 64),
                (128, 128),
                (256, 256),
            ]
        );
        for frame in &frames {
            assert_eq!(frame.planes, 1);
            assert_eq!(frame.bit_count, 32);
            if frame.pixel_width() <= 48 {
                assert!(!frame.is_png(), "sizes <=48px should be classic 32bpp DIB");
            } else {
                assert!(frame.is_png(), "sizes >=64px should be PNG-compressed");
            }
        }

        let res = encode_ico_to_res(CANONICAL_ICO).expect("encode canonical .ico to .res");
        let entries = parse_res(&res).expect("round-trip parse generated .res");
        assert_eq!(entries.len(), frames.len() + 1);

        for (index, (frame, entry)) in frames.iter().zip(&entries[..frames.len()]).enumerate() {
            assert_eq!(entry.type_id, RT_ICON);
            assert_eq!(entry.name_id, (index + 1) as u16);
            assert_eq!(entry.memory_flags, RT_ICON_MEMORY_FLAGS);
            assert_eq!(entry.language_id, LANG_EN_US);
            assert_eq!(entry.data, frame.data);
        }

        let group_entry = entries.last().unwrap();
        assert_eq!(group_entry.type_id, RT_GROUP_ICON);
        assert_eq!(group_entry.name_id, ICON_GROUP_ID);
        assert_eq!(group_entry.memory_flags, RT_GROUP_ICON_MEMORY_FLAGS);
        assert_eq!(group_entry.language_id, LANG_EN_US);

        let group = parse_group_icon(group_entry.data).expect("parse RT_GROUP_ICON payload");
        assert_eq!(group.len(), frames.len());
        for (index, (frame, grp)) in frames.iter().zip(&group).enumerate() {
            assert_eq!(grp.width, frame.width);
            assert_eq!(grp.height, frame.height);
            assert_eq!(grp.color_count, frame.color_count);
            assert_eq!(grp.planes, frame.planes);
            assert_eq!(grp.bit_count, frame.bit_count);
            assert_eq!(grp.bytes_in_res as usize, frame.data.len());
            assert_eq!(grp.n_id, (index + 1) as u16);
        }
    }

    #[test]
    fn windows_res_encoder_dword_aligns_odd_length_frames_and_group() {
        // 33 + 1 = 34 (mod 4 == 2), 33 + 2 = 35 (mod 4 == 3), 33 + 0 = 33 (mod 4 == 1).
        // Group payload for 3 frames is 6 + 3 * 14 = 48 (mod 4 == 0); test 1-frame group too (6 + 14 = 20).
        let ico_three = synthetic_ico(&[
            (64, 64, synthetic_png_frame(64, 64, 1)),
            (128, 128, synthetic_png_frame(128, 128, 2)),
            (0, 0, synthetic_png_frame(256, 256, 0)),
        ]);
        let res_three = encode_ico_to_res(&ico_three).unwrap();
        let parsed = parse_res(&res_three).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].data.len(), 34);
        assert_eq!(parsed[1].data.len(), 35);
        assert_eq!(parsed[2].data.len(), 33);
        assert_eq!(parsed[3].type_id, RT_GROUP_ICON);
        assert_eq!(parsed[3].data.len(), 6 + 3 * 14);

        // Two frames -> group size is 6 + 2 * 14 = 34 (mod 4 == 2) -> exercises trailing group padding.
        let ico_two = synthetic_ico(&[
            (64, 64, synthetic_png_frame(64, 64, 1)),
            (0, 0, synthetic_png_frame(256, 256, 3)),
        ]);
        let res_two = encode_ico_to_res(&ico_two).unwrap();
        assert_eq!(res_two.len() % 4, 0);
        let parsed_two = parse_res(&res_two).unwrap();
        assert_eq!(parsed_two.len(), 3);
        assert_eq!(parsed_two[2].data.len(), 34);
    }

    #[test]
    fn windows_icon_ico_parser_rejects_malformed_inputs() {
        assert!(parse_ico(&[]).is_err());
        assert!(parse_ico(&[0, 0, 2, 0, 1, 0]).is_err()); // cursor, not icon
        assert!(parse_ico(&[1, 0, 1, 0, 1, 0]).is_err()); // non-zero reserved
        assert!(parse_ico(&[0, 0, 1, 0, 0, 0]).is_err()); // zero entries

        let mut bad_dim = synthetic_ico(&[(64, 64, synthetic_png_frame(128, 128, 0))]);
        assert!(parse_ico(&bad_dim).is_err());

        // Valid PNG frame, then corrupt directory bReserved.
        bad_dim = synthetic_ico(&[(64, 64, synthetic_png_frame(64, 64, 0))]);
        assert!(parse_ico(&bad_dim).is_ok());
        bad_dim[6 + 3] = 1;
        assert!(parse_ico(&bad_dim).is_err());

        // Truncate payload.
        let mut truncated = synthetic_ico(&[(64, 64, synthetic_png_frame(64, 64, 4))]);
        truncated.pop();
        assert!(parse_ico(&truncated).is_err());
    }
}
