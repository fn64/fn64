//! Turns a ROM's file name or cartridge header name into the title a player sees.
//!
//! Only the text shown changes. Paths, hashes, save names and names the player
//! chose never go through here.
//!
//! Dump sets write release tags in brackets, and replace each character a file
//! name cannot hold with `_`. Three steps undo that:
//!
//! 1. ROM extensions go.
//! 2. A bracketed group goes when everything in it is a known region, language,
//!    revision, release status or dump mark. Any other group is part of the title.
//! 3. Each underscore is read from what it touches:
//!    - between two words it is an apostrophe in a contraction, a possessive or
//!      `O'Name`, and otherwise a space. So names that use `_` for every space
//!      need no separate mode.
//!    - `_n_` between words is `'n'`.
//!    - against the end of a word, with a space (or a second `_`) after it, it is
//!      the apostrophe of a clipped word (`Racin' `), else a colon.
//!    - against the start of a word it is the apostrophe of a clipped word or a
//!      two-digit year, or opens a quotation that a later one closes.
//!    - alone between spaces it is a dash.
//!    - anywhere else it goes.
//!
//! One `_` cannot say which character it replaced, so a plural possessive
//! (`Sailors_ Club`) comes out with a colon, and a lost `?` or `*` is dropped.

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
use std::path::Path;

const EXTENSIONS: [&str; 6] = ["z64", "n64", "v64", "rom", "bin", "zip"];

#[rustfmt::skip]
const REGIONS: &[&str] = &[
    // Dump-set codes.
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "r", "s", "u", "w", "eu", "fc", "gr",
    "hk", "je", "ju", "jue", "ue", "uk", "us", "ntsc", "ntsc-j", "ntsc-u", "pal",
    // Names.
    "argentina", "asia", "australia", "austria", "belgium", "brazil", "canada", "china",
    "denmark", "europe", "finland", "france", "germany", "greece", "holland", "hong kong",
    "italy", "japan", "korea", "latin america", "mexico", "netherlands", "new zealand",
    "norway", "poland", "portugal", "russia", "scandinavia", "south korea", "spain", "sweden",
    "switzerland", "taiwan", "united kingdom", "unknown", "usa", "world",
];

/// ISO 639-1 codes, alone or with a variant (`Pt-BR`).
#[rustfmt::skip]
const LANGUAGES: &[&str] = &[
    "ar", "ca", "cs", "da", "de", "el", "en", "es", "fi", "fr", "he", "hr", "hu", "it", "ja",
    "ko", "nl", "no", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "tr", "zh",
];

/// Release statuses, alone or numbered (`Beta 2`).
#[rustfmt::skip]
const STATUSES: &[&str] = &[
    "aftermarket", "alpha", "alt", "beta", "debug", "demo", "kiosk", "pd", "pirate",
    "possible proto", "promo", "proto", "prototype", "public domain", "reprint", "sample",
    "tech demo", "unl", "unlicensed", "unreleased", "virtual console",
];

/// Words ending in `in` that are not a clipped `-ing`. Words ending in `ain`
/// and words of one syllable are recognised without a list.
#[rustfmt::skip]
const WHOLE_IN_WORDS: &[&str] = &[
    "assassin", "basin", "begin", "berlin", "cabin", "coin", "cousin", "dolphin", "goblin",
    "griffin", "join", "latin", "margin", "marlin", "martin", "merlin", "muffin", "origin",
    "paladin", "penguin", "pumpkin", "robin", "ruin", "satin", "violin", "within",
];

const CLIPPED_ENDS: &[&str] = &["lil", "o", "ol"];
const CLIPPED_STARTS: &[&str] = &["bout", "cause", "em", "n", "round", "til", "tis", "twas"];

/// The title for a ROM file, or its path when it has no file name.
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
pub fn title_from_path(rom: &Path) -> String {
    rom.file_name().map_or_else(
        || rom.display().to_string(),
        |name| clean_display_title(&name.to_string_lossy()),
    )
}

/// The title in a ROM file name or header name. Returns the name without its
/// extension when nothing else would be left.
pub fn clean_display_title(name: &str) -> String {
    let stem = strip_extensions(name);
    let deduped = strip_browser_duplicate_suffixes(stem);
    let untagged = strip_release_tags(deduped);
    let title = uninvert_leading_article(&tidy(&restore_punctuation(strip_extensions(&untagged))));
    if title.is_empty() {
        stem.to_owned()
    } else {
        title
    }
}

/// Un-invert No-Intro trailing definite articles (`", The - "`, `", The: "`,
/// or trailing `", The"`), preserving the matched article's capitalization.
pub fn uninvert_leading_article(title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 5 <= bytes.len() {
        if bytes[i] == b','
            && bytes[i + 1] == b' '
            && bytes[i + 2..i + 5].eq_ignore_ascii_case(b"the")
        {
            let main = trimmed[..i].trim_end();
            let article = &trimmed[i + 2..i + 5];
            let rest = &trimmed[i + 5..];
            if !main.is_empty()
                && (rest.is_empty() || rest.starts_with(" - ") || rest.starts_with(": "))
            {
                return format!("{article} {main}{rest}");
            }
        }
        i += trimmed[i..].chars().next().map_or(1, char::len_utf8);
    }
    trimmed.to_owned()
}

/// Strip trailing browser-download duplicate counters such as `" (1)"` or
/// `" (2)"` (`1..=99`, no leading zero) from the end of a filename stem while
/// preserving years (`"(1998)"`), titled groups (`"(Part 2)"`), and mid-title
/// numbers.
fn strip_browser_duplicate_suffixes(mut stem: &str) -> &str {
    loop {
        let trimmed = stem.trim_end();
        let Some(without_close) = trimmed.strip_suffix(')') else {
            return trimmed;
        };
        let Some((before, inside)) = without_close.rsplit_once('(') else {
            return trimmed;
        };
        let is_dup_counter = !inside.is_empty()
            && inside.len() <= 2
            && !inside.starts_with('0')
            && inside.bytes().all(|b| b.is_ascii_digit());
        let separated = before.ends_with(|c: char| c.is_whitespace() || c == '_');
        let remaining = before.trim_end_matches([' ', '\t', '_']);
        if !is_dup_counter || !separated || remaining.is_empty() {
            return trimmed;
        }
        stem = remaining;
    }
}

fn strip_extensions(name: &str) -> &str {
    let mut stem = name.trim();
    while let Some((rest, extension)) = stem.rsplit_once('.') {
        let known = EXTENSIONS
            .iter()
            .any(|rom| extension.eq_ignore_ascii_case(rom));
        if !known || rest.trim().is_empty() {
            break;
        }
        stem = rest.trim_end();
    }
    stem
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Bracket {
    Round,
    Square,
}

impl Bracket {
    fn opened_by(c: char) -> Option<Self> {
        match c {
            '(' => Some(Self::Round),
            '[' => Some(Self::Square),
            _ => None,
        }
    }

    fn closer(self) -> char {
        match self {
            Self::Round => ')',
            Self::Square => ']',
        }
    }
}

fn strip_release_tags(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        let group = Bracket::opened_by(c)
            .and_then(|bracket| Some((bracket, &after[..after.find(bracket.closer())?])));
        match group {
            Some((bracket, content)) if is_release_tag(bracket, content) => {
                // The `_` on each side only separated the tag from its neighbours.
                if out.ends_with('_') {
                    out.pop();
                }
                out.push(' ');
                rest = &after[content.len() + 1..];
                rest = rest.strip_prefix('_').unwrap_or(rest);
            }
            _ => {
                out.push(c);
                rest = after;
            }
        }
    }
    out
}

fn is_release_tag(bracket: Bracket, content: &str) -> bool {
    let content = content.trim_matches(|c: char| c == '_' || c.is_whitespace());
    if content.is_empty() || content == "!" {
        return true;
    }
    if bracket == Bracket::Square && (is_dump_mark(content) || is_translation_mark(content)) {
        return true;
    }
    let spaced = content.replace('_', " ");
    let listed = |separators: &[char], text: &str| {
        text.split(separators)
            .all(|part| is_release_word(part.trim()))
    };
    listed(&[',', '+', '/', '&'], &spaced) || listed(&[',', '+', '/', '&', '_'], content)
}

/// Dump marks: a letter for the kind, then a number and any detail
/// (`b1`, `h1C`, `f1_PAL`), and the pending mark `!p`.
fn is_dump_mark(content: &str) -> bool {
    let mut chars = content.chars();
    match chars.next() {
        Some('!') => chars.as_str().eq_ignore_ascii_case("p"),
        Some(kind) if "abcfhmoptx".contains(kind.to_ascii_lowercase()) => {
            chars.next().is_none_or(|c| c.is_ascii_digit())
        }
        _ => false,
    }
}

fn is_translation_mark(content: &str) -> bool {
    ["T+", "T-", "Trad-"]
        .iter()
        .any(|mark| content.starts_with(mark))
}

fn is_release_word(word: &str) -> bool {
    let word = word.to_lowercase();
    let language = word.split_once('-').map_or(word.as_str(), |(code, _)| code);
    REGIONS.contains(&word.as_str())
        || LANGUAGES.contains(&language)
        || is_status(&word)
        || is_revision(&word)
        || is_language_count(&word)
        || is_date(&word)
}

fn is_status(word: &str) -> bool {
    let numbered = word.rsplit_once(' ').filter(|(_, number)| {
        number.len() == 1 || number.bytes().all(|digit| digit.is_ascii_digit())
    });
    STATUSES.contains(&word) || numbered.is_some_and(|(status, _)| STATUSES.contains(&status))
}

/// `rev a`, `rev1`, `v1.0`, `version 1.1`.
fn is_revision(word: &str) -> bool {
    let after = |prefixes: &[&str]| prefixes.iter().find_map(|prefix| word.strip_prefix(prefix));
    let number = |text: &str| {
        text.starts_with(|c: char| c.is_ascii_digit())
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    };
    if let Some(revision) = after(&["revision ", "rev ", "rev"]) {
        let letter = revision.len() == 1 && revision.starts_with(|c: char| c.is_ascii_alphabetic());
        return letter || number(revision);
    }
    after(&["version ", "ver ", "v"]).is_some_and(number)
}

/// `m5`: a release in five languages.
fn is_language_count(word: &str) -> bool {
    word.strip_prefix('m')
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|c| c.is_ascii_digit()))
}

/// `1998-08-04`, as prototypes are dated.
fn is_date(word: &str) -> bool {
    word.len() == 10
        && word.bytes().enumerate().all(|(at, c)| match at {
            4 | 7 => c == b'-',
            _ => c.is_ascii_digit(),
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    Mark(char),
    /// Whitespace and underscores.
    Gap(&'a str),
}

impl<'a> Token<'a> {
    fn word(self) -> Option<&'a str> {
        match self {
            Self::Word(word) => Some(word),
            Self::Mark(_) | Self::Gap(_) => None,
        }
    }

    fn has_underscore(self) -> bool {
        matches!(self, Self::Gap(gap) if gap.contains('_'))
    }
}

fn is_gap(c: char) -> bool {
    c == '_' || c.is_whitespace()
}

/// Letters, digits and combining accents, which macOS file names keep apart
/// from their letter.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '\u{300}'..='\u{36f}' | '\u{3099}' | '\u{309a}')
}

fn tokenize(text: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let run = |same: fn(char) -> bool| rest.find(|c| !same(c)).unwrap_or(rest.len());
        let (token, length) = if is_gap(c) {
            (Token::Gap(&rest[..run(is_gap)]), run(is_gap))
        } else if is_word(c) {
            (Token::Word(&rest[..run(is_word)]), run(is_word))
        } else {
            (Token::Mark(c), c.len_utf8())
        };
        tokens.push(token);
        rest = &rest[length..];
    }
    tokens
}

fn restore_punctuation(text: &str) -> String {
    let tokens = tokenize(text);
    let mut out = Restored::default();
    for (at, token) in tokens.iter().enumerate() {
        match *token {
            Token::Word(word) => out.text.push_str(word),
            Token::Mark(mark) => out.text.push(mark),
            Token::Gap(gap) => out.fill(gap, &tokens, at),
        }
    }
    out.text
}

#[derive(Default)]
struct Restored {
    text: String,
    /// Where a quotation mark goes if a closing one turns up.
    quote: Option<usize>,
}

impl Restored {
    fn fill(&mut self, gap: &str, tokens: &[Token<'_>], at: usize) {
        let left = at.checked_sub(1).map(|before| tokens[before]);
        let right = tokens.get(at + 1).copied();
        if !gap.contains('_') {
            self.text.push(' ');
        } else if joins_words(tokens, at + 1) {
            self.text.push_str(" '");
        } else if at > 0 && joins_words(tokens, at - 1) {
            self.text.push_str("' ");
        } else if let (Some(left), Some(right), "_") = (left, right, gap) {
            self.fill_single(left, right, at > 1 && tokens[at - 2].has_underscore());
        } else {
            let only_underscores = gap.bytes().all(|c| c == b'_');
            let closes = left.is_some() && gap.starts_with('_');
            let opens = gap.ends_with('_') && (left.is_none() || !only_underscores);
            if !(closes || opens) || only_underscores && gap.len() > 2 {
                self.text.push_str(" - ");
                return;
            }
            if closes {
                self.close(left, right);
            }
            self.text.push(' ');
            if opens {
                self.open(right);
            }
        }
    }

    /// One underscore with text on both sides and no space.
    fn fill_single(&mut self, left: Token<'_>, right: Token<'_>, underscore_before: bool) {
        match (left, right) {
            (Token::Word(left), Token::Word(right)) => {
                let name = !underscore_before && is_o_name(left, right);
                let apostrophe = name || is_contraction(left, right);
                self.text.push(if apostrophe { '\'' } else { ' ' });
            }
            (Token::Mark('(' | '['), _) => self.open(Some(right)),
            (_, Token::Mark(')' | ']' | ',' | '.' | '!' | '?' | ';' | ':')) => {
                self.close(Some(left), Some(right));
            }
            _ => self.text.push(' '),
        }
    }

    /// An underscore against the start of `right`.
    fn open(&mut self, right: Option<Token<'_>>) {
        let Some(word) = right.and_then(Token::word) else {
            return;
        };
        let year = word.len() == 2 && word.bytes().all(|c| c.is_ascii_digit());
        if year || CLIPPED_STARTS.contains(&word.to_lowercase().as_str()) {
            self.text.push('\'');
        } else {
            self.quote = Some(self.text.len());
        }
    }

    /// An underscore against the end of `left`.
    fn close(&mut self, left: Option<Token<'_>>, right: Option<Token<'_>>) {
        if let Some(opened) = self.quote.take() {
            // Marks around the whole title add nothing.
            if !self.text[..opened].trim().is_empty() || right.is_some() {
                self.text.insert(opened, '"');
                self.text.push('"');
            }
            return;
        }
        let Some(left) = left.and_then(Token::word) else {
            return;
        };
        if is_clipped(left) {
            self.text.push('\'');
        } else if matches!(right, Some(Token::Word(_))) {
            self.text.push(':');
        }
    }
}

/// Whether the token at `at` is the `n` of `Rock 'n' Roll`.
fn joins_words(tokens: &[Token<'_>], at: usize) -> bool {
    let Some([before, left, Token::Word(n @ ("n" | "N")), right, after]) = at
        .checked_sub(2)
        .and_then(|start| tokens.get(start..start + 5))
    else {
        return false;
    };
    let (Some(before), Some(after)) = (before.word(), after.word()) else {
        return false;
    };
    let spaced = |gap: &Token<'_>| matches!(gap, Token::Gap(gap) if gap.len() > 1);
    left.has_underscore()
        && right.has_underscore()
        && (*n == "n" || spaced(left) && spaced(right) || is_upper(before) && is_upper(after))
}

fn is_upper(word: &str) -> bool {
    word.chars().count() > 1 && !word.chars().any(char::is_lowercase)
}

fn is_o_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case("o")
        && (right.starts_with(char::is_uppercase) || right.eq_ignore_ascii_case("clock"))
}

fn is_contraction(left: &str, right: &str) -> bool {
    let same_case =
        !right.chars().any(char::is_uppercase) || is_upper(left) || left == "I" || left == "Y";
    if !same_case {
        return false;
    }
    let left = left.to_lowercase();
    let after = |words: &[&str]| words.contains(&left.as_str());
    match right.to_lowercase().as_str() {
        "s" => true,
        "t" => left.ends_with('n'),
        "n" => right == "n",
        "m" => after(&["i"]),
        "d" | "ll" => after(&[
            "he", "i", "it", "she", "that", "there", "they", "we", "who", "you",
        ]),
        "re" => after(&["they", "we", "what", "who", "you"]),
        "ve" => after(&[
            "could", "i", "might", "must", "should", "they", "we", "would", "you",
        ]),
        "all" => left == "y",
        "am" => left == "ma",
        "l" => left == "li",
        _ => false,
    }
}

fn is_clipped(word: &str) -> bool {
    let word = word.to_lowercase();
    let clipped_ing = word.strip_suffix("in").is_some_and(|stem| {
        stem.contains(['a', 'e', 'i', 'o', 'u', 'y'])
            && !stem.ends_with('a')
            && !WHOLE_IN_WORDS.contains(&word.as_str())
    });
    clipped_ing || CLIPPED_ENDS.contains(&word.as_str())
}

fn tidy(text: &str) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    words.dedup_by(|next, last| *next == "-" && *last == "-");
    words
        .join(" ")
        .trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '-' | '–' | '—' | ':' | ';' | ',' | '_')
        })
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(cases: &[(&str, &str)]) {
        for (name, title) in cases {
            assert_eq!(clean_display_title(name), *title, "from {name:?}");
            assert_eq!(
                clean_display_title(title),
                *title,
                "cleaned twice: {name:?}"
            );
        }
    }

    #[test]
    fn extensions_go_in_any_case_and_other_dots_stay() {
        check(&[
            ("Lantern Harbor.z64", "Lantern Harbor"),
            ("Lantern Harbor.N64", "Lantern Harbor"),
            ("Lantern Harbor.v64", "Lantern Harbor"),
            ("Lantern Harbor.RoM", "Lantern Harbor"),
            ("Lantern Harbor.bin", "Lantern Harbor"),
            ("Lantern Harbor (USA).ZIP", "Lantern Harbor"),
            ("Lantern Harbor.z64.zip", "Lantern Harbor"),
            ("Lantern Harbor.z64.n64", "Lantern Harbor"),
            ("Lantern Harbor.z64 (U).z64", "Lantern Harbor"),
            ("Dr. Lantern vs. Mr. Fog", "Dr. Lantern vs. Mr. Fog"),
            ("Lantern Vol.2.z64", "Lantern Vol.2"),
            ("Lantern Harbor.txt", "Lantern Harbor.txt"),
        ]);
    }

    #[test]
    fn release_tags_go() {
        #[rustfmt::skip]
        let tags = [
            "(U)", "(u)", "[U]", "(E)", "(J)", "(JU)", "(UE)", "(USA)", "(Europe)", "(Japan)",
            "(Japan, USA)", "(USA, Europe)", "(USA_Europe)", "(Hong Kong)", "(En)", "(En,Fr,De)",
            "(En_Fr_De)", "(En,Pt-BR)", "(En+Fr)", "(M5)", "(!)", "[!]", "[!p]", "[a1]", "[b]",
            "[b1]", "[f1]", "[f1_PAL]", "[h1C]", "[o1]", "[p1]", "[t1]", "[T+Fre1.0]", "[Trad-En]",
            "(Rev A)", "(Rev 1)", "(Rev_1)", "(RevB)", "(REV01)", "(V1.0)", "(v1.01)", "[V1.1]",
            "(Version 1.2)", "(Beta)", "(Beta 2)", "(Proto)", "(Proto A)", "(Prototype)", "(Unl)",
            "(Unreleased)", "(Demo)", "(1998-08-04)", "()", "[_]",
        ];
        for tag in tags {
            for name in [
                format!("Lantern Harbor {tag}.z64"),
                format!("Lantern Harbor{tag}.z64"),
                format!("Lantern_Harbor_{tag}.z64"),
                format!("Lantern Harbor {tag} [!].z64"),
                format!("Lantern Harbor (U){tag}.z64"),
                format!("Lantern_Harbor_(U)_{tag}_[!].z64"),
                format!("{tag} Lantern Harbor.z64"),
                format!("Lantern Harbor - {tag}.z64"),
            ] {
                assert_eq!(
                    clean_display_title(&name),
                    "Lantern Harbor",
                    "from {name:?}"
                );
            }
        }
    }

    #[test]
    fn groups_that_belong_to_the_title_stay() {
        check(&[
            (
                "Lantern Harbor (Part 2) (U) [!].z64",
                "Lantern Harbor (Part 2)",
            ),
            (
                "Lantern Harbor (Director's Cut) (USA).z64",
                "Lantern Harbor (Director's Cut)",
            ),
            (
                "Lantern Harbor (Director_s Cut) (USA).z64",
                "Lantern Harbor (Director's Cut)",
            ),
            ("Lantern_Harbor_(Part_2)_(U).z64", "Lantern Harbor (Part 2)"),
            ("Lantern Harbor (Reverse).z64", "Lantern Harbor (Reverse)"),
            ("Lantern Harbor (Vice).z64", "Lantern Harbor (Vice)"),
            (
                "Lantern Harbor (Europe Tour).z64",
                "Lantern Harbor (Europe Tour)",
            ),
            (
                "Lantern Harbor (Demolition).z64",
                "Lantern Harbor (Demolition)",
            ),
            ("Lantern Harbor [Bonus].z64", "Lantern Harbor [Bonus]"),
            ("Lantern Harbor (b1).z64", "Lantern Harbor (b1)"),
            ("Lantern Harbor (1998).z64", "Lantern Harbor (1998)"),
            ("Lantern (2) Harbor.z64", "Lantern (2) Harbor"),
            ("Lantern Harbor (U.z64", "Lantern Harbor (U"),
            ("Lantern Harbor U).z64", "Lantern Harbor U)"),
        ]);
    }

    #[test]
    fn browser_duplicate_suffixes_go_while_non_duplicates_stay() {
        check(&[
            ("Lantern Harbor (U) [!] (1).z64", "Lantern Harbor"),
            ("Lantern Harbor (U) (2).z64", "Lantern Harbor"),
            ("Lantern Harbor (1).z64", "Lantern Harbor"),
            ("Lantern_Harbor_(2).z64", "Lantern Harbor"),
            ("Lantern Harbor (1) (2).z64", "Lantern Harbor"),
            ("Lantern Harbor (12).z64", "Lantern Harbor"),
            ("Lantern Harbor (0).z64", "Lantern Harbor (0)"),
            ("Lantern Harbor (01).z64", "Lantern Harbor (01)"),
            ("Lantern Harbor (1998).z64", "Lantern Harbor (1998)"),
            ("(1).z64", "(1)"),
        ]);
    }

    #[test]
    fn no_intro_trailing_the_is_uninverted_cleanly() {
        check(&[
            (
                "Chronicle of Starlight, The - Moonrise (USA).z64",
                "The Chronicle of Starlight - Moonrise",
            ),
            (
                "Chronicle of Starlight, The - Moonrise",
                "The Chronicle of Starlight - Moonrise",
            ),
            (
                "Chronicle of Starlight, The: Moonrise",
                "The Chronicle of Starlight: Moonrise",
            ),
            ("Lantern Harbor, The (U) [!].z64", "The Lantern Harbor"),
            ("Lantern Harbor, The", "The Lantern Harbor"),
            (
                "CHRONICLE OF STARLIGHT, THE - MOONRISE",
                "THE CHRONICLE OF STARLIGHT - MOONRISE",
            ),
            ("Alpha, The Beta", "Alpha, The Beta"),
            (", The - Moonrise", "The - Moonrise"),
        ]);
        assert_eq!(
            uninvert_leading_article("  Chronicle of Amber, The - Dawn  "),
            "The Chronicle of Amber - Dawn"
        );
        assert_eq!(
            uninvert_leading_article("Chronicle of Amber, The"),
            "The Chronicle of Amber"
        );
    }

    #[test]
    fn apostrophes_come_back() {
        check(&[
            (
                "Captain_s Racin_ Quest (U) [!].z64",
                "Captain's Racin' Quest",
            ),
            ("Don_t Wake Grandpa (U).z64", "Don't Wake Grandpa"),
            ("You_re It_ I_m Not", "You're It: I'm Not"),
            ("They_ll Say We_ve Won", "They'll Say We've Won"),
            ("Sail _n_ Soar", "Sail 'n' Soar"),
            ("Sail _N_ Soar", "Sail 'N' Soar"),
            ("Sail_n_Soar", "Sail 'n' Soar"),
            ("SAIL_N_SOAR", "SAIL 'N' SOAR"),
            ("Sail _n Soar", "Sail 'n Soar"),
            ("Sail_n Soar", "Sail'n Soar"),
            ("Sailin_ 64", "Sailin' 64"),
            ("Keep On Sailin_ (U).z64", "Keep On Sailin'"),
            ("Sailin_! (U).z64", "Sailin'!"),
            ("Sailin_, Soarin_ and Divin_", "Sailin', Soarin' and Divin'"),
            ("Ol_ Lantern of O_Malley", "Ol' Lantern of O'Malley"),
            ("9 O_Clock Lantern", "9 O'Clock Lantern"),
            ("Y_all Li_l Lanterns", "Y'all Li'l Lanterns"),
            ("Lantern League _99", "Lantern League '99"),
            ("_Til Lanterns Fade", "'Til Lanterns Fade"),
            ("CAPTAIN_S LANTERN", "CAPTAIN'S LANTERN"),
            ("Cafe\u{301}_s Lantern", "Cafe\u{301}'s Lantern"),
            ("満月_s Lantern", "満月's Lantern"),
        ]);
    }

    #[test]
    fn underscores_for_spaces_become_spaces() {
        check(&[
            ("Lantern_Harbor_64.z64", "Lantern Harbor 64"),
            ("Lantern_Harbor_64 (U) [!].z64", "Lantern Harbor 64"),
            ("Captain_s_Lantern_64.z64", "Captain's Lantern 64"),
            ("Don_t_Wake_Grandpa.z64", "Don't Wake Grandpa"),
            ("Keep_Sailin_Home.z64", "Keep Sailin Home"),
            ("Keep_Sailin__Home.z64", "Keep Sailin' Home"),
            ("Lantern_League_99.z64", "Lantern League 99"),
            ("Lantern_-_Night_Tour.z64", "Lantern - Night Tour"),
            ("Lantern_&_Fog.z64", "Lantern & Fog"),
            ("Dr._Lantern!_Go,_Go.z64", "Dr. Lantern! Go, Go"),
            ("Class_S_Lantern.z64", "Class S Lantern"),
            ("Vitamin_N_Quest.z64", "Vitamin N Quest"),
            ("Mega_T_Quest.z64", "Mega T Quest"),
            ("mega_t_quest.z64", "mega t quest"),
            ("Keep_Sailin_(U).z64", "Keep Sailin"),
            ("Lantern_League_(U)_99.z64", "Lantern League 99"),
            ("Group_O_Lantern.z64", "Group O Lantern"),
            ("Quest_RE.z64", "Quest RE"),
            ("lantern_harbor_64.z64", "lantern harbor 64"),
            ("CAPTAIN_S_LANTERN", "CAPTAIN'S LANTERN"),
        ]);
    }

    #[test]
    fn other_lost_punctuation_reads_cleanly() {
        check(&[
            (
                "Lantern Harbor_ Night Tour (USA).z64",
                "Lantern Harbor: Night Tour",
            ),
            ("Lantern 2_ Night Tour", "Lantern 2: Night Tour"),
            ("Lantern__Night_Tour", "Lantern: Night Tour"),
            ("Captain_ Night Tour", "Captain: Night Tour"),
            ("Berlin_ Night Tour", "Berlin: Night Tour"),
            ("Twin_ Night Tour", "Twin: Night Tour"),
            ("Lantern _ Fog", "Lantern - Fog"),
            ("Lantern___Fog", "Lantern - Fog"),
            ("The _Quiet_ Lantern", "The \"Quiet\" Lantern"),
            ("The _Quiet Fog_ Lantern", "The \"Quiet Fog\" Lantern"),
            ("The _Quiet_", "The \"Quiet\""),
            (
                "Lantern Harbor_ - Night Tour",
                "Lantern Harbor - Night Tour",
            ),
            ("Where Is Lantern_ (U).z64", "Where Is Lantern"),
            ("Lantern (_Quiet_) Harbor", "Lantern (\"Quiet\") Harbor"),
            ("Lantern _Fog", "Lantern Fog"),
        ]);
    }

    #[test]
    fn spaces_and_dangling_separators_are_trimmed() {
        check(&[
            ("  Lantern \t  Harbor  .z64", "Lantern Harbor"),
            ("Lantern Harbor - .z64", "Lantern Harbor"),
            ("- Lantern Harbor -", "Lantern Harbor"),
            ("Lantern - (U) - Fog.z64", "Lantern - Fog"),
            ("Lantern (U) Harbor", "Lantern Harbor"),
            ("__Lantern_Harbor__", "Lantern Harbor"),
            ("_Lantern Harbor_ (U).z64", "Lantern Harbor"),
        ]);
    }

    #[test]
    fn a_name_with_nothing_else_in_it_is_kept() {
        check(&[
            ("(U) [!].z64", "(U) [!]"),
            ("[!]", "[!]"),
            ("___.z64", "___"),
            (" - ", "-"),
            (".z64", ".z64"),
            ("", ""),
        ]);
    }

    #[test]
    fn no_arrangement_of_the_special_characters_leaves_an_underscore_beside_a_word() {
        const PARTS: [&str; 8] = ["_", " ", "(", ")", "[U]", "in", "n", "é"];
        for code in 0..PARTS.len().pow(5) {
            let mut code = code;
            let mut name = String::from("Fog");
            for _ in 0..5 {
                name.push_str(PARTS[code % PARTS.len()]);
                code /= PARTS.len();
            }
            let title = clean_display_title(&name);
            assert!(!title.contains('_'), "{name:?} became {title:?}");
            assert!(title.starts_with("Fog"), "{name:?} became {title:?}");
            assert_eq!(title, title.trim(), "from {name:?}");
        }
    }

    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    #[test]
    fn a_path_gives_the_title_of_its_file() {
        let title = |path: &str| title_from_path(Path::new(path));
        assert_eq!(title("/games (U)/Captain_s Fog (U).z64"), "Captain's Fog");
        assert_eq!(title("/"), "/");
    }
}
