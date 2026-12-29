//! Session boot and discovery must use the same segment and entry checks.
pub(crate) use fn64_discover_core::elf_boot::ElfBoot;
pub use fn64_discover_core::elf_boot::ElfBootError;

const _: () =
    assert!(fn64_rom_intake::MAX_ROM_BYTES == fn64_discover_core::elf_boot::MAX_ROM_BYTES);

#[cfg(test)]
mod tests;
