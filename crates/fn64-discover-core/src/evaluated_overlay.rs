//! Paired section discovery from an IPL3 initializer and captured o32 loader.
//! The join is by loader index, never by source order or descriptor ROM hints.
use crate::{
    boot_capture::BootCaptureBankV1,
    facts::{Fact, MaterializationEvaluatorV1, MaterializedImageSourceV1, ProofState},
    materialized_image::{
        evaluate_materialized_image_v1, MaterializedImageEvaluationV1, MaterializedImageLimitsV1,
    },
    FactDb, NormalizedRom, RomAddressSpace,
};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluatedOverlayV1 {
    pub(crate) bank: String,
    pub(crate) caller: String,
    pub(crate) caller_digest: String,
    pub(crate) start: u32,
    pub(crate) text_end: u32,
    pub(crate) bss_end: u32,
    pub(crate) image: MaterializedImageEvaluationV1,
}

impl EvaluatedOverlayV1 {
    pub fn input(&self) -> crate::snapshot::MaterializedBankInput<'_> {
        crate::snapshot::MaterializedBankInput {
            bank: &self.bank,
            va_start: self.start,
            bytes: &self.image.bytes()[..(self.text_end - self.start) as usize],
            seed_roots: &[],
        }
    }
}

fn word(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        b.get(i..i.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn rs(w: u32) -> u32 {
    w >> 21 & 31
}
fn rt(w: u32) -> u32 {
    w >> 16 & 31
}
fn rd(w: u32) -> u32 {
    w >> 11 & 31
}
fn imm(w: u32) -> i16 {
    w as i16
}
fn i(op: u32, s: u32, t: u32, k: i16) -> u32 {
    op << 26 | s << 21 | t << 16 | k as u16 as u32
}
fn r(s: u32, t: u32, d: u32, f: u32) -> u32 {
    s << 21 | t << 16 | d << 11 | f
}
fn address(hi: u32, lo: u32) -> Option<u32> {
    (hi >> 21 == 15 << 5 && rt(hi) != 0 && lo >> 26 == 9 && rs(lo) == rt(hi) && rt(lo) != 0)
        .then(|| (hi << 16).wrapping_add_signed(imm(lo) as i32))
}
fn unique<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

struct Table {
    base: u32,
    pairs: Vec<(u32, u32)>,
}

fn initializer(code: &[u8], rom: &[u8]) -> Option<Table> {
    let mut regs = [None; 32];
    regs[0] = Some(0u32);
    let mut stores = BTreeMap::new();
    let mut delay = false;
    for chunk in code.chunks_exact(4).take(512) {
        let w = u32::from_be_bytes(chunk.try_into().ok()?);
        let (s, t) = (rs(w) as usize, rt(w) as usize);
        let add = || regs[s]?.checked_add_signed(imm(w) as i32);
        match w >> 26 {
            15 if s == 0 && t != 0 => regs[t] = Some(w << 16),
            9 if t != 0 => regs[t] = Some(add()?),
            43 => {
                if stores.insert(add()?, regs[t]?).is_some() {
                    return None;
                }
            }
            0 if w == r(31, 0, 0, 8) && !delay => {
                delay = true;
                continue;
            }
            _ => return None,
        }
        if delay {
            if stores.len() < 8 || stores.len() % 2 != 0 {
                return None;
            }
            let base = *stores.keys().next()?;
            if !base.is_multiple_of(4)
                || !(0x8000_0000..0x8080_0000).contains(&base)
                || base + stores.len() as u32 * 4 > 0x8080_0000
            {
                return None;
            }
            let mut pairs = Vec::new();
            for j in 0..stores.len() / 2 {
                let p = base + 8 * j as u32;
                let (a, b) = (*stores.get(&p)?, *stores.get(&(p + 4))?);
                if a >= b
                    || !rom.get(a as usize..b as usize)?.starts_with(&[0x11, 0x72])
                    || pairs.iter().any(|&(x, y)| a < y && x < b)
                {
                    return None;
                }
                pairs.push((a, b));
            }
            return Some(Table { base, pairs });
        }
    }
    None
}

struct Code<'a> {
    base: u32,
    bytes: &'a [u8],
}
impl Code<'_> {
    fn at(&self, pc: u32) -> Option<u32> {
        word(self.bytes, pc.checked_sub(self.base)? as usize)
    }
    fn call(&self, pc: u32) -> Option<u32> {
        let w = self.at(pc)?;
        let dest = (pc.wrapping_add(4) & 0xf000_0000) | ((w & 0x03ff_ffff) << 2);
        self.at(dest)?;
        (w >> 26 == 3).then_some(dest)
    }
    fn sequence(&self, pc: u32, expected: &[(u32, u32)]) -> bool {
        expected
            .iter()
            .all(|&(off, w)| self.at(pc.wrapping_add(off)) == Some(w))
    }

    fn descriptor(&self, pc: u32, table: &Table) -> Option<u32> {
        let current = rt(self.at(pc - 32)?);
        let state = rs(self.at(pc - 32)?);
        if pc < self.base + 60
            || [0, 4, 29, 31, state].contains(&current)
            || [0, 4, 29, 31].contains(&state)
            || address(self.at(pc - 40)?, self.at(pc - 36)?).is_none()
            || rt(self.at(pc - 36)?) != state
            || rt(self.at(pc - 40)?) == 4
            || !self.sequence(
                pc - 60,
                &[
                    (0, i(9, 29, 29, -56)),
                    (8, i(43, 29, 31, 52)),
                    (4, i(5, 4, 0, 3)),
                    (28, i(35, state, current, 0)),
                    (40, i(5, 4, current, 3)),
                    (
                        44,
                        r(0, rd(self.at(pc - 28)?), rd(self.at(pc - 28)?), 2 << 6),
                    ),
                    (48, i(4, 0, 0, 26)),
                    (72, i(43, state, 4, 0)),
                ],
            )
        {
            return None;
        }
        let desc = address(self.at(pc)?, self.at(pc + 4)?)?;
        if desc % 4 != 0
            || desc < self.base
            || desc.checked_add(44 * table.pairs.len() as u32)?
                > self.base + self.bytes.len() as u32
        {
            return None;
        }
        let shift = self.at(pc - 28)?;
        let index = rd(shift);
        let ptr = rt(self.at(pc + 4)?);
        let row = rd(self.at(pc + 16)?);
        if [0, 4, 29, 31, state, current].contains(&index)
            || [0, 4, index, 29, 31, state].contains(&ptr)
            || [0, 4, index, 29, 31, state].contains(&rt(self.at(pc)?))
            || [0, 4, 5, 6, 7, 29, 31].contains(&row)
            || !self.sequence(
                pc - 28,
                &[
                    (0, r(0, 4, index, 2 << 6)),
                    (4, r(index, 4, index, 35)),
                    (8, i(5, 4, rt(self.at(pc - 20)?), 3)),
                    (12, r(0, index, index, 2 << 6)),
                    (24, r(index, 4, index, 35)),
                    (36, r(0, index, index, 2 << 6)),
                    (40, i(43, rs(self.at(pc + 12)?), 4, 0)),
                    (44, r(index, ptr, row, 33)),
                    (52, i(35, row, 5, 4)),
                    (56, i(35, row, 6, 8)),
                    (60, i(35, row, 7, 12)),
                ],
            )
        {
            return None;
        }
        for k in (16..=40).step_by(4) {
            let load = if k == 16 { 20 } else { 40 + 2 * (k - 20) };
            let save = match k {
                16 => 36,
                40 => 88,
                _ => load + 4,
            };
            let reg = rt(self.at(pc + load)?);
            if [0, 4, 5, 6, 7, 29, 31, row].contains(&reg)
                || !self.sequence(
                    pc,
                    &[
                        (load, i(35, row, reg, k as i16)),
                        (save, i(43, 29, reg, k as i16)),
                    ],
                )
            {
                return None;
            }
        }
        self.loader(self.call(pc + 84)?, table.base)?;
        Some(desc)
    }

    fn loader(&self, entry: u32, table: u32) -> Option<()> {
        let frame = imm(self.at(entry)?).checked_neg()?;
        let p = entry + 92;
        if !(32..=4096).contains(&frame) || address(self.at(p)?, self.at(p + 4)?)? != table {
            return None;
        }
        let base = rt(self.at(p + 4)?);
        let scaled = rd(self.at(p + 8)?);
        let pair = rd(self.at(p + 12)?);
        if [0, 4, 29].contains(&rt(self.at(p)?))
            || [0, 4, 29].contains(&base)
            || [0, 4, 29, base].contains(&scaled)
            || [0, 4, 5, 29].contains(&pair)
        {
            return None;
        }
        if !self.sequence(
            entry,
            &[
                (0, i(9, 29, 29, -frame)),
                (4, i(43, 29, 31, 28)),
                (8, i(43, 29, 16, 24)),
                (12, i(43, 29, 4, frame)),
                (16, i(43, 29, 5, frame + 4)),
                (20, i(43, 29, 6, frame + 8)),
                (28, i(43, 29, 7, frame + 12)),
                (32, i(35, 29, 4, frame + 4)),
                (36, i(35, 29, 14, frame + 8)),
                (44, r(14, 4, 5, 35)),
                (48, i(35, 29, 4, frame + 4)),
                (52, i(35, 29, 15, frame + 8)),
                (60, r(15, 4, 5, 35)),
                (72, i(4, 16, 0, 3)),
                (76, r(24, 16, 5, 35)),
                (84, r(16, 0, 4, 37)),
                (64, i(35, 29, 16, frame + 36)),
                (68, i(35, 29, 24, frame + 40)),
                (88, i(35, 29, 4, frame)),
            ],
        ) || !self.sequence(
            p,
            &[
                (8, r(0, 4, scaled, 3 << 6)),
                (12, r(scaled, base, pair, 33)),
                (16, i(35, pair, 5, 0)),
                (20, i(4, 4, 0, 9)),
                (24, i(35, pair, 3, 4)),
                (28, i(43, 29, 3, frame + 16)),
                (36, i(43, 29, 5, frame + 12)),
                (44, i(35, 29, 3, frame + 16)),
                (48, i(35, 29, 5, frame + 12)),
                (52, i(4, 0, 0, 3)),
                (68, r(3, 5, 6, 35)),
                (76, i(43, 29, 4, frame - 4)),
                (80, i(9, 29, 4, frame - 4)),
                (88, i(9, 29, 5, frame + 4)),
                (92, i(15, 0, 9, imm(self.at(p + 92)?))),
                (96, i(15, 0, 10, imm(self.at(p + 96)?))),
                (100, i(35, 9, 9, imm(self.at(p + 100)?))),
                (104, i(35, 10, 10, imm(self.at(p + 104)?))),
                (116, i(43, 29, 9, frame - 12)),
                (124, i(43, 29, 10, frame - 8)),
                (108, i(9, 29, 4, frame - 4)),
                (112, i(9, 29, 5, frame + 4)),
                (128, i(4, 16, 0, 16)),
                (132, i(35, 29, 11, frame + 40)),
                (136, r(16, 0, 4, 37)),
                (144, r(11, 16, 5, 35)),
            ],
        ) {
            return None;
        }
        let scratch = address(self.at(p + 40)?, self.at(p + 56)?)?;
        if rt(self.at(p + 56)?) != 4 || !(0x8000_0000..0x8080_0000).contains(&scratch) {
            return None;
        }
        for offset in [24, 40, 56, 80, 124] {
            self.call(entry + offset)?;
        }
        self.call(p + 72)?;
        self.call(p + 140)?;
        let wrapper = self.call(p + 84)?;
        if self.call(p + 120)? != wrapper {
            return None;
        }
        if !self.sequence(
            wrapper,
            &[
                (0, i(9, 29, 29, -24)),
                (4, i(43, 29, 31, 20)),
                (8, i(15, 0, 6, imm(self.at(wrapper + 8)?))),
                (16, i(35, 6, 6, imm(self.at(wrapper + 16)?))),
                (20, i(35, 29, 31, 20)),
                (24, i(9, 29, 29, 24)),
                (28, r(31, 0, 0, 8)),
                (32, 0),
            ],
        ) {
            return None;
        }
        let decode = self.call(wrapper + 12)?;
        let stream = self.call(decode + 24)?;
        let produced =
            (self.at(decode + 36)? << 16).wrapping_add_signed(imm(self.at(decode + 40)?) as i32);
        let consumed =
            (self.at(decode + 100)? << 16).wrapping_add_signed(imm(self.at(decode + 104)?) as i32);
        let globals = address(self.at(stream)?, self.at(stream + 4)?)?;
        if produced != globals.checked_add(12)?
            || consumed != globals.checked_add(8)?
            || !self.sequence(
                stream,
                &[
                    (8, i(43, 2, 4, 0)),
                    (28, i(35, 2, 14, 0)),
                    (40, i(9, 14, 15, 6)),
                    (44, i(43, 2, 15, 0)),
                    (48, i(43, 1, 0, produced as i16)),
                    (64, i(43, 1, 0, consumed as i16)),
                ],
            )
        {
            return None;
        }
        self.call(stream + 60)?;
        // Cursor pair: *out = align16(*out + produced), *in += consumed + 6.
        self.sequence(
            decode,
            &[
                (0, i(9, 29, 29, -24)),
                (4, i(43, 29, 31, 20)),
                (36, i(15, 0, 24, imm(self.at(decode + 36)?))),
                (40, i(35, 24, 24, imm(self.at(decode + 40)?))),
                (100, i(15, 0, 12, imm(self.at(decode + 100)?))),
                (104, i(35, 12, 12, imm(self.at(decode + 104)?))),
                (8, i(43, 29, 4, 24)),
                (12, r(5, 0, 7, 37)),
                (16, i(35, 5, 5, 0)),
                (20, i(35, 4, 4, 0)),
                (28, i(43, 29, 7, 28)),
                (32, i(35, 29, 7, 28)),
                (44, i(35, 7, 15, 0)),
                (48, i(35, 29, 6, 24)),
                (52, r(2, 0, 5, 37)),
                (112, r(5, 0, 2, 37)),
                (56, r(15, 24, 25, 33)),
                (60, i(12, 25, 8, 15)),
                (64, r(25, 0, 3, 37)),
                (68, i(4, 8, 0, 6)),
                (72, i(43, 7, 25, 0)),
                (76, i(9, 0, 1, -16)),
                (80, r(25, 1, 9, 36)),
                (84, i(9, 9, 10, 16)),
                (88, i(4, 0, 0, 2)),
                (92, i(43, 7, 10, 0)),
                (96, i(43, 7, 3, 0)),
                (108, i(35, 6, 11, 0)),
                (116, r(11, 12, 13, 33)),
                (120, i(9, 13, 14, 6)),
                (124, i(43, 6, 14, 0)),
            ],
        )
        .then_some(())
    }
}

fn stage(
    rom: &NormalizedRom,
    facts: &FactDb,
    caller: &BootCaptureBankV1,
    pair: (u32, u32),
    row: &[u8],
) -> Option<EvaluatedOverlayV1> {
    let start = word(row, 4)?;
    let text_end = word(row, 24)?;
    let end = word(row, 32)?;
    let bss_end = word(row, 40)?;
    if start != caller.va_end
        || start != word(row, 20)?
        || text_end != word(row, 28)?
        || end != word(row, 36)?
        || bss_end != word(row, 8)?
        || !(0x8000_0000 <= start
            && start < text_end
            && text_end < end
            && end < bss_end
            && bss_end <= 0x8080_0000)
        || [start, text_end, end, bss_end].iter().any(|x| x % 16 != 0)
    {
        return None;
    }
    let source = MaterializedImageSourceV1 {
        rom_space: RomAddressSpace::Physical,
        rom_start: pair.0,
        rom_end: pair.1,
        cursor: 0,
    };
    let len = (end - start) as usize;
    let image = evaluate_materialized_image_v1(
        rom,
        facts,
        &source,
        &MaterializationEvaluatorV1::HeaderedRawDeflateSequenceV1 { stream_count: 2 },
        MaterializedImageLimitsV1 {
            max_streams: 2,
            max_aggregate_output_bytes: len,
            max_stream_output_bytes: len,
            ..Default::default()
        },
    )
    .ok()?;
    let receipt = image.receipt();
    let [text, data] = receipt.streams.as_slice() else {
        return None;
    };
    if text.declared_output_len != text_end - start
        || data.declared_output_len != end - text_end
        || receipt.output_len != end - start
        || receipt.trailing_suffix.len >= 16
        || [text, data].iter().any(|s| {
            rom.bytes
                .get(pair.0 as usize + s.source_range.start as usize..)
                .is_none_or(|b| !b.starts_with(&[0x11, 0x72]))
        })
    {
        return None;
    }
    Some(EvaluatedOverlayV1 {
        bank: format!("evaluated_{:08x}", pair.0),
        caller: caller.bank.clone(),
        caller_digest: caller.bytes_sha256.clone(),
        start,
        text_end,
        bss_end,
        image,
    })
}

fn recover(
    rom: &NormalizedRom,
    facts: &FactDb,
    boot_start: u32,
    boot: &[u8],
    caller: &BootCaptureBankV1,
) -> Option<Vec<EvaluatedOverlayV1>> {
    let code = Code {
        base: boot_start,
        bytes: boot,
    };
    let table = unique((0..boot.len()).step_by(4).filter_map(|off| {
        if word(boot, off)? >> 26 != 15 || word(boot, off + 4)? >> 26 != 9 {
            return None;
        }
        let table = initializer(&boot[off..], &rom.bytes)?;
        (0..boot.len())
            .step_by(4)
            .any(|n| code.call(boot_start + n as u32) == Some(boot_start + off as u32))
            .then_some(table)
    }))?;
    let code = Code {
        base: caller.va_start,
        bytes: &caller.bytes,
    };
    let desc = unique(
        (60..caller.bytes.len().saturating_sub(92))
            .step_by(4)
            .filter_map(|off| {
                if word(&caller.bytes, off)? >> 26 != 15 {
                    return None;
                }
                code.descriptor(code.base + off as u32, &table)
            }),
    )?;
    let rows = &caller.bytes[(desc - code.base) as usize..];
    // The first row describes the caller, followed by an empty section sentinel.
    if word(rows, 8)? != caller.va_end
        || word(rows, 40)? != caller.va_end
        || word(rows, 48)? != caller.va_end
        || rows.get(64..88)?.iter().any(|&x| x != 0)
    {
        return None;
    }
    table
        .pairs
        .into_iter()
        .enumerate()
        .skip(2)
        .map(|(j, pair)| stage(rom, facts, caller, pair, rows.get(j * 44..)?))
        .collect()
}

pub fn admit_evaluated_overlays_v1(
    rom: &NormalizedRom,
    facts: &mut FactDb,
    boot_start: u32,
    boot: &[u8],
    captures: &[BootCaptureBankV1],
) -> Result<Vec<EvaluatedOverlayV1>, String> {
    let [caller] = captures else {
        return Ok(vec![]);
    };
    let boot_proven = facts.proven_bank_images().into_iter().any(|b| {
        let crate::facts::BankBackingV1::RomAffine {
            rom_space: RomAddressSpace::Physical,
            rom_start,
            rom_end,
        } = b.backing
        else {
            return false;
        };
        b.bank == crate::banks::BOOT_BANK
            && b.va_start == boot_start
            && rom
                .bytes
                .get(rom_start as usize..rom_end as usize)
                .is_some_and(|bytes| bytes.starts_with(boot))
    });
    if !boot_proven
        || caller.va_start.checked_add(caller.bytes.len() as u32) != Some(caller.va_end)
        || caller.va_end > 0x8080_0000
        || caller.va_start < 0x8000_0000
        || caller.physical_start != caller.va_start & 0x1fff_ffff
    {
        return Ok(vec![]);
    }
    let Some(stages) = recover(rom, facts, boot_start, boot, caller) else {
        return Ok(vec![]);
    };
    for stage in &stages {
        let fact = facts.insert(Fact::EvaluatedImage {
            bank: stage.bank.clone(),
            va_start: stage.start,
            va_end: stage.start + stage.image.receipt().output_len,
            receipt: stage.image.receipt().clone(),
        });
        facts
            .conclude(
                format!("bank:{}", stage.bank),
                ProofState::Proven,
                vec![fact],
                "paired_section_loader_v1",
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(stages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dense_aot_pack::*, generation_topology::*, runtime_generation_catalog::*};
    use flate2::{write::DeflateEncoder, Compression};
    use fn64_cpu_runtime::GuestPc;
    use sha2::{Digest, Sha256};
    use std::io::Write;

    const SLOT: u32 = 0x8002_0000;
    fn fixture() -> (NormalizedRom, BootCaptureBankV1, Vec<u8>, (u32, u32)) {
        let mut raw = vec![0; 0x2000];
        raw[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        let mut payload = vec![];
        for data in [[0u8; 16], [7u8; 16]] {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&data).unwrap();
            payload.extend([0x11, 0x72]);
            payload.extend(16u32.to_be_bytes());
            payload.extend(encoder.finish().unwrap());
        }
        raw[0x1800..0x1800 + payload.len()].copy_from_slice(&payload);
        let bytes = [
            (3 << 26) | (SLOT & 0x0fff_ffff) >> 2,
            0,
            (3 << 26) | ((SLOT + 16) & 0x0fff_ffff) >> 2,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
        let caller = BootCaptureBankV1 {
            bank: "caller".into(),
            va_start: SLOT - 16,
            va_end: SLOT,
            physical_start: (SLOT & 0x1fff_ffff) - 16,
            bytes_sha256: format!("{:x}", Sha256::digest(&bytes)),
            bytes,
            seed_roots: vec![SLOT - 16],
            generation: 0,
        };
        let row = [
            0,
            SLOT,
            SLOT + 48,
            0,
            0,
            SLOT,
            SLOT + 16,
            SLOT + 16,
            SLOT + 32,
            SLOT + 32,
            SLOT + 48,
        ]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
        (
            crate::normalize(&raw).unwrap(),
            caller,
            row,
            (0x1800, 0x1800 + payload.len() as u32),
        )
    }

    fn dense(rom: &NormalizedRom, base: u32) -> DenseAotPackV1 {
        let end = base + 16;
        build_dense_aot_pack_v1(
            rom,
            &[DenseAotGenerationInput {
                name: "boot",
                source_rom_start: 0x1000,
                source_rom_end: 0x1010,
                load_start: base,
                text_start: base,
                text_end: end,
                data_start: end,
                data_end: end,
                bss_start: end,
                bss_end: end,
            }],
        )
        .unwrap()
    }

    #[test]
    fn evaluated_overlay_rejects_descriptor_and_stream_mutations() {
        let (mut rom, caller, mut row, pair) = fixture();
        let facts = FactDb::new();
        let accepted = stage(&rom, &facts, &caller, pair, &row).unwrap();
        for offset in [4, 8, 20, 24, 28, 32, 36, 40] {
            row[offset + 3] ^= 4;
            assert!(stage(&rom, &facts, &caller, pair, &row).is_none());
            row[offset + 3] ^= 4;
        }
        let second = accepted.image.receipt().streams[1].source_range.start;
        rom.bytes[(pair.0 + second) as usize] ^= 1;
        assert!(stage(&rom, &facts, &caller, pair, &row).is_none());
        assert!(crate::materialized_image::rederive_materialized_image_v1(
            &rom,
            &facts,
            accepted.image.receipt(),
            Default::default()
        )
        .is_err());
    }

    #[test]
    fn evaluated_overlay_refuses_resident_alias_and_incompatible_caller() {
        let (rom, mut caller, row, pair) = fixture();
        let stages = [stage(&rom, &FactDb::new(), &caller, pair, &row).unwrap()];
        let build = |base, bank| {
            build_generation_topology_with_evaluated_overlays_v1(
                &rom,
                &dense(&rom, base),
                "boot",
                b"test",
                &[],
                &[bank],
                &stages,
            )
        };
        assert!(matches!(
            build((SLOT + 32) | 0x2000_0000, caller.clone()),
            Err(GenerationTopologyError::ResidentAliasConflict { .. })
        ));
        caller.physical_start += 4;
        assert!(matches!(
            build(0x8000_0400, caller),
            Err(GenerationTopologyError::InvalidEvaluatedOverlay { .. })
        ));
    }

    #[test]
    fn evaluated_overlay_mutable_data_preserves_activation_and_text_retires() {
        let (rom, caller, row, pair) = fixture();
        let stages = [stage(&rom, &FactDb::new(), &caller, pair, &row).unwrap()];
        let pack = dense(&rom, 0x8000_0400);
        let captures = [caller];
        let topology = build_generation_topology_with_evaluated_overlays_v1(
            &rom,
            &pack,
            "boot",
            b"test",
            &[],
            &captures,
            &stages,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom, &pack, &topology, &captures,
        )
        .unwrap();
        let context = validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
            &rom, &pack, &topology, &catalog, &captures,
        )
        .unwrap();
        let edge = |offset| {
            context
                .verify(ExactTransferRequestV1 {
                    source_bank: "caller".into(),
                    source_pc: SLOT - 16 + offset,
                    kind: ExactTransferKindV1::Call,
                    target_pc: SLOT + offset * 2,
                })
                .unwrap()
        };
        assert!(matches!(
            edge(0),
            CatalogBoundExactTransferResolutionV1::Guarded(_)
        ));
        assert!(matches!(
            edge(8),
            CatalogBoundExactTransferResolutionV1::ActivationMiss { .. }
        ));
        let pa = SLOT & 0x1fff_ffff;
        let evidence = catalog.evidence_snapshot();
        let backing = evidence
            .backings
            .iter()
            .find(|b| b.spans[0].physical_start() == pa)
            .unwrap();
        assert_eq!(backing.spans[0].byte_len(), 48);
        let mut bytes = stages[0].image.bytes().to_vec();
        let pc = GuestPc::new(SLOT);
        catalog
            .activate_for_fetch_with_physical(pc, |p| bytes[(p - pa) as usize])
            .unwrap();
        assert!(catalog.resolve_active(GuestPc::new(SLOT + 16)).is_err());
        assert!(catalog
            .invalidate_physical_write(pa + 32, pa + 36)
            .unwrap()
            .is_empty());
        bytes[16] ^= 1;
        assert!(catalog
            .invalidate_physical_write(pa + 16, pa + 20)
            .unwrap()
            .is_empty());
        assert!(catalog.resolve_active(pc).is_ok());
        assert_eq!(
            catalog.invalidate_physical_write(pa, pa + 4).unwrap(),
            [backing.generation]
        );
        assert!(catalog.resolve_active(pc).is_err());
        catalog
            .activate_for_fetch_with_physical(pc, |p| bytes[(p - pa) as usize])
            .unwrap();
        bytes[0] ^= 1;
        assert_eq!(
            catalog.invalidate_physical_write(pa, pa + 4).unwrap(),
            [backing.generation]
        );
        assert!(catalog
            .activate_for_fetch_with_physical(pc, |p| bytes[(p - pa) as usize])
            .is_err());
    }
    #[test]
    fn evaluated_overlay_initializer_preserves_index_order_and_delay_store() {
        let mut rom = vec![0; 256];
        let mut words = vec![i(15, 0, 2, 0x8001u16 as i16), i(9, 2, 2, 32)];
        let starts = [96, 64, 128, 32];
        for (n, start) in starts.into_iter().enumerate() {
            rom[start..start + 2].copy_from_slice(&[0x11, 0x72]);
            for (offset, value) in [(0, start), (4, start + 16)] {
                words.push(i(9, 0, 3, value as i16));
                words.push(i(43, 2, 3, (8 * n + offset) as i16));
            }
        }
        words.insert(words.len() - 1, r(31, 0, 0, 8));
        let bytes = |words: &[u32]| {
            words
                .iter()
                .copied()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>()
        };
        let table = initializer(&bytes(&words), &rom).unwrap();
        assert_eq!(table.pairs, starts.map(|v| (v as u32, v as u32 + 16)));
        *words.last_mut().unwrap() = i(43, 2, 3, 24);
        assert!(initializer(&bytes(&words), &rom).is_none());
    }

    #[test]
    fn evaluated_overlay_guarded_set_selects_by_text_and_rejects_delay_store() {
        let (rom, mut caller, row, pair) = fixture();
        let mut raw = rom.bytes.clone();
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&[9; 16]).unwrap();
        let second = stage(&rom, &FactDb::new(), &caller, pair, &row)
            .unwrap()
            .image
            .receipt()
            .streams[1]
            .source_range
            .start;
        let alt = 0x1900;
        let prefix = (second + 6) as usize;
        raw.copy_within(pair.0 as usize..pair.0 as usize + prefix, alt);
        let stream = encoder.finish().unwrap();
        let end = alt + prefix + stream.len();
        raw[alt + prefix..end].copy_from_slice(&stream);
        caller.bytes.copy_within(0..4, 8);
        caller.bytes[12..].copy_from_slice(&i(43, 29, 4, 0).to_be_bytes());
        caller.bytes_sha256 = format!("{:x}", Sha256::digest(&caller.bytes));
        let captures = [caller];
        let alternatives = |raw: &[u8], limit: usize| {
            let rom = crate::normalize(raw).unwrap();
            let stages = [pair, (alt as u32, limit as u32)]
                .map(|src| stage(&rom, &FactDb::new(), &captures[0], src, &row).unwrap());
            let pack = dense(&rom, 0x8000_0400);
            (rom, pack, stages)
        };
        let (rom, pack, stages) = alternatives(&raw, end);
        assert!(matches!(
            build_generation_topology_with_evaluated_overlays_v1(
                &rom,
                &pack,
                "boot",
                b"test",
                &[],
                &captures,
                &stages,
            ),
            Err(GenerationTopologyError::InvalidEvaluatedOverlay { index: 1 })
        ));

        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&[1; 16]).unwrap();
        let text = encoder.finish().unwrap();
        let data_start = alt + 6 + text.len();
        raw.copy_within(alt + second as usize..end, data_start);
        raw[alt + 6..data_start].copy_from_slice(&text);
        let (rom, pack, stages) = alternatives(&raw, data_start + end - (alt + second as usize));
        let topology = build_generation_topology_with_evaluated_overlays_v1(
            &rom,
            &pack,
            "boot",
            b"test",
            &[],
            &captures,
            &stages,
        )
        .unwrap();
        let mut catalog = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom, &pack, &topology, &captures,
        )
        .unwrap();
        let context = validate_catalog_bound_exact_transfer_context_with_boot_captures_v1(
            &rom, &pack, &topology, &catalog, &captures,
        )
        .unwrap();
        let edge = |source_pc| {
            context.verify(ExactTransferRequestV1 {
                source_bank: "caller".into(),
                source_pc,
                kind: ExactTransferKindV1::Call,
                target_pc: SLOT,
            })
        };
        let CatalogBoundExactTransferResolutionV1::Guarded(set) = edge(SLOT - 16).unwrap() else {
            panic!("missing guarded alternatives")
        };
        assert_eq!(set.0.len(), 2);
        assert!(matches!(
            edge(SLOT - 8),
            Err(CatalogBoundExactTransferErrorV1::ControlOrDelayMayWriteMemory { .. })
        ));
        let pa = SLOT & 0x1fff_ffff;
        for stage in &stages {
            catalog.invalidate_physical_write(pa, pa + 16).unwrap();
            let got = catalog
                .activate_for_fetch_with_physical(GuestPc::new(SLOT), |p| {
                    stage.image.bytes()[(p - pa) as usize]
                })
                .unwrap();
            assert!(set
                .0
                .iter()
                .any(|m| m.target_bank() == stage.bank
                    && m.target_generation() == got.generation.get()));
        }
    }

    #[test]
    fn evaluated_overlay_replacement_retires_code_in_bss() {
        use fn64_cpu_runtime::{
            BankId, GenerationId, PrecompiledGeneration, PrecompiledGenerationCatalog,
            PrecompiledShard,
        };
        let (rom, caller, row, pair) = fixture();
        let stages = [stage(&rom, &FactDb::new(), &caller, pair, &row).unwrap()];
        let captures = [caller];
        let pack = dense(&rom, 0x8000_0400);
        let topology = build_generation_topology_with_evaluated_overlays_v1(
            &rom,
            &pack,
            "boot",
            b"test",
            &[],
            &captures,
            &stages,
        )
        .unwrap();
        let backed = build_backed_dense_generation_catalog_with_boot_captures_v1(
            &rom, &pack, &topology, &captures,
        )
        .unwrap();
        let mut catalog = PrecompiledGenerationCatalog::new();
        let slot = GuestPc::new(SLOT);
        let bss = GuestPc::new(SLOT + 32);
        let limit = GuestPc::new(SLOT + 48);
        catalog
            .register(
                backed
                    .generations()
                    .iter()
                    .find(|g| g.image_start() == slot)
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(1),
                    bss,
                    limit,
                    bss,
                    limit,
                    Sha256::digest([3; 16]).into(),
                    vec![PrecompiledShard::new(BankId::new(2), bss, limit).unwrap()],
                )
                .unwrap(),
            )
            .unwrap();
        catalog.activate_for_fetch_with(bss, |_| 3).unwrap();
        assert!(catalog.resolve_active(bss).is_ok());
        catalog
            .activate_for_fetch_with(slot, |va| stages[0].image.bytes()[(va - SLOT) as usize])
            .unwrap();
        assert!(catalog.resolve_active(bss).is_err());
        assert!(catalog.resolve_active(slot).is_ok());
    }
}
