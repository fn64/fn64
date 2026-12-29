//! Build with scripts/build-aot-gate.sh and its --k10 variant. Set
//! FN64_ELF_BUILDER, FN64_ELF_K10 and FN64_ELF_K10_ARTIFACTS to the resulting
//! executables and K10 JSONL file. The two processes have independent ABI state.

#[path = "support/compressed.rs"]
mod compressed;
#[path = "support/elf_rom.rs"]
mod elf_rom;

use std::process::Command;

fn run(command: &mut Command) -> String {
    let output = command
        .env_remove("FN64_BOOT_CAPTURE_RECEIPT")
        .env("FN64_NO_AUDIO", "1")
        .output()
        .expect("launch executable");
    assert!(output.status.success(), "{command:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "requires the stamped discovery builder and standalone K10 build records"]
fn elf_aot_matches_dynamic_rdram_and_cpu_at_every_field() {
    let builder = std::env::var_os("FN64_ELF_BUILDER").expect("FN64_ELF_BUILDER");
    let artifacts = std::env::var_os("FN64_ELF_K10_ARTIFACTS").expect("FN64_ELF_K10_ARTIFACTS");
    let dynamic = std::path::PathBuf::from(std::env::var_os("FN64_ELF_K10").expect("FN64_ELF_K10"));
    for (wide, entry, mut segments) in [
        (true, elf_rom::ENTRY, elf_rom::segments()),
        (
            false,
            compressed::COMPRESSED_ENTRY,
            compressed::compressed_segments(),
        ),
    ] {
        // Replace the final spin with a call into a second resident load.
        // The last eight bytes of the compressed fixture are LZ4 literals.
        let text = &mut segments.iter_mut().find(|s| s.kind == 1).unwrap().bytes;
        let spin = text.len() - 8;
        text[spin..spin + 4].copy_from_slice(&0x0c00_0c00u32.to_be_bytes());
        // Program the beam as in the session synthetic kernel.
        let mut vi = elf_rom::segments().remove(0);
        vi.file_at = 0x600;
        vi.vaddr = 0x8000_3000;
        vi.bytes = [
            0x3c0c_a440u32, // lui   $t4, 0xa440
            0x240d_0002,    // addiu $t5, $zero, 2
            0xad8d_0000,    // sw    $t5, VI_STATUS($t4)
            0xad8d_000c,    // sw    $t5, VI_INTR($t4)
            0x240d_020d,    // addiu $t5, $zero, 525
            0xad8d_0018,    // sw    $t5, VI_V_SYNC($t4)
            0x240d_0c15,    // addiu $t5, $zero, 0xc15
            0xad8d_001c,    // sw    $t5, VI_H_SYNC($t4)
            0x1000_ffff,
            0, // b .; nop
        ]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
        vi.mem_len = vi.bytes.len() as u32;
        segments.push(vi);
        let work = tempfile::tempdir().unwrap();
        let rom = work.path().join("synthetic.z64");
        let native = work
            .path()
            .join("native")
            .with_extension(std::env::consts::EXE_EXTENSION);
        std::fs::write(&rom, elf_rom::elf_rom(wide, entry, &segments)).unwrap();
        run(Command::new(&builder)
            .args(["build-aot-probe", "--overlays", "native", "--rom"])
            .arg(&rom)
            .arg("--probe-artifacts")
            .arg(&artifacts)
            .arg("--out")
            .arg(&native));
        let trace = |exe: &std::path::Path, name: &str| {
            let path = work.path().join(name);
            let stdout = run(Command::new(exe)
                .arg("--rom")
                .arg(&rom)
                .args([
                    "--fields",
                    "3",
                    "--timeout-secs",
                    "15",
                    "--cpu-trace",
                    "--field-trace",
                ])
                .arg(&path));
            assert!(stdout.contains("outcome=completed"), "{stdout}");
            if exe == native {
                let count = stdout
                    .split_once("generated_instructions=")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                // Reaching this count requires executing the loop in the second load.
                assert!(count > 1000, "{stdout}");
            }
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.lines().count() >= 4);
            // The header binds each lane's own artifact identity.
            text.lines().skip(1).collect::<Vec<_>>().join("\n")
        };
        assert_eq!(
            trace(&dynamic, "dynamic.trace"),
            trace(&native, "native.trace")
        );
    }
}
