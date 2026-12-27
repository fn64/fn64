//! Finite boot PI paths. These describe possible completed loads. Only
//! a catalog match on the live image can select one for execution.
use super::*;
use crate::boot_capture::BootCaptureBankV1;
use crate::pi_dma::epi_wrappers::is_cache_maintenance_leaf;
use fn64_cpu_runtime::decoder::Instruction;
use path::{Event, Path, Value};

mod lists;
mod path;

struct Image<'a> {
    base: u32,
    words: &'a [u32],
    cfg: &'a Cfg,
    calls: BTreeMap<u32, u32>,
    pi: u32,
    recv: u32,
    rom_len: u32,
}
impl Image<'_> {
    fn at(&self, va: u32) -> Option<&[u32]> {
        if va % 4 != 0 {
            return None;
        }
        self.words.get((va.checked_sub(self.base)? / 4) as usize..)
    }
    fn word(&self, va: u32) -> Option<u32> {
        self.at(va)?.first().copied()
    }
    fn code(&self, pc: u32) -> Option<u32> {
        if self.cfg.word_class.get(&pc) != Some(&WordClass::ProvenCode) {
            return None;
        }
        self.word(pc)
    }
    fn call(&self, pc: u32, target: u32) -> bool {
        self.calls.get(&pc) == Some(&target)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Transfer {
    device: u32,
    dest: u32,
    len: u32,
}

impl Transfer {
    fn candidate(self, rom_len: u32) -> Option<CandidateKey> {
        let (rom_start, rom_end) =
            normalize_cart_rom_device_address(self.device, self.len, rom_len)?;
        let va_end = self.dest.checked_add(self.len)?;
        let physical = direct_mapped_physical_span(self.dest, va_end)?;
        if physical.end > RDRAM_WINDOW_BYTES || self.dest % 4 != 0 {
            return None;
        }
        Some(CandidateKey {
            rom_start,
            rom_end,
            va_start: self.dest,
            va_end,
        })
    }
}

fn completed_request(path: &mut Path<'_>) -> Option<Transfer> {
    if path.arg(2)? != Value::Word(0) {
        return None;
    }
    let request = Transfer {
        device: path.arg(3)?.word()?,
        dest: path.arg(4)?.word()?,
        len: path.arg(5)?.word()?,
    };
    let queue = path.arg(6)?;
    let dest = direct_mapped_physical_span(request.dest, request.dest.checked_add(request.len)?)?;
    if dest.end > RDRAM_WINDOW_BYTES {
        return None;
    }
    match queue {
        Value::Frame(offset) if offset <= -24 && offset % 4 == 0 => {}
        Value::Word(address) if address.is_multiple_of(4) => {
            let q = direct_mapped_physical_span(address, address.checked_add(24)?)?;
            if q.end > RDRAM_WINDOW_BYTES || spans_overlap(q.start, q.end, dest.start, dest.end) {
                return None;
            }
        }
        _ => return None,
    }
    path.clobber();
    let Event::Call(_, wait) = path.next(false)? else {
        return None;
    };
    if wait != path.image.recv
        || path.arg(0)? != queue
        || path.arg(1)? != Value::Word(0)
        || path.arg(2)? != Value::Word(1)
    {
        return None;
    }
    path.clobber();
    Some(request)
}

fn single(image: &Image<'_>, entry: u32, mode: u32) -> Option<Option<Transfer>> {
    let mut path = Path::new(image, entry, &[mode], 128);
    let mut transfer = None;
    loop {
        match path.next(false)? {
            Event::Return
                if path.writes.is_empty() && path.reads.is_empty() && path.saved_byte.is_none() =>
            {
                return Some(transfer)
            }
            Event::Call(_, callee) if callee == image.pi && transfer.is_none() => {
                transfer = Some(completed_request(&mut path)?)
            }
            Event::Call(_, callee) if is_cache_maintenance_leaf(image.at(callee)?) => {
                path.clobber()
            }
            _ => return None,
        }
    }
}

fn constant_arg(w: u32) -> Option<u32> {
    match decode(w) {
        Instruction::Addiu { rt: 4, rs: 0, imm } => Some(imm as u32),
        Instruction::Addu {
            rd: 4,
            rs: 0,
            rt: 0,
        }
        | Instruction::Or {
            rd: 4,
            rs: 0,
            rt: 0,
        } => Some(0),
        _ => None,
    }
}

fn switch_sets(image: &Image<'_>) -> Vec<(u32, Vec<Transfer>)> {
    let mut sets = vec![];
    for block in &image.cfg.blocks {
        let BlockTerminator::ResolvedIndirect {
            targets,
            via_call: false,
        } = &block.terminator
        else {
            continue;
        };
        if !(2..=MAX_BOOT_PI_DMA_BANKS).contains(&targets.len()) {
            continue;
        }
        let mut groups = BTreeMap::<u32, Vec<_>>::new();
        for &pc in targets {
            if let Some(&callee) = image.calls.get(&pc) {
                groups.entry(callee).or_default().push(pc);
            }
        }
        for (entry, sites) in groups {
            if sites.len() < 2 {
                continue;
            }
            let writes = sites
                .iter()
                .map(|pc| single(image, entry, constant_arg(image.code(pc + 4)?)?))
                .collect::<Option<Vec<_>>>();
            if let Some(writes) = writes {
                sets.push((entry, writes.into_iter().flatten().collect()));
            }
        }
    }
    sets
}

// The captured slot is an exact generation witness. Never turn bytes before
// it into a prefix of another load or append a replacement at its old end.
fn replacement(
    rom: &NormalizedRom,
    banks: &[BootCaptureBankV1],
    writes: &[Transfer],
) -> Option<(CandidateKey, usize)> {
    let mut keys = writes
        .iter()
        .map(|w| w.candidate(rom.len().try_into().ok()?))
        .collect::<Option<BTreeSet<_>>>()?;
    if keys.len() != 2 {
        return None;
    }
    let short = keys.pop_first()?;
    let long = keys.pop_first()?;
    if long.va_start != short.va_start || long.va_end <= short.va_end {
        return None;
    }
    let bytes = rom
        .bytes
        .get(short.rom_start as usize..short.rom_end as usize)?;
    if rom
        .bytes
        .get(long.rom_start as usize..long.rom_end as usize)?
        .starts_with(bytes)
    {
        return None;
    }
    let index = banks.iter().position(|b| {
        b.va_start <= short.va_start
            && b.va_end == short.va_end
            && b.physical_start == b.va_start & 0x1fff_ffff
            && b.bytes.ends_with(bytes)
            && b.seed_roots.iter().any(|&r| r >= short.va_start)
    })?;
    Some((long, index))
}

fn split_capture(banks: &mut Vec<BootCaptureBankV1>, index: usize, start: u32) {
    let bank = &mut banks[index];
    if bank.va_start == start {
        return;
    }
    let offset = start - bank.va_start;
    let bytes = bank.bytes.split_off(offset as usize);
    let seeds = bank
        .seed_roots
        .split_off(bank.seed_roots.partition_point(|r| *r < start));
    let suffix = BootCaptureBankV1 {
        bank: format!("{}_slot", bank.bank),
        physical_start: bank.physical_start + offset,
        generation: bank.generation,
        va_start: start,
        va_end: bank.va_end,
        bytes_sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes,
        seed_roots: seeds,
    };
    bank.va_end = start;
    bank.bytes_sha256 = format!("{:x}", Sha256::digest(&bank.bytes));
    banks.push(suffix);
}

pub(crate) struct FinitePiGeneration {
    key: CandidateKey,
    roots: BTreeSet<u32>,
    recipe: OverlayLoadRecipeV1,
    evidence: String,
}

impl FinitePiGeneration {
    pub(crate) fn publish(self, db: &mut FactDb) -> (String, OverlayLoadRecipeV1) {
        let bank = publish_pi_mapping(db, 0, self.key, &self.roots, self.evidence);
        (bank, self.recipe)
    }
}

enum Selection {
    Switch { helper: u32, capture: usize },
    List { call: u32, root: u32 },
}

pub(crate) fn recover_finite_pi(
    rom: &NormalizedRom,
    db: &FactDb,
    banks: &mut Vec<BootCaptureBankV1>,
) -> Option<FinitePiGeneration> {
    if banks.is_empty() || db.proven_bank_images().len() != 1 {
        return None;
    }
    let scan = collect_boot_loads(rom, db).ok()?;
    let image = Image {
        base: scan.boot_va_start,
        words: &scan.boot_words,
        cfg: &scan.cfg,
        calls: scan.cfg.direct_calls.iter().copied().collect(),
        pi: discover_pi_start_dma_host_binding(&scan.boot_words, scan.boot_va_start)
            .ok()??
            .vram,
        recv: discover_recv_mesg_host_binding(&scan.boot_words, scan.boot_va_start)
            .ok()??
            .vram,
        rom_len: rom.len().try_into().ok()?,
    };
    let mut choices = vec![];
    let mut competitors = Vec::new();
    for (entry, writes) in switch_sets(&image) {
        if let Some((key, index)) = replacement(rom, banks, &writes) {
            choices.push((
                key,
                Selection::Switch {
                    helper: entry,
                    capture: index,
                },
            ));
        } else {
            competitors.extend(writes);
        }
    }
    for (pc, key, root) in lists::candidates(&image) {
        choices.push((key, Selection::List { call: pc, root }));
    }
    let [(key, selection)] = choices.as_slice() else {
        return None;
    };
    let (observed, evidence) = match selection {
        Selection::Switch { helper, capture } => (
            Some(*capture),
            format!("switch-selected PI helper 0x{helper:08x}"),
        ),
        Selection::List { call, .. } => (
            None,
            format!("selector-proven PI list call at 0x{call:08x}"),
        ),
    };
    let span = direct_mapped_physical_span(key.va_start, key.va_end)?;
    let overlaps = |start, end| spans_overlap(span.start, span.end, start, end);
    let boot = direct_mapped_physical_span(scan.boot_va_start, scan.boot_va_end)?;
    if overlaps(boot.start, boot.end)
        || competitors.iter().any(|w| {
            w.dest
                .checked_add(w.len)
                .and_then(|end| direct_mapped_physical_span(w.dest, end))
                .is_none_or(|other| overlaps(other.start, other.end))
        })
        || scan
            .ineligible
            .iter()
            .any(|w| overlaps(w.phys_start, w.phys_end))
        || scan
            .all_candidates
            .iter()
            .any(|w| w.key != *key && overlaps(w.phys_start, w.phys_end))
        || banks.iter().enumerate().any(|(i, b)| {
            Some(i) != observed
                && overlaps(b.physical_start, b.physical_start + (b.va_end - b.va_start))
        })
    {
        return None;
    }
    let mut targets = BTreeSet::new();
    collect_authoritative_outgoing_targets(&scan.cfg, image.base, scan.boot_va_end, &mut targets);
    let lower = observed.map_or(key.va_start, |i| banks[i].va_end);
    let roots: BTreeSet<_> = targets.range(lower..key.va_end).copied().collect();
    if roots.is_empty()
        || matches!(selection, Selection::List { root, .. } if roots != BTreeSet::from([*root]))
    {
        return None;
    }
    let bytes = rom
        .bytes
        .get(key.rom_start as usize..key.rom_end as usize)?;
    let closure = build_cfg_value_set_closed(
        "pi_generation",
        bytes,
        key.va_start,
        &roots.iter().copied().collect::<Vec<_>>(),
    );
    if !cfg_decodes_cleanly(&closure.cfg, bytes, key.va_start)
        || roots
            .iter()
            .any(|&r| !entry_block_has_nonzero_word(&closure.cfg, bytes, key.va_start, r))
    {
        return None;
    }
    let recipe = flat_overlay_recipe_for_candidate(rom, *key)?;
    if let Some(index) = observed {
        split_capture(banks, index, key.va_start)
    }
    Some(FinitePiGeneration {
        key: *key,
        recipe,
        roots,
        evidence,
    })
}

#[cfg(test)]
mod tests;
