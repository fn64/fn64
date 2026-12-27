//! Resolve only a consecutive loader/call pair. A manager's count checks
//! an independently derived selector domain, never supplies that domain.
use super::*;
use crate::host_bindings::is_create_mesg_queue;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Site {
    pc: u32,
    manager: u32,
    loader: u32,
    target: u32,
}

fn selected(image: &Image<'_>, entry: u32, index: u32) -> Option<(Site, u32)> {
    let mut path = Path::new(image, entry, &[index], 160);
    while let Event::Call(pc, loader) = path.next(true)? {
        if loader == image.pi || loader == image.recv {
            return None;
        }
        if let Some(&target) = image.calls.get(&(pc + 8)) {
            if image.word(target).is_none()
                && matches!(
                    decode(image.code(pc + 12)?),
                    Instruction::Nop | Instruction::Addiu { rt: 4, rs: 29, .. }
                )
                && matches!(decode(image.code(pc - 8)?), Instruction::Beq { rs: 5, rt, off }
                    if off > 4 && path.reg(rt) == Value::Word(u32::MAX))
                && matches!(decode(image.code(pc - 12)?), Instruction::Lw { rt: 5, .. })
                && image.code(pc - 4)? == 0
                && matches!(
                    decode(image.code(pc + 4)?),
                    Instruction::Addiu { rt: 4, .. }
                )
            {
                let manager = path.arg(0)?.word()?;
                let selector = path.arg(1)?.word()?;
                let &last = path.reads.last()?;
                if image.word(last)? != selector
                    || path.writes.contains_key(&last)
                    || selector >= MAX_BOOT_PI_DMA_BANKS as u32
                {
                    return None;
                }
                return Some((
                    Site {
                        pc,
                        manager,
                        loader,
                        target,
                    },
                    selector,
                ));
            }
        }
        path.clobber();
    }
    None
}

fn selectors(image: &Image<'_>) -> BTreeMap<Site, BTreeSet<u32>> {
    let mut sites = BTreeMap::<Site, BTreeSet<u32>>::new();
    for b in &image.cfg.blocks {
        let BlockTerminator::Branch {
            target,
            fallthrough,
            link: false,
        } = b.terminator
        else {
            continue;
        };
        if target != fallthrough + 4 || b.end_va != fallthrough {
            continue;
        }
        let Some(&entry) = image.calls.get(&target) else {
            continue;
        };
        if !matches!(
            image.code(target + 4).map(decode),
            Some(Instruction::Nop | Instruction::Lui { rt: 16..=23, .. })
        ) {
            continue;
        }
        for pc in [fallthrough - 4, fallthrough] {
            let Some(index) = image.code(pc).and_then(constant_arg) else {
                continue;
            };
            if index >= MAX_BOOT_PI_DMA_BANKS as u32 {
                continue;
            }
            if let Some((site, mode)) = selected(image, entry, index) {
                sites.entry(site).or_default().insert(mode);
            }
        }
    }
    sites
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Descriptor {
    address: u32,
    transfer: Transfer,
    limit: u32,
    callback: u32,
}

pub(super) fn row(image: &Image<'_>, manager: u32, mode: u32) -> Option<(u32, Vec<Descriptor>)> {
    let table = image.word(manager.checked_add(8)?)?;
    let record = table.checked_add(mode.checked_mul(16)?)?;
    let &[n, list, _, _] = image.at(record)?.first_chunk::<4>()?;
    if !(1..=MAX_BOOT_PI_DMA_BANKS as u32).contains(&n) {
        return None;
    }
    let mut cursor = image.word(manager)?;
    let mut descriptors = vec![];
    for &address in image.at(list)?.get(..n as usize)? {
        let &[_, device, end, dest, limit, post, post_end, callback] =
            image.at(address)?.first_chunk::<8>()?;
        let len = end.checked_sub(device)?;
        let span = direct_mapped_physical_span(dest, limit)?;
        let rounded = len.checked_add(len & 1)?;
        if (dest ^ image.base) & 0xe000_0000 != 0
            || cursor != dest
            || dest % 8 != 0
            || len == 0
            || device % 2 != 0
            || dest.checked_add(rounded)? > limit
            || span.end > RDRAM_WINDOW_BYTES
            || dest < image.base.checked_add(image.words.len() as u32 * 4)?
            || post != post_end
            || !(dest..=limit).contains(&post)
            || (callback != 0 && image.word(callback).is_none())
        {
            return None;
        }
        // A halfword tail can finish short of a word boundary. Validate a
        // containing cart word but keep both the logical and actual lengths.
        let aligned = device & !3;
        let extent = device.checked_add(rounded)?.checked_add(3)? & !3;
        normalize_cart_rom_device_address(aligned, extent.checked_sub(aligned)?, image.rom_len)?;
        descriptors.push(Descriptor {
            address,
            transfer: Transfer { device, dest, len },
            limit,
            callback,
        });
        cursor = limit;
    }
    Some((record, descriptors))
}

pub(super) fn chunked(image: &Image<'_>, entry: u32, request: Transfer) -> Option<()> {
    let Transfer { device, dest, len } = request;
    let mut path = Path::new(image, entry, &[dest, device, len], 32768);
    let total = len.checked_add(len & 1)?;
    let mut done = 0u32;
    let mut cap = None;
    let mut queue = None;
    loop {
        match path.next(false)? {
            Event::Call(_, callee) if callee == image.pi => {
                if path.restored_byte.is_some()
                    || path.saved_byte != (len & 1 != 0).then_some(dest.checked_add(len)?)
                    || Some(path.arg(6)?) != queue
                {
                    return None;
                }
                let chunk = completed_request(&mut path)?;
                if chunk.device != device.checked_add(done)?
                    || chunk.dest != dest.checked_add(done)?
                    || chunk.len == 0
                    || chunk.len % 2 != 0
                    || chunk.len != (*cap.get_or_insert(chunk.len)).min(total.checked_sub(done)?)
                {
                    return None;
                }
                done = done.checked_add(chunk.len)?;
            }
            Event::Call(_, callee) if is_cache_maintenance_leaf(image.at(callee)?) => {
                path.clobber()
            }
            Event::Call(_, callee)
                if queue.is_none() && is_create_mesg_queue(image.at(callee)?.get(..9)?) =>
            {
                if !matches!(path.arg(0)?, Value::Frame(_)) || path.arg(2)? != Value::Word(1) {
                    return None;
                }
                queue = Some(path.arg(0)?);
                path.clobber();
            }
            Event::Return => {
                let extra = (len & 1 != 0).then_some(dest.checked_add(len)?);
                return (done == total
                    && path.saved_byte == extra
                    && path.restored_byte == extra
                    && path.writes.is_empty()
                    && path.reads.is_empty())
                .then_some(());
            }
            _ => return None,
        }
    }
}

// Final allocator/setup leaves may initialize a suffix of the arena.
// Check their actual stores, including stores in return delay slots.
fn disjoint_leaf(path: &Path<'_>, callee: u32, selected: Descriptor) -> Option<()> {
    let args: Vec<_> = (0..4).map_while(|n| path.arg(n)?.word()).collect();
    let mut leaf = Path::new(path.image, callee, &args, 64);
    if !matches!(leaf.next(false)?, Event::Return)
        || !leaf.reads.is_empty()
        || leaf.saved_byte.is_some()
    {
        return None;
    }
    let protected = direct_mapped_physical_span(selected.transfer.dest, selected.limit)?;
    for &addr in leaf.writes.keys() {
        let written = direct_mapped_physical_span(addr, addr.checked_add(4)?)?;
        if written.end > RDRAM_WINDOW_BYTES
            || spans_overlap(written.start, written.end, protected.start, protected.end)
        {
            return None;
        }
    }
    Some(())
}

fn run_list(image: &Image<'_>, site: Site, mode: u32) -> Option<Descriptor> {
    let (record, descriptors) = row(image, site.manager, mode)?;
    let mut path = Path::new(image, site.loader, &[site.manager, mode], 4096);
    let mut copied = 0usize;
    let mut selected = None;
    let mut callback = None;
    let mut wrapper = None;
    let mut reads = 0;
    let mut setup = BTreeSet::new();
    loop {
        match path.next(false)? {
            Event::Call(_, callee) if callee == image.pi || callee == image.recv => return None,
            Event::Call(pc, callee) => {
                if let Some(d) = descriptors.get(copied) {
                    let t = d.transfer;
                    if path.arg(0)? == Value::Word(t.dest)
                        && path.arg(1)? == Value::Word(t.device)
                        && path.arg(2)? == Value::Word(t.len)
                    {
                        let list = image.word(record + 4)?;
                        let fields = &path.reads[reads..];
                        if callback.is_some()
                            || !fields.contains(&(list + 4 * copied as u32))
                            || ![4, 8, 12]
                                .iter()
                                .all(|off| fields.contains(&(d.address + off)))
                            || *wrapper.get_or_insert(callee) != callee
                        {
                            return None;
                        }
                        chunked(image, callee, t)?;
                        if (t.dest..t.dest.checked_add(t.len)?).contains(&site.target) {
                            if selected.is_some() || d.callback != 0 {
                                return None;
                            }
                            selected = Some(*d);
                        }
                        if d.callback != 0 {
                            callback = Some(d.callback)
                        }
                        copied += 1;
                        reads = path.reads.len();
                    } else {
                        // Only previously observed loop setup calls can
                        // intervene between the selected copy and a later one.
                        if wrapper == Some(callee)
                            || (selected.is_some() && !setup.contains(&(pc, callee)))
                        {
                            return None;
                        }
                        setup.insert((pc, callee));
                    }
                } else {
                    disjoint_leaf(&path, callee, selected?)?;
                }
                path.clobber();
            }
            Event::Callback(callee) if callback.take() == Some(callee) && selected.is_none() => {
                path.clobber()
            }
            Event::Return => {
                if copied != descriptors.len()
                    || callback.is_some()
                    || ![site.manager + 8, record, record + 4]
                        .iter()
                        .all(|a| path.reads.contains(a))
                    || path.writes.keys().any(|a| *a != site.manager + 16)
                {
                    return None;
                }
                return selected;
            }
            _ => return None,
        }
    }
}

fn common(image: &Image<'_>, site: Site, modes: BTreeSet<u32>) -> Option<CandidateKey> {
    let count = image.word(site.manager.checked_add(4)?)?;
    if modes.len() < 2 || modes.iter().copied().ne(0..count) {
        return None;
    }
    let mut shared = None;
    for mode in modes {
        let d = run_list(image, site, mode)?;
        if *shared.get_or_insert(d) != d {
            return None;
        }
    }
    shared?.transfer.candidate(image.rom_len)
}

pub(super) fn candidates(image: &Image<'_>) -> Vec<(u32, CandidateKey, u32)> {
    selectors(image)
        .into_iter()
        .filter_map(|(site, modes)| Some((site.pc, common(image, site, modes)?, site.target)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{cfg, chunk_loader, image, jal, BASE, SLOT};
    use super::*;

    #[test]
    fn finite_pi_requires_all_selectors_and_same_descriptor_not_just_a_valid_offset() {
        let mut words = chunk_loader();
        let start = BASE + 0x200;
        let manager = BASE + 0x300;
        let table = manager + 32;
        let lists = table + 32;
        let desc = lists + 16;
        words.resize(128, 0);
        words.extend([
            0x27bd_ffe0,
            0xafbf_001c,
            0x8c88_0008, // table
            0x0005_4900,
            0x0109_4021,
            0x8d09_0000,
            0x8d08_0004, // indexed record
            0x8d08_0000,
            0x8d04_000c,
            0x8d05_0004,
            0x8d06_0008,
            jal(BASE),
            0x00c5_3023, // exclusive end minus start
            0x8fbf_001c,
            0x03e0_0008,
            0x27bd_0020,
        ]);
        words.resize(192, 0);
        words.extend([
            SLOT,
            2,
            table,
            0,
            0,
            0,
            0,
            0,
            1,
            lists,
            0,
            0,
            1,
            lists + 4,
            0,
            0,
            desc,
            desc,
            0,
            0,
        ]);
        words.extend([0, 0x2000, 0x2020, SLOT, SLOT + 32, SLOT, SLOT, 0]);
        words.extend([0, 0x3000, 0x3020, SLOT, SLOT + 32, SLOT, SLOT, 0]);
        let bytes: Vec<_> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
        let graph = crate::cfg::build_cfg("test", &bytes, BASE, &[start]);
        let site = Site {
            pc: BASE,
            manager,
            loader: start,
            target: SLOT + 4,
        };
        let prove = |w: &[u32], modes: &[u32]| {
            common(&image(w, &graph), site, modes.iter().copied().collect())
        };
        assert_eq!(prove(&words, &[1, 0]).unwrap().rom_start, 0x2000);
        for invalid in [&[0][..], &[0, 2], &[0, 1, u32::MAX]] {
            assert_eq!(prove(&words, invalid), None);
        }
        words[209] = desc + 32;
        assert_eq!(prove(&words, &[0, 1]), None);
        words[209] = desc;
        words[204] = 2;
        assert_eq!(prove(&words, &[0, 1]), None);
    }
    #[test]
    fn finite_pi_post_copy_delay_store_checks_physical_aliases() {
        let selected = Descriptor {
            address: 0,
            transfer: Transfer {
                device: 0x2000,
                dest: SLOT,
                len: 32,
            },
            limit: SLOT + 32,
            callback: 0,
        };
        for (hi, valid) in [(0x8020, false), (0xa020, false), (0x8030, true)] {
            let words = [0x3c08_0000 | hi, 0x03e0_0008, 0xad00_0004];
            let graph = cfg(&words);
            let boot = image(&words, &graph);
            let path = Path::new(&boot, BASE, &[], 32);
            assert_eq!(disjoint_leaf(&path, BASE, selected).is_some(), valid);
        }
    }

    #[test]
    fn finite_pi_selectors_come_from_the_caller_diamond_and_skip_sentinel() {
        let mut words = vec![
            0x14a0_0002,
            0x2404_0000,
            0x2404_0001,
            jal(BASE + 32),
            0,
            0x03e0_0008,
            0,
            0,
            0x0004_4080,
            0x3c09_8000,
            0x2529_4100,
            0x0109_4021,
            0x2410_ffff,
            0x3c11_8000,
            0x8d05_0000,
            0x10b0_0005,
            0,
            jal(BASE + 128),
            0x2624_4180,
            jal(SLOT + 4),
            0x27a4_0010,
            0x03e0_0008,
            0,
        ];
        words.resize(32, 0);
        words.extend([0x03e0_0008, 0]);
        words.resize(64, 0);
        words.extend([1, 0]);
        let modes = |w: &[u32]| {
            selectors(&image(w, &cfg(w)))
                .into_values()
                .flatten()
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(modes(&words), BTreeSet::from([0, 1]));
        words[64] = u32::MAX;
        assert_eq!(modes(&words), BTreeSet::from([0]));
        words[4] = 0x2404_0001;
        assert!(modes(&words).is_empty());
    }
}
