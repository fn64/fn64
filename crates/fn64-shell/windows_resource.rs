//! The Windows executable's icon and version details, as a compiled resource
//! (`.res`) file.
//!
//! Sources: Microsoft's public "Resource File Formats", "NEWHEADER",
//! "RESDIR", "BITMAPINFOHEADER" and "VS_VERSIONINFO" references. Written here
//! rather than compiled from an `.rc` so that no build, native or cross, needs
//! `rc.exe`; both `link.exe` and `lld-link` take the result as an input.

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const LANG_EN_US: u16 = 0x0409;
const CODEPAGE_UTF16: u16 = 1200;

/// Edge lengths Explorer, the taskbar and the title bar ask for. The first is
/// the source artwork's own size.
const ICON_SIZES: [usize; 6] = [256, 64, 48, 32, 24, 16];

/// The `.res` bytes for a square 256-pixel RGBA `icon` and a `x.y.z` `version`.
pub fn compile(icon: &[u8], version: &str) -> Vec<u8> {
    let source = ICON_SIZES[0];
    assert_eq!(icon.len(), source * source * 4, "icon must be 256x256 RGBA");
    // The empty first resource marks the 32-bit format.
    let mut res = Vec::new();
    push_resource(&mut res, 0, 0, 0, &[]);

    let mut group = Vec::new();
    push_u16s(&mut group, &[0, 1, ICON_SIZES.len() as u16]);
    for (index, &size) in ICON_SIZES.iter().enumerate() {
        let id = index as u16 + 1;
        let image = icon_image(&shrink(icon, source, size), size);
        // One byte per edge, where 0 means 256.
        group.extend([size as u8, size as u8, 0, 0]);
        push_u16s(&mut group, &[1, 32]);
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(id.to_le_bytes());
        push_resource(&mut res, RT_ICON, id, LANG_EN_US, &image);
    }
    push_resource(&mut res, RT_GROUP_ICON, 1, LANG_EN_US, &group);
    push_resource(&mut res, RT_VERSION, 1, LANG_EN_US, &version_info(version));
    res
}

fn push_u16s(out: &mut Vec<u8>, values: &[u16]) {
    out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
}

fn align4(out: &mut Vec<u8>) {
    out.resize(out.len().next_multiple_of(4), 0);
}

fn push_resource(out: &mut Vec<u8>, kind: u16, name: u16, language: u16, data: &[u8]) {
    const HEADER_LEN: u32 = 32;
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(HEADER_LEN.to_le_bytes());
    // 0xffff introduces a numeric type or name; then a zero data version,
    // memory flags, language, and zero version and characteristics.
    push_u16s(out, &[0xffff, kind, 0xffff, name]);
    push_u16s(out, &[0, 0, 0, language, 0, 0, 0, 0]);
    out.extend(data);
    align4(out);
}

/// Area-average `rgba` from `from` to `to` pixels square, weighting colour by
/// alpha so transparent pixels do not darken the edges.
fn shrink(rgba: &[u8], from: usize, to: usize) -> Vec<u8> {
    // How much of source pixel `s` target pixel `t` covers, in 1/to pixels.
    let overlap = |t: usize, s: usize| {
        let (low, high) = ((t * from).max(s * to), ((t + 1) * from).min((s + 1) * to));
        high.saturating_sub(low) as u64
    };
    let covered = |t: usize| (t * from / to)..((t + 1) * from).div_ceil(to);
    let mut out = Vec::with_capacity(to * to * 4);
    for y in 0..to {
        for x in 0..to {
            let mut colour = [0u64; 3];
            let mut alpha = 0u64;
            for source_y in covered(y) {
                for source_x in covered(x) {
                    let at = (source_y * from + source_x) * 4;
                    let weight =
                        overlap(y, source_y) * overlap(x, source_x) * u64::from(rgba[at + 3]);
                    alpha += weight;
                    for (sum, &channel) in colour.iter_mut().zip(&rgba[at..at + 3]) {
                        *sum += weight * u64::from(channel);
                    }
                }
            }
            out.extend(colour.map(|sum| (sum + alpha / 2).checked_div(alpha).unwrap_or(0) as u8));
            let area = (from * from) as u64;
            out.push(((alpha + area / 2) / area) as u8);
        }
    }
    out
}

/// One icon image: a double-height `BITMAPINFOHEADER`, bottom-up BGRA rows, and
/// an all-zero one-bit mask, which 32-bit icons carry but do not use.
fn icon_image(rgba: &[u8], size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend(40u32.to_le_bytes());
    out.extend((size as i32).to_le_bytes());
    out.extend((size as i32 * 2).to_le_bytes());
    push_u16s(&mut out, &[1, 32]);
    out.extend([0u8; 24]);
    for row in rgba.chunks_exact(size * 4).rev() {
        for pixel in row.chunks_exact(4) {
            out.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    let mask_row = size.div_ceil(32) * 4;
    out.resize(out.len() + mask_row * size, 0);
    out
}

enum Value<'a> {
    None,
    Binary(&'a [u8]),
    Text(&'a str),
}

/// One node of the `VS_VERSIONINFO` tree. Every node starts on a 4-byte
/// boundary; its own length excludes trailing padding.
fn version_node(key: &str, value: Value<'_>, children: &[Vec<u8>]) -> Vec<u8> {
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let (value_len, is_text, value) = match value {
        Value::None => (0, true, Vec::new()),
        Value::Binary(bytes) => (bytes.len(), false, bytes.to_vec()),
        Value::Text(text) => {
            let text = wide(text);
            let mut bytes = Vec::new();
            push_u16s(&mut bytes, &text);
            // Text counts UTF-16 units, binary counts bytes.
            (text.len(), true, bytes)
        }
    };
    let mut out = Vec::new();
    push_u16s(&mut out, &[0, value_len as u16, u16::from(is_text)]);
    push_u16s(&mut out, &wide(key));
    align4(&mut out);
    out.extend(value);
    for child in children {
        align4(&mut out);
        out.extend(child);
    }
    let len = out.len() as u16;
    out[..2].copy_from_slice(&len.to_le_bytes());
    out
}

fn version_info(version: &str) -> Vec<u8> {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut numbers = core.split('.').map(|part| part.parse::<u16>().unwrap_or(0));
    let mut next = || u32::from(numbers.next().unwrap_or(0));
    let high = next() << 16 | next();
    let low = next() << 16;

    // VS_FIXEDFILEINFO: signature, structure version, file and product
    // versions, flag mask, flags, VOS_NT_WINDOWS32, VFT_APP, subtype, date.
    let fixed: Vec<u8> = [
        0xfeef_04bd, 0x0001_0000, high, low, high, low, 0x3f, 0, 0x0004_0004, 1, 0, 0, 0,
    ]
    .iter()
    .flat_map(|word: &u32| word.to_le_bytes())
    .collect();
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "fn64 contributors"),
        ("FileDescription", "fn64"),
        ("FileVersion", version),
        ("InternalName", "fn64"),
        ("LegalCopyright", "MIT OR Apache-2.0"),
        ("OriginalFilename", "fn64.exe"),
        ("ProductName", "fn64"),
        ("ProductVersion", version),
    ]
    .iter()
    .map(|(key, value)| version_node(key, Value::Text(value), &[]))
    .collect();
    let mut translation = Vec::new();
    push_u16s(&mut translation, &[LANG_EN_US, CODEPAGE_UTF16]);
    let table = version_node(
        &format!("{LANG_EN_US:04x}{CODEPAGE_UTF16:04x}"),
        Value::None,
        &strings,
    );
    version_node(
        "VS_VERSION_INFO",
        Value::Binary(&fixed),
        &[
            version_node("StringFileInfo", Value::None, &[table]),
            version_node(
                "VarFileInfo",
                Value::None,
                &[version_node("Translation", Value::Binary(&translation), &[])],
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ICON: &[u8] = include_bytes!("assets/fn64-app-icon.rgba");

    fn u32_at(bytes: &[u8], at: usize) -> usize {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
    }

    /// Every resource as `(type, name, data)`, walked the way a linker does.
    fn resources(res: &[u8]) -> Vec<(u16, u16, &[u8])> {
        let mut found = Vec::new();
        let mut at = 0;
        while at < res.len() {
            let (data_len, header_len) = (u32_at(res, at), u32_at(res, at + 4));
            let half = |offset| u16::from_le_bytes([res[at + offset], res[at + offset + 1]]);
            assert_eq!((half(8), half(12)), (0xffff, 0xffff));
            let data = at + header_len;
            found.push((half(10), half(14), &res[data..data + data_len]));
            at = (data + data_len).next_multiple_of(4);
        }
        assert_eq!(at, res.len());
        found
    }

    #[test]
    fn the_group_names_every_icon_with_its_real_size() {
        let res = compile(ICON, "0.1.0");
        let found = resources(&res);
        assert_eq!(found[0], (0, 0, &[][..]), "the 32-bit format marker");
        let of = |kind| found.iter().filter(move |entry| entry.0 == kind);
        assert_eq!(of(RT_ICON).count(), ICON_SIZES.len());
        let group = of(RT_GROUP_ICON).next().unwrap().2;
        assert_eq!(group.len(), 6 + 14 * ICON_SIZES.len());
        for (index, &size) in ICON_SIZES.iter().enumerate() {
            let entry = &group[6 + 14 * index..][..14];
            let id = u16::from_le_bytes([entry[12], entry[13]]);
            let image = of(RT_ICON).find(|icon| icon.1 == id).unwrap().2;
            assert_eq!(usize::from(entry[0]), size % 256);
            assert_eq!(u32_at(entry, 8), image.len());
            assert_eq!((u32_at(image, 4), u32_at(image, 8)), (size, size * 2));
        }
    }

    #[test]
    fn shrinking_ignores_the_colour_of_transparent_pixels() {
        // Half opaque white, half transparent black.
        let row = [[255, 255, 255, 255], [0, 0, 0, 0]].concat();
        assert_eq!(shrink(&row.repeat(2), 2, 1), [255, 255, 255, 128]);
        assert_eq!(shrink(ICON, 256, 256).len(), ICON.len());
    }

    #[test]
    fn version_nodes_state_their_own_length_and_numbers() {
        let info = version_info("1.2.3-rc.1");
        assert_eq!(usize::from(u16::from_le_bytes([info[0], info[1]])), info.len());
        let fixed = info
            .windows(4)
            .position(|window| window == 0xfeef_04bdu32.to_le_bytes())
            .unwrap();
        assert_eq!(fixed % 4, 0);
        assert_eq!(u32_at(&info, fixed + 8), 0x0001_0002);
        assert_eq!(u32_at(&info, fixed + 12), 0x0003_0000);
    }
}
