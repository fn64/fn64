//! Clean-room parser for the documented N64 GameShark / Action Replay code
//! dialect into the typed [`MemoryRuleGroup`] IR.
//!
//! # Supported Opcodes (Documented Public Dialect)
//!
//! Each code line is an 8-hex address/opcode word followed by a 4-hex value:
//!
//! - `80xxxxxx 00yy`: 8-bit constant write (`Freeze`, `U8`, KSEG0 RDRAM `0x8000_0000 | xxxxxx`)
//! - `81xxxxxx yyyy`: 16-bit constant write (`Freeze`, `U16`, KSEG0 RDRAM, 2-byte aligned)
//! - `A0xxxxxx 00yy`: 8-bit uncached constant write (`Freeze`, `U8`, KSEG1 RDRAM `0xA000_0000 | xxxxxx`)
//! - `A1xxxxxx yyyy`: 16-bit uncached constant write (`Freeze`, `U16`, KSEG1 RDRAM, 2-byte aligned)
//! - `88` / `89`: KSEG0 byte / halfword writes while the GS button is held
//! - `5000XXYY ZZZZ`: repeat the next constant write XX times, stepping YY bytes and adding ZZZZ
//! - `D0xxxxxx 00yy`: 8-bit equal-to activator (`Eq`, `U8`, KSEG0 RDRAM) guarding the next line
//! - `D1xxxxxx yyyy`: 16-bit equal-to activator (`Eq`, `U16`, KSEG0 RDRAM, 2-byte aligned) guarding the next line
//! - `D2xxxxxx 00yy`: 8-bit not-equal activator (`Ne`, `U8`, KSEG0 RDRAM) guarding the next line
//! - `D3xxxxxx yyyy`: 16-bit not-equal activator (`Ne`, `U16`, KSEG0 RDRAM, 2-byte aligned) guarding the next line
//!
//! Consecutive activators (`D0`/`D1`/`D2`/`D3`) chain into a conjunction
//! ([`MemoryRulePredicate::All`]) guarding the action line that terminates the
//! chain. All other opcodes, malformed lines, misaligned 16-bit
//! addresses, 8-bit values exceeding `0x00FF`, out-of-RDRAM addresses, and
//! dangling activators fail closed before any rule in the group is activated.

use super::{
    MemoryRule, MemoryRuleAction, MemoryRuleError, MemoryRuleEvent, MemoryRuleGroup,
    MemoryRulePredicate, MemoryRuleWidth, RdramRuleAddress, MAX_PREDICATE_LEAVES,
    MAX_RULES_PER_GROUP,
};

const KSEG0_BASE: u32 = 0x8000_0000;
const KSEG1_BASE: u32 = 0xA000_0000;

struct Repeater {
    line: usize,
    count: u8,
    stride: u8,
    increment: u16,
}

impl Repeater {
    fn missing_write(&self) -> MemoryRuleError {
        MemoryRuleError::MalformedCodeLine {
            line: self.line,
            detail: "50 repeater requires a following 80, 81, A0 or A1 write".into(),
        }
    }
}

/// Strip a trailing comment starting with `#`, `//`, `;`, or `--`.
fn strip_comment(raw_line: &str) -> &str {
    let bytes = raw_line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'#' | b';' => return &raw_line[..i],
            b'/' if bytes.get(i + 1) == Some(&b'/') => return &raw_line[..i],
            b'-' if bytes.get(i + 1) == Some(&b'-') => return &raw_line[..i],
            _ => i += 1,
        }
    }
    raw_line
}

/// Parse a documented GameShark / Action Replay code text into a validated
/// [`MemoryRuleGroup`].
///
/// Optional `[label]` header lines attach human-readable labels to subsequent
/// rules; blank lines and `#`/`//`/`;`/`--` comments are ignored.
pub fn parse_gameshark_rules(
    group_id: impl Into<String>,
    label: impl Into<String>,
    source: &str,
) -> Result<MemoryRuleGroup, MemoryRuleError> {
    let mut rules = Vec::new();
    let mut pending_predicates: Vec<(usize, MemoryRulePredicate)> = Vec::new();
    let mut current_label: Option<String> = None;
    let mut repeater: Option<Repeater> = None;
    let mut label_bytes = 0usize;

    for (zero_idx, raw_line) in source.lines().enumerate() {
        let line_no = zero_idx + 1;
        let trimmed = strip_comment(raw_line).trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some(section_label) = rest.strip_suffix(']') {
                if let Some(repeat) = repeater {
                    return Err(repeat.missing_write());
                }
                if let Some((activator_line, _)) = pending_predicates.first() {
                    return Err(MemoryRuleError::DanglingActivator {
                        line: *activator_line,
                    });
                }
                let section_label = section_label.trim();
                current_label = (!section_label.is_empty()).then(|| section_label.to_owned());
                continue;
            }
        }

        let mut parts = trimmed.split_whitespace();
        let Some(addr_tok) = parts.next() else {
            continue;
        };
        let Some(val_tok) = parts.next() else {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: line_no,
                detail: "expected `<8-hex> <4-hex>` pair".to_owned(),
            });
        };
        if parts.next().is_some() {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: line_no,
                detail: "unexpected trailing tokens after `<8-hex> <4-hex>` pair".to_owned(),
            });
        }
        if addr_tok.len() != 8 || !addr_tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: line_no,
                detail: format!("first token `{addr_tok}` must be exactly 8 hexadecimal digits"),
            });
        }
        if val_tok.len() != 4 || !val_tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(MemoryRuleError::MalformedCodeLine {
                line: line_no,
                detail: format!("second token `{val_tok}` must be exactly 4 hexadecimal digits"),
            });
        }

        let raw_word =
            u32::from_str_radix(addr_tok, 16).map_err(|_| MemoryRuleError::MalformedCodeLine {
                line: line_no,
                detail: format!("invalid 32-bit hex word `{addr_tok}`"),
            })?;
        let raw_value =
            u16::from_str_radix(val_tok, 16).map_err(|_| MemoryRuleError::MalformedCodeLine {
                line: line_no,
                detail: format!("invalid 16-bit hex value `{val_tok}`"),
            })?;

        let opcode = (raw_word >> 24) as u8;
        let offset24 = raw_word & 0x00FF_FFFF;

        if let Some(repeat) = &repeater {
            if !matches!(opcode, 0x80 | 0x81 | 0xA0 | 0xA1) {
                return Err(repeat.missing_write());
            }
        }
        let width = if opcode & 1 == 0 {
            MemoryRuleWidth::U8
        } else {
            MemoryRuleWidth::U16
        };
        match opcode {
            0x50 => {
                let [_, reserved, count, stride] = raw_word.to_be_bytes();
                if reserved != 0 || count == 0 {
                    return Err(MemoryRuleError::MalformedCodeLine {
                        line: line_no,
                        detail: "expected 5000XXYY ZZZZ with nonzero repeat count XX".into(),
                    });
                }
                repeater = Some(Repeater {
                    line: line_no,
                    count,
                    stride,
                    increment: raw_value,
                });
            }
            0x80 | 0x81 | 0xA0 | 0xA1 | 0x88 | 0x89 => {
                let repeat = repeater.take().unwrap_or(Repeater {
                    line: line_no,
                    count: 1,
                    stride: 0,
                    increment: 0,
                });
                let count = rules.len() + usize::from(repeat.count);
                if count > MAX_RULES_PER_GROUP {
                    return Err(MemoryRuleError::TooManyRules { count });
                }
                let label = current_label
                    .clone()
                    .unwrap_or_else(|| format!("GameShark line {line_no}"));
                // Bound label amplification independently of the number of rules.
                label_bytes = label_bytes
                    .saturating_add(label.len().saturating_mul(usize::from(repeat.count)));
                if label_bytes > 4 * 1024 * 1024 {
                    return Err(MemoryRuleError::MalformedCodeLine {
                        line: line_no,
                        detail: "expanded rule labels exceed 4 MiB".into(),
                    });
                }
                if matches!(opcode, 0x88 | 0x89) {
                    // Short-circuit before any coherent RDRAM predicate reads.
                    pending_predicates.insert(0, (line_no, MemoryRulePredicate::GsButton));
                }
                let predicate = take_predicate(&mut pending_predicates);
                let base = if matches!(opcode, 0xA0 | 0xA1) {
                    KSEG1_BASE
                } else {
                    KSEG0_BASE
                };
                let mut value = width.validate_value(raw_value)?;
                for i in 0..repeat.count {
                    // A 24-bit offset plus the product of two bytes fits u32.
                    let offset = offset24 + u32::from(i) * u32::from(repeat.stride);
                    let address = RdramRuleAddress::parse(base | offset, width)?;
                    let seq = rules.len() as u64 + 1;
                    rules.push(MemoryRule {
                        rule_id: format!("gs-{seq:04}"),
                        label: label.clone(),
                        enabled: true,
                        sequence_number: seq,
                        event: MemoryRuleEvent::OnViBoundary,
                        address,
                        width,
                        predicate: predicate.clone(),
                        action: MemoryRuleAction::Freeze { value },
                    });
                    value = value.wrapping_add(repeat.increment) & width.max_value();
                }
            }
            0xD0..=0xD3 => {
                if pending_predicates.len() >= MAX_PREDICATE_LEAVES {
                    return Err(MemoryRuleError::PredicateTooLarge {
                        rule_id: format!("gs-{:04}", rules.len() + 1),
                    });
                }
                let address = KSEG0_BASE | offset24;
                let condition = if opcode < 0xD2 {
                    MemoryRulePredicate::eq(address, width, raw_value)?
                } else {
                    MemoryRulePredicate::ne(address, width, raw_value)?
                };
                pending_predicates.push((line_no, condition));
            }
            _ => {
                fn64_runtime::record_unsupported_event(
                    fn64_runtime::UnsupportedSubsystem::Abi,
                    "abi.memory-rules.unsupported-gameshark-opcode",
                    format!(
                        "GameShark/Action Replay opcode 0x{opcode:02X} at line {line_no} is unsupported"
                    ),
                    None,
                    fn64_runtime::UnsupportedDisposition::ReturnedError,
                );
                return Err(MemoryRuleError::UnsupportedOpcode {
                    line: line_no,
                    opcode,
                    raw_address: raw_word,
                });
            }
        }
    }

    if let Some(repeat) = repeater {
        return Err(repeat.missing_write());
    }
    if let Some((activator_line, _)) = pending_predicates.first() {
        return Err(MemoryRuleError::DanglingActivator {
            line: *activator_line,
        });
    }

    MemoryRuleGroup::new(group_id, label, rules)
}

fn take_predicate(pending: &mut Vec<(usize, MemoryRulePredicate)>) -> MemoryRulePredicate {
    if pending.is_empty() {
        MemoryRulePredicate::Always
    } else if pending.len() == 1 {
        pending.pop().unwrap().1
    } else {
        MemoryRulePredicate::All(pending.drain(..).map(|(_, pred)| pred).collect())
    }
}
