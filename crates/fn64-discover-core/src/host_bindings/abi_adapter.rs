//! In-tree adapter connecting `fn64-discover-core`'s structural dynamic
//! host-binding recognizer to `fn64-abi`'s `DynamicHostBindingRecognizerV1`
//! runtime seam (feature `dynamic-host-binding-adapter`).
//!
//! Keeps symbol conversion exhaustive (zero silent drops), escalates any
//! address conflict loudly as an error, and maps primary routine-body spans,
//! auxiliary inspected spans, and anchor binding dependencies directly into
//! `DynamicHostBindingProposalV1`.

use fn64_abi::recompiled::{
    AbiHostShimV1, DynamicHostBindingAmbiguityV1, DynamicHostBindingProposalV1,
    DynamicHostBindingRecognizerV1, DynamicHostBindingScanInputV1, DynamicHostBindingScanOutcomeV1,
};

use super::{
    recognize_dynamic_code_generation_host_bindings, DynamicCodeGenerationImage, HostBinding,
    HostBindingSymbol,
};

/// Exhaustively convert a [`HostBindingSymbol`] into its corresponding
/// [`AbiHostShimV1`].
///
/// Only [`HostBindingSymbol::OsDriveRomInit`] has no runtime ABI host shim
/// (it identifies a 64DD guard word for static discovery rather than a shimmed
/// libultra entry).
pub const fn host_binding_symbol_to_abi_shim(symbol: HostBindingSymbol) -> Option<AbiHostShimV1> {
    match symbol {
        HostBindingSymbol::OsCreateMesgQueue => Some(AbiHostShimV1::OsCreateMesgQueue),
        HostBindingSymbol::OsCreateThread => Some(AbiHostShimV1::OsCreateThread),
        HostBindingSymbol::OsDriveRomInit => None,
        HostBindingSymbol::OsEPiStartDma => Some(AbiHostShimV1::OsEPiStartDma),
        HostBindingSymbol::OsPiStartDma => Some(AbiHostShimV1::OsPiStartDma),
        HostBindingSymbol::OsGetThreadPri => Some(AbiHostShimV1::OsGetThreadPri),
        HostBindingSymbol::OsRecvMesg => Some(AbiHostShimV1::OsRecvMesg),
        HostBindingSymbol::OsSendMesg => Some(AbiHostShimV1::OsSendMesg),
        HostBindingSymbol::OsSetEventMesg => Some(AbiHostShimV1::OsSetEventMesg),
        HostBindingSymbol::OsSiDeviceBusy => Some(AbiHostShimV1::OsSiDeviceBusy),
        HostBindingSymbol::OsSetThreadPri => Some(AbiHostShimV1::OsSetThreadPri),
        HostBindingSymbol::OsSetTimer => Some(AbiHostShimV1::OsSetTimer),
        HostBindingSymbol::OsSpTaskLoad => Some(AbiHostShimV1::OsSpTaskLoad),
        HostBindingSymbol::OsSpTaskStartGo => Some(AbiHostShimV1::OsSpTaskStartGo),
        HostBindingSymbol::OsSpTaskYield => Some(AbiHostShimV1::OsSpTaskYield),
        HostBindingSymbol::OsSpTaskYielded => Some(AbiHostShimV1::OsSpTaskYielded),
        HostBindingSymbol::OsStartThread => Some(AbiHostShimV1::OsStartThread),
        HostBindingSymbol::OsStopThread => Some(AbiHostShimV1::OsStopThread),
        HostBindingSymbol::OsEPiWriteIo => Some(AbiHostShimV1::OsEPiWriteIo),
        HostBindingSymbol::OsEPiReadIo => Some(AbiHostShimV1::OsEPiReadIo),
        HostBindingSymbol::OsFlashInit => Some(AbiHostShimV1::OsFlashInit),
        HostBindingSymbol::OsFlashReadId => Some(AbiHostShimV1::OsFlashReadId),
        HostBindingSymbol::OsFlashReadStatus => Some(AbiHostShimV1::OsFlashReadStatus),
        HostBindingSymbol::OsFlashClearStatus => Some(AbiHostShimV1::OsFlashClearStatus),
        HostBindingSymbol::OsFlashAllErase => Some(AbiHostShimV1::OsFlashAllErase),
        HostBindingSymbol::OsFlashSectorErase => Some(AbiHostShimV1::OsFlashSectorErase),
        HostBindingSymbol::OsFlashWriteBuffer => Some(AbiHostShimV1::OsFlashWriteBuffer),
        HostBindingSymbol::OsFlashWriteArray => Some(AbiHostShimV1::OsFlashWriteArray),
        HostBindingSymbol::OsFlashReadArray => Some(AbiHostShimV1::OsFlashReadArray),
        HostBindingSymbol::OsStopTimer => Some(AbiHostShimV1::OsStopTimer),
    }
}

/// Exhaustively convert an [`AbiHostShimV1`] into its [`HostBindingSymbol`].
pub const fn abi_shim_to_host_binding_symbol(shim: AbiHostShimV1) -> HostBindingSymbol {
    match shim {
        AbiHostShimV1::OsCreateMesgQueue => HostBindingSymbol::OsCreateMesgQueue,
        AbiHostShimV1::OsCreateThread => HostBindingSymbol::OsCreateThread,
        AbiHostShimV1::OsEPiStartDma => HostBindingSymbol::OsEPiStartDma,
        AbiHostShimV1::OsPiStartDma => HostBindingSymbol::OsPiStartDma,
        AbiHostShimV1::OsGetThreadPri => HostBindingSymbol::OsGetThreadPri,
        AbiHostShimV1::OsRecvMesg => HostBindingSymbol::OsRecvMesg,
        AbiHostShimV1::OsSendMesg => HostBindingSymbol::OsSendMesg,
        AbiHostShimV1::OsSetEventMesg => HostBindingSymbol::OsSetEventMesg,
        AbiHostShimV1::OsSiDeviceBusy => HostBindingSymbol::OsSiDeviceBusy,
        AbiHostShimV1::OsSetThreadPri => HostBindingSymbol::OsSetThreadPri,
        AbiHostShimV1::OsSetTimer => HostBindingSymbol::OsSetTimer,
        AbiHostShimV1::OsSpTaskLoad => HostBindingSymbol::OsSpTaskLoad,
        AbiHostShimV1::OsSpTaskStartGo => HostBindingSymbol::OsSpTaskStartGo,
        AbiHostShimV1::OsSpTaskYield => HostBindingSymbol::OsSpTaskYield,
        AbiHostShimV1::OsSpTaskYielded => HostBindingSymbol::OsSpTaskYielded,
        AbiHostShimV1::OsStartThread => HostBindingSymbol::OsStartThread,
        AbiHostShimV1::OsStopThread => HostBindingSymbol::OsStopThread,
        AbiHostShimV1::OsEPiWriteIo => HostBindingSymbol::OsEPiWriteIo,
        AbiHostShimV1::OsEPiReadIo => HostBindingSymbol::OsEPiReadIo,
        AbiHostShimV1::OsFlashInit => HostBindingSymbol::OsFlashInit,
        AbiHostShimV1::OsFlashReadId => HostBindingSymbol::OsFlashReadId,
        AbiHostShimV1::OsFlashReadStatus => HostBindingSymbol::OsFlashReadStatus,
        AbiHostShimV1::OsFlashClearStatus => HostBindingSymbol::OsFlashClearStatus,
        AbiHostShimV1::OsFlashAllErase => HostBindingSymbol::OsFlashAllErase,
        AbiHostShimV1::OsFlashSectorErase => HostBindingSymbol::OsFlashSectorErase,
        AbiHostShimV1::OsFlashWriteBuffer => HostBindingSymbol::OsFlashWriteBuffer,
        AbiHostShimV1::OsFlashWriteArray => HostBindingSymbol::OsFlashWriteArray,
        AbiHostShimV1::OsFlashReadArray => HostBindingSymbol::OsFlashReadArray,
        AbiHostShimV1::OsStopTimer => HostBindingSymbol::OsStopTimer,
    }
}

/// Physical address of `vram` inside the scanned generation, which the
/// runtime maps linearly from `va_start` to `physical_start`.
fn scan_physical(input: &DynamicHostBindingScanInputV1<'_>, vram: u32) -> Result<u32, String> {
    vram.checked_sub(input.va_start)
        .and_then(|offset| input.physical_start.checked_add(offset))
        .filter(|&physical| physical < input.physical_end)
        .ok_or_else(|| {
            format!(
                "{vram:#010x} lies outside the scanned generation at {:#010x}",
                input.va_start
            )
        })
}

/// Install [`DiscoverDynamicHostBindingRecognizer`] on the live dynamic-mapped
/// program, so libultra a title installs after boot is host-bound before it
/// first runs. Call after booting thread 0 and before guest execution.
pub fn install_discover_dynamic_host_binding_recognizer() {
    fn64_abi::recompiled::install_dynamic_host_binding_recognizer_v1(Box::new(
        DiscoverDynamicHostBindingRecognizer,
    ));
}

/// Canonical `fn64-discover-core` implementation of
/// [`DynamicHostBindingRecognizerV1`].
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscoverDynamicHostBindingRecognizer;

impl DynamicHostBindingRecognizerV1 for DiscoverDynamicHostBindingRecognizer {
    fn recognizer_id(&self) -> &'static str {
        "fn64.discover-core.dynamic-host-bindings.v1"
    }

    fn recognize(
        &self,
        input: &DynamicHostBindingScanInputV1<'_>,
    ) -> Result<DynamicHostBindingScanOutcomeV1, String> {
        let already_bound: Vec<HostBinding> = input
            .active_bindings
            .iter()
            .map(|binding| HostBinding {
                symbol: abi_shim_to_host_binding_symbol(binding.shim),
                vram: binding.target_pc,
            })
            .collect();
        let recognition =
            recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
                va_start: input.va_start,
                words: input.words,
                already_bound: &already_bound,
            })
            .map_err(|error| format!("dynamic host-binding discovery error: {error:?}"))?;

        if !recognition.conflicts.is_empty() {
            return Err(format!(
                "dynamic host-binding address conflicts detected: {:?}",
                recognition.conflicts
            ));
        }

        let mut proposals = Vec::with_capacity(recognition.bindings.len());
        for binding in recognition.bindings {
            let shim = host_binding_symbol_to_abi_shim(binding.symbol).ok_or_else(|| {
                format!(
                    "dynamic host-binding recognizer produced unmapped symbol {:?} at {:#010x}",
                    binding.symbol, binding.vram
                )
            })?;
            let pa_start = scan_physical(input, binding.vram)?;
            let byte_len = binding
                .backing_words
                .checked_mul(4)
                .ok_or_else(|| format!("backing word length overflow for {:?}", binding.symbol))?;
            let pa_end = pa_start
                .checked_add(byte_len)
                .ok_or_else(|| format!("backing physical end overflow for {:?}", binding.symbol))?;

            let mut auxiliary_backing_ranges = Vec::with_capacity(binding.auxiliary_backing.len());
            for aux in binding.auxiliary_backing {
                let aux_start = scan_physical(input, aux.vram)?;
                let aux_len = aux.words.checked_mul(4).ok_or_else(|| {
                    format!(
                        "auxiliary backing word length overflow for {:?}",
                        binding.symbol
                    )
                })?;
                let aux_end = aux_start.checked_add(aux_len).ok_or_else(|| {
                    format!(
                        "auxiliary backing physical end overflow for {:?}",
                        binding.symbol
                    )
                })?;
                auxiliary_backing_ranges.push((aux_start, aux_end));
            }

            proposals.push(DynamicHostBindingProposalV1 {
                target_pc: binding.vram,
                shim,
                backing_physical_start: pa_start,
                backing_physical_end: pa_end,
                auxiliary_backing_ranges,
                depends_on_targets: binding.depends_on_bindings,
            });
        }

        let mut ambiguities = Vec::with_capacity(recognition.ambiguities.len());
        for ambiguity in recognition.ambiguities {
            let shim = host_binding_symbol_to_abi_shim(ambiguity.symbol).ok_or_else(|| {
                format!(
                    "dynamic host-binding recognizer produced unmapped ambiguity symbol {:?}",
                    ambiguity.symbol
                )
            })?;
            ambiguities.push(DynamicHostBindingAmbiguityV1 {
                shim,
                candidates: ambiguity.candidates,
            });
        }

        Ok(DynamicHostBindingScanOutcomeV1 {
            proposals,
            ambiguities,
            running_thread_global: recognition.running_thread_global,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_abi::recompiled::AbiHostShimBindingV1;

    #[test]
    fn exhaustive_symbol_shim_round_trip() {
        let all_symbols = [
            HostBindingSymbol::OsCreateMesgQueue,
            HostBindingSymbol::OsCreateThread,
            HostBindingSymbol::OsDriveRomInit,
            HostBindingSymbol::OsEPiStartDma,
            HostBindingSymbol::OsPiStartDma,
            HostBindingSymbol::OsGetThreadPri,
            HostBindingSymbol::OsRecvMesg,
            HostBindingSymbol::OsSendMesg,
            HostBindingSymbol::OsSetEventMesg,
            HostBindingSymbol::OsSiDeviceBusy,
            HostBindingSymbol::OsSetThreadPri,
            HostBindingSymbol::OsSetTimer,
            HostBindingSymbol::OsSpTaskLoad,
            HostBindingSymbol::OsSpTaskStartGo,
            HostBindingSymbol::OsSpTaskYield,
            HostBindingSymbol::OsSpTaskYielded,
            HostBindingSymbol::OsStartThread,
            HostBindingSymbol::OsStopThread,
            HostBindingSymbol::OsStopTimer,
            HostBindingSymbol::OsEPiWriteIo,
            HostBindingSymbol::OsEPiReadIo,
            HostBindingSymbol::OsFlashInit,
            HostBindingSymbol::OsFlashReadId,
            HostBindingSymbol::OsFlashReadStatus,
            HostBindingSymbol::OsFlashClearStatus,
            HostBindingSymbol::OsFlashAllErase,
            HostBindingSymbol::OsFlashSectorErase,
            HostBindingSymbol::OsFlashWriteBuffer,
            HostBindingSymbol::OsFlashWriteArray,
            HostBindingSymbol::OsFlashReadArray,
        ];
        for symbol in all_symbols {
            match host_binding_symbol_to_abi_shim(symbol) {
                Some(shim) => assert_eq!(abi_shim_to_host_binding_symbol(shim), symbol),
                None => assert_eq!(symbol, HostBindingSymbol::OsDriveRomInit),
            }
        }
    }

    #[test]
    fn adapter_escalates_conflicts_loudly_and_preserves_trimmed_spans_and_ambiguities() {
        let jal = |target: u32| (3 << 26) | ((target >> 2) & 0x03ff_ffff);
        // Minimal synthetic `osSpTaskYielded` (19 words).
        let yielded = [
            0x27bd_ffe8,
            0xafb0_0010,
            0xafbf_0014,
            jal(0x8000_3600),
            0x0080_8021,
            0x0002_2202,
            0x3042_0080,
            0x1040_0006,
            0x3084_0001,
            0x8e02_0004,
            0x2403_fffd,
            0x0044_1025,
            0x0043_1024,
            0xae02_0004,
            0x0080_1021,
            0x8fbf_0014,
            0x8fb0_0010,
            0x03e0_0008,
            0x27bd_0018,
        ];
        let mut words = vec![0u32; 96];
        words[4..4 + yielded.len()].copy_from_slice(&yielded);
        let recognizer = DiscoverDynamicHostBindingRecognizer;

        // Clean recognition produces exact trimmed physical backing span.
        let ok = recognizer
            .recognize(&DynamicHostBindingScanInputV1 {
                physical_start: 0x0002_0000,
                physical_end: 0x0002_0000 + (words.len() as u32) * 4,
                va_start: 0x8002_0000,
                words: &words,
                active_bindings: &[],
            })
            .unwrap();
        assert!(ok.ambiguities.is_empty());
        assert_eq!(
            ok.proposals,
            vec![DynamicHostBindingProposalV1 {
                target_pc: 0x8002_0010,
                shim: AbiHostShimV1::OsSpTaskYielded,
                backing_physical_start: 0x0002_0010,
                backing_physical_end: 0x0002_0010 + (yielded.len() as u32) * 4,
                auxiliary_backing_ranges: Vec::new(),
                depends_on_targets: Vec::new(),
            }]
        );

        // Conflicting active binding at 0x8002_0010 must return `Err`, never drop silently.
        let conflict = recognizer.recognize(&DynamicHostBindingScanInputV1 {
            physical_start: 0x0002_0000,
            physical_end: 0x0002_0000 + (words.len() as u32) * 4,
            va_start: 0x8002_0000,
            words: &words,
            active_bindings: &[AbiHostShimBindingV1 {
                target_pc: 0x8002_0010,
                shim: AbiHostShimV1::OsGetThreadPri,
            }],
        });
        assert!(
            conflict.is_err(),
            "conflicting address claim must escalate loudly as Err"
        );

        // Duplicate routine produces explicit ambiguity without proposals.
        words[48..48 + yielded.len()].copy_from_slice(&yielded);
        let ambiguous = recognizer
            .recognize(&DynamicHostBindingScanInputV1 {
                physical_start: 0x0002_0000,
                physical_end: 0x0002_0000 + (words.len() as u32) * 4,
                va_start: 0x8002_0000,
                words: &words,
                active_bindings: &[],
            })
            .unwrap();
        assert!(ambiguous.proposals.is_empty());
        assert_eq!(
            ambiguous.ambiguities,
            vec![DynamicHostBindingAmbiguityV1 {
                shim: AbiHostShimV1::OsSpTaskYielded,
                candidates: vec![0x8002_0010, 0x8002_00c0],
            }]
        );
    }

    #[test]
    fn adapter_forwards_auxiliary_backing_and_cross_generation_dependencies() {
        let jal = |target: u32| (3 << 26) | ((target >> 2) & 0x03ff_ffff);
        let base = 0x8002_0000u32;
        let epi_write = 0x8000_4000u32;
        let epi_read = 0x8000_4100u32;
        let clear_status = [
            0x27bd_ffe8,
            0xafbf_0014,
            0x3c06_d200,
            jal(epi_write),
            0x0000_0000,
            jal(epi_write),
            0x0000_0000,
            0x8fbf_0014,
            0x03e0_0008,
            0x27bd_0018,
        ];
        let mut words = vec![0u32; 64];
        words[8..8 + clear_status.len()].copy_from_slice(&clear_status);

        let recognizer = DiscoverDynamicHostBindingRecognizer;
        let outcome = recognizer
            .recognize(&DynamicHostBindingScanInputV1 {
                physical_start: 0x0002_0000,
                physical_end: 0x0002_0000 + (words.len() as u32) * 4,
                va_start: base,
                words: &words,
                active_bindings: &[
                    AbiHostShimBindingV1 {
                        target_pc: epi_write,
                        shim: AbiHostShimV1::OsEPiWriteIo,
                    },
                    AbiHostShimBindingV1 {
                        target_pc: epi_read,
                        shim: AbiHostShimV1::OsEPiReadIo,
                    },
                ],
            })
            .unwrap();
        assert!(outcome.ambiguities.is_empty());
        assert_eq!(
            outcome.proposals,
            vec![DynamicHostBindingProposalV1 {
                target_pc: base + 32,
                shim: AbiHostShimV1::OsFlashClearStatus,
                backing_physical_start: 0x0002_0020,
                backing_physical_end: 0x0002_0020 + (clear_status.len() as u32) * 4,
                auxiliary_backing_ranges: Vec::new(),
                depends_on_targets: vec![epi_write, epi_read],
            }]
        );
    }
}
