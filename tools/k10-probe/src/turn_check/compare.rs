//! Compares chosen native turns of a running game with the dynamic lane (#1122).
//!
//! The comparison is the one of `fn64-cpu-runtime/tests/native_turns.rs`. The
//! native turn runs live. A worker thread runs the dynamic lane from a copy of the
//! state in front of it and takes the devices from a log, so it cannot reach the
//! game. All state of a lane outside registers and memory is per thread.
//!
//! A program without generated banks has no native turns. There, dynamic turns are
//! the cases, so the check runs against itself: any difference is its own fault.

#![allow(dead_code, unused_imports)]

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::{mpsc, OnceLock};

include!("../../../../crates/fn64-cpu-runtime/tests/support/native_turns_harness.rs");
include!("../../../../crates/fn64-cpu-runtime/tests/support/resident_turns_harness.rs");

// What the tests define behind the harness.
static PROGRAMS: &[Program] = &[];

fn run_bank(
    _: &CodeCatalog,
    _: BankId,
    _: ExecutionKey,
    _: InstructionBudget,
    _: &mut RecompContext,
    _: &mut Rdram<'_>,
) -> Result<BlockRun, NoInterpreter> {
    unreachable!("a turn outside kernel mode is not compared")
}

/// Stands for the error of the interpreter, which the probe does not have.
struct NoInterpreter {
    at: ExecutionKey,
}

impl NoInterpreter {
    fn into_cpu_fault(self) -> CpuFault {
        unreachable!("a turn outside kernel mode is not compared")
    }
}

/// One generated bank, as the driver has it.
pub struct BankTable {
    pub id: u64,
    pub words: &'static [u32],
    /// First address, offset in `words` and length of each block.
    pub spans: &'static [(u32, u32, u32)],
    pub shards: Vec<(u32, u32)>,
    /// Where one native turn is one dynamic turn. The rest has resident turns.
    pub fixed: Vec<Range<u32>>,
}

impl BankTable {
    fn extent(&self) -> Range<u32> {
        let end = self.spans.last().map_or(0, |&(va, _, len)| va + 4 * len);
        self.spans.first().map_or(0, |span| span.0)..end
    }

    fn word(&self, pc: u32) -> Option<u32> {
        let after = self.spans.partition_point(|&(va, ..)| va <= pc);
        let (va, offset, len) = *self.spans.get(after.checked_sub(1)?)?;
        let at = (pc - va) / 4;
        (at < len).then(|| self.words[(offset + at) as usize])
    }

    fn shard(&self, pc: u32) -> Option<(u32, u32)> {
        let after = self.shards.partition_point(|&(start, _)| start <= pc);
        let shard = *self.shards.get(after.checked_sub(1)?)?;
        (pc < shard.1).then_some(shard)
    }

    /// The one table of a program without generated banks: its code is what memory
    /// holds, in turns of fixed length.
    fn of_memory() -> Self {
        Self {
            id: 0,
            words: &[],
            spans: &[],
            shards: Vec::new(),
            fixed: std::iter::once(0..u32::MAX).collect(),
        }
    }

    fn is_memory(&self) -> bool {
        self.spans.is_empty()
    }

    fn is_fixed(&self, pc: u32) -> bool {
        self.fixed.iter().any(|range| range.contains(&pc))
    }
}

static TABLES: OnceLock<Vec<BankTable>> = OnceLock::new();

/// Called by the generated driver before the game starts.
pub fn describe(tables: Vec<BankTable>) {
    assert!(TABLES.set(tables).is_ok(), "the banks are described once");
}

/// Which turns are compared. Decided when a turn starts, from the course of the
/// game and a fixed seed, so every run takes the same ones.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Choice {
    pub limit: u32,
    /// The first calls of each entry.
    pub calls: u32,
    /// One more call in each doubling interval.
    pub later: bool,
}

impl std::str::FromStr for Choice {
    type Err = String;

    /// `LIMIT[,CALLS[,nolater]]`
    fn from_str(text: &str) -> Result<Self, String> {
        let number = |text: &str| text.parse::<u32>().map_err(|error| error.to_string());
        let mut parts = text.split(',');
        let choice = Self {
            limit: number(parts.next().unwrap_or(""))?,
            calls: parts.next().map_or(Ok(4), number)?,
            later: match parts.next() {
                None => true,
                Some("nolater") => false,
                Some(other) => return Err(format!("{other:?} is not `nolater`")),
            },
        };
        if parts.next().is_some() || !matches!(choice.calls, 1 | 2 | 4) {
            return Err("LIMIT[,CALLS[,nolater]] with 1, 2 or 4 calls".to_owned());
        }
        Ok(choice)
    }
}

/// Words from an entry on that one block can hold, and a slot behind them.
const BLOCK_WORDS: u32 = 66;

const SEED: &str = "1122-step2-v1";
/// Turns of each instruction form that are taken first, and how many per entry.
const RARE: u32 = 16;
const RARE_PER_ENTRY: u8 = 4;
const CALLS_AFTER_A_NEW_EXIT: u8 = 4;
/// A quarter of the limit is kept for the fields from here on.
const SECOND_HALF: u64 = 1_201;

/// Names of instruction forms, and how many compared turns ran each.
#[derive(Default)]
struct Forms {
    ids: HashMap<(u32, bool, bool), u16>,
    names: BTreeMap<String, u16>,
    turns: Vec<u32>,
    skipped: Vec<u32>,
}

impl Forms {
    /// The form of `word`: its instruction and COP0 register, in a slot or not, in
    /// code with fixed turns or not.
    fn id(&mut self, word: u32, slot: bool, fixed: bool) -> u16 {
        if let Some(&id) = self.ids.get(&(word, slot, fixed)) {
            return id;
        }
        let shown = format!("{:?}", fn64_cpu_runtime::decode(word));
        let mut name = shown.split([' ', '{']).next().unwrap().to_owned();
        if word >> 26 == 0x10 && word >> 25 & 1 == 0 {
            name += &format!(" {}", word >> 11 & 31);
        }
        name += if slot { ", in a slot" } else { "" };
        name += if fixed { ", fixed" } else { ", resident" };
        let next = self.names.len() as u16;
        let id = *self.names.entry(name).or_insert(next);
        self.turns.resize(self.names.len(), 0);
        self.skipped.resize(self.names.len(), 0);
        self.ids.insert((word, slot, fixed), id);
        id
    }
}

#[derive(Default)]
struct Entry {
    calls: u32,
    instructions: u64,
    compared: u32,
    /// Exits seen so far, by kind and target.
    exits: Vec<u64>,
    calls_after_exit: u8,
    rare: u8,
    /// Every form from here on was taken often enough. That stays so.
    no_rare_left: bool,
    /// Seeded call of the next interval, and the interval.
    later: Option<(u32, u32)>,
    /// A compared turn stored a byte or a half word.
    short_store: bool,
}

struct Bank {
    table: &'static BankTable,
    start: u32,
    entries: Vec<Entry>,
}

#[derive(Default, Debug)]
struct Report {
    compared: [u32; 2],
    refused: u32,
    known: BTreeMap<String, u32>,
    skipped: BTreeMap<&'static str, u32>,
    findings: Vec<String>,
    findings_not_shown: u32,
    /// Cases during which another thread changed the memory of the game.
    disturbed: u32,
    accesses: u64,
    capture: std::time::Duration,
    compare: std::time::Duration,
}

impl Report {
    fn cases(&self) -> u32 {
        self.compared.iter().sum::<u32>()
            + self.refused
            + self.known.values().sum::<u32>()
            + self.skipped.values().sum::<u32>()
            + self.findings.len() as u32
            + self.findings_not_shown
    }
}

/// What the worker needs for one case. `RecompContext`, bytes and plain values
/// only: nothing here points into the game.
struct LiveTurn {
    at: String,
    bank: usize,
    entry: ExecutionKey,
    budget: u32,
    before: Machine,
    native: Left,
    /// What the turn may run, if no generated bank holds it.
    words: Vec<u32>,
}

/// A chosen turn that is running.
struct OpenTurn {
    bank: usize,
    entry: ExecutionKey,
    budget: u32,
    started: std::time::Instant,
    before: Machine,
    epoch: u64,
    words: Vec<u32>,
}

enum Verdict {
    Same,
    Refused,
    Known(Known),
    Found(String),
}

struct Worker {
    cases: mpsc::SyncSender<LiveTurn>,
    verdicts: mpsc::Receiver<(Verdict, LiveTurn)>,
}

struct Game {
    choice: Choice,
    banks: Vec<Bank>,
    forms: Forms,
    worker: Worker,
    report: Report,
    fields: fn() -> u64,
    options: Options,
    list: Option<std::io::BufWriter<std::fs::File>>,
}

/// What a run writes beside its report.
#[derive(Clone, Default)]
pub(super) struct Options {
    /// Every case with its verdict, then every entry that ran.
    pub(super) list: Option<std::path::PathBuf>,
    /// The number of a case, and where the state in front of it goes.
    pub(super) save: Option<(u32, std::path::PathBuf)>,
}

thread_local! {
    static OPEN: std::cell::RefCell<Option<OpenTurn>> = const { std::cell::RefCell::new(None) };
    static GAME: std::cell::RefCell<Option<Game>> = const { std::cell::RefCell::new(None) };
    /// Set while a chosen turn runs.
    static LOG: std::cell::RefCell<Option<Log>> = const { std::cell::RefCell::new(None) };
    static STORES: std::cell::RefCell<Vec<GuestWriteEvent>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static LIVE: std::cell::Cell<Option<Hooks>> = const { std::cell::Cell::new(None) };
}

/// The hooks of the live program, which the logging ones call.
#[derive(Clone, Copy)]
struct Hooks {
    read: fn(u64) -> Option<u32>,
    write: fn(u64, u32) -> bool,
    stored: fn(GuestWriteEvent),
    line: Option<fn() -> bool>,
    held: Option<fn() -> bool>,
}

fn live() -> Hooks {
    LIVE.get().expect("the logging hooks are in place")
}

/// Run a device access of the game and note it with what it charged.
fn logged<T>(
    write: bool,
    address: u64,
    run: impl FnOnce() -> T,
    value: impl Fn(&T) -> Option<u32>,
) -> T {
    let open = mmio_stall_cycles();
    let result = run();
    LOG.with_borrow_mut(|log| {
        if let Some(log) = log {
            let stall = mmio_stall_cycles() - open;
            let value = value(&result);
            log.accesses.push(Access {
                write,
                address,
                value,
                stall,
            });
        }
    });
    result
}

fn logged_read(address: u64) -> Option<u32> {
    logged(false, address, || (live().read)(address), |value| *value)
}

fn logged_write(address: u64, value: u32) -> bool {
    logged(
        true,
        address,
        || (live().write)(address, value),
        |done| done.then_some(value),
    )
}

fn logged_store(event: GuestWriteEvent) {
    if LOG.with_borrow(Option::is_some) {
        STORES.with_borrow_mut(|stores| stores.push(event));
    }
    (live().stored)(event);
}

fn logged_level(held: bool, probe: Option<fn() -> bool>) -> bool {
    let up = probe.is_some_and(|probe| probe());
    LOG.with_borrow_mut(|log| {
        if let Some(log) = log {
            let accesses = log.accesses.len();
            log.levels.push(Level { held, accesses, up });
        }
    });
    up
}

fn logged_line() -> bool {
    logged_level(false, live().line)
}

fn logged_held() -> bool {
    logged_level(true, live().held)
}

/// Put the logging hooks in front of those of the live program. Installing device
/// hooks clears stalls, cache tags and a requested interrupt window, so this is
/// only right in front of the first turn.
fn install_hooks() {
    assert!(
        fn64_cpu_runtime::mmio_elapsed_cycles() == 0
            && cpi::icache_tags() == {
                let tags = cpi::icache_tags();
                cpi::reset_icache();
                let cold = cpi::icache_tags();
                cpi::restore_icache_tags(&tags);
                cold
            },
        "turn-check: the game ran before the first turn was seen"
    );
    let (read, write) = fn64_cpu_runtime::set_mmio_hooks(Some(logged_read), Some(logged_write));
    let stored = fn64_cpu_runtime::set_write_observer(Some(logged_store));
    let line = fn64_cpu_runtime::set_rcp_interrupt_line(Some(logged_line));
    let held = fn64_cpu_runtime::set_held_thread_switch(Some(logged_held));
    LIVE.set(Some(Hooks {
        read: read.expect("the live program reads devices"),
        write: write.expect("the live program writes devices"),
        stored: stored.expect("the live program observes stores"),
        line,
        held,
    }));
}

/// Compare the turns that `choice` names from now on. `fields` tells how far the
/// game is.
pub(super) fn start(choice: Choice, options: Options, fields: fn() -> u64) {
    let tables = TABLES.get_or_init(|| vec![BankTable::of_memory()]);
    start_with(tables, choice, options, fields);
}

fn start_with(tables: &'static [BankTable], choice: Choice, options: Options, fields: fn() -> u64) {
    let banks = tables.iter().map(|table| {
        let extent = if table.is_memory() {
            0x8000_0000..0x8080_0000
        } else {
            table.extent()
        };
        let entries = (0..extent.len() / 4).map(|_| Entry::default()).collect();
        let start = extent.start;
        Bank {
            table,
            start,
            entries,
        }
    });
    GAME.set(Some(Game {
        choice,
        banks: banks.collect(),
        forms: Forms::default(),
        worker: Worker::start(tables),
        report: Report::default(),
        fields,
        list: options.list.as_ref().map(|path| {
            std::io::BufWriter::new(std::fs::File::create(path).expect("create --turn-list"))
        }),
        options,
    }));
}

/// In front of the first turn of either lane.
pub(super) fn before_first_turn() {
    if GAME.with_borrow(Option::is_some) && LIVE.get().is_none() {
        install_hooks();
    }
}

fn memory_of(mem: &Rdram<'_>) -> Vec<u8> {
    mem.as_slice().to_vec()
}

/// The machine as it stands. Reads the open stalls and takes nothing.
fn capture(ctx: &RecompContext, mem: &Rdram<'_>) -> Machine {
    let open = mmio_stall_cycles();
    // `half_count` sees the open stalls too.
    let odd = half_count(ctx) != (open % 2 == 1);
    Machine {
        ctx: ctx.clone(),
        storage: memory_of(mem),
        icache: cpi::icache_tags().to_vec(),
        count_phase: odd.into(),
        open,
        log: None,
    }
}

/// `exit` as it was before the live program asked to look at a store. The lane of
/// the worker keeps no code.
fn without_watch(exit: BlockExit) -> BlockExit {
    match exit {
        BlockExit::ExecutableWriteResolveCall {
            source_bank,
            target_pc,
            resume,
        } => BlockExit::ResolveCall {
            source_bank,
            target_pc,
            resume,
        },
        BlockExit::ExecutableWriteFault(fault) => BlockExit::Fault(fault),
        exit => exit,
    }
}

/// Start to log the turn at `entry` if it is one of the chosen ones.
fn begin(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &RecompContext,
    mem: &Rdram<'_>,
) -> Option<OpenTurn> {
    let (bank, words) = GAME.with_borrow_mut(|game| {
        let game = game.as_mut()?;
        let bank = game.choose(entry, ctx, mem)?;
        let first = entry.pc.get();
        let words = if game.banks[bank].table.is_memory() {
            let words = (first..first + 4 * BLOCK_WORDS).step_by(4);
            words.map_while(|pc| memory_word(mem, pc)).collect()
        } else {
            Vec::new()
        };
        Some((bank, words))
    })?;
    let started = std::time::Instant::now();
    let before = capture(ctx, mem);
    LOG.set(Some(Log::default()));
    STORES.with_borrow_mut(Vec::clear);
    Some(OpenTurn {
        bank,
        entry,
        budget: budget.get(),
        started,
        before,
        epoch: fn64_cpu_runtime::guest_write_epoch(),
        words,
    })
}

/// Compare the turn that `begin` opened, which ended with `run`.
fn end(open: OpenTurn, run: BlockRun, ctx: &RecompContext, mem: &Rdram<'_>) {
    let epoch = fn64_cpu_runtime::guest_write_epoch() - open.epoch;
    let log = LOG.take().expect("the turn was logged");
    let after = capture(ctx, mem);
    let before = open.before;
    let exit = without_watch(run.exit);
    let native = Left {
        retired: run.instructions,
        stall: after.open - before.open,
        device_stall: log.accesses.iter().map(|access| access.stall).sum(),
        blocks: 1,
        first_block: None,
        exit: left_through(&exit),
        next: goes_on_at(&exit),
        raw: Ok(exit),
        devices: (log.accesses.iter())
            .filter_map(|access| {
                let kind = if access.write { 'w' } else { 'r' };
                Some((kind, access.address, access.value?))
            })
            .collect(),
        accesses: log.accesses.clone(),
        writes: STORES.take(),
        epoch,
        half_count: after.count_phase == 1,
        // Requests that are still open cannot be read without taking them.
        window: None,
        requests: [false; 3],
        machine: after,
    };
    let turn = LiveTurn {
        at: String::new(),
        bank: open.bank,
        entry: open.entry,
        budget: open.budget,
        before: Machine {
            log: Some(log),
            ..before
        },
        native,
        words: open.words,
    };
    GAME.with_borrow_mut(|game| {
        let game = game.as_mut().unwrap();
        game.report.capture += open.started.elapsed();
        game.compare(turn, mem);
    });
}

fn note_end(entry: ExecutionKey, run: BlockRun) {
    GAME.with_borrow_mut(|game| {
        if let Some(game) = game {
            game.ran(entry, run);
        }
    });
}

/// Run a native turn, and compare it if it is one of the chosen ones.
pub(super) fn native(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    run: impl FnOnce(&mut RecompContext, &mut Rdram<'_>) -> BlockRun,
) -> BlockRun {
    let open = begin(entry, budget, ctx, mem);
    let run = run(ctx, mem);
    if let Some(open) = open {
        end(open, run, ctx, mem);
    }
    note_end(entry, run);
    run
}

/// Whether dynamic turns are the cases of this run.
fn compares_dynamic_turns() -> bool {
    GAME.with_borrow(|game| {
        let banks = game.as_ref().map(|game| &game.banks);
        banks.is_some_and(|banks| banks[0].table.is_memory())
    })
}

pub(super) fn dynamic_enter(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &RecompContext,
    mem: &Rdram<'_>,
) {
    if compares_dynamic_turns() {
        OPEN.set(begin(entry, budget, ctx, mem));
    }
}

/// `run` is `None` if the catalog admits no block there.
pub(super) fn dynamic_leave(
    entry: ExecutionKey,
    run: Option<BlockRun>,
    ctx: &RecompContext,
    mem: &Rdram<'_>,
) {
    if !compares_dynamic_turns() {
        return;
    }
    if let Some(open) = OPEN.take() {
        end(open, run.expect("the catalog admits the block"), ctx, mem);
    }
    if let Some(run) = run {
        note_end(entry, run);
    }
}

fn memory_word(mem: &Rdram<'_>, pc: u32) -> Option<u32> {
    let unmapped = (0x8000_0000..0xc000_0000).contains(&pc) && pc % 4 == 0;
    let physical = unmapped.then_some(pc & 0x1fff_ffff)?;
    let inside = physical as usize + 4 <= mem.as_slice().len();
    mem.physical_rdram_word(physical).filter(|_| inside)
}

fn digest(parts: &[&[u8]]) -> u64 {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    hash.update(SEED);
    for part in parts {
        hash.update((part.len() as u32).to_be_bytes());
        hash.update(part);
    }
    u64::from_be_bytes(hash.finalize()[..8].try_into().unwrap())
}

impl Game {
    fn entry(&mut self, key: ExecutionKey) -> Option<(usize, &mut Entry)> {
        let id = key.bank.get();
        let of_table = |bank: &Bank| bank.table.is_memory() || bank.table.id == id;
        let index = self.banks.iter().position(of_table)?;
        let bank = &mut self.banks[index];
        let at = key.pc.get().checked_sub(bank.start)? / 4;
        Some((index, bank.entries.get_mut(at as usize)?))
    }

    /// The forms from `pc` on along straight code, up to the end of its shard.
    fn forms_from(&mut self, bank: usize, pc: u32, mem: &Rdram<'_>) -> Vec<u16> {
        let table = self.banks[bank].table;
        let end = if table.is_memory() {
            pc + 4 * BLOCK_WORDS
        } else {
            table.shard(pc).map_or(pc, |shard| shard.1)
        };
        let (fixed, mut slot) = (table.is_fixed(pc), false);
        let mut found = Vec::new();
        for at in (pc..end).step_by(4) {
            let word = if table.is_memory() {
                memory_word(mem, at)
            } else {
                table.word(at)
            };
            let Some(word) = word else {
                break;
            };
            found.push(self.forms.id(word, slot, fixed));
            if slot || word == ERET {
                break;
            }
            slot = fn64_cpu_runtime::decode(word).has_delay_slot();
        }
        found
    }

    /// The bank of a chosen turn.
    fn choose(&mut self, key: ExecutionKey, ctx: &RecompContext, mem: &Rdram<'_>) -> Option<usize> {
        let (choice, pc) = (self.choice, key.pc.get());
        let (bank, entry) = self.entry(key)?;
        entry.calls += 1;
        let (calls, look) = (
            entry.calls,
            !entry.no_rare_left && entry.rare < RARE_PER_ENTRY,
        );
        let rare = look && {
            let forms = self.forms_from(bank, pc, mem);
            (forms.iter()).any(|&form| self.forms.turns[form as usize] < RARE)
        };
        let table = self.banks[bank].table;
        let fixed = table.is_fixed(pc);
        let (_, entry) = self.entry(key)?;
        entry.no_rare_left |= look && !rare;
        entry.rare += u8::from(rare);
        let after_exit = entry.calls_after_exit > 0;
        entry.calls_after_exit -= u8::from(after_exit);
        let mut later = false;
        if choice.later && calls > 4 {
            let interval = (calls - 1).ilog2();
            let (known, call) = entry.later.unwrap_or((0, 0));
            let call = if known == interval {
                call
            } else {
                let form: &[u8] = if fixed { b"fixed" } else { b"resident" };
                let parts = [
                    &table.id.to_be_bytes()[..],
                    form,
                    &pc.to_be_bytes(),
                    &[interval as u8],
                ];
                let drawn = (digest(&parts) % (1 << interval)) as u32;
                let call = (1 << interval) + 1 + drawn;
                entry.later = Some((interval, call));
                call
            };
            later = calls == call;
        }
        if !(rare || calls <= choice.calls || after_exit || later) {
            return None;
        }
        let used = self.report.cases();
        let first_half = (self.fields)() < SECOND_HALF;
        let of_fixed = self.report.compared[1];
        // The rare forms are never cut.
        let over = used >= choice.limit
            || !rare
                && (first_half && used >= choice.limit / 4 * 3
                    || fixed && of_fixed >= choice.limit / 3 * 2);
        if over {
            return None;
        }
        let reason = if !(0x8000_0000..0xc000_0000).contains(&pc) {
            Some("mapped code")
        } else if !ctx.in_kernel_mode() {
            Some("not in kernel mode")
        } else {
            None
        };
        if let Some(reason) = reason {
            let forms = self.forms_from(bank, pc, mem);
            self.skip(reason, forms);
            return None;
        }
        Some(bank)
    }

    fn skip(&mut self, reason: &'static str, forms: impl IntoIterator<Item = u16>) {
        *self.report.skipped.entry(reason).or_default() += 1;
        for form in forms {
            self.forms.skipped[form as usize] += 1;
        }
    }

    /// Note how a turn ended.
    fn ran(&mut self, key: ExecutionKey, run: BlockRun) {
        let kind = match run.exit {
            BlockExit::Transfer(_) | BlockExit::ResolveTransfer { .. } => 1,
            BlockExit::ResolveCall { .. } => 2,
            BlockExit::Checkpoint(_) => 3,
            BlockExit::Yield(_) => 4,
            BlockExit::Fault(_) => 5,
            BlockExit::ImageChanged { .. } => 6,
            _ => 7,
        };
        let target = u64::from(goes_on_at(&run.exit).unwrap_or(0));
        let Some((_, entry)) = self.entry(key) else {
            return;
        };
        entry.instructions += u64::from(run.instructions);
        let exit = kind << 32 | target;
        // JR and JALR can have very many targets.
        if entry.exits.len() < 64 && !entry.exits.contains(&exit) {
            let first = entry.exits.is_empty();
            entry.exits.push(exit);
            if !first {
                entry.calls_after_exit = CALLS_AFTER_A_NEW_EXIT;
            }
        }
    }

    fn compare(&mut self, mut turn: LiveTurn, mem: &Rdram<'_>) {
        let started = std::time::Instant::now();
        let table = self.banks[turn.bank].table;
        let pc = turn.entry.pc.get();
        let (number, fixed) = (self.report.cases() + 1, table.is_fixed(pc));
        turn.at = format!(
            "case {number} field {} bank {:#x} {} at {pc:#x} budget {}",
            (self.fields)(),
            turn.entry.bank.get(),
            if fixed { "fixed" } else { "resident" },
            turn.budget
        );
        if let Some((_, folder)) = (self.options.save.as_ref()).filter(|save| save.0 == number) {
            save_entry_state(folder, &turn);
        }
        let ran = self.forms_of(&turn, fixed);
        // The other lane has no device that could write memory.
        let by_cpu = |write: &GuestWriteEvent| {
            write.channel() == fn64_cpu_runtime::WriterChannel::CpuInstructionStore
        };
        if !turn.native.writes.iter().all(by_cpu) {
            self.skip("another writer in the turn", ran);
            self.write(format_args!("{} skipped", turn.at));
            return;
        }
        self.worker.cases.send(turn).expect("the worker lives");
        let (verdict, turn) = (self.worker.verdicts.recv())
            .expect("turn-check: the worker failed outside guest code, so this run has no verdict");
        let live = &turn.native.machine.storage;
        self.report.disturbed += u32::from(!live.is_empty() && live != mem.as_slice());
        self.report.accesses += turn.native.accesses.len() as u64;
        let name = match verdict {
            Verdict::Same => {
                self.report.compared[usize::from(fixed)] += 1;
                self.covered(&turn, ran);
                "same".to_owned()
            }
            Verdict::Refused => {
                self.report.refused += 1;
                "refused".to_owned()
            }
            Verdict::Known(known) => {
                let known = format!("{known:?}");
                *self.report.known.entry(known.clone()).or_default() += 1;
                self.covered(&turn, ran);
                known
            }
            Verdict::Found(text) => {
                eprintln!("[turn-check] FOUND {text}");
                if self.report.findings.len() < 200 {
                    self.report.findings.push(text);
                } else {
                    self.report.findings_not_shown += 1;
                }
                "FOUND".to_owned()
            }
        };
        self.write(format_args!("{} {name}", turn.at));
        self.report.compare += started.elapsed();
    }

    /// Add a line to `--turn-list`.
    fn write(&mut self, line: std::fmt::Arguments<'_>) {
        if let Some(list) = &mut self.list {
            std::io::Write::write_fmt(list, format_args!("{line}\n")).expect("write --turn-list");
        }
    }

    /// The forms that `turn` ran.
    fn forms_of(&mut self, turn: &LiveTurn, fixed: bool) -> std::collections::BTreeSet<u16> {
        let (table, pc) = (self.banks[turn.bank].table, turn.entry.pc.get());
        let mut slot = false;
        let mut ran = std::collections::BTreeSet::new();
        for at in 0..turn.native.retired {
            let word = if table.is_memory() {
                turn.words.get(at as usize).copied()
            } else {
                table.word(pc + 4 * at)
            };
            let Some(word) = word else {
                break;
            };
            ran.insert(self.forms.id(word, slot, fixed));
            slot = fn64_cpu_runtime::decode(word).has_delay_slot();
        }
        ran
    }

    /// Count a compared turn at its entry and for each form that it ran.
    fn covered(&mut self, turn: &LiveTurn, ran: std::collections::BTreeSet<u16>) {
        for form in ran {
            self.forms.turns[form as usize] += 1;
        }
        let bank = &mut self.banks[turn.bank];
        let at = (turn.entry.pc.get() - bank.start) as usize / 4;
        let entry = &mut bank.entries[at];
        entry.compared += 1;
        entry.short_store |= (turn.native.writes.iter()).any(|write| write.range().1 < 4);
    }
}

/// What a second look at one case needs: memory, and the rest as text.
fn save_entry_state(folder: &std::path::Path, turn: &LiveTurn) {
    let before = &turn.before;
    let text = format!(
        "{}\nopen {} count_phase {}\n{:#?}\n{:#?}\nicache {:?}\n",
        turn.at,
        before.open,
        before.count_phase,
        before.log,
        before.ctx.evidence_snapshot_v1(),
        before.icache
    );
    std::fs::create_dir(folder).expect("create the --turn-save folder");
    std::fs::write(folder.join("memory.bin"), &before.storage).expect("save the memory");
    std::fs::write(folder.join("state.txt"), text).expect("save the state");
}

impl Worker {
    fn start(tables: &'static [BankTable]) -> Self {
        let (cases, received) = mpsc::sync_channel::<LiveTurn>(1);
        let (sender, verdicts) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("fn64-turn-check".to_owned())
            // A dynamic lane that panics unwinds through the interpreter.
            .stack_size(64 << 20)
            .spawn(move || {
                let mut lane = DynamicLane::new(tables);
                for case in received {
                    let (verdict, case) = lane.compare(case);
                    if sender.send((verdict, case)).is_err() {
                        return;
                    }
                }
            })
            .expect("start the turn-check worker");
        Self { cases, verdicts }
    }
}

/// The worker's side.
struct DynamicLane {
    tables: &'static [BankTable],
    catalog: DynamicMappedUnitCatalogV1,
    programs: HashMap<(usize, u32), &'static Program>,
    seen: Seen,
}

/// The level that the live turn saw behind the same device access. A lane may ask
/// more often than the other one: the dynamic lane does so twice on either side of
/// a store. The last level seen there holds.
fn replayed_level(held: bool) -> bool {
    let accesses = ACCESSES.with_borrow(Vec::len);
    LEVELS.with_borrow_mut(|levels| {
        let here = |level: &Level| (level.held, level.accesses) == (held, accesses);
        let Some(first) = levels.iter().position(here) else {
            DEVICES.with_borrow_mut(|seen| seen.push(('?', 0, 0)));
            return false;
        };
        let up = levels[first].up;
        if levels[first + 1..].iter().any(here) {
            levels.remove(first);
        }
        up
    })
}

fn never(_: ExecutionKey, _: InstructionBudget, _: &mut RecompContext, _: &mut Rdram) -> BlockRun {
    unreachable!("the native turn ran in the game")
}

impl DynamicLane {
    fn new(tables: &'static [BankTable]) -> Self {
        let catalog = cold_catalog();
        fn64_cpu_runtime::set_rcp_interrupt_line(Some(|| replayed_level(false)));
        fn64_cpu_runtime::set_held_thread_switch(Some(|| replayed_level(true)));
        Self {
            tables,
            catalog,
            programs: HashMap::new(),
            seen: Seen::default(),
        }
    }

    /// The words of the shard at `pc` and the pair behind it. The one shard of the
    /// program is the extent in which targets are proven.
    fn program(&mut self, bank: usize, shard: (u32, u32)) -> &'static Program {
        let table = &self.tables[bank];
        *self.programs.entry((bank, shard.0)).or_insert_with(|| {
            let words = (shard.0..shard.1 + 8).step_by(4);
            let words: Vec<_> = words.map(|pc| table.word(pc).unwrap_or(0)).collect();
            let extent = table.extent();
            let whole = Shard {
                start: extent.start,
                end: extent.end,
                run: never,
            };
            Box::leak(Box::new(Program {
                name: "game",
                bank: BankId::new(table.id),
                code_va: shard.0,
                code: words.leak(),
                shards: vec![whole].leak(),
                proven_va: None,
                status: 0,
            }))
        })
    }

    /// The words that memory held behind an entry, as a program of its own.
    fn from_memory(entry: ExecutionKey, words: &[u32]) -> &'static Program {
        Box::leak(Box::new(Program {
            name: "memory",
            bank: entry.bank,
            code_va: entry.pc.get(),
            code: words.to_vec().leak(),
            shards: &[],
            proven_va: None,
            status: 0,
        }))
    }

    fn compare(&mut self, turn: LiveTurn) -> (Verdict, LiveTurn) {
        let LiveTurn {
            at,
            bank,
            entry,
            budget,
            before,
            native,
            words,
        } = turn;
        let (table, pc) = (&self.tables[bank], entry.pc.get());
        let (accesses, retired) = (native.accesses.clone(), native.retired);
        let shard = table.shard(pc);
        let program = match shard {
            _ if table.is_memory() => Some(Self::from_memory(entry, &words)),
            Some(shard) => Some(self.program(bank, shard)),
            // The runner declines an address that no shard holds.
            None => None,
        };
        let result = program.map(|program| {
            let start = Start {
                program,
                machine: &before,
                pc,
                budget,
            };
            let catalog = &mut self.catalog;
            let (first, end) = shard.unwrap_or((pc, pc + 4 * BLOCK_WORDS));
            let shard = Shard {
                start: first,
                end,
                run: never,
            };
            if !table.is_fixed(pc) {
                let native = start.served(native, budget);
                return compare_native(&start, &shard, native, &at, catalog, &mut self.seen);
            }
            let resident = &self.tables[0];
            let ends = |va: u32| resident.word(va).is_some() && !resident.is_fixed(va);
            let result = compare_fixed(&start, &shard, native, &at, catalog, ends);
            if table.is_memory() {
                result.and_then(|native| compare_joined(&start, native, &at, catalog))
            } else {
                result
            }
        });
        let (verdict, live) = match result {
            None | Some(Ok(None)) => (Verdict::Refused, None),
            Some(Ok(live)) => (Verdict::Same, live),
            Some(Err((report, found))) => (
                match found.known {
                    Some(known) => Verdict::Known(known),
                    None => Verdict::Found(report),
                },
                None,
            ),
        };
        // What the game thread still reads.
        let mut native = live.unwrap_or_else(|| start_over(&before));
        (native.retired, native.accesses) = (retired, accesses);
        let turn = LiveTurn {
            at,
            bank,
            entry,
            budget,
            before,
            native,
            words,
        };
        (verdict, turn)
    }
}

/// Take the same dynamic turn once more through the lane that resident turns are
/// compared with, told where to stop.
fn compare_joined(
    start: &Start,
    native: Option<Left>,
    at: &str,
    catalog: &mut DynamicMappedUnitCatalogV1,
) -> Result<Option<Left>, (String, TurnDifference)> {
    let native = match native {
        Some(native) if native.fault().is_none() => native,
        other => return Ok(other),
    };
    let again = start.dynamic(catalog, Some(native.retired));
    let mut found = compare_turn(&native, &again, false);
    found.machine.remove("open window");
    if found.is_empty() {
        return Ok(Some(native));
    }
    let (machine, time) = (&found.machine, &found.time);
    let report = format!("{at}: joined blocks: machine {machine:?} time {time:?}");
    Err((report, found))
}

/// An empty `Left`.
fn start_over(before: &Machine) -> Left {
    Left {
        machine: Machine {
            storage: Vec::new(),
            log: None,
            icache: Vec::new(),
            ctx: before.ctx.clone(),
            ..*before
        },
        retired: 0,
        stall: 0,
        device_stall: 0,
        blocks: 0,
        first_block: None,
        raw: Ok(BlockExit::ThreadReturn),
        exit: String::new(),
        next: None,
        devices: Vec::new(),
        accesses: Vec::new(),
        writes: Vec::new(),
        epoch: 0,
        half_count: false,
        window: None,
        requests: [false; 3],
    }
}

/// A turn of fixed length is one dynamic block, and equal to it in everything.
/// `ends` tells where proven code starts, which ends a block. `None` if the
/// native lane refused the entry and left everything as it was.
fn compare_fixed(
    start: &Start,
    shard: &Shard,
    native: Left,
    at: &str,
    catalog: &mut DynamicMappedUnitCatalogV1,
    ends: impl Fn(u32) -> bool,
) -> Result<Option<Left>, (String, TurnDifference)> {
    let refused = native.retired == 0 && !matches!(native.raw, Ok(BlockExit::Fault(_)));
    let changed = matches!(
        native.raw,
        Ok(BlockExit::ImageChanged { .. } | BlockExit::ExecutableWrite { .. })
    );
    // Every other end is one that the dynamic block has to find itself.
    let until = if refused || changed {
        (start.native_end(&native, shard)).map_err(|reason| stop(at, reason))?
    } else {
        None
    };
    if refused {
        let touched = compare_turn(&native, &start.untouched(), false);
        let touched = without_exit(touched);
        return if touched.is_empty() {
            Ok(None)
        } else {
            let report = format!("{at}: refused, but left machine {:?}", touched.machine);
            Err((report, touched))
        };
    }
    let dynamic = start.unopened(start.machine.clone().lane(|ctx, mem| {
        fn64_cpu_runtime::charge_cpu_stall_cycles(start.machine.open);
        let block = catalog.activate_and_run_basic_block_view(
            start.key(start.pc),
            InstructionBudget::new(until.unwrap_or(start.budget)).unwrap(),
            ctx,
            mem,
            |va| ends(va.get()),
            |_| false,
        );
        let run = match block {
            Ok(block) => block.run,
            Err(DynamicMappedErrorV1::Fetch {
                fault,
                attempted_instructions,
            }) => BlockRun::new(BlockExit::Fault(fault), attempted_instructions),
            Err(error) => panic!("the dynamic lane admits the block: {error:?}"),
        };
        (run.exit, run.instructions, take_mmio_stall_cycles(), 1)
    }));
    let mut found = compare_turn(&native, &dynamic, false);
    // Only the live turn has its requests left out.
    found.machine.remove("open window");
    if [&native, &dynamic]
        .iter()
        .any(|left| start.undeclared(left).is_some())
    {
        found.machine.insert("undeclared write".to_owned());
    }
    if found.is_empty() {
        return Ok(Some(native));
    }
    let report = format!(
        "{at}\n  dynamic {}\n  native  {}\n  machine {:?} time {:?}",
        dynamic.brief(),
        native.brief(),
        found.machine,
        found.time
    );
    Err((report, found))
}

fn without_exit(mut found: TurnDifference) -> TurnDifference {
    found.machine.remove("exit");
    found
}

/// What a run with cases came to, beside its report.
pub(super) struct Ended {
    /// Makes the run void.
    pub(super) error: Option<String>,
    pub(super) end: Option<super::End>,
    /// The file of `--turn-list`.
    pub(super) list: Option<std::fs::File>,
}

pub(super) fn finish() -> Ended {
    let Some(mut game) = GAME.take() else {
        return Ended {
            error: None,
            end: None,
            list: None,
        };
    };
    let report = std::mem::take(&mut game.report);
    let (cases, skipped) = (report.cases(), report.skipped.values().sum::<u32>());
    let found = report.findings.len() as u32 + report.findings_not_shown;
    println!(
        "[turn-check] {:?} cases={cases} resident={} fixed={} refused={} known={:?} skipped={:?} found={found} disturbed={} accesses={} capture_ms={} compare_ms={}",
        game.choice,
        report.compared[0],
        report.compared[1],
        report.refused,
        report.known,
        report.skipped,
        report.disturbed,
        report.accesses,
        report.capture.as_millis(),
        report.compare.as_millis(),
    );
    for fixed in [false, true] {
        let mut entries = [0u64; 2];
        let mut instructions = [0u64; 2];
        let mut lines = Vec::new();
        for bank in &game.banks {
            for (at, entry) in bank.entries.iter().enumerate() {
                let pc = bank.start + 4 * at as u32;
                if entry.calls > 0 && bank.table.is_fixed(pc) == fixed {
                    for hit in 0..1 + usize::from(entry.compared > 0) {
                        entries[hit] += 1;
                        instructions[hit] += entry.instructions;
                    }
                    lines.push(format!(
                        "entry bank {:#x} {} at {pc:#x} calls {} instructions {} compared {}{}",
                        bank.table.id,
                        if fixed { "fixed" } else { "resident" },
                        entry.calls,
                        entry.instructions,
                        entry.compared,
                        if entry.short_store {
                            " short store"
                        } else {
                            ""
                        }
                    ));
                }
            }
        }
        for line in lines {
            game.write(format_args!("{line}"));
        }
        println!(
            "[turn-check] {}: entries {} of {}, instructions in them {} of {}",
            if fixed { "fixed" } else { "resident" },
            entries[1],
            entries[0],
            instructions[1],
            instructions[0],
        );
    }
    let forms = (game.forms.names.iter()).map(|(name, &id)| {
        let at = id as usize;
        (name.clone(), game.forms.turns[at], game.forms.skipped[at])
    });
    let forms: Vec<_> = forms.collect();
    for (name, turns, skipped) in &forms {
        game.write(format_args!(
            "form {name}: compared {turns} skipped {skipped}"
        ));
    }
    let seldom = forms.iter().filter(|form| form.1 < RARE);
    let seldom: Vec<_> = seldom
        .map(|(name, turns, _)| format!("{name}: {turns}"))
        .collect();
    println!(
        "[turn-check] forms {} of them under {RARE} turns {}: {}",
        forms.len(),
        seldom.len(),
        seldom.join("; ")
    );
    let always_skipped = forms.iter().filter(|form| form.1 == 0 && form.2 > 0);
    let always_skipped: Vec<_> = always_skipped.map(|form| form.0.as_str()).collect();
    if !always_skipped.is_empty() {
        println!("[turn-check] skipped every time: {always_skipped:?}");
    }
    let list = game.list.take();
    let list = list.map(|list| list.into_inner().expect("write --turn-list"));
    let too_many = u64::from(skipped) * 100 > u64::from(cases) || !always_skipped.is_empty();
    let end = if found > 0 {
        Some(super::End::Found)
    } else {
        too_many.then_some(super::End::Skipped)
    };
    let disturbed = report.disturbed;
    let error = if cases == 0 {
        Some("no turn was compared".to_owned())
    } else {
        (disturbed > 0).then(|| format!("memory of the game changed during {disturbed} cases"))
    };
    Ended { error, end, list }
}

#[cfg(test)]
mod tests;
