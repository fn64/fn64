//! Clean-room decoder for the 20-byte N64 cartridge header title field
//! (`0x20..0x34`), covering JIS X 0201 (ASCII + half-width katakana with voiced
//! mark composition) and the common Shift-JIS 2-byte punctuation, fullwidth
//! Latin/digit, hiragana, and katakana subset with NFKC normalization.
//!
//! Provenance (clean-room public standards):
//! - N64 cartridge header title offset `0x20..0x34` (public N64 hardware docs).
//! - JIS X 0201 byte tables (`0x20..=0x7E`, `0xA1..=0xDF`).
//! - Shift-JIS 2-byte lead/trail layout (`0x81..=0x83` punctuation/fullwidth/kana).
//! - Unicode Standard Annex #15 (NFKC halfwidth-to-fullwidth katakana & fullwidth
//!   ASCII/digit compatibility decomposition + canonical composition).
//!
//! Nonclaim: Shift-JIS Kanji rows (`0x88..=0x9F`, `0xE0..=0xEF`) are outside
//! this lightweight subset and decode to U+FFFD rather than bundling multi-MiB
//! Kanji mapping tables.

/// Half-width katakana table for JIS X 0201 bytes `0xA1..=0xDF`, mapped directly
/// to their NFKC canonical full-width counterparts.
const HALFWIDTH_KATAKANA_NFKC: [char; 63] = [
    '。', '「', '」', '、', '・', 'ヲ', 'ァ', 'ィ', 'ゥ', 'ェ', 'ォ', 'ャ', 'ュ', 'ョ', 'ッ', 'ー',
    'ア', 'イ', 'ウ', 'エ', 'オ', 'カ', 'キ', 'ク', 'ケ', 'コ', 'サ', 'シ', 'ス', 'セ', 'ソ', 'タ',
    'チ', 'ツ', 'テ', 'ト', 'ナ', 'ニ', 'ヌ', 'ネ', 'ノ', 'ハ', 'ヒ', 'フ', 'ヘ', 'ホ', 'マ', 'ミ',
    'ム', 'メ', 'モ', 'ヤ', 'ユ', 'ヨ', 'ラ', 'リ', 'ル', 'レ', 'ロ', 'ワ', 'ン', '\u{3099}',
    '\u{309A}',
];

/// Combine a base katakana character with a trailing dakuten (`゛`) into its
/// precomposed NFC/NFKC form, if defined by Unicode.
fn compose_dakuten(base: char) -> Option<char> {
    Some(match base {
        'ウ' => 'ヴ',
        'カ' => 'ガ',
        'キ' => 'ギ',
        'ク' => 'グ',
        'ケ' => 'ゲ',
        'コ' => 'ゴ',
        'サ' => 'ザ',
        'シ' => 'ジ',
        'ス' => 'ズ',
        'セ' => 'ゼ',
        'ソ' => 'ゾ',
        'タ' => 'ダ',
        'チ' => 'ヂ',
        'ツ' => 'ヅ',
        'テ' => 'デ',
        'ト' => 'ド',
        'ハ' => 'バ',
        'ヒ' => 'ビ',
        'フ' => 'ブ',
        'ヘ' => 'ベ',
        'ホ' => 'ボ',
        'ワ' => 'ヷ',
        'ヲ' => 'ヺ',
        _ => return None,
    })
}

/// Combine a base katakana character with a trailing handakuten (`゜`) into its
/// precomposed NFC/NFKC form, if defined by Unicode.
fn compose_handakuten(base: char) -> Option<char> {
    Some(match base {
        'ハ' => 'パ',
        'ヒ' => 'ピ',
        'フ' => 'プ',
        'ヘ' => 'ペ',
        'ホ' => 'ポ',
        _ => return None,
    })
}

/// Decode common 2-byte Shift-JIS sequences (punctuation, fullwidth digits/ASCII,
/// hiragana, katakana) directly to their NFKC-normalized Unicode character.
fn decode_sjis_double_nfkc(lead: u8, trail: u8) -> Option<char> {
    match (lead, trail) {
        // Ideographic space U+3000 -> NFKC ASCII space
        (0x81, 0x40) => Some(' '),
        (0x81, 0x41) => Some('、'),
        (0x81, 0x42) => Some('。'),
        (0x81, 0x43) => Some(','),
        (0x81, 0x44) => Some('.'),
        (0x81, 0x45) => Some('・'),
        (0x81, 0x46) => Some(':'),
        (0x81, 0x47) => Some(';'),
        (0x81, 0x48) => Some('?'),
        (0x81, 0x49) => Some('!'),
        (0x81, 0x5B) => Some('ー'),
        (0x81, 0x5C) => Some('—'),
        (0x81, 0x5E) => Some('/'),
        (0x81, 0x69) => Some('('),
        (0x81, 0x6A) => Some(')'),
        (0x81, 0x7C) => Some('\u{2212}'), // JIS minus sign U+2212 (unchanged under NFKC)
        (0x81, 0x7B) => Some('+'),
        // Fullwidth digits '０'..='９' (0x82 0x4F..=0x58) -> NFKC '0'..='9'
        (0x82, 0x4F..=0x58) => Some((b'0' + (trail - 0x4F)) as char),
        // Fullwidth uppercase 'Ａ'..='Ｚ' (0x82 0x60..=0x79) -> NFKC 'A'..='Z'
        (0x82, 0x60..=0x79) => Some((b'A' + (trail - 0x60)) as char),
        // Fullwidth lowercase 'ａ'..='ｚ' (0x82 0x81..=0x9A) -> NFKC 'a'..='z'
        (0x82, 0x81..=0x9A) => Some((b'a' + (trail - 0x81)) as char),
        // Hiragana 'ぁ'..='ん' (0x82 0x9F..=0xF1 -> U+3041..=U+3093)
        (0x82, 0x9F..=0xF1) => char::from_u32(0x3041 + u32::from(trail - 0x9F)),
        // Katakana 'ァ'..='ミ' (0x83 0x40..=0x7E -> U+30A1..=U+30DF)
        (0x83, 0x40..=0x7E) => char::from_u32(0x30A1 + u32::from(trail - 0x40)),
        // Katakana 'ム'..='ヶ' (0x83 0x80..=0x96 -> U+30E0..=U+30F6; 0x7F skipped in Shift-JIS)
        (0x83, 0x80..=0x96) => char::from_u32(0x30E0 + u32::from(trail - 0x80)),
        _ => None,
    }
}

/// Decode a raw N64 cartridge header name slice (typically `&rom[0x20..0x34]`)
/// from Shift-JIS / JIS X 0201 into a cleaned, NFKC-normalized UTF-8 string.
pub fn decode_n64_header_title(raw: &[u8]) -> String {
    let mut decoded = String::with_capacity(raw.len() * 3);
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == 0 {
            i += 1;
            continue;
        }
        // Standard printable ASCII (JIS X 0201 Roman; 0x5C -> backslash, 0x7E -> tilde).
        if (0x20..=0x7E).contains(&b) {
            decoded.push(b as char);
            i += 1;
            continue;
        }
        // Half-width katakana (0xA1..=0xDF), mapped to NFKC full-width + composed marks.
        if (0xA1..=0xDF).contains(&b) {
            match b {
                0xDE => {
                    if let Some(prev) = decoded.chars().next_back() {
                        if let Some(composed) = compose_dakuten(prev) {
                            decoded.pop();
                            decoded.push(composed);
                        } else {
                            decoded.push('\u{3099}');
                        }
                    } else {
                        decoded.push('\u{3099}');
                    }
                }
                0xDF => {
                    if let Some(prev) = decoded.chars().next_back() {
                        if let Some(composed) = compose_handakuten(prev) {
                            decoded.pop();
                            decoded.push(composed);
                        } else {
                            decoded.push('\u{309A}');
                        }
                    } else {
                        decoded.push('\u{309A}');
                    }
                }
                _ => {
                    decoded.push(HALFWIDTH_KATAKANA_NFKC[(b - 0xA1) as usize]);
                }
            }
            i += 1;
            continue;
        }
        // Shift-JIS 2-byte lead byte (0x81..=0x9F or 0xE0..=0xFC).
        if matches!(b, 0x81..=0x9F | 0xE0..=0xFC) && i + 1 < raw.len() {
            let trail = raw[i + 1];
            if matches!(trail, 0x40..=0x7E | 0x80..=0xFC) {
                if let Some(ch) = decode_sjis_double_nfkc(b, trail) {
                    decoded.push(ch);
                } else {
                    decoded.push('\u{FFFD}');
                }
                i += 2;
                continue;
            }
        }
        // Control bytes or undecodable single byte: treat control as whitespace
        // separator and drop trailing/repeated spaces below.
        if b < 0x20 || b == 0x7F {
            decoded.push(' ');
        } else {
            decoded.push('\u{FFFD}');
        }
        i += 1;
    }

    decoded
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_ascii_header_and_collapses_padding() {
        let mut field = [b' '; 20];
        field[..13].copy_from_slice(b"CLOUD CIRCUIT");
        field[13] = 0;
        assert_eq!(decode_n64_header_title(&field), "CLOUD CIRCUIT");
    }

    #[test]
    fn decodes_japanese_halfwidth_katakana_with_voiced_nfkc_composition() {
        // Half-width Shift-JIS: ﾊﾟｰﾌｪｸﾄﾀﾞｰｸ (Perfect Dark JP-style katakana)
        // ﾊ(CA) ﾟ(DF) ｰ(B0) ﾌ(CC) ｪ(AA) ｸ(B8) ﾄ(C4) ﾀ(C0) ﾞ(DE) ｰ(B0) ｸ(B8)
        let raw = [
            0xCA, 0xDF, 0xB0, 0xCC, 0xAA, 0xB8, 0xC4, 0xC0, 0xDE, 0xB0, 0xB8, b' ', b' ',
        ];
        assert_eq!(decode_n64_header_title(&raw), "パーフェクトダーク");

        // Voiced ｳﾞ -> ヴ and ｶﾞ -> ガ
        let voiced = [0xB3, 0xDE, 0xB6, 0xDE];
        assert_eq!(decode_n64_header_title(&voiced), "ヴガ");
    }

    #[test]
    fn decodes_two_byte_shift_jis_fullwidth_ascii_and_kana_via_nfkc() {
        // Fullwidth "ＡＢ６４" + space + Katakana "テスト"
        let raw = [
            0x82, 0x60, // Ａ -> A
            0x82, 0x61, // Ｂ -> B
            0x82, 0x55, // ６ -> 6
            0x82, 0x53, // ４ -> 4
            0x81, 0x40, // fullwidth space -> ' '
            0x83, 0x65, // テ
            0x83, 0x58, // ス
            0x83, 0x67, // ト
        ];
        assert_eq!(decode_n64_header_title(&raw), "AB64 テスト");
    }
}
