//! Direct-mapped kernel segments (VR4300 User's Manual, chapter 5, table 5-3).

const KSEG_SIZE: u32 = 0x2000_0000;

pub(crate) fn direct_mapped_physical_address(va: u32) -> Option<u32> {
    (0x8000_0000..0xc000_0000)
        .contains(&va)
        .then_some(va & (KSEG_SIZE - 1))
}

pub(crate) fn direct_mapped_physical_span(start: u32, end: u32) -> Option<std::ops::Range<u32>> {
    let len = end.checked_sub(start)?;
    let start = direct_mapped_physical_address(start)?;
    let end = start.checked_add(len)?;
    (len != 0 && end <= KSEG_SIZE).then_some(start..end)
}
