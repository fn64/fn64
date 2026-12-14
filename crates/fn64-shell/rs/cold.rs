//! Cold function-lane link. The shell seeds sections 0..3 from the ROM.
//! Only admit a contiguous, identity-mapped resident image without aliases.
use fn64_boot_harness::{parse_boot_context, TvType};
use fn64_cpu_runtime_codegen::cold_shell;
use fn64_discover_core::banks::{BOOT_COPY_ROM_START, BOOT_COPY_SIZE};
use fn64_discover_core::host_bindings::{
    discover_guest_thread_globals, discover_os_create_thread_host_binding,
    extract_flash_handle_vram, host_binding_symbol_to_abi_shim,
    recognize_dynamic_code_generation_host_bindings, DynamicCodeGenerationImage,
    GuestThreadGlobals, HostBindingDiscoveryError, HostBindingSymbol, FLASH_HOST_SYMBOLS,
};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::path::Path;

pub fn generate(rom: &[u8], sha: &str, boot: &[u8], tv: &str) -> String {
    let dir = Path::new("recompiled");
    println!("cargo:rerun-if-changed={}", dir.display());
    println!(
        "cargo:rerun-if-changed={}",
        dir.join(cold_shell::RECEIPT).display()
    );
    let image = cold_shell::verify(dir, sha).unwrap_or_else(|e| panic!("cold shell: {e}"));
    let tv = match tv {
        "ntsc" => TvType::Ntsc,
        "pal" => TvType::Pal,
        "mpal" => TvType::Mpal,
        _ => panic!("cold shell: unknown TV standard {tv}"),
    };
    let context = parse_boot_context(boot, rom, tv)
        .unwrap_or_else(|e| panic!("cold shell: invalid boot data: {e}"));
    let base = image.entrypoint;
    context
        .validate_for_entry(base)
        .expect("cold shell: wrong boot entry");
    let start = BOOT_COPY_ROM_START as usize;
    let ipl3 = rom.get(0x40..start).expect("cold shell: missing IPL3 data");
    assert_eq!(
        context.cic.ipl3_sha256.to_string(),
        format!("{:x}", Sha256::digest(ipl3)),
        "cold shell: wrong-image IPL3 evidence"
    );
    assert_eq!(
        context.region.destination_code, rom[0x3e],
        "cold shell: wrong boot region"
    );
    assert_eq!(
        rom[8..12],
        base.to_be_bytes(),
        "cold shell: wrong-image entry"
    );
    let mut size = 0u32;
    let resident = image
        .sections
        .get(..3)
        .expect("cold shell: missing resident section geometry");
    for &(offset, vram, len) in resident {
        assert!(
            len != 0
                && len.is_multiple_of(4)
                && offset == BOOT_COPY_ROM_START + size
                && base.checked_add(size) == Some(vram),
            "cold shell: required transform or noncontiguous resident image"
        );
        size = size
            .checked_add(len)
            .filter(|n| *n <= BOOT_COPY_SIZE)
            .expect("cold shell: invalid boot copy length");
    }
    let end = base
        .checked_add(size)
        .expect("cold shell: resident overflow");
    assert!(
        base >= 0x8000_0000 && end <= 0x8080_0000,
        "cold shell: resident image outside RDRAM"
    );
    for &(_, vram, len) in &image.sections[3..] {
        let addr = vram & 0x1fff_ffff;
        assert!(
            addr >= end - 0x8000_0000
                || addr
                    .checked_add(len)
                    .is_some_and(|n| n <= base - 0x8000_0000),
            "cold shell: ambiguous resident overlay"
        );
    }
    let bytes = rom
        .get(start..start + size as usize)
        .expect("cold shell: truncated resident image");
    let words: Vec<_> = bytes
        .chunks_exact(4)
        .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
        .collect();
    let thread = discover_os_create_thread_host_binding(&words, base).unwrap_or_else(|e| match e {
        HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. }
            if candidates.is_empty() =>
        {
            panic!("cold shell: missing osCreateThread evidence")
        }
        HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. } => {
            panic!("cold shell: ambiguous osCreateThread evidence: {candidates:x?}")
        }
        other => panic!("cold shell: thread recognition failed: {other:?}"),
    });
    let scan = recognize_dynamic_code_generation_host_bindings(&DynamicCodeGenerationImage {
        va_start: base,
        words: &words,
        already_bound: &[],
    })
    .expect("cold shell: host recognition failed");
    let has_get_thread_pri = scan
        .bindings
        .iter()
        .any(|b| b.symbol == HostBindingSymbol::OsGetThreadPri);
    let has_set_thread_pri = scan
        .bindings
        .iter()
        .any(|b| b.symbol == HostBindingSymbol::OsSetThreadPri);
    let running_thread_global = match discover_guest_thread_globals(&words, base) {
        Ok(GuestThreadGlobals {
            running_thread_vram: vram,
        }) => {
            assert!(
                vram.is_multiple_of(4),
                "cold shell: unaligned running-thread global {vram:#010x}"
            );
            let physical = vram & 0x1fff_ffff;
            assert!(
                (0x8000_0000..0xc000_0000).contains(&vram)
                    && physical.checked_add(4).is_some_and(|end| end <= 0x0080_0000),
                "cold shell: out-of-range running-thread global {vram:#010x}"
            );
            Some(vram)
        }
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { candidates, .. })
            if candidates.is_empty() =>
        {
            assert!(
                !(has_get_thread_pri && has_set_thread_pri),
                "cold shell: thread-priority recognizers disagree"
            );
            None
        }
        Err(HostBindingDiscoveryError::NonUniqueSemanticMatch { symbol, candidates }) => {
            panic!(
                "cold shell: ambiguous {symbol:?} evidence for running-thread global: {candidates:x?}"
            );
        }
        Err(HostBindingDiscoveryError::InconsistentRunningThreadGlobals {
            get_thread_pri,
            set_thread_pri,
        }) => {
            panic!(
                "cold shell: conflicting running-thread globals: osGetThreadPri={get_thread_pri:#010x}, osSetThreadPri={set_thread_pri:#010x}"
            );
        }
        Err(HostBindingDiscoveryError::ProbeFailed { symbol, detail }) => {
            panic!("cold shell: running-thread global proof failed for {symbol:?}: {detail}");
        }
        Err(other) => {
            panic!("cold shell: running-thread global discovery failed: {other:?}");
        }
    };
    assert!(
        scan.ambiguities.is_empty() && scan.conflicts.is_empty(),
        "cold shell: ambiguous host evidence: {:?} {:?}",
        scan.ambiguities,
        scan.conflicts
    );
    if running_thread_global.is_some() {
        assert!(
            has_get_thread_pri && has_set_thread_pri,
            "cold shell: thread-priority recognizers disagree"
        );
    }
    assert!(
        scan.bindings
            .iter()
            .any(|b| (b.symbol, b.vram) == (thread.symbol, thread.vram)),
        "cold shell: thread recognizers disagree"
    );

    for target in image.required_targets {
        assert!(
            scan.bindings.iter().any(|b| b.vram == target),
            "cold shell: missing host evidence for omitted function {target:#010x}"
        );
    }
    let discovered_flash_ram = scan
        .bindings
        .iter()
        .any(|b| FLASH_HOST_SYMBOLS.contains(&b.symbol));
    let discovered_flash_handle_vram = scan
        .bindings
        .iter()
        .find(|b| b.symbol == HostBindingSymbol::OsFlashInit)
        .and_then(|b| extract_flash_handle_vram(&words, base, b.vram));
    let mut source = String::from(
        "use fn64_abi::recompiled::{abi_host_shim_callable, AbiHostShimV1};\n\
        pub fn recompiled_or_host_lookup(vram: u32) -> Option<fn64_cpu_runtime::RecompFunc> {\n\
        let shim = match vram {\n",
    );
    for binding in scan.bindings {
        let shim =
            host_binding_symbol_to_abi_shim(binding.symbol).expect("cold shell: missing ABI shim");
        writeln!(source, "{:#010x} => AbiHostShimV1::{shim:?},", binding.vram).unwrap();
    }
    source.push_str("_ => return None,\n};\nSome(abi_host_shim_callable(shim))\n}\n");
    let global_expr = match running_thread_global {
        Some(vram) => format!("Some(VerifiedRunningThreadGlobal({vram:#010x}))"),
        None => String::from("None"),
    };
    let flash_handle_expr = match discovered_flash_handle_vram {
        Some(vram) => format!("Some({vram:#010x})"),
        None => String::from("None"),
    };
    writeln!(
        source,
        "#[allow(dead_code)]\n\
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]\n\
        pub struct VerifiedRunningThreadGlobal(u32);\n\
        \n\
        impl VerifiedRunningThreadGlobal {{\n\
            #[allow(dead_code)]\n\
            pub const fn vram(self) -> u32 {{\n\
                self.0\n\
            }}\n\
        }}\n\
        \n\
        #[allow(dead_code)]\n\
        pub const GUEST_RUNNING_THREAD_GLOBAL: Option<VerifiedRunningThreadGlobal> = {global_expr};\n\
        #[allow(dead_code)]\n\
        pub const DISCOVERED_FLASH_RAM: bool = {discovered_flash_ram};\n\
        #[allow(dead_code)]\n\
        pub const DISCOVERED_FLASH_HANDLE_VRAM: Option<u32> = {flash_handle_expr};"
    )
    .unwrap();
    source
}
