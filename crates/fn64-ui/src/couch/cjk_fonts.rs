//! OS Japanese/CJK system font fallback probing for `egui` typography.
//!
//! Probes standard platform system fonts once at startup with a bounded file
//! size cap, validates the SFNT/TTC structure before handing bytes to `epaint`,
//! verifies Hiragana, Katakana, and Joyo Kanji coverage, and appends the font
//! to the end of every [`FontFamily`] so bundled Latin weights stay primary.

use std::borrow::Cow;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use egui::epaint::text::{Fonts, TextOptions};
use egui::{FontData, FontDefinitions, FontFamily, FontId};

/// Font key registered in [`FontDefinitions::font_data`] when a verified OS
/// CJK/Japanese fallback font is available.
pub const CJK_FALLBACK_FONT_KEY: &str = "os-cjk-fallback";

/// Hard upper bound on system font file size (64 MiB) so a corrupt or huge
/// file on disk cannot exhaust memory during startup probing.
pub const MAX_SYSTEM_FONT_BYTES: u64 = 64 * 1024 * 1024;

/// Representative Hiragana ('a'), Katakana ('a'), and Joyo Kanji ('sun/day')
/// code points that a candidate fallback font must map to non-notdef glyphs.
const JAPANESE_PROBE_CHARS: [char; 3] = ['\u{3042}', '\u{30A2}', '\u{65E5}'];

const TTC_TAG: &[u8; 4] = b"ttcf";
const SFNT_TRUETYPE: [u8; 4] = [0x00, 0x01, 0x00, 0x00];
const SFNT_OPENTYPE_CFF: [u8; 4] = *b"OTTO";
const SFNT_APPLE_TRUETYPE: [u8; 4] = *b"true";
const HEAD_MAGIC: u32 = 0x5F0F_3CF5;
const HEAD_MIN_LEN: usize = 54;

static SYSTEM_CJK_FALLBACK: OnceLock<Option<Arc<FontData>>> = OnceLock::new();

/// Return the cached OS Japanese/CJK fallback font, probing once per process.
///
/// Pins only the single winning font buffer as `&'static [u8]` (`Cow::Borrowed`)
/// so `epaint::Fonts::new` never deep-copies multi-megabyte font data on reuse
/// while rejected candidates are freed normally.
pub(crate) fn system_cjk_fallback_font() -> Option<Arc<FontData>> {
    SYSTEM_CJK_FALLBACK
        .get_or_init(|| {
            load_first_valid_cjk_font(&platform_cjk_font_candidates(), MAX_SYSTEM_FONT_BYTES)
                .map(|(_, data)| pin_for_process(data))
        })
        .clone()
}

fn pin_for_process(data: FontData) -> Arc<FontData> {
    let font = match data.font {
        Cow::Borrowed(bytes) => Cow::Borrowed(bytes),
        Cow::Owned(bytes) => Cow::Borrowed(Box::leak(bytes.into_boxed_slice())),
    };
    Arc::new(FontData {
        font,
        index: data.index,
        tweak: data.tweak,
    })
}

/// Append `fallback` to the end of every [`FontFamily`] in `fonts` so bundled
/// Latin faces stay primary and CJK glyphs fall back cleanly.
pub(crate) fn append_cjk_fallback(fonts: &mut FontDefinitions, fallback: Option<Arc<FontData>>) {
    let Some(font_data) = fallback else {
        return;
    };
    fonts
        .font_data
        .insert(CJK_FALLBACK_FONT_KEY.to_owned(), font_data);
    for family_fonts in fonts.families.values_mut() {
        if !family_fonts.iter().any(|name| name == CJK_FALLBACK_FONT_KEY) {
            family_fonts.push(CJK_FALLBACK_FONT_KEY.to_owned());
        }
    }
}

fn load_first_valid_cjk_font(
    candidates: &[PathBuf],
    max_bytes: u64,
) -> Option<(PathBuf, FontData)> {
    for path in candidates {
        if let Some(data) = load_verified_cjk_font_from_path(path, max_bytes) {
            return Some((path.clone(), data));
        }
    }
    None
}

fn load_verified_cjk_font_from_path(path: &Path, max_bytes: u64) -> Option<FontData> {
    if max_bytes == 0 {
        return None;
    }
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max_bytes {
        return None;
    }

    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() as u64 > max_bytes {
        return None;
    }

    validate_and_wrap_cjk_font(bytes)
}

fn validate_and_wrap_cjk_font(bytes: Vec<u8>) -> Option<FontData> {
    // Reject truncated/malformed files before calling `epaint::Fonts::new`,
    // which panics on unparseable font blobs.
    if !validate_sfnt_or_ttc(&bytes, 0) {
        return None;
    }
    let font_data = Arc::new(FontData::from_owned(bytes));
    if !probe_japanese_glyph_support(&font_data) {
        return None;
    }
    Arc::try_unwrap(font_data).ok()
}

fn probe_japanese_glyph_support(font_data: &Arc<FontData>) -> bool {
    let mut defs = FontDefinitions::empty();
    defs.font_data
        .insert("cjk-probe".to_owned(), Arc::clone(font_data));
    defs.families
        .insert(FontFamily::Proportional, vec!["cjk-probe".to_owned()]);

    let probed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut fonts = Fonts::new(
            TextOptions {
                font_hinting: false,
                ..Default::default()
            },
            defs,
        );
        let font_id = FontId::proportional(16.0);
        // `epaint::Font::has_glyph` compares against `replacement_face_key`,
        // which yields false negatives in single-font families. Rasterize an
        // unassigned code point alongside Hiragana, Katakana, and Kanji to
        // verify real distinct outlines are produced by `skrifa` + `vello_cpu`.
        let replacement = rasterize_single_char(&mut fonts, font_id.clone(), '\u{10FFFD}');
        let mut bitmaps = Vec::with_capacity(JAPANESE_PROBE_CHARS.len());
        for ch in JAPANESE_PROBE_CHARS {
            let Some(bitmap) = rasterize_single_char(&mut fonts, font_id.clone(), ch) else {
                return false;
            };
            if bitmap.0 == 0 || bitmap.1 == 0 || !bitmap.2.iter().any(|&a| a > 0) {
                return false;
            }
            if replacement.as_ref() == Some(&bitmap) {
                return false;
            }
            if bitmaps.iter().any(|seen| seen == &bitmap) {
                return false;
            }
            bitmaps.push(bitmap);
        }
        true
    }));
    matches!(probed, Ok(true))
}

fn rasterize_single_char(
    fonts: &mut Fonts,
    font_id: FontId,
    ch: char,
) -> Option<(usize, usize, Vec<u8>)> {
    let galley = fonts.with_pixels_per_point(1.0).layout_no_wrap(
        ch.to_string(),
        font_id,
        egui::Color32::WHITE,
    );
    let glyph = galley.rows.first()?.glyphs.first()?;
    let uv = glyph.uv_rect;
    let w = usize::from(uv.max[0].saturating_sub(uv.min[0]));
    let h = usize::from(uv.max[1].saturating_sub(uv.min[1]));
    let atlas = fonts.texture_atlas().image();
    let mut alpha = Vec::with_capacity(w * h);
    for row in 0..h {
        for col in 0..w {
            let px = atlas[(usize::from(uv.min[0]) + col, usize::from(uv.min[1]) + row)];
            alpha.push(px.a());
        }
    }
    Some((w, h, alpha))
}

fn read_u16_be(bytes: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let slice = bytes.get(offset..end)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let slice = bytes.get(offset..end)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn validate_sfnt_or_ttc(bytes: &[u8], face_index: u32) -> bool {
    let Some(magic) = bytes.get(0..4) else {
        return false;
    };
    if magic == TTC_TAG {
        let Some(version) = read_u32_be(bytes, 4) else {
            return false;
        };
        if version != 0x0001_0000 && version != 0x0002_0000 {
            return false;
        }
        let Some(num_fonts) = read_u32_be(bytes, 8) else {
            return false;
        };
        if num_fonts == 0 || face_index >= num_fonts {
            return false;
        }
        let Some(offsets_bytes) = (num_fonts as usize).checked_mul(4) else {
            return false;
        };
        let Some(offsets_end) = 12usize.checked_add(offsets_bytes) else {
            return false;
        };
        if offsets_end > bytes.len() {
            return false;
        }
        let Some(face_offset_pos) = (face_index as usize)
            .checked_mul(4)
            .and_then(|o| 12usize.checked_add(o))
        else {
            return false;
        };
        let Some(face_offset) = read_u32_be(bytes, face_offset_pos) else {
            return false;
        };
        validate_sfnt(bytes, face_offset as usize)
    } else {
        face_index == 0 && validate_sfnt(bytes, 0)
    }
}

fn validate_sfnt(bytes: &[u8], offset: usize) -> bool {
    let Some(header_end) = offset.checked_add(12) else {
        return false;
    };
    let Some(version) = bytes.get(offset..offset + 4) else {
        return false;
    };
    if version != SFNT_TRUETYPE && version != SFNT_OPENTYPE_CFF && version != SFNT_APPLE_TRUETYPE {
        return false;
    }
    let Some(num_tables) = read_u16_be(bytes, offset + 4).map(usize::from) else {
        return false;
    };
    if num_tables == 0 {
        return false;
    }
    let Some(records_bytes) = num_tables.checked_mul(16) else {
        return false;
    };
    let Some(records_end) = header_end.checked_add(records_bytes) else {
        return false;
    };
    if records_end > bytes.len() {
        return false;
    }

    let mut has_cmap = false;
    let mut has_head = false;
    let mut has_hhea = false;
    let mut has_maxp = false;
    let mut has_hmtx = false;
    let mut has_outlines = false;

    for i in 0..num_tables {
        let rec = header_end + i * 16;
        let tag = &bytes[rec..rec + 4];
        let Some(table_offset) = read_u32_be(bytes, rec + 8).map(|v| v as usize) else {
            return false;
        };
        let Some(table_len) = read_u32_be(bytes, rec + 12).map(|v| v as usize) else {
            return false;
        };
        let Some(table_end) = table_offset.checked_add(table_len) else {
            return false;
        };
        if table_end > bytes.len() {
            return false;
        }
        match tag {
            b"cmap" => has_cmap = true,
            b"head" => {
                if table_len < HEAD_MIN_LEN {
                    return false;
                }
                let Some(magic_offset) = table_offset.checked_add(12) else {
                    return false;
                };
                if read_u32_be(bytes, magic_offset) != Some(HEAD_MAGIC) {
                    return false;
                }
                has_head = true;
            }
            b"hhea" => has_hhea = true,
            b"maxp" => has_maxp = true,
            b"hmtx" => has_hmtx = true,
            b"glyf" | b"CFF " | b"CFF2" => has_outlines = true,
            _ => {}
        }
    }

    has_cmap && has_head && has_hhea && has_maxp && has_hmtx && has_outlines
}

#[cfg(target_os = "macos")]
fn platform_cjk_font_candidates() -> Vec<PathBuf> {
    macos_candidate_paths()
}

#[cfg(target_os = "windows")]
fn platform_cjk_font_candidates() -> Vec<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("WINDIR").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
    windows_candidate_paths_for_root(&root)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_cjk_font_candidates() -> Vec<PathBuf> {
    linux_candidate_paths()
}

#[cfg(not(any(target_os = "macos", target_os = "windows", unix)))]
fn platform_cjk_font_candidates() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn macos_candidate_paths() -> Vec<PathBuf> {
    // Prefer native Japanese Hiragino Sans W3/W4 (on-disk NFD first, NFC
    // fallback) before broader CJK collections.
    [
        "/System/Library/Fonts/\u{30D2}\u{30E9}\u{30AD}\u{3099}\u{30CE}\u{89D2}\u{30B3}\u{3099}\u{30B7}\u{30C3}\u{30AF} W3.ttc",
        "/System/Library/Fonts/\u{30D2}\u{30E9}\u{30AE}\u{30CE}\u{89D2}\u{30B4}\u{30B7}\u{30C3}\u{30AF} W3.ttc",
        "/System/Library/Fonts/\u{30D2}\u{30E9}\u{30AD}\u{3099}\u{30CE}\u{89D2}\u{30B3}\u{3099}\u{30B7}\u{30C3}\u{30AF} W4.ttc",
        "/System/Library/Fonts/\u{30D2}\u{30E9}\u{30AE}\u{30CE}\u{89D2}\u{30B4}\u{30B7}\u{30C3}\u{30AF} W4.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_candidate_paths_for_root(system_root: &Path) -> Vec<PathBuf> {
    let fonts_dir = system_root.join("Fonts");
    ["YuGothM.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"]
        .into_iter()
        .map(|name| fonts_dir.join(name))
        .collect()
}

#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn linux_candidate_paths() -> Vec<PathBuf> {
    [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansJP-Regular.ttf",
        "/usr/share/fonts/opentype/ipafont-gothic/ipag.ttf",
        "/usr/share/fonts/truetype/vlgothic/VL-Gothic-Regular.ttf",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::couch::theme::{
        build_font_definitions_with_fallback, FAMILY_DISPLAY_SB, FAMILY_MONO_SB, FAMILY_UI_MED,
        FAMILY_UI_SB,
    };

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "fn64-ui-cjk-fonts-{}-{}-{seq}",
                std::process::id(),
                label
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn missing_oversized_and_invalid_font_files_fail_safely() {
        let dir = TempTestDir::new("invalid");

        // 1. Missing file and directory path.
        assert!(load_verified_cjk_font_from_path(
            &dir.path.join("does-not-exist.ttc"),
            MAX_SYSTEM_FONT_BYTES
        )
        .is_none());
        assert!(load_verified_cjk_font_from_path(&dir.path, MAX_SYSTEM_FONT_BYTES).is_none());

        // 2. Empty file.
        let empty = dir.path.join("empty.ttf");
        std::fs::write(&empty, []).unwrap();
        assert!(load_verified_cjk_font_from_path(&empty, MAX_SYSTEM_FONT_BYTES).is_none());

        // 3. Corrupt non-font bytes.
        let garbage = dir.path.join("garbage.ttf");
        std::fs::write(&garbage, b"not a valid font file at all").unwrap();
        assert!(load_verified_cjk_font_from_path(&garbage, MAX_SYSTEM_FONT_BYTES).is_none());

        // 4. Truncated TTC header.
        let trunc_ttc = dir.path.join("truncated.ttc");
        std::fs::write(&trunc_ttc, b"ttcf\x00\x02\x00\x00\x00\x00\x00\x01").unwrap();
        assert!(load_verified_cjk_font_from_path(&trunc_ttc, MAX_SYSTEM_FONT_BYTES).is_none());

        // 5. SFNT header with out-of-bounds table pointer.
        let mut bad_sfnt = Vec::new();
        bad_sfnt.extend_from_slice(&SFNT_TRUETYPE);
        bad_sfnt.extend_from_slice(&1u16.to_be_bytes());
        bad_sfnt.extend_from_slice(&[0u8; 6]);
        bad_sfnt.extend_from_slice(b"head");
        bad_sfnt.extend_from_slice(&0u32.to_be_bytes());
        bad_sfnt.extend_from_slice(&9999u32.to_be_bytes());
        bad_sfnt.extend_from_slice(&64u32.to_be_bytes());
        let bad_sfnt_path = dir.path.join("oob.ttf");
        std::fs::write(&bad_sfnt_path, &bad_sfnt).unwrap();
        assert!(load_verified_cjk_font_from_path(&bad_sfnt_path, MAX_SYSTEM_FONT_BYTES).is_none());

        // 6. Oversized file rejected cleanly by cap without OOM or panic.
        let oversized = dir.path.join("oversized.ttf");
        std::fs::write(&oversized, vec![0xABu8; 1024]).unwrap();
        assert!(load_verified_cjk_font_from_path(&oversized, 512).is_none());
        assert!(load_verified_cjk_font_from_path(&oversized, 0).is_none());

        // 7. Valid Latin-only bundled TTF lacks Japanese glyphs and is rejected.
        let latin_only = dir.path.join("latin-only.ttf");
        let inter_bytes = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
        std::fs::write(&latin_only, inter_bytes).unwrap();
        assert!(validate_sfnt_or_ttc(inter_bytes, 0));
        assert!(load_verified_cjk_font_from_path(&latin_only, MAX_SYSTEM_FONT_BYTES).is_none());

        // 8. Candidate list containing only invalid/missing files returns None.
        assert!(load_first_valid_cjk_font(
            &[
                dir.path.join("missing.ttc"),
                garbage,
                trunc_ttc,
                bad_sfnt_path,
                latin_only,
            ],
            MAX_SYSTEM_FONT_BYTES
        )
        .is_none());
    }

    #[test]
    fn windows_and_linux_candidate_lists_are_well_formed() {
        let win = windows_candidate_paths_for_root(Path::new("C:\\CustomWindows"));
        let win_names: Vec<&str> = win
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(
            win_names,
            vec!["YuGothM.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"]
        );
        let expected_fonts_dir = Path::new("C:\\CustomWindows").join("Fonts");
        assert!(win
            .iter()
            .all(|p| p.parent() == Some(expected_fonts_dir.as_path())));

        let linux = linux_candidate_paths();
        assert_eq!(linux.len(), 5);
        assert!(linux.iter().all(|p| p.starts_with("/usr/share/fonts")));

        let macos = macos_candidate_paths();
        assert!(macos.len() >= 5);
        assert!(macos.iter().all(|p| p.starts_with("/System/Library/Fonts")));
    }

    #[test]
    fn fallback_registration_preserves_primary_latin_order_across_every_family() {
        let baseline = build_font_definitions_with_fallback(None);
        assert!(!baseline.font_data.contains_key(CJK_FALLBACK_FONT_KEY));

        let fake_fallback = Arc::new(FontData::from_static(include_bytes!(
            "../../assets/fonts/Inter-Regular.ttf"
        )));
        let mut with_fallback = build_font_definitions_with_fallback(Some(Arc::clone(&fake_fallback)));
        assert!(with_fallback.font_data.contains_key(CJK_FALLBACK_FONT_KEY));

        let expected_families = [
            FontFamily::Proportional,
            FontFamily::Monospace,
            FontFamily::Name(FAMILY_DISPLAY_SB.into()),
            FontFamily::Name(FAMILY_UI_MED.into()),
            FontFamily::Name(FAMILY_UI_SB.into()),
            FontFamily::Name(FAMILY_MONO_SB.into()),
        ];
        assert_eq!(with_fallback.families.len(), expected_families.len());

        for family in &expected_families {
            let base_chain = &baseline.families[family];
            let full_chain = &with_fallback.families[family];
            assert_eq!(
                full_chain.len(),
                base_chain.len() + 1,
                "family {family:?} must append exactly one fallback key"
            );
            assert_eq!(
                &full_chain[..base_chain.len()],
                base_chain.as_slice(),
                "family {family:?} primary Latin chain must stay unchanged"
            );
            assert_eq!(
                full_chain.last().map(String::as_str),
                Some(CJK_FALLBACK_FONT_KEY),
                "family {family:?} must append CJK fallback at the end"
            );
        }

        // Appending again is idempotent and does not duplicate the fallback key.
        append_cjk_fallback(&mut with_fallback, Some(fake_fallback));
        for family in &expected_families {
            let count = with_fallback.families[family]
                .iter()
                .filter(|key| key.as_str() == CJK_FALLBACK_FONT_KEY)
                .count();
            assert_eq!(count, 1, "family {family:?} must not duplicate fallback key");
        }
    }

    #[test]
    fn cached_winning_font_is_pinned_as_cow_borrowed() {
        let already_borrowed = pin_for_process(FontData::from_static(b"static-font"));
        assert!(matches!(already_borrowed.font, Cow::Borrowed(_)));

        let cached = system_cjk_fallback_font();
        #[cfg(target_os = "macos")]
        let cached = Some(cached.expect("macOS must cache a verified CJK fallback font"));
        if let Some(font) = cached {
            assert!(
                matches!(font.font, Cow::Borrowed(_)),
                "cached OS CJK fallback must use Cow::Borrowed so epaint::Fonts::new avoids deep copies"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_cjk_fallback_rasterizes_distinct_non_tofu_japanese_glyphs() {
        use std::collections::HashSet;

        use crate::couch::theme::build_font_definitions;
        let (loaded_path, _) =
            load_first_valid_cjk_font(&macos_candidate_paths(), MAX_SYSTEM_FONT_BYTES)
                .expect("macOS must provide a verified Japanese/CJK system fallback font");
        assert!(
            loaded_path.starts_with("/System/Library/Fonts"),
            "unexpected font path: {}",
            loaded_path.display()
        );

        // Oversized cap rejects the real macOS font safely.
        assert!(load_verified_cjk_font_from_path(&loaded_path, 1024).is_none());

        let defs = build_font_definitions();
        assert!(defs.font_data.contains_key(CJK_FALLBACK_FONT_KEY));

        let mut fonts = Fonts::new(
            TextOptions {
                font_hinting: false,
                ..Default::default()
            },
            defs,
        );

        // Representative Hiragana, Katakana, Joyo Kanji, and CJK symbols.
        let jp_samples: [char; 12] = [
            '\u{3042}', // Hiragana A
            '\u{3044}', // Hiragana I
            '\u{306E}', // Hiragana NO
            '\u{30A2}', // Katakana A
            '\u{30DE}', // Katakana MA
            '\u{30FC}', // Katakana prolonged sound mark
            '\u{65E5}', // Kanji day/sun
            '\u{672C}', // Kanji book/origin
            '\u{5927}', // Kanji big
            '\u{5C71}', // Kanji mountain
            '\u{3001}', // Ideographic comma
            '\u{300C}', // Left corner bracket
        ];

        let all_families = [
            FontFamily::Proportional,
            FontFamily::Monospace,
            FontFamily::Name(FAMILY_DISPLAY_SB.into()),
            FontFamily::Name(FAMILY_UI_MED.into()),
            FontFamily::Name(FAMILY_UI_SB.into()),
            FontFamily::Name(FAMILY_MONO_SB.into()),
        ];

        for family in &all_families {
            let fid = FontId::new(28.0, family.clone());
            let replacement_fffd = rasterize_single_char(&mut fonts, fid.clone(), '\u{FFFD}')
                .expect("U+FFFD glyph");
            let replacement_unmapped =
                rasterize_single_char(&mut fonts, fid.clone(), '\u{10FFFD}')
                    .expect("unmapped replacement glyph");

            let mut unique_bitmaps = HashSet::new();
            for ch in jp_samples {
                assert!(
                    fonts.has_glyph(&fid, ch),
                    "family {family:?} missing glyph U+{:04X}",
                    u32::from(ch)
                );
                let bitmap = rasterize_single_char(&mut fonts, fid.clone(), ch)
                    .expect("Japanese glyph must layout");
                assert!(
                    bitmap.0 > 0 && bitmap.1 > 0,
                    "family {family:?} glyph U+{:04X} has empty bounding box",
                    u32::from(ch)
                );
                assert!(
                    bitmap.2.iter().any(|&a| a > 0),
                    "family {family:?} glyph U+{:04X} has zero inked pixels",
                    u32::from(ch)
                );
                assert_ne!(
                    bitmap, replacement_fffd,
                    "family {family:?} glyph U+{:04X} rendered identically to U+FFFD",
                    u32::from(ch)
                );
                assert_ne!(
                    bitmap, replacement_unmapped,
                    "family {family:?} glyph U+{:04X} rendered identically to unmapped tofu",
                    u32::from(ch)
                );
                assert!(
                    unique_bitmaps.insert(bitmap),
                    "family {family:?} glyph U+{:04X} collided with another Japanese glyph",
                    u32::from(ch)
                );
            }

            // Primary Latin still rasterizes cleanly in every family.
            let latin_a =
                rasterize_single_char(&mut fonts, fid, 'A').expect("Latin A must layout");
            assert!(latin_a.0 > 0 && latin_a.1 > 0 && latin_a.2.iter().any(|&a| a > 0));
        }

        // Primary Latin glyphs rasterize identically with vs. without CJK fallback.
        let mut baseline_fonts = Fonts::new(
            TextOptions {
                font_hinting: false,
                ..Default::default()
            },
            build_font_definitions_with_fallback(None),
        );
        for family in &all_families {
            let fid = FontId::new(28.0, family.clone());
            let with_cjk =
                rasterize_single_char(&mut fonts, fid.clone(), 'A').expect("Latin A with CJK");
            let without_cjk = rasterize_single_char(&mut baseline_fonts, fid, 'A')
                .expect("Latin A without CJK");
            assert_eq!(
                with_cjk, without_cjk,
                "family {family:?} Latin rendering changed after adding CJK fallback"
            );
        }
    }
}
