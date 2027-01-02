//! Versioned machine payload decoder and step-by-step migrator (Spec R4 §5.2).
//!
//! Rules enforced here and checked by `scripts/check-save-format.py`:
//! - Each format decodes at its own version, validates, upgrades one step at a
//!   time, and validates after each step.
//! - Upgrade functions are pure (`fn upgrade_N_to_N1(old: vN::Machine) -> Result<vN1::Machine, UpgradeError>`):
//!   no I/O, no session access, no `Default::default()`, and no `..` field elision.
//! - Every newly introduced field receives an explicit default value with a
//!   one-line justification comment.

use crate::codec::{WireDecodeError, WireReader};
use crate::v26::{self, ValidationError, FORMAT_VERSION as V26_FORMAT, MACHINE_MAGIC};
use crate::MACHINE_FORMAT;

/// Decoded machine payload at any supported released/current version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnyMachine {
    V26(Box<v26::Machine>),
}

impl AnyMachine {
    pub const fn format_version(&self) -> u32 {
        match self {
            Self::V26(_) => V26_FORMAT,
        }
    }
}

/// Error decoding or validating a machine payload prior to migration.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MachineDecodeError {
    #[error("made with a newer fn64 (machine format {found}; this build supports up to {supported}). Update fn64 to load it.")]
    NewerFormat { found: u32, supported: u32 },
    #[error("unsupported legacy machine format {found} (first released format is {first_released})")]
    UnsupportedLegacyFormat { found: u32, first_released: u32 },
    #[error("wire decode error: {0}")]
    Wire(#[from] WireDecodeError),
    #[error("machine validation failed: {0}")]
    Validation(#[from] ValidationError),
}

/// Error during a pure format upgrade step.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UpgradeError {
    #[error("pre-upgrade validation failed at format {format}: {source}")]
    InputInvalid {
        format: u32,
        #[source]
        source: ValidationError,
    },
    #[error("post-upgrade validation failed at format {format}: {source}")]
    OutputInvalid {
        format: u32,
        #[source]
        source: ValidationError,
    },
}

/// Inspect the 12-byte machine header (`FN64MACH` + `u32le` format version)
/// without decoding the body.
pub fn peek_machine_format(bytes: &[u8]) -> Result<u32, WireDecodeError> {
    let mut reader = WireReader::new(bytes);
    let magic = reader.take_array::<8>("machine magic")?;
    if magic != MACHINE_MAGIC {
        return Err(WireDecodeError::InvalidMagic);
    }
    reader.read_u32("machine format")
}

/// Decode a `machine.bin` payload at its own version and validate it.
pub fn decode_any_machine(bytes: &[u8]) -> Result<AnyMachine, MachineDecodeError> {
    let found = peek_machine_format(bytes)?;
    if found > MACHINE_FORMAT {
        return Err(MachineDecodeError::NewerFormat {
            found,
            supported: MACHINE_FORMAT,
        });
    }
    if found < V26_FORMAT {
        return Err(MachineDecodeError::UnsupportedLegacyFormat {
            found,
            first_released: V26_FORMAT,
        });
    }
    match found {
        V26_FORMAT => {
            let machine = v26::Machine::decode_payload(bytes)?;
            machine.validate()?;
            Ok(AnyMachine::V26(Box::new(machine)))
        }
        other => Err(MachineDecodeError::NewerFormat {
            found: other,
            supported: MACHINE_FORMAT,
        }),
    }
}

/// Upgrade any supported `AnyMachine` step-by-step to the current format (`v26::Machine`),
/// validating before and after every step.
pub fn upgrade_to_current(any: AnyMachine) -> Result<v26::Machine, UpgradeError> {
    match any {
        AnyMachine::V26(machine) => {
            machine.validate().map_err(|source| UpgradeError::InputInvalid {
                format: V26_FORMAT,
                source,
            })?;
            Ok(*machine)
        }
    }
}

/// Decode, validate, and upgrade `machine.bin` to the current format in one call.
pub fn decode_and_upgrade(bytes: &[u8]) -> Result<v26::Machine, Box<dyn std::error::Error + Send + Sync>> {
    let any = decode_any_machine(bytes)?;
    let current = upgrade_to_current(any)?;
    Ok(current)
}

// ---------------------------------------------------------------------------
// Synthetic test-only v27 upgrade proof (Spec R4 §5.2 & §7 item 6)
// Compiled ONLY under `#[cfg(test)]`: adds a field, removes a field, and
// changes the meaning of a field without using `Default::default()` or `..`.
// ---------------------------------------------------------------------------
#[cfg(test)]
pub(crate) mod synthetic_v27_test {
    use super::*;
    use crate::codec::{WireCodec, WireWriter};
    use crate::wire_struct;

    pub const FORMAT_V27_TEST: u32 = 27;
    pub const SYNTHETIC_AI_EPOCH_DEFAULT: u64 = 1;

    /// Test-only v27 residual section demonstrating:
    /// - Added field: `ai_timing_epoch: u64` (explicit default = 1)
    /// - Removed field: `ai_next_buffer_bug_flag` (retired)
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ResidualV27Test {
        pub cpu_context_count: u32,
        pub cpu_context_compare: u32,
        pub ai_timing_epoch: u64,
        pub rcp_interrupt_mask: u8,
        pub next_event_sequence: u64,
    }

    wire_struct!(ResidualV27Test {
        cpu_context_count: u32,
        cpu_context_compare: u32,
        ai_timing_epoch: u64 ["added_in_v27_test; unit=epoch"],
        rcp_interrupt_mask: u8 ["range=0..=0x3f"],
        next_event_sequence: u64,
    });

    /// Test-only v27 machine projection demonstrating:
    /// - Added field (`residual.ai_timing_epoch`)
    /// - Removed field (`ai_next_buffer_bug_flag` dropped)
    /// - Meaning change (`cpu.cop0_random_phase` raw counter -> `random_slot: u8` in `wired..=31`)
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct MachineV27Test {
        pub timing: v26::TimingSection,
        pub pc: u32,
        pub cop0_wired: u32,
        /// Semantic change: reduced from raw u32 counter `cop0_random_phase` into
        /// architectural TLB random slot `wired + (phase % (32 - wired))`.
        pub random_slot: u8,
        pub clocks: v26::ClocksSection,
        pub residual: ResidualV27Test,
    }

    wire_struct!(MachineV27Test {
        timing: v26::TimingSection,
        pc: u32,
        cop0_wired: u32 ["range=0..=31"],
        random_slot: u8 ["range=cop0_wired..=31"],
        clocks: v26::ClocksSection,
        residual: ResidualV27Test,
    });

    impl MachineV27Test {
        pub fn encode_payload(&self) -> Vec<u8> {
            let mut w = WireWriter::new();
            w.write_raw(&MACHINE_MAGIC);
            w.write_u32(FORMAT_V27_TEST);
            self.encode(&mut w);
            w.into_bytes()
        }

        pub fn validate(&self) -> Result<(), ValidationError> {
            if self.cop0_wired >= 32 {
                return Err(ValidationError::Range {
                    field: "cop0_wired",
                    value: u64::from(self.cop0_wired),
                    reason: "must be in 0..=31",
                });
            }
            if u32::from(self.random_slot) < self.cop0_wired || self.random_slot >= 32 {
                return Err(ValidationError::Range {
                    field: "random_slot",
                    value: u64::from(self.random_slot),
                    reason: "must be in cop0_wired..=31",
                });
            }
            if self.residual.ai_timing_epoch == 0 {
                return Err(ValidationError::Range {
                    field: "residual.ai_timing_epoch",
                    value: 0,
                    reason: "epoch counter starts at 1",
                });
            }
            if self.residual.rcp_interrupt_mask & !0x3F != 0 {
                return Err(ValidationError::Range {
                    field: "residual.rcp_interrupt_mask",
                    value: u64::from(self.residual.rcp_interrupt_mask),
                    reason: "only 6 bits valid",
                });
            }
            Ok(())
        }
    }

    /// Pure step-by-step upgrade function: no I/O, no session access, no
    /// `Default::default()`, no `..`. Every field is explicitly moved or initialized.
    pub fn upgrade_26_to_27_test(old: v26::Machine) -> Result<MachineV27Test, UpgradeError> {
        old.validate().map_err(|source| UpgradeError::InputInvalid {
            format: V26_FORMAT,
            source,
        })?;

        let v26::Machine {
            timing,
            cpu,
            clocks,
            rcp: _retired_rcp_in_projection,
            rsp: _retired_rsp_in_projection,
            rdp: _retired_rdp_in_projection,
            cart: _retired_cart_in_projection,
            ports: _retired_ports_in_projection,
            rdram: _retired_rdram_in_projection,
            hidden: _retired_hidden_in_projection,
            residual,
        } = old;

        // Meaning change: convert raw v26 counter `cop0_random_phase` into an
        // explicit architectural TLB random slot bounded to `[cop0_wired, 31]`.
        let span = 32 - cpu.cop0_wired;
        let random_slot = (cpu.cop0_wired + (cpu.cop0_random_phase % span)) as u8;

        // Explicitly drop retired field `ai_next_buffer_bug_flag` and initialize
        // new field `ai_timing_epoch` to 1 (first generation after AI timing split).
        let _removed_ai_bug_flag: bool = residual.ai_next_buffer_bug_flag;
        let upgraded = MachineV27Test {
            timing,
            pc: cpu.pc,
            cop0_wired: cpu.cop0_wired,
            random_slot,
            clocks,
            residual: ResidualV27Test {
                cpu_context_count: residual.cpu_context_count,
                cpu_context_compare: residual.cpu_context_compare,
                // Explicit default: epoch 1 marks pre-v27 timelines upgraded cleanly.
                ai_timing_epoch: SYNTHETIC_AI_EPOCH_DEFAULT,
                rcp_interrupt_mask: residual.rcp_interrupt_mask,
                next_event_sequence: residual.next_event_sequence,
            },
        };

        upgraded
            .validate()
            .map_err(|source| UpgradeError::OutputInvalid {
                format: FORMAT_V27_TEST,
                source,
            })?;
        Ok(upgraded)
    }

    #[test]
    fn synthetic_v26_to_v27_upgrade_checks_added_removed_and_meaning_changed_fields() {
        let mut old = v26::Machine::minimal_valid();
        old.cpu.pc = 0x8000_4320;
        old.cpu.cop0_wired = 6;
        // span = 32 - 6 = 26; 35 % 26 = 9; expected random_slot = 6 + 9 = 15.
        old.cpu.cop0_random_phase = 35;
        old.residual.ai_next_buffer_bug_flag = true;
        old.residual.cpu_context_count = 999;
        old.residual.cpu_context_compare = 2000;
        old.residual.rcp_interrupt_mask = 0x15;

        let decoded = decode_and_upgrade(&old.encode_payload()).expect("read older payload");
        let upgraded = upgrade_26_to_27_test(decoded).expect("valid v26 upgrades cleanly");
        assert_eq!(upgraded.pc, 0x8000_4320);
        assert_eq!(upgraded.cop0_wired, 6);
        assert_eq!(upgraded.random_slot, 15, "meaning-changed random_slot");
        assert_eq!(
            upgraded.residual.ai_timing_epoch, SYNTHETIC_AI_EPOCH_DEFAULT,
            "added field must carry explicit default"
        );
        assert_eq!(upgraded.residual.cpu_context_count, 999);
        assert_eq!(upgraded.residual.cpu_context_compare, 2000);
        assert_eq!(upgraded.residual.rcp_interrupt_mask, 0x15);

        // Encoded v27 payload is cleanly refused by the current v26 reader as NewerFormat.
        let v27_bytes = upgraded.encode_payload();
        let mut reader = WireReader::new(&v27_bytes[MACHINE_MAGIC.len() + 4..]);
        let decoded = MachineV27Test::decode(&mut reader).expect("read upgraded payload");
        reader.finish().expect("all fields consumed");
        decoded.validate().expect("valid new machine");
        assert_eq!(decoded, upgraded);
        assert_eq!(
            decode_any_machine(&v27_bytes),
            Err(MachineDecodeError::NewerFormat {
                found: FORMAT_V27_TEST,
                supported: V26_FORMAT,
            })
        );

        // Invalid input fails pre-upgrade validation before transformation.
        let mut bad = old;
        bad.cpu.cop0_wired = 32;
        assert!(matches!(
            upgrade_26_to_27_test(bad),
            Err(UpgradeError::InputInvalid { format: 26, .. })
        ));
    }
}
