//! Narrow, fail-closed admission of guarded unmapped transfers.
//!
//! An `outside_all_mappings` destination may be compiled to a fail-closed
//! `CpuFaultKind::GuardedUnmappedTransfer` exit — rather than blocking Stage A
//! closure — only when ALL of the following hold generically:
//!
//! 1. Verified boot-capture observations exist and record zero writes and zero
//!    instruction fetches anywhere on the target's 4 KiB physical RDRAM page.
//! 2. The target is a word-aligned direct-mapped RDRAM address outside every
//!    mapped bank and outside `UnbackedFetchRegion`.
//! 3. Every authority-projected incoming edge to the target is a static direct
//!    transfer (`names_static_target()`), never an indirect edge, continuation,
//!    or fallthrough.
//! 4. Every such incoming transfer is strictly edge-dominated (across both the
//!    broad and authority CFGs, considering all proven/seed roots, indirect
//!    targets, cross-bank targets, delay-entry aliases, and zero-indegree
//!    blocks) by the nonzero arm of a conditional branch whose condition loads
//!    an aligned resident-boot memory word proven initially zero in the
//!    immutable boot image and observed unwritten across capture (including all
//!    contrast reruns).
//!
//! Neither discovery nor codegen ever elides the branch, guesses the guard
//! value, or copies candidate bytes into guest memory: generated code runs the
//! real guest load, real branch, and real delay slot natively, and emits a
//! typed fail-closed `GuardedUnmappedTransfer` trap at every static transfer
//! targeting an admitted destination (including alternate direct entries).

use crate::boot_capture::{BootCaptureObservationV1, MAX_BOOT_CAPTURE_RDRAM_BYTES};
use crate::cfg::{BasicBlock, BlockTerminator, Cfg};
use crate::closure::{
    concrete_successors, ConcreteTransferKind, DestinationReason, IncomingTransferV1,
    UnsupportedDestinationAuditV1,
};
use crate::hardware_address::{direct_mapped_physical_address, direct_mapped_physical_span};
use crate::snapshot::{BankSnapshotV1, ProgramSnapshotV1};
use fn64_cpu_runtime::{decode, span, DataAccessKind, Instruction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Exclusive end of the VR4300 exception-vector / IPL3 boot-globals low-memory
/// page (`[0x0000_0000, 0x0000_0400)`). Words below this boundary are never
/// treated as immutable resident-boot guards.
const LOW_MEM_END: u32 = 0x0400;
const PAGE_BYTES: u32 = 0x1000;

/// Read-only view of one composed bank's immutable bytes for guarded-exit
/// inspection.
#[derive(Clone, Copy, Debug)]
pub struct BankCodeView<'a> {
    pub bank: &'a str,
    pub va_start: u32,
    pub bytes: &'a [u8],
    pub is_resident_boot: bool,
}

impl<'a> BankCodeView<'a> {
    fn va_end(&self) -> Option<u32> {
        let len = u32::try_from(self.bytes.len()).ok()?;
        self.va_start.checked_add(len)
    }

    fn word_at_va(&self, va: u32) -> Option<u32> {
        if !va.is_multiple_of(4) {
            return None;
        }
        let offset = va.checked_sub(self.va_start)? as usize;
        let bytes: [u8; 4] = self.bytes.get(offset..offset + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes))
    }
}

/// One `outside_all_mappings` concrete destination admitted only as a guarded
/// fail-closed unmapped exit (distinct from strict unconditional closure).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardedUnmappedExitV1 {
    pub destination_va: u32,
    /// Resident-boot memory word VA(s) proven initially zero in the immutable
    /// boot image and observed unwritten across capture.
    pub guard_word_vas: Vec<u32>,
    /// Static transfer site VAs targeting `destination_va` that emit
    /// `CpuFaultKind::GuardedUnmappedTransfer`.
    pub transfer_site_vas: Vec<u32>,
}

#[derive(Clone, Copy)]
struct ResidentBootView<'a> {
    phys_start: u32,
    phys_end: u32,
    bytes: &'a [u8],
}

impl<'a> ResidentBootView<'a> {
    fn from_banks(banks: &[BankCodeView<'a>]) -> Option<Self> {
        let mut found: Option<BankCodeView<'a>> = None;
        for &bank in banks {
            if bank.is_resident_boot {
                if found.is_some() {
                    return None;
                }
                found = Some(bank);
            }
        }
        let boot = found?;
        let va_end = boot.va_end()?;
        let span = direct_mapped_physical_span(boot.va_start, va_end)?;
        if span.start < LOW_MEM_END || span.end > MAX_BOOT_CAPTURE_RDRAM_BYTES {
            return None;
        }
        Some(Self {
            phys_start: span.start,
            phys_end: span.end,
            bytes: boot.bytes,
        })
    }

    fn initial_word_at_phys(&self, pa: u32) -> Option<u32> {
        if !pa.is_multiple_of(4) || pa < self.phys_start {
            return None;
        }
        let end = pa.checked_add(4)?;
        if end > self.phys_end {
            return None;
        }
        let offset = (pa - self.phys_start) as usize;
        let bytes: [u8; 4] = self.bytes.get(offset..offset + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegVal {
    Unknown,
    Const(u32),
    BootZeroWord { va: u32, pa: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ZeroGuardBranch {
    guard_va: u32,
    zero_arm: u32,
    nonzero_arm: u32,
}

fn analyze_zero_guard_branch(
    block: &BasicBlock,
    bank_code: &BankCodeView<'_>,
    resident_boot: ResidentBootView<'_>,
    observation: &BootCaptureObservationV1,
) -> Option<ZeroGuardBranch> {
    let (target, fallthrough) = match block.terminator {
        BlockTerminator::Branch {
            target,
            fallthrough,
            link: false,
        }
        | BlockTerminator::BranchLikely {
            target,
            fallthrough,
            link: false,
        } => (target, fallthrough),
        _ => return None,
    };
    if target == fallthrough {
        return None;
    }
    let branch_pc = block.end_va.checked_sub(8)?;
    if branch_pc < block.start_va || !block.start_va.is_multiple_of(4) {
        return None;
    }

    let mut regs = [RegVal::Unknown; 32];
    regs[0] = RegVal::Const(0);
    let mut tainted_by_store = false;

    let mut pc = block.start_va;
    while pc < branch_pc {
        let word = bank_code.word_at_va(pc)?;
        let instr = decode(word);

        if matches!(
            instr,
            Instruction::Cache { .. }
                | Instruction::Tlbwi
                | Instruction::Tlbwr
                | Instruction::Syscall { .. }
                | Instruction::Break { .. }
                | Instruction::Eret
                | Instruction::Unknown { .. }
        ) {
            return None;
        }

        if matches!(span::data_access(instr), Some((DataAccessKind::Store, _))) {
            // Any pre-load store (including through an unknown `$sp`) could
            // alias the resident-boot guard word on an unobserved path; taint
            // subsequent loads in this block. Post-load stores do not affect
            // already-loaded registers.
            tainted_by_store = true;
        }

        match instr {
            Instruction::Lui { rt, imm } => {
                regs[rt as usize] = RegVal::Const(u32::from(imm) << 16);
            }
            Instruction::Addiu { rt, rs, imm } => {
                regs[rt as usize] = if imm == 0 {
                    regs[rs as usize]
                } else if let RegVal::Const(base) = regs[rs as usize] {
                    RegVal::Const(base.wrapping_add_signed(i32::from(imm)))
                } else {
                    RegVal::Unknown
                };
            }
            Instruction::Ori { rt, rs, imm } => {
                regs[rt as usize] = if imm == 0 {
                    regs[rs as usize]
                } else if let RegVal::Const(base) = regs[rs as usize] {
                    RegVal::Const(base | u32::from(imm))
                } else {
                    RegVal::Unknown
                };
            }
            Instruction::Addu { rd, rs, rt } | Instruction::Daddu { rd, rs, rt } => {
                regs[rd as usize] = if rs == 0 {
                    regs[rt as usize]
                } else if rt == 0 {
                    regs[rs as usize]
                } else if let (RegVal::Const(a), RegVal::Const(b)) =
                    (regs[rs as usize], regs[rt as usize])
                {
                    RegVal::Const(a.wrapping_add(b))
                } else {
                    RegVal::Unknown
                };
            }
            Instruction::Or { rd, rs, rt } => {
                regs[rd as usize] = if rs == 0 {
                    regs[rt as usize]
                } else if rt == 0 {
                    regs[rs as usize]
                } else if let (RegVal::Const(a), RegVal::Const(b)) =
                    (regs[rs as usize], regs[rt as usize])
                {
                    RegVal::Const(a | b)
                } else {
                    RegVal::Unknown
                };
            }
            Instruction::Sll { rd, rt, sa: 0 } => {
                regs[rd as usize] = regs[rt as usize];
            }
            Instruction::Lw { rt, base, off } | Instruction::Lwu { rt, base, off } => {
                regs[rt as usize] = if !tainted_by_store {
                    if let RegVal::Const(base_va) = regs[base as usize] {
                        let guard_va = base_va.wrapping_add_signed(i32::from(off));
                        direct_mapped_physical_address(guard_va)
                            .filter(|&pa| {
                                guard_va.is_multiple_of(4)
                                    && pa >= LOW_MEM_END
                                    && resident_boot.initial_word_at_phys(pa) == Some(0)
                                    && !observation.was_phys_word_written(pa)
                            })
                            .map_or(RegVal::Unknown, |pa| RegVal::BootZeroWord {
                                va: guard_va,
                                pa,
                            })
                    } else {
                        RegVal::Unknown
                    }
                } else {
                    RegVal::Unknown
                };
            }
            other => {
                if let Some(dst) = other.written_gpr() {
                    regs[dst as usize] = RegVal::Unknown;
                }
            }
        }
        regs[0] = RegVal::Const(0);
        pc = pc.checked_add(4)?;
    }

    let branch_instr = decode(bank_code.word_at_va(branch_pc)?);
    // Exclude all linking branches (`BGEZAL`, `BGEZALL`, `BLTZAL`, `BLTZALL`):
    // a called target on the zero arm can return via `$ra` directly into the
    // fallthrough arm, bypassing single-edge CFG domination.
    let (tested_reg, taken_when_zero) = match branch_instr {
        Instruction::Beq { rs, rt: 0, .. }
        | Instruction::Beq { rs: 0, rt: rs, .. }
        | Instruction::Beql { rs, rt: 0, .. }
        | Instruction::Beql { rs: 0, rt: rs, .. }
        | Instruction::Blez { rs, .. }
        | Instruction::Blezl { rs, .. }
        | Instruction::Bgez { rs, .. }
        | Instruction::Bgezl { rs, .. } => (rs, true),

        Instruction::Bne { rs, rt: 0, .. }
        | Instruction::Bne { rs: 0, rt: rs, .. }
        | Instruction::Bnel { rs, rt: 0, .. }
        | Instruction::Bnel { rs: 0, rt: rs, .. }
        | Instruction::Bgtz { rs, .. }
        | Instruction::Bgtzl { rs, .. }
        | Instruction::Bltz { rs, .. }
        | Instruction::Bltzl { rs, .. } => (rs, false),

        _ => return None,
    };

    let RegVal::BootZeroWord { va: guard_va, .. } = regs[tested_reg as usize] else {
        return None;
    };
    let (zero_arm, nonzero_arm) = if taken_when_zero {
        (target, fallthrough)
    } else {
        (fallthrough, target)
    };
    Some(ZeroGuardBranch {
        guard_va,
        zero_arm,
        nonzero_arm,
    })
}

fn bank_entry_points(
    snapshots: &[ProgramSnapshotV1],
    target_bank: &BankSnapshotV1,
    bank_va_start: u32,
    bank_va_end: u32,
) -> BTreeSet<u32> {
    let in_bank = |va: u32| va >= bank_va_start && va < bank_va_end;
    let mut entries = BTreeSet::new();
    entries.extend(target_bank.authority_closure.cfg.proven_roots.iter().copied());
    entries.extend(target_bank.closure.cfg.proven_roots.iter().copied());
    for snapshot in snapshots {
        for pc in snapshot
            .facts
            .proven_function_entries(target_bank.input.bank.as_str())
        {
            if in_bank(pc) {
                entries.insert(pc);
            }
        }
    }
    for alias in target_bank
        .authority_closure
        .cfg
        .plain_delay_entry_aliases
        .iter()
        .chain(&target_bank.closure.cfg.plain_delay_entry_aliases)
    {
        if in_bank(alias.entry_va) {
            entries.insert(alias.entry_va);
        }
        if in_bank(alias.continuation_va) {
            entries.insert(alias.continuation_va);
        }
    }
    for snapshot in snapshots {
        for other in &snapshot.banks {
            let same_bank = other.input.bank == target_bank.input.bank;
            for cfg in [&other.authority_closure.cfg, &other.closure.cfg] {
                for block in &cfg.blocks {
                    for succ in concrete_successors(block) {
                        if !in_bank(succ.destination_va) {
                            continue;
                        }
                        let is_resolved_indirect = matches!(
                            succ.kind,
                            ConcreteTransferKind::ResolvedIndirectJump
                                | ConcreteTransferKind::ResolvedIndirectCall
                        );
                        if !same_bank || is_resolved_indirect {
                            entries.insert(succ.destination_va);
                        }
                    }
                }
            }
            for indirect in other
                .authority_closure
                .indirect
                .iter()
                .chain(&other.closure.indirect)
            {
                for &target in &indirect.targets {
                    if in_bank(target) {
                        entries.insert(target);
                    }
                }
            }
        }
    }
    entries
}

struct CfgGraph {
    blocks_by_start: BTreeMap<u32, (u32, u32)>,
    edges: BTreeMap<u32, Vec<u32>>,
    indegree: BTreeMap<u32, usize>,
    interior_targets: BTreeSet<u32>,
}

impl CfgGraph {
    fn from_cfg(cfg: &Cfg, bank_va_start: u32, bank_va_end: u32) -> Self {
        let mut blocks_by_start = BTreeMap::new();
        let mut edges: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        let mut indegree: BTreeMap<u32, usize> = BTreeMap::new();
        for block in &cfg.blocks {
            blocks_by_start.insert(block.start_va, (block.start_va, block.end_va));
            edges.entry(block.start_va).or_default();
            indegree.entry(block.start_va).or_insert(0);
        }

        let mut interior_targets = BTreeSet::new();
        let mut add_edge = |from: u32, to: u32| {
            if to < bank_va_start || to >= bank_va_end {
                return;
            }
            if blocks_by_start.contains_key(&to) {
                edges.entry(from).or_default().push(to);
                *indegree.entry(to).or_insert(0) += 1;
            } else {
                // Record any edge landing strictly inside an existing block so
                // domination checks can fail closed if it touches a guard or
                // transfer block.
                interior_targets.insert(to);
            }
        };

        for block in &cfg.blocks {
            for succ in concrete_successors(block) {
                add_edge(block.start_va, succ.destination_va);
            }
        }
        for alias in &cfg.plain_delay_entry_aliases {
            if let Some(pred) = cfg
                .blocks
                .iter()
                .find(|block| block.end_va == alias.continuation_va && block.start_va <= alias.control_pc)
            {
                add_edge(pred.start_va, alias.continuation_va);
            }
        }
        for succs in edges.values_mut() {
            succs.sort_unstable();
            succs.dedup();
        }
        Self {
            blocks_by_start,
            edges,
            indegree,
            interior_targets,
        }
    }

    fn has_interior_entry(
        &self,
        block_start: u32,
        block_end: u32,
        bank_entries: &BTreeSet<u32>,
    ) -> bool {
        let strictly_inside = |va: u32| va > block_start && va < block_end;
        self.blocks_by_start
            .keys()
            .copied()
            .any(strictly_inside)
            || bank_entries.iter().copied().any(strictly_inside)
            || self.interior_targets.iter().copied().any(strictly_inside)
    }

    /// True iff `guard_start -> nonzero_arm` strictly edge-dominates
    /// `transfer_start` across every entry point of this CFG.
    fn strictly_edge_dominated(
        &self,
        bank_entries: &BTreeSet<u32>,
        guard_start: u32,
        guard_end: u32,
        nonzero_arm: u32,
        transfer_start: u32,
        transfer_end: u32,
    ) -> bool {
        if bank_entries.contains(&transfer_start)
            || self.has_interior_entry(guard_start, guard_end, bank_entries)
            || self.has_interior_entry(transfer_start, transfer_end, bank_entries)
        {
            return false;
        }
        if !self.blocks_by_start.contains_key(&guard_start)
            || !self.blocks_by_start.contains_key(&nonzero_arm)
            || !self.blocks_by_start.contains_key(&transfer_start)
        {
            return false;
        }

        // Seed BFS from every known bank entry point PLUS every zero-indegree
        // block in this CFG (so orphan blocks cannot hide an unguarded path).
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for &entry in bank_entries {
            if self.blocks_by_start.contains_key(&entry) && visited.insert(entry) {
                queue.push_back(entry);
            }
        }
        for (&start, &deg) in &self.indegree {
            if deg == 0 && visited.insert(start) {
                queue.push_back(start);
            }
        }

        // Traverse every edge EXCEPT `(guard_start -> nonzero_arm)`.
        while let Some(node) = queue.pop_front() {
            if let Some(succs) = self.edges.get(&node) {
                for &succ in succs {
                    if node == guard_start && succ == nonzero_arm {
                        continue;
                    }
                    if visited.insert(succ) {
                        queue.push_back(succ);
                    }
                }
            }
        }

        // Guard must be reachable from roots, and transfer must NOT be
        // reachable without taking `(guard_start -> nonzero_arm)`.
        if !visited.contains(&guard_start) || visited.contains(&transfer_start) {
            return false;
        }

        // Verify `transfer_start` IS reachable from `nonzero_arm`.
        let mut from_nonzero = BTreeSet::from([nonzero_arm]);
        let mut q2 = VecDeque::from([nonzero_arm]);
        while let Some(node) = q2.pop_front() {
            if node == transfer_start {
                return true;
            }
            if let Some(succs) = self.edges.get(&node) {
                for &succ in succs {
                    if from_nonzero.insert(succ) {
                        q2.push_back(succ);
                    }
                }
            }
        }
        false
    }
}

fn prove_edge_guarded(
    snapshots: &[ProgramSnapshotV1],
    bank_snap: &BankSnapshotV1,
    bank_code: &BankCodeView<'_>,
    resident_boot: ResidentBootView<'_>,
    observation: &BootCaptureObservationV1,
    edge: &IncomingTransferV1,
    destination_va: u32,
) -> Option<u32> {
    let bank_va_end = bank_code.va_end()?;
    let bank_entries = bank_entry_points(snapshots, bank_snap, bank_code.va_start, bank_va_end);

    let broad_cfg = &bank_snap.closure.cfg;
    let auth_cfg = &bank_snap.authority_closure.cfg;
    let broad_graph = CfgGraph::from_cfg(broad_cfg, bank_code.va_start, bank_va_end);
    let auth_graph = CfgGraph::from_cfg(auth_cfg, bank_code.va_start, bank_va_end);

    let broad_transfer = broad_cfg.blocks.iter().find(|block| {
        block.start_va == edge.block_start_va && block.end_va == edge.block_end_va
    })?;
    let auth_transfer = auth_cfg.blocks.iter().find(|block| {
        edge.source_site_va >= block.start_va && edge.source_site_va < block.end_va
    })?;

    // Case A: the incoming edge itself is the nonzero taken branch of a
    // zero-guarded conditional branch targeting `destination_va`.
    if matches!(
        edge.kind,
        ConcreteTransferKind::BranchTaken { .. } | ConcreteTransferKind::BranchLikelyTaken { .. }
    ) {
        if !broad_graph.has_interior_entry(
            broad_transfer.start_va,
            broad_transfer.end_va,
            &bank_entries,
        ) && !auth_graph.has_interior_entry(
            auth_transfer.start_va,
            auth_transfer.end_va,
            &bank_entries,
        ) {
            if let (Some(broad_guard), Some(auth_guard)) = (
                analyze_zero_guard_branch(broad_transfer, bank_code, resident_boot, observation),
                analyze_zero_guard_branch(auth_transfer, bank_code, resident_boot, observation),
            ) {
                if broad_guard.nonzero_arm == destination_va
                    && auth_guard.nonzero_arm == destination_va
                    && broad_guard.guard_va == auth_guard.guard_va
                    && broad_guard.zero_arm != broad_guard.nonzero_arm
                {
                    return Some(broad_guard.guard_va);
                }
            }
        }
    }

    // Case B: the transfer block is strictly edge-dominated by the nonzero arm
    // of a zero-guarded conditional branch in the same bank (verified in BOTH
    // the broad CFG and the authority CFG).
    for broad_guard_block in &broad_cfg.blocks {
        let Some(guard) =
            analyze_zero_guard_branch(broad_guard_block, bank_code, resident_boot, observation)
        else {
            continue;
        };
        if !broad_graph.strictly_edge_dominated(
            &bank_entries,
            broad_guard_block.start_va,
            broad_guard_block.end_va,
            guard.nonzero_arm,
            broad_transfer.start_va,
            broad_transfer.end_va,
        ) {
            continue;
        }
        let branch_pc = broad_guard_block.end_va - 8;
        let Some(auth_guard_block) = auth_cfg
            .blocks
            .iter()
            .find(|block| block.end_va.checked_sub(8) == Some(branch_pc))
        else {
            continue;
        };
        let Some(auth_guard) =
            analyze_zero_guard_branch(auth_guard_block, bank_code, resident_boot, observation)
        else {
            continue;
        };
        if auth_guard.guard_va != guard.guard_va || auth_guard.nonzero_arm != guard.nonzero_arm {
            continue;
        }
        if auth_graph.strictly_edge_dominated(
            &bank_entries,
            auth_guard_block.start_va,
            auth_guard_block.end_va,
            auth_guard.nonzero_arm,
            auth_transfer.start_va,
            auth_transfer.end_va,
        ) {
            return Some(guard.guard_va);
        }
    }

    None
}

/// Identify `outside_all_mappings` destinations in `audit` that qualify as
/// fail-closed guarded unmapped exits. Fails closed (returns empty) whenever
/// `observation` is absent or any eligibility criterion is unmet.
pub fn guarded_unmapped_exits_v1(
    snapshots: &[ProgramSnapshotV1],
    audit: &[UnsupportedDestinationAuditV1],
    banks: &[BankCodeView<'_>],
    observation: Option<&BootCaptureObservationV1>,
) -> Vec<GuardedUnmappedExitV1> {
    let Some(observation) = observation else {
        return Vec::new();
    };
    if observation.has_unobservable_jump_chain_fetch() {
        return Vec::new();
    }
    let Some(resident_boot) = ResidentBootView::from_banks(banks) else {
        return Vec::new();
    };

    let code_by_name: BTreeMap<&str, BankCodeView<'_>> =
        banks.iter().copied().map(|view| (view.bank, view)).collect();
    let snap_by_name: BTreeMap<&str, &BankSnapshotV1> = snapshots
        .iter()
        .flat_map(|snapshot| &snapshot.banks)
        .map(|bank| (bank.input.bank.as_str(), bank))
        .collect();

    let mut admitted = Vec::new();
    for entry in audit {
        if entry.reason != DestinationReason::OutsideAllMappings
            || entry.trap_stub_region().is_some()
            || entry.incoming.is_empty()
            || !entry.destination_va.is_multiple_of(4)
            || !entry
                .incoming
                .iter()
                .all(|edge| edge.kind.names_static_target())
        {
            continue;
        }
        let Some(target_pa) = direct_mapped_physical_address(entry.destination_va) else {
            continue;
        };
        // Reject physical page 0 (`[0x0000, 0x1000)`): vector/boot-global
        // writes below `0x400` are outside the general guest-write bitmap, so
        // page 0 cannot be certified completely unwritten.
        if !(PAGE_BYTES..MAX_BOOT_CAPTURE_RDRAM_BYTES).contains(&target_pa) {
            continue;
        }
        let page_start = target_pa & !(PAGE_BYTES - 1);
        let Some(page_end) = page_start.checked_add(PAGE_BYTES) else {
            continue;
        };
        if page_end > MAX_BOOT_CAPTURE_RDRAM_BYTES
            || observation.was_phys_range_written(page_start, page_end)
            || observation.was_phys_range_executed(page_start, page_end)
        {
            continue;
        }

        let mut guard_word_vas = BTreeSet::new();
        let mut transfer_site_vas = BTreeSet::new();
        let mut all_edges_guarded = true;
        for edge in &entry.incoming {
            let (Some(&bank_snap), Some(&bank_code)) = (
                snap_by_name.get(edge.bank.as_str()),
                code_by_name.get(edge.bank.as_str()),
            ) else {
                all_edges_guarded = false;
                break;
            };
            let Some(guard_va) = prove_edge_guarded(
                snapshots,
                bank_snap,
                &bank_code,
                resident_boot,
                observation,
                edge,
                entry.destination_va,
            ) else {
                all_edges_guarded = false;
                break;
            };
            guard_word_vas.insert(guard_va);
            transfer_site_vas.insert(edge.source_site_va);
        }

        if all_edges_guarded {
            admitted.push(GuardedUnmappedExitV1 {
                destination_va: entry.destination_va,
                guard_word_vas: guard_word_vas.into_iter().collect(),
                transfer_site_vas: transfer_site_vas.into_iter().collect(),
            });
        }
    }
    admitted.sort_by_key(|exit| exit.destination_va);
    admitted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::closure::unsupported_destination_audit_v1;
    use crate::facts::{
        executable_range_subject, function_entry_subject, BankAddr, CandidateDetector, Fact,
        FunctionEntryEvidence, ProloguePattern, ProofState, RomAddressSpace,
    };
    use crate::normalize;
    use crate::snapshot::{compose_materialized_bank_v1, MaterializedBankInput};
    use crate::{FactDb, NormalizedRom};

    const BASE: u32 = 0x8000_1000;
    const ROM_START: u32 = 0x1000;
    const UNMAPPED_EXPANSION_TARGET: u32 = 0x8040_2000;
    const NOP: u32 = 0;
    const JR_RA: u32 = 0x03e0_0008;

    fn asm(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    fn jal(target: u32) -> u32 {
        0x0c00_0000 | ((target >> 2) & 0x03ff_ffff)
    }

    fn rom_with_bank(bank: &[u8]) -> NormalizedRom {
        let mut bytes = vec![0u8; ROM_START as usize + bank.len()];
        bytes[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        bytes[8..12].copy_from_slice(&BASE.to_be_bytes());
        bytes[ROM_START as usize..].copy_from_slice(bank);
        normalize(&bytes).unwrap()
    }

    fn facts_for(byte_len: u32, roots: &[u32]) -> FactDb {
        let mut facts = FactDb::new();
        let mapping = facts.insert(Fact::RomMapping {
            bank: "boot".into(),
            rom_space: RomAddressSpace::Physical,
            rom_start: ROM_START,
            rom_end: ROM_START + byte_len,
            va_start: BASE,
            va_end: BASE + byte_len,
        });
        facts
            .conclude("bank:boot", ProofState::Proven, vec![mapping], "test")
            .unwrap();
        let executable = facts.insert(Fact::ExecutableRange {
            bank: "boot".into(),
            va_start: BASE,
            va_end: BASE + byte_len,
        });
        facts
            .conclude(
                executable_range_subject("boot", BASE, BASE + byte_len),
                ProofState::Proven,
                vec![executable],
                "test",
            )
            .unwrap();
        for &entry in roots {
            let target = BankAddr::new("boot", entry);
            let claim = facts.insert(Fact::FunctionEntryClaim {
                target: target.clone(),
                detector: CandidateDetector::ProloguePattern,
                evidence: FunctionEntryEvidence::Prologue {
                    stack_adjust: target.clone(),
                    frame_size: 16,
                    pattern: ProloguePattern::LeafWithMatchedRestore,
                    corroborating_site: BankAddr::new("boot", entry + 4),
                },
                proposed_state: ProofState::Proven,
            });
            facts
                .conclude(
                    function_entry_subject(&target),
                    ProofState::Proven,
                    vec![claim],
                    "test",
                )
                .unwrap();
        }
        facts
    }

    fn compose_boot(bytes: &[u8], roots: &[u32]) -> ProgramSnapshotV1 {
        let rom = rom_with_bank(bytes);
        let facts = facts_for(bytes.len() as u32, roots);
        compose_materialized_bank_v1(
            &rom,
            &facts,
            MaterializedBankInput {
                bank: "boot",
                va_start: BASE,
                bytes,
                seed_roots: roots,
            },
        )
        .unwrap()
    }

    fn guarded_program_bytes(guard_initial_word: u32, extra_unguarded_call: bool) -> Vec<u8> {
        // Guard word sits at BASE + 0x40 (phys 0x1040).
        // BASE + 0x00: lui   $v0, 0x8000
        // BASE + 0x04: addiu $sp, $sp, -0x20   (unrelated prologue stack op)
        // BASE + 0x08: lw    $v0, 0x1040($v0)
        // BASE + 0x0C: sw    $ra, 0x14($sp)    (stack save after load)
        // BASE + 0x10: beq   $v0, $zero, BASE + 0x20 (+3 words from 0x14)
        // BASE + 0x14: nop
        // BASE + 0x18: jal   UNMAPPED_EXPANSION_TARGET
        // BASE + 0x1C: nop
        // BASE + 0x20: jr    $ra
        // BASE + 0x24: addiu $sp, $sp, 0x20
        // Optional second root at BASE + 0x28: unguarded `jal UNMAPPED_EXPANSION_TARGET; nop; jr $ra; nop`
        let mut words = vec![
            0x3c02_8000, // lui $v0, 0x8000
            0x27bd_ffe0, // addiu $sp, $sp, -0x20
            0x8c42_1040, // lw $v0, 0x1040($v0)
            0xafbf_0014, // sw $ra, 0x14($sp)
            0x1040_0003, // beq $v0, $zero, BASE + 0x20
            NOP,
            jal(UNMAPPED_EXPANSION_TARGET),
            NOP,
            JR_RA,
            0x27bd_0020, // addiu $sp, $sp, 0x20
        ];
        if extra_unguarded_call {
            words.extend_from_slice(&[jal(UNMAPPED_EXPANSION_TARGET), NOP, JR_RA, NOP]);
        }
        words.resize(16, 0);
        words.push(guard_initial_word);
        asm(&words)
    }

    #[test]
    fn admits_strictly_dominated_zero_guarded_unmapped_call_with_clean_capture() {
        let bytes = guarded_program_bytes(0, false);
        let snapshot = compose_boot(&bytes, &[BASE]);
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snapshot));
        assert_eq!(audit.len(), 1);

        let view = [BankCodeView {
            bank: "boot",
            va_start: BASE,
            bytes: &bytes,
            is_resident_boot: true,
        }];
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[0x1000, 0x1010]);
        let admitted = guarded_unmapped_exits_v1(
            std::slice::from_ref(&snapshot),
            &audit,
            &view,
            Some(&clean_obs),
        );
        assert_eq!(
            admitted,
            vec![GuardedUnmappedExitV1 {
                destination_va: UNMAPPED_EXPANSION_TARGET,
                guard_word_vas: vec![BASE + 0x40],
                transfer_site_vas: vec![BASE + 0x18],
            }]
        );

        // Cold run (no capture observation) fails closed.
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&snapshot),
            &audit,
            &view,
            None,
        )
        .is_empty());
    }

    #[test]
    fn rejects_nonzero_initialized_or_observed_written_guard_or_written_target_page() {
        // Non-zero initial boot word -> rejected.
        let nonzero_bytes = guarded_program_bytes(1, false);
        let nonzero_snap = compose_boot(&nonzero_bytes, &[BASE]);
        let nonzero_audit = unsupported_destination_audit_v1(std::slice::from_ref(&nonzero_snap));
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[]);
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&nonzero_snap),
            &nonzero_audit,
            &[BankCodeView {
                bank: "boot",
                va_start: BASE,
                bytes: &nonzero_bytes,
                is_resident_boot: true,
            }],
            Some(&clean_obs),
        )
        .is_empty());

        // Zero initial boot word, but guard word written during capture -> rejected.
        let zero_bytes = guarded_program_bytes(0, false);
        let zero_snap = compose_boot(&zero_bytes, &[BASE]);
        let zero_audit = unsupported_destination_audit_v1(std::slice::from_ref(&zero_snap));
        let view = [BankCodeView {
            bank: "boot",
            va_start: BASE,
            bytes: &zero_bytes,
            is_resident_boot: true,
        }];
        let guard_written_obs = BootCaptureObservationV1::from_observed_phys_words(&[0x1040], &[]);
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&zero_snap),
            &zero_audit,
            &view,
            Some(&guard_written_obs),
        )
        .is_empty());

        // Target page written during capture -> rejected.
        let target_written_obs =
            BootCaptureObservationV1::from_observed_phys_words(&[0x0040_2100], &[]);
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&zero_snap),
            &zero_audit,
            &view,
            Some(&target_written_obs),
        )
        .is_empty());

        // Target page fetched during capture -> rejected.
        let target_fetched_obs =
            BootCaptureObservationV1::from_observed_phys_words(&[], &[0x0040_2000]);
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&zero_snap),
            &zero_audit,
            &view,
            Some(&target_fetched_obs),
        )
        .is_empty());
    }

    #[test]
    fn rejects_alternate_entry_or_second_unguarded_call_site() {
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[]);

        // Alternate static root directly at the JAL block bypasses the guard -> rejected.
        let bytes = guarded_program_bytes(0, false);
        let alt_snap = compose_boot(&bytes, &[BASE, BASE + 0x18]);
        let alt_audit = unsupported_destination_audit_v1(std::slice::from_ref(&alt_snap));
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&alt_snap),
            &alt_audit,
            &[BankCodeView {
                bank: "boot",
                va_start: BASE,
                bytes: &bytes,
                is_resident_boot: true,
            }],
            Some(&clean_obs),
        )
        .is_empty());

        // Second unguarded call site to the same unmapped target -> rejected.
        let two_site_bytes = guarded_program_bytes(0, true);
        let two_site_snap = compose_boot(&two_site_bytes, &[BASE, BASE + 0x28]);
        let two_site_audit = unsupported_destination_audit_v1(std::slice::from_ref(&two_site_snap));
        assert!(guarded_unmapped_exits_v1(
            std::slice::from_ref(&two_site_snap),
            &two_site_audit,
            &[BankCodeView {
                bank: "boot",
                va_start: BASE,
                bytes: &two_site_bytes,
                is_resident_boot: true,
            }],
            Some(&clean_obs),
        )
        .is_empty());
    }

    #[test]
    fn rejects_inverted_polarity_clobbered_register_and_pre_load_non_stack_store() {
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[]);
        let cases: &[(&str, [u32; 8])] = &[
            (
                "inverted polarity: bne skips JAL so zero takes JAL",
                [
                    0x3c02_8000, // lui $v0, 0x8000
                    0x8c42_1040, // lw $v0, 0x1040($v0)
                    0x1440_0003, // bne $v0, $zero, BASE + 0x18
                    NOP,
                    jal(UNMAPPED_EXPANSION_TARGET),
                    NOP,
                    JR_RA,
                    NOP,
                ],
            ),
            (
                "register clobbered between lw and beq",
                [
                    0x3c02_8000, // lui $v0, 0x8000
                    0x8c42_1040, // lw $v0, 0x1040($v0)
                    0x2442_0001, // addiu $v0, $v0, 1
                    0x1040_0003, // beq $v0, $zero, BASE + 0x1C
                    NOP,
                    jal(UNMAPPED_EXPANSION_TARGET),
                    NOP,
                    JR_RA,
                ],
            ),
            (
                "non-stack store before lw taints immutable zero",
                [
                    0x3c02_8000, // lui $v0, 0x8000
                    0xac43_1040, // sw $v1, 0x1040($v0)
                    0x8c42_1040, // lw $v0, 0x1040($v0)
                    0x1040_0003, // beq $v0, $zero, BASE + 0x1C
                    NOP,
                    jal(UNMAPPED_EXPANSION_TARGET),
                    NOP,
                    JR_RA,
                ],
            ),
        ];

        for (label, prefix) in cases {
            let mut words = prefix.to_vec();
            words.push(NOP);
            words.resize(16, 0);
            words.push(0); // guard word = 0 at BASE + 0x40
            let bytes = asm(&words);
            let snap = compose_boot(&bytes, &[BASE]);
            let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snap));
            assert_eq!(audit.len(), 1, "{label}");
            let admitted = guarded_unmapped_exits_v1(
                std::slice::from_ref(&snap),
                &audit,
                &[BankCodeView {
                    bank: "boot",
                    va_start: BASE,
                    bytes: &bytes,
                    is_resident_boot: true,
                }],
                Some(&clean_obs),
            );
            assert!(admitted.is_empty(), "must reject {label}: {admitted:?}");
        }
    }

    #[test]
    fn rejects_linking_branch_guard_whose_callee_returns_to_fallthrough() {
        // BGEZAL $v0, +3 calls the returning helper at BASE+0x18 when guard == 0;
        // that helper executes `jr $ra` and returns directly into `jal unmapped`
        // at BASE+0x10, bypassing domination if link branches were admitted.
        let mut words = vec![
            0x3c02_8000, // lui $v0, 0x8000
            0x8c42_1040, // lw  $v0, 0x1040($v0)
            0x0451_0003, // bgezal $v0, BASE + 0x18
            NOP,
            jal(UNMAPPED_EXPANSION_TARGET), // BASE + 0x10
            NOP,
            JR_RA, // BASE + 0x18: returning callee
            NOP,
        ];
        words.resize(16, 0);
        words.push(0); // guard word = 0 at BASE + 0x40
        let bytes = asm(&words);
        let snap = compose_boot(&bytes, &[BASE]);
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snap));
        assert_eq!(audit.len(), 1);
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[]);
        let admitted = guarded_unmapped_exits_v1(
            std::slice::from_ref(&snap),
            &audit,
            &[BankCodeView {
                bank: "boot",
                va_start: BASE,
                bytes: &bytes,
                is_resident_boot: true,
            }],
            Some(&clean_obs),
        );
        assert!(admitted.is_empty(), "link branch must be rejected: {admitted:?}");
    }

    #[test]
    fn rejects_pre_load_stack_store_before_guard_load() {
        // Pre-load `sw $t0, 0($sp)` before `lw $v0, guard` must taint the load
        // because an unobserved caller could point `$sp` at the guard word.
        let mut words = vec![
            0x3c02_8000, // lui $v0, 0x8000
            0xafa8_0000, // sw  $t0, 0($sp)  <-- pre-load store via $sp
            0x8c42_1040, // lw  $v0, 0x1040($v0)
            0x1040_0003, // beq $v0, $zero, BASE + 0x1C
            NOP,
            jal(UNMAPPED_EXPANSION_TARGET),
            NOP,
            JR_RA,
            NOP,
        ];
        words.resize(16, 0);
        words.push(0); // guard word = 0 at BASE + 0x40
        let bytes = asm(&words);
        let snap = compose_boot(&bytes, &[BASE]);
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snap));
        assert_eq!(audit.len(), 1);
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[]);
        let admitted = guarded_unmapped_exits_v1(
            std::slice::from_ref(&snap),
            &audit,
            &[BankCodeView {
                bank: "boot",
                va_start: BASE,
                bytes: &bytes,
                is_resident_boot: true,
            }],
            Some(&clean_obs),
        );
        assert!(
            admitted.is_empty(),
            "pre-load $sp store must reject guard admission: {admitted:?}"
        );
    }

    #[test]
    fn rejects_unmapped_target_on_physical_page_zero() {
        // Unmapped target 0x8000_0800 lies on physical page 0 ([0x0000, 0x1000)),
        // which shares a page with low-memory exception vectors below 0x400.
        let page0_target = 0x8000_0800u32;
        let mut words = vec![
            0x3c02_8000, // lui $v0, 0x8000
            0x8c42_1040, // lw  $v0, 0x1040($v0)
            0x1040_0003, // beq $v0, $zero, BASE + 0x18
            NOP,
            jal(page0_target),
            NOP,
            JR_RA,
            NOP,
        ];
        words.resize(16, 0);
        words.push(0);
        let bytes = asm(&words);
        let snap = compose_boot(&bytes, &[BASE]);
        let audit = unsupported_destination_audit_v1(std::slice::from_ref(&snap));
        assert_eq!(audit.len(), 1);
        let clean_obs = BootCaptureObservationV1::from_observed_phys_words(&[], &[]);
        let admitted = guarded_unmapped_exits_v1(
            std::slice::from_ref(&snap),
            &audit,
            &[BankCodeView {
                bank: "boot",
                va_start: BASE,
                bytes: &bytes,
                is_resident_boot: true,
            }],
            Some(&clean_obs),
        );
        assert!(
            admitted.is_empty(),
            "physical page 0 target must be rejected: {admitted:?}"
        );
    }
}
