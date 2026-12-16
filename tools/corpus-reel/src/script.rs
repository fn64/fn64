//! Declarative scripted controller input, clocked in emulated VI fields.
//!
//! The script is data (`input/*.toml`); nothing here knows a title. Time is
//! measured in 60-field script seconds, independent of the console TV standard.

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const SCRIPT_SCHEMA: &str = "fn64.corpus-reel.input.v1";
pub const FIELDS_PER_SECOND: u64 = 60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PadState {
    pub buttons: u16,
    pub stick_x: i8,
    pub stick_y: i8,
}

impl PadState {
    pub const NEUTRAL: Self = Self {
        buttons: 0,
        stick_x: 0,
        stick_y: 0,
    };
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScriptError {
    Parse(String),
    Schema(String),
    UnknownButton(String),
    EmptyWindow { from_s: String, to_s: String },
    BadTime(String),
    Overlap { first_ends: u64, second_starts: u64 },
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "input script TOML: {e}"),
            Self::Schema(s) => write!(f, "input script schema `{s}` is not `{SCRIPT_SCHEMA}`"),
            Self::UnknownButton(b) => write!(f, "unknown button `{b}`"),
            Self::BadTime(t) => write!(f, "hold time {t}s must be finite and not negative"),
            Self::EmptyWindow { from_s, to_s } => {
                write!(f, "hold window {from_s}s..{to_s}s contains no field")
            }
            Self::Overlap {
                first_ends,
                second_starts,
            } => write!(
                f,
                "hold windows overlap: one ends at field {first_ends}, next starts at {second_starts}"
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScript {
    schema: String,
    name: String,
    #[serde(default, rename = "hold")]
    holds: Vec<RawHold>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHold {
    from_s: f64,
    to_s: f64,
    #[serde(default)]
    buttons: Vec<String>,
    #[serde(default)]
    stick: Option<[i8; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Hold {
    from_field: u64,
    to_field: u64,
    pad: PadState,
}

#[derive(Clone, Debug)]
pub struct InputScript {
    pub name: String,
    pub sha256_hex: String,
    holds: Vec<Hold>,
}

fn button_mask(name: &str) -> Result<u16, ScriptError> {
    Ok(match name {
        "A" => 0x8000,
        "B" => 0x4000,
        "Z" => 0x2000,
        "START" => 0x1000,
        "DUP" => 0x0800,
        "DDOWN" => 0x0400,
        "DLEFT" => 0x0200,
        "DRIGHT" => 0x0100,
        "L" => 0x0020,
        "R" => 0x0010,
        "CUP" => 0x0008,
        "CDOWN" => 0x0004,
        "CLEFT" => 0x0002,
        "CRIGHT" => 0x0001,
        other => return Err(ScriptError::UnknownButton(other.to_string())),
    })
}

fn seconds_to_field(seconds: f64) -> u64 {
    (seconds * FIELDS_PER_SECOND as f64).round() as u64
}

impl InputScript {
    pub fn parse(text: &str) -> Result<Self, ScriptError> {
        let raw: RawScript = toml::from_str(text).map_err(|e| ScriptError::Parse(e.to_string()))?;
        if raw.schema != SCRIPT_SCHEMA {
            return Err(ScriptError::Schema(raw.schema));
        }
        let mut holds = Vec::with_capacity(raw.holds.len());
        for h in &raw.holds {
            for t in [h.from_s, h.to_s] {
                if !t.is_finite() || t < 0.0 {
                    return Err(ScriptError::BadTime(t.to_string()));
                }
            }
            let from_field = seconds_to_field(h.from_s);
            let to_field = seconds_to_field(h.to_s);
            if to_field <= from_field {
                return Err(ScriptError::EmptyWindow {
                    from_s: h.from_s.to_string(),
                    to_s: h.to_s.to_string(),
                });
            }
            let mut buttons = 0u16;
            for b in &h.buttons {
                buttons |= button_mask(b)?;
            }
            let [stick_x, stick_y] = h.stick.unwrap_or([0, 0]);
            holds.push(Hold {
                from_field,
                to_field,
                pad: PadState {
                    buttons,
                    stick_x,
                    stick_y,
                },
            });
        }
        holds.sort_by_key(|h| h.from_field);
        for pair in holds.windows(2) {
            if pair[1].from_field < pair[0].to_field {
                return Err(ScriptError::Overlap {
                    first_ends: pair[0].to_field,
                    second_starts: pair[1].from_field,
                });
            }
        }
        Ok(Self {
            name: raw.name,
            sha256_hex: Sha256::digest(text.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            holds,
        })
    }

    pub fn pad_at(&self, field: u64) -> PadState {
        self.holds
            .iter()
            .find(|h| (h.from_field..h.to_field).contains(&field))
            .map_or(PadState::NEUTRAL, |h| h.pad)
    }

    pub fn nonneutral_fields_within(&self, total_fields: u64) -> u64 {
        self.holds
            .iter()
            .filter(|h| h.pad != PadState::NEUTRAL)
            .map(|h| h.to_field.min(total_fields).saturating_sub(h.from_field))
            .sum()
    }

    /// First field with a non-neutral pad, if the script ever presses anything.
    pub fn first_nonneutral_field(&self) -> Option<u64> {
        self.holds.iter().find(|h| h.pad != PadState::NEUTRAL).map(|h| h.from_field)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO: &str = r#"
schema = "fn64.corpus-reel.input.v1"
name = "t"
[[hold]]
from_s = 1.0
to_s = 2.0
buttons = ["START", "A"]
[[hold]]
from_s = 3.0
to_s = 3.5
stick = [70, -70]
"#;

    #[test]
    fn windows_are_half_open_in_emulated_fields() {
        let s = InputScript::parse(TWO).unwrap();
        assert_eq!(s.pad_at(59), PadState::NEUTRAL);
        assert_eq!(s.pad_at(60).buttons, 0x9000);
        assert_eq!(s.pad_at(119).buttons, 0x9000);
        assert_eq!(s.pad_at(120), PadState::NEUTRAL);
        assert_eq!(
            s.pad_at(180),
            PadState {
                buttons: 0,
                stick_x: 70,
                stick_y: -70
            }
        );
        assert_eq!(s.nonneutral_fields_within(1800), 60 + 30);
        assert_eq!(s.nonneutral_fields_within(90), 30);
        assert_eq!(s.first_nonneutral_field(), Some(60));
    }

    #[test]
    fn rejects_overlap_unknown_button_and_wrong_schema() {
        let overlap = TWO.replace("from_s = 3.0", "from_s = 1.5");
        assert!(matches!(
            InputScript::parse(&overlap),
            Err(ScriptError::Overlap { .. })
        ));
        let bad = TWO.replace("\"A\"", "\"TURBO\"");
        assert_eq!(
            InputScript::parse(&bad).unwrap_err(),
            ScriptError::UnknownButton("TURBO".into())
        );
        let schema = TWO.replace("input.v1", "input.v9");
        assert!(matches!(
            InputScript::parse(&schema),
            Err(ScriptError::Schema(_))
        ));
        for bad in ["-2.0", "nan", "inf"] {
            let text = TWO.replace("from_s = 1.0", &format!("from_s = {bad}"));
            assert!(matches!(InputScript::parse(&text), Err(ScriptError::BadTime(_))), "{bad}");
        }
        let empty = TWO.replace("to_s = 2.0", "to_s = 1.0");
        assert!(matches!(
            InputScript::parse(&empty),
            Err(ScriptError::EmptyWindow { .. })
        ));
    }

    #[test]
    fn shipped_scripts_parse() {
        for text in [
            include_str!("../input/standard.toml"),
            include_str!("../input/attract.toml"),
        ] {
            InputScript::parse(text).unwrap();
        }
    }
}
