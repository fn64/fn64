//! What the whole machine was doing at a sampled exception, when RSP, SI and
//! AI work stopped, and at the end of the run (`FN64_EXC_SNAPSHOTS=<folder>`).
//!
//! Each snapshot is one JSON file: the CPU at its last checkpoint, the guest
//! threads, device registers and scheduled events, and the last thread
//! switches and device operations with their times. The first one of each
//! kind also saves RDRAM and its last writers, so that a chain of values can
//! be walked without another run. The files hold guest data.
//!
//! Everything here reads guest state and never writes it.

use super::exception_forensics::active_thread;
use super::RsContext;
use crate::rdram_view::ProcessRdram;
use fn64_cpu_runtime::GuestPc;
use fn64_runtime::device_history::{self, DeviceHistory, OperationClass};
use fn64_runtime::{
    DeviceTraceKind, EmulatedInstant, PiDeviceAddress, RdramAddr, RdramView, SiDmaKind,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::io::Write as _;

const SWITCHES_KEPT: usize = 32;
/// Switches after the last RSP, SI or AI start before the ring is set aside,
/// so it holds as many from before the stop as from after it.
const SWITCHES_AFTER_ACTIVITY: usize = SWITCHES_KEPT / 2;
/// Fields without an RSP, SI or AI start that make a stall: one second.
const STALL_FIELDS: u64 = 60;
const MAX_EXCEPTIONS: usize = 32;
const MAX_STALLS: usize = 8;
const MAX_THREADS: usize = 64;
const PCS_COUNTED: usize = 4096;
const PCS_LISTED: usize = 16;
const EVENTS_LISTED: usize = 64;

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static SNAPSHOTS: RefCell<Option<Snapshots>> = const { RefCell::new(None) };
}

pub(super) fn on() -> bool {
    ON.with(Cell::get)
}

fn with_snapshots(act: impl FnOnce(&mut Snapshots)) {
    if on() {
        SNAPSHOTS.with(|snapshots| {
            if let Some(snapshots) = snapshots.borrow_mut().as_mut() {
                act(snapshots);
            }
        });
    }
}

/// Offsets into the public libultra `OSThread` (`os_thread.h`), whose saved
/// general registers are 64-bit and in register order without `$zero`,
/// `$k0` and `$k1`.
mod os_thread {
    pub const NEXT: u32 = 0x00;
    pub const PRIORITY: u32 = 0x04;
    pub const QUEUE: u32 = 0x08;
    pub const STATE: u32 = 0x10;
    pub const ID: u32 = 0x14;
    pub const SP: u32 = 0xf4;
    pub const RA: u32 = 0x104;
    pub const PC: u32 = 0x11c;
    pub const SIZE: u32 = 0x1b0;

    pub const STATE_RUNNING: u16 = 4;
    pub const STATE_WAITING: u16 = 8;
}

/// Offsets into the public libultra `OSMesgQueue` (`os_message.h`).
mod os_mesg_queue {
    pub const FULL_QUEUE: u32 = 0x04;
    pub const VALID_COUNT: u32 = 0x08;
    pub const FIRST: u32 = 0x0c;
    pub const MSG_COUNT: u32 = 0x10;
    pub const MSG: u32 = 0x14;
    pub const SIZE: u32 = 0x18;
}

/// A guest thread object at a physical address, and what a dispatch of it
/// will resume with.
#[derive(Clone, Copy)]
struct Dispatch {
    thread: u32,
    priority: u32,
    id: u32,
    pc: u32,
    sp: u32,
}

#[derive(Clone, Copy)]
enum Switch {
    /// The guest kernel resumed another of its threads, or one whose
    /// predecessor is not known (`from` is `None`).
    Guest { from: Option<u32>, to: Dispatch },
    /// The host scheduler resumed another coroutine.
    Host { from: Option<u32>, to: u32 },
}

#[derive(Clone, Copy)]
struct SwitchAt {
    at: u64,
    field: u64,
    switch: Switch,
}

/// CP0 and the PC the last time the dispatcher stood between guest blocks.
#[derive(Clone, Copy)]
struct Checkpoint {
    at: u64,
    field: u64,
    pc: u32,
    status: u32,
    cause: u32,
    epc: u32,
    sp: u32,
    ra: u32,
}

/// How often the dispatcher stood at each PC, for the first [`PCS_COUNTED`]
/// PCs: a guest without VI interrupts never ends a field.
#[derive(Default)]
struct PcCounts {
    counts: BTreeMap<u32, u32>,
    uncounted: u64,
}

impl PcCounts {
    fn note(&mut self, pc: u32) {
        if let Some(count) = self.counts.get_mut(&pc) {
            *count = count.saturating_add(1);
        } else if self.counts.len() < PCS_COUNTED {
            self.counts.insert(pc, 1);
        } else {
            self.uncounted += 1;
        }
    }
}

struct Snapshots {
    folder: PrivateFolder,
    /// Read only where the host clock stands between device commits.
    registered: ProcessRdram,
    field: u64,
    written: usize,
    exceptions: usize,
    exceptions_not_taken: u64,
    stalls: usize,
    stalls_not_taken: u64,
    imaged: BTreeSet<String>,

    switches: VecDeque<SwitchAt>,
    /// [`Self::switches`] as it was [`SWITCHES_AFTER_ACTIVITY`] switches after
    /// the last activity.
    switches_at_stop: Option<Vec<SwitchAt>>,
    switches_since_activity: usize,
    activity_at_switch: u64,
    dispatching: Option<Dispatch>,
    /// The thread that runs, unless an ERET since resumed something else than
    /// the thread object of its dispatch says: a watch that does not cover
    /// that object sees no difference from a return to the same thread.
    running: Option<u32>,
    last_confirmed: Option<u32>,
    threads: BTreeSet<u32>,
    threads_not_kept: u64,
    unnamed_returns: u64,

    checkpoint: Option<Checkpoint>,
    pcs: PcCounts,
    pcs_last_field: PcCounts,

    activity_at_field: u64,
    quiet_fields: u64,
}

/// A folder that is empty and only its owner can read, outside every git
/// checkout, because the files hold guest data. It is resolved once: files
/// are created relative to the open folder, whatever its path names later.
#[cfg(unix)]
pub(super) struct PrivateFolder(std::fs::File);

#[cfg(unix)]
impl PrivateFolder {
    /// The error says what is wrong without naming the folder.
    pub(super) fn open(path: &str) -> Result<Self, String> {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let path = std::fs::canonicalize(path).map_err(|error| format!("cannot be opened: {error}"))?;
        if path.ancestors().any(|folder| folder.join(".git").exists()) {
            return Err("is inside a git checkout".to_owned());
        }
        let mut entries =
            std::fs::read_dir(&path).map_err(|error| format!("is not a readable folder: {error}"))?;
        if entries.next().is_some() {
            return Err("is not empty".to_owned());
        }
        let folder = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| format!("cannot be opened: {error}"))?;
        let entry = folder.metadata().map_err(|error| format!("cannot be read: {error}"))?;
        if entry.permissions().mode() & 0o077 != 0 {
            return Err("is open to other users; chmod 700 it".to_owned());
        }
        Ok(Self(folder))
    }

    /// A new file only its owner can read. An existing name is an error, a
    /// link included.
    fn create(&self, name: &str) -> std::io::Result<std::io::BufWriter<std::fs::File>> {
        use std::os::fd::{AsRawFd as _, FromRawFd as _};
        const OWNER_ONLY: libc::c_uint = 0o600;
        let name = std::ffi::CString::new(name)?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `name` is NUL-terminated and the folder's descriptor is
        // open for the whole call.
        let file = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags, OWNER_ONLY) };
        if file < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `openat` just returned this descriptor; nothing else owns it.
        Ok(std::io::BufWriter::new(unsafe { std::fs::File::from_raw_fd(file) }))
    }
}

/// There is none where this crate cannot check who reads a folder and create
/// files relative to it, so snapshots stay off there.
#[cfg(not(unix))]
pub(super) enum PrivateFolder {}

#[cfg(not(unix))]
impl PrivateFolder {
    pub(super) fn open(_path: &str) -> Result<Self, String> {
        Err("cannot be checked for privacy on this system".to_owned())
    }

    fn create(&self, _name: &str) -> std::io::Result<std::io::BufWriter<std::fs::File>> {
        match *self {}
    }
}

pub(super) fn arm(folder: PrivateFolder, registered: ProcessRdram) {
    SNAPSHOTS.with(|snapshots| {
        *snapshots.borrow_mut() = Some(Snapshots {
            folder,
            registered,
            field: 0,
            written: 0,
            exceptions: 0,
            exceptions_not_taken: 0,
            stalls: 0,
            stalls_not_taken: 0,
            imaged: BTreeSet::new(),
            switches: VecDeque::with_capacity(SWITCHES_KEPT),
            switches_at_stop: None,
            switches_since_activity: 0,
            activity_at_switch: 0,
            dispatching: None,
            running: None,
            last_confirmed: None,
            threads: BTreeSet::new(),
            threads_not_kept: 0,
            unnamed_returns: 0,
            checkpoint: None,
            pcs: PcCounts::default(),
            pcs_last_field: PcCounts::default(),
            activity_at_field: 0,
            quiet_fields: 0,
        });
    });
    device_history::keep(true);
    fn64_cpu_runtime::set_exception_return_observer(Some(exception_returned));
    ON.with(|on| on.set(true));
}

pub(super) fn reset_for_session() {
    ON.with(|on| on.set(false));
    fn64_cpu_runtime::set_exception_return_observer(None);
    device_history::keep(false);
    SNAPSHOTS.with(|snapshots| *snapshots.borrow_mut() = None);
}

// ------------------------------------------------------------ observers

/// RSP tasks, SI transfers and AI buffers started so far.
fn activity() -> u64 {
    let counts = crate::device_trace_summary();
    counts.rcp_tasks_started + counts.si_dma_started + counts.ai_dma_started
}

/// A watched CPU store committed. libultra marks a thread running just before
/// it restores its context, so such a store names the thread that the next
/// ERET resumes, if that ERET resumes what the thread object holds.
pub(super) fn cpu_stored(live: RdramView<'_>, physical: u32, len: u32) {
    if len != 2 || physical % 8 != 0 || !on() {
        return;
    }
    let Some(thread) = physical.checked_sub(os_thread::STATE) else {
        return;
    };
    if (thread + os_thread::SIZE) as usize > live.len()
        || live.read_u16(RdramAddr::from_offset(physical)) != os_thread::STATE_RUNNING
    {
        return;
    }
    with_snapshots(|snapshots| snapshots.dispatching = Some(Dispatch::read(live, thread)));
}

pub(super) fn exception_returned(ctx: &RsContext, target: u32) {
    fn64_diag::exception::finish_first_fault(fn64_diag::exception::HandlerOutcome::Returned(target));
    if !on() {
        fn64_cpu_runtime::set_exception_return_observer(None);
        return;
    }
    with_snapshots(|snapshots| {
        let resumed = snapshots
            .dispatching
            .take()
            .filter(|to| to.pc == target && to.sp == ctx.r_u32(29));
        let Some(to) = resumed else {
            snapshots.unnamed_returns += 1;
            snapshots.running = None;
            return;
        };
        snapshots.last_confirmed = Some(to.thread);
        if snapshots.threads.len() < MAX_THREADS {
            snapshots.threads.insert(to.thread);
        } else if !snapshots.threads.contains(&to.thread) {
            snapshots.threads_not_kept += 1;
        }
        let from = snapshots.running.replace(to.thread);
        if from != Some(to.thread) {
            snapshots.switched(Switch::Guest { from, to });
        }
    });
}

pub(super) fn host_thread_switched(from: Option<u32>, to: u32) {
    with_snapshots(|snapshots| snapshots.switched(Switch::Host { from, to }));
}

pub(super) fn checkpoint(ctx: &RsContext, pc: GuestPc) {
    with_snapshots(|snapshots| {
        snapshots.checkpoint = Some(Checkpoint {
            at: crate::sim_time(),
            field: snapshots.field,
            pc: pc.get(),
            status: ctx.cop0_status,
            cause: ctx.cop0_cause,
            epc: ctx.cop0_epc as u32,
            sp: ctx.r_u32(29),
            ra: ctx.r_u32(31),
        });
        snapshots.pcs.note(pc.get());
    });
}

/// `count` VI interrupts were taken, up to `field` in all.
pub(super) fn field_ended(field: u64, count: u32) {
    with_snapshots(|snapshots| {
        snapshots.field = field;
        snapshots.pcs_last_field = std::mem::take(&mut snapshots.pcs);
        let activity = activity();
        if activity != snapshots.activity_at_field {
            snapshots.activity_at_field = activity;
            snapshots.quiet_fields = 0;
            return;
        }
        let before = snapshots.quiet_fields;
        snapshots.quiet_fields += u64::from(count);
        let stalled = (before + 1..=snapshots.quiet_fields).contains(&STALL_FIELDS);
        if !stalled || activity == 0 {
            return;
        }
        if snapshots.stalls == MAX_STALLS {
            snapshots.stalls_not_taken += 1;
        } else {
            snapshots.stalls += 1;
            let live = snapshots.registered;
            snapshots.take("stall", None, live.view());
        }
    });
}

pub(super) struct ExceptionAt {
    pub mnemonic: &'static str,
    pub code: u32,
    pub epc: u32,
    pub pc: u32,
    pub bad_vaddr: Option<u64>,
}

pub(super) fn exception_sampled(exception: &ExceptionAt, live: RdramView<'_>) {
    with_snapshots(|snapshots| {
        if snapshots.exceptions == MAX_EXCEPTIONS {
            snapshots.exceptions_not_taken += 1;
        } else {
            snapshots.exceptions += 1;
            snapshots.take(exception.mnemonic, Some(exception), live);
        }
    });
}

/// The run is over; no guest code runs again.
pub(super) fn run_ended() {
    with_snapshots(|snapshots| {
        let live = snapshots.registered;
        snapshots.take("end", None, live.view());
    });
}

impl Dispatch {
    fn read(live: RdramView<'_>, thread: u32) -> Self {
        let word = |offset| live.read_u32(RdramAddr::from_offset(thread + offset));
        Self {
            thread,
            priority: word(os_thread::PRIORITY),
            id: word(os_thread::ID),
            pc: word(os_thread::PC),
            sp: word(os_thread::SP),
        }
    }
}

// ---------------------------------------------------------------- output

const fn kseg0(physical: u32) -> u32 {
    0x8000_0000 | physical
}

/// The physical address a KSEG0 or KSEG1 pointer to `size` bytes of RDRAM
/// names.
fn direct_mapped(live: RdramView<'_>, pointer: u32, size: u32) -> Option<u32> {
    let physical = pointer & 0x1fff_ffff;
    (matches!(pointer >> 29, 4 | 5)
        && pointer % 4 == 0
        && (physical as usize).checked_add(size as usize).is_some_and(|end| end <= live.len()))
    .then_some(physical)
}

fn push_list<T>(
    out: &mut String,
    name: &str,
    items: impl IntoIterator<Item = T>,
    mut push: impl FnMut(&mut String, T),
) {
    let _ = write!(out, ",\n\"{name}\":[");
    for (index, item) in items.into_iter().enumerate() {
        out.push_str(if index > 0 { ",\n " } else { "\n " });
        push(out, item);
    }
    out.push(']');
}

fn optional(value: Option<impl std::fmt::Display>) -> String {
    value.map_or_else(|| "null".to_owned(), |value| value.to_string())
}

fn instant(at: Option<EmulatedInstant>) -> String {
    optional(at.map(EmulatedInstant::get))
}

fn thread_name(thread: Option<u32>) -> String {
    optional(thread.map(|thread| format!("\"{:08x}\"", kseg0(thread))))
}

fn push_switch(out: &mut String, SwitchAt { at, field, switch }: &SwitchAt) {
    let _ = write!(out, "{{\"at\":{at},\"field\":{field},");
    let _ = match switch {
        Switch::Guest { from, to } => write!(
            out,
            "\"from\":{},\"to\":\"{:08x}\",\"id\":{},\"priority\":{},\"pc\":\"{:08x}\",\"sp\":\"{:08x}\"}}",
            thread_name(*from),
            kseg0(to.thread),
            to.id,
            to.priority,
            to.pc,
            to.sp,
        ),
        Switch::Host { from, to } => {
            write!(out, "\"host_from\":{},\"host_to\":{to}}}", optional(*from))
        }
    };
}

/// Which side of a message queue a thread waits on.
struct Wait {
    queue: u32,
    operation: &'static str,
    valid: i32,
    capacity: i32,
}

/// What a waiting `thread` waits for, when the thread list at `list` is one of
/// the two of a message queue. Both readings are tried and all the fields must
/// make sense, because the other one finds its counts in unrelated fields.
fn message_wait(live: RdramView<'_>, list: u32, thread: u32) -> Option<Wait> {
    use os_mesg_queue::{FIRST, FULL_QUEUE, MSG, MSG_COUNT, SIZE, VALID_COUNT};
    if !is_listed(live, list, thread) {
        return None;
    }
    let read = |queue: u32, operation, blocks: fn(i32, i32) -> bool| {
        let at = direct_mapped(live, queue, SIZE)?;
        let word = |offset| live.read_u32(RdramAddr::from_offset(at + offset));
        let [valid, first, capacity] = [VALID_COUNT, FIRST, MSG_COUNT].map(|offset| word(offset) as i32);
        let sound = capacity > 0
            && (0..=capacity).contains(&valid)
            && (0..capacity).contains(&first)
            && direct_mapped(live, word(MSG), (capacity as u32).checked_mul(4)?).is_some();
        (sound && blocks(valid, capacity)).then_some(Wait { queue, operation, valid, capacity })
    };
    let receive = read(list, "receive", |valid, _| valid == 0);
    let send = read(list.wrapping_sub(FULL_QUEUE), "send", |valid, capacity| valid == capacity);
    match (receive, send) {
        (Some(wait), None) | (None, Some(wait)) => Some(wait),
        _ => None,
    }
}

/// Whether `thread` is on the libultra thread list whose head is at `list`.
fn is_listed(live: RdramView<'_>, list: u32, thread: u32) -> bool {
    let next = |pointer: u32| {
        let at = direct_mapped(live, pointer, 4)?;
        let next = live.read_u32(RdramAddr::from_offset(at));
        direct_mapped(live, next, os_thread::SIZE).map(|physical| (next, physical))
    };
    let mut at = list;
    for _ in 0..MAX_THREADS {
        match next(at) {
            Some((_, physical)) if physical == thread => return true,
            Some((pointer, _)) => at = pointer.wrapping_add(os_thread::NEXT),
            None => return false,
        }
    }
    false
}

fn push_thread(out: &mut String, live: RdramView<'_>, thread: u32) {
    let word = |offset| live.read_u32(RdramAddr::from_offset(thread + offset));
    let state = live.read_u16(RdramAddr::from_offset(thread + os_thread::STATE));
    let queue = word(os_thread::QUEUE);
    let wait = if state == os_thread::STATE_WAITING {
        message_wait(live, queue, thread).map_or_else(
            || "\"unknown\"".to_owned(),
            |Wait { queue, operation, valid, capacity }| {
                format!("{{\"queue\":\"{queue:08x}\",\"on\":\"{operation}\",\"valid\":{valid},\"capacity\":{capacity}}}")
            },
        )
    } else {
        "null".to_owned()
    };
    let _ = write!(
        out,
        "{{\"thread\":\"{:08x}\",\"id\":{},\"priority\":{},\"state\":{state},\"pc\":\"{:08x}\",\"sp\":\"{:08x}\",\"ra\":\"{:08x}\",\"list\":\"{queue:08x}\",\"wait\":{}}}",
        kseg0(thread),
        word(os_thread::ID),
        word(os_thread::PRIORITY),
        word(os_thread::PC),
        word(os_thread::SP),
        word(os_thread::RA),
        wait,
    );
}

fn push_operation(out: &mut String, operation: &device_history::DeviceOperation) {
    let _ = write!(
        out,
        "{{\"device\":\"{}\",\"start\":{},\"bytes\":{},\"end\":{}",
        operation.class.as_str(),
        operation.started.get(),
        instant(operation.bytes),
        instant(operation.completed),
    );
    let _ = match operation.start {
        DeviceTraceKind::PiDmaStarted(request) => {
            let (space, offset) = match request.device {
                PiDeviceAddress::RomOffset(offset) => ("rom", offset),
                PiDeviceAddress::SramOffset(offset) => ("sram", offset),
                PiDeviceAddress::Dom1Addr3Offset(offset) => ("dom1_addr3", offset),
            };
            write!(
                out,
                ",\"kind\":\"{:?}\",\"space\":\"{space}\",\"offset\":\"{offset:08x}\",\"rdram\":\"{:08x}\",\"len\":{}",
                request.direction,
                request.dram_addr.offset(),
                request.len
            )
        }
        DeviceTraceKind::SiDmaStarted(request) => {
            let kind: SiDmaKind = request.kind;
            write!(
                out,
                ",\"kind\":\"{kind:?}\",\"rdram\":\"{:08x}\"",
                request.dram_addr.offset()
            )
        }
        DeviceTraceKind::PifControlStarted(command) => write!(out, ",\"kind\":\"{command:?}\""),
        DeviceTraceKind::AiDmaStarted(request) => write!(
            out,
            ",\"rdram\":\"{:08x}\",\"len\":{}",
            request.dram_addr.offset(),
            request.len
        ),
        DeviceTraceKind::SpDmaStarted(request) => write!(
            out,
            ",\"kind\":\"{:?}\",\"rdram\":\"{:08x}\",\"len\":{},\"lines\":{}",
            request.direction,
            request.dram_addr.offset(),
            request.line_len(),
            request.line_count()
        ),
        DeviceTraceKind::RcpTaskStarted { needs_dp } => write!(
            out,
            ",\"needs_dp\":{needs_dp},\"dp_end\":{}",
            instant(operation.dp_completed)
        ),
        other => write!(out, ",\"kind\":\"{other:?}\""),
    };
    out.push('}');
}

/// Returns how many scheduled events are not listed.
fn push_devices(out: &mut String) -> usize {
    let (device, scheduled, unlisted): (_, Vec<_>, _) = crate::with_host(|host| {
        let fabric = &host.device_fabric;
        let mut events = fabric.scheduled_events();
        let listed = events.by_ref().take(EVENTS_LISTED).collect();
        (fabric.snapshot(), listed, events.count())
    });
    let _ = write!(
        out,
        ",\n\"devices\":{{\"now\":{},\"mi_pending\":\"{:02x}\",\"mi_mask\":\"{:02x}\",\"pi_status\":\"{:x}\",\"pi_rdram\":\"{:08x}\",\"pi_cart\":\"{:08x}\",\"si_status\":\"{:x}\",\"ai_status\":\"{:08x}\",\"ai_length\":{},\"sp_status\":\"{:x}\",\"sp_busy\":{},\"dpc_status\":\"{:x}\",\"dpc_start\":\"{:08x}\",\"dpc_current\":\"{:08x}\",\"dpc_end\":\"{:08x}\",\"dp_busy\":{},\"vi_intr\":{},\"vi_current\":{}}}",
        device.now.get(),
        device.mi_pending,
        device.mi_mask,
        device.pi_status,
        device.pi_dram_addr.offset(),
        device.pi_cart_addr,
        device.si_status,
        device.ai_status,
        device.ai_length,
        device.sp_status,
        device.sp_busy,
        device.dpc_status,
        device.dpc_start,
        device.dpc_current,
        device.dpc_end,
        device.dp_busy,
        device.vi_intr,
        device.vi_current,
    );
    push_list(out, "scheduled", scheduled, |out, event| {
        let _ = write!(out, "{{\"at\":{},\"event\":\"{:?}\"}}", event.at.get(), event.kind);
    });
    unlisted
}

fn push_history(out: &mut String, history: &DeviceHistory) {
    let mut operations: Vec<_> = OperationClass::ALL
        .into_iter()
        .flat_map(|class| history.operations(class))
        .collect();
    operations.sort_by_key(|operation| operation.started);
    push_list(out, "operations", operations, push_operation);
    push_list(out, "interrupts", &history.interrupt_edges, |out, edge| {
        let _ = write!(
            out,
            "{{\"at\":{},\"source\":\"{:?}\",\"raised\":{}}}",
            edge.at.get(),
            edge.source,
            edge.raised
        );
    });
}

impl Snapshots {
    fn switched(&mut self, switch: Switch) {
        let activity = activity();
        if activity != self.activity_at_switch {
            self.activity_at_switch = activity;
            self.switches_since_activity = 0;
            self.switches_at_stop = None;
        }
        if self.switches.len() == SWITCHES_KEPT {
            self.switches.pop_front();
        }
        self.switches.push_back(SwitchAt {
            at: crate::sim_time(),
            field: self.field,
            switch,
        });
        self.switches_since_activity += 1;
        if self.switches_since_activity == SWITCHES_AFTER_ACTIVITY {
            self.switches_at_stop = Some(self.switches.iter().copied().collect());
        }
    }

    /// A failed write is reported and the run goes on: ending it here would
    /// lose the records it still has to write.
    fn take(&mut self, kind: &str, exception: Option<&ExceptionAt>, live: RdramView<'_>) {
        self.written += 1;
        let name = format!("{:03}-{kind}", self.written);
        let image = self.imaged.insert(kind.to_owned());
        let result = self.write(&name, kind, exception, live, image);
        match result {
            Ok(()) => eprintln!("[exception-forensics] snapshot {name} at field {}", self.field),
            Err(error) => {
                eprintln!("[exception-forensics] SNAPSHOT {name} WAS NOT WRITTEN: {error}");
            }
        }
    }

    fn write(
        &self,
        name: &str,
        kind: &str,
        exception: Option<&ExceptionAt>,
        live: RdramView<'_>,
        image: bool,
    ) -> std::io::Result<()> {
        let create = |suffix: &str| self.folder.create(&format!("{name}.{suffix}"));
        let mut writers = false;
        if image {
            let len = live.len().min(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE) & !3;
            let words = live.storage_slice(0, len).expect("the whole device");
            let mut file = create("rdram")?;
            file.write_all(words)?;
            file.flush()?;
            let mut file = create("writers.tsv")?;
            writers = fn64_diag::exception::write_last_writers(&mut file)?;
            file.flush()?;
        }
        let json = self.json(kind, exception, live, image, writers);
        let mut file = create("json")?;
        file.write_all(json.as_bytes())?;
        file.flush()
    }

    fn json(
        &self,
        kind: &str,
        exception: Option<&ExceptionAt>,
        live: RdramView<'_>,
        image: bool,
        writers: bool,
    ) -> String {
        let mut out = format!(
            "{{\"schema\":\"fn64.exception-forensics.snapshot.v1\",\n\"kind\":\"{kind}\",\"at\":{},\"field\":{},\"fields_without_activity\":{},\"rdram_image\":{image},\"last_writers\":{writers},\n\"exception\":",
            crate::sim_time(),
            self.field,
            self.quiet_fields,
        );
        match exception {
            None => out.push_str("null"),
            Some(exception) => {
                let _ = write!(
                    out,
                    "{{\"code\":\"{:08x}\",\"epc\":\"{:08x}\",\"pc\":\"{:08x}\",\"badvaddr\":{},\"host_thread\":{}}}",
                    exception.code,
                    exception.epc,
                    exception.pc,
                    optional(exception.bad_vaddr.map(|address| format!("\"{address:016x}\""))),
                    optional(active_thread()),
                );
            }
        }
        out.push_str(",\n\"cpu\":");
        match &self.checkpoint {
            None => out.push_str("null"),
            Some(cpu) => {
                let _ = write!(
                    out,
                    "{{\"at\":{},\"field\":{},\"pc\":\"{:08x}\",\"status\":\"{:08x}\",\"cause\":\"{:08x}\",\"epc\":\"{:08x}\",\"sp\":\"{:08x}\",\"ra\":\"{:08x}\"}}",
                    cpu.at, cpu.field, cpu.pc, cpu.status, cpu.cause, cpu.epc, cpu.sp, cpu.ra
                );
            }
        }
        let mut pcs: Vec<_> = self.pcs_last_field.counts.iter().collect();
        pcs.sort_by_key(|&(_, &count)| std::cmp::Reverse(count));
        push_list(
            &mut out,
            "pcs_last_field",
            pcs.into_iter().take(PCS_LISTED),
            |out, (pc, count)| {
                let _ = write!(out, "[\"{pc:08x}\",{count}]");
            },
        );
        let events_not_listed = push_devices(&mut out);
        let _ = write!(
            out,
            ",\n\"running\":{},\"last_confirmed\":{},\"unnamed_returns\":{}",
            thread_name(self.running),
            thread_name(self.last_confirmed),
            self.unnamed_returns,
        );
        push_list(&mut out, "threads", &self.threads, |out, &thread| {
            push_thread(out, live, thread);
        });
        push_list(&mut out, "switches", &self.switches, push_switch);
        // A start since the last switch is newer than what the ring was set
        // aside for.
        let at_stop = self.switches_at_stop.iter().filter(|_| activity() == self.activity_at_switch).flatten();
        push_list(&mut out, "switches_at_last_activity", at_stop, push_switch);
        push_history(&mut out, &device_history::snapshot().unwrap_or_default());
        let _ = write!(
            out,
            ",\n\"cut\":{{\"pcs_not_listed\":{},\"checkpoints_not_counted\":{},\"events_not_listed\":{events_not_listed},\"dispatches_of_threads_not_kept\":{},\"exceptions_not_taken\":{},\"stalls_not_taken\":{}}}}}\n",
            self.pcs_last_field.counts.len().saturating_sub(PCS_LISTED),
            self.pcs_last_field.uncounted,
            self.threads_not_kept,
            self.exceptions_not_taken,
            self.stalls_not_taken,
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pc_counts_are_bounded_and_say_what_they_left_out() {
        let mut pcs = PcCounts::default();
        for _ in 0..2 {
            (0..PCS_COUNTED as u32 + 3).for_each(|pc| pcs.note(pc));
        }
        assert_eq!((pcs.counts.len(), pcs.uncounted), (PCS_COUNTED, 6));
        assert!(pcs.counts.values().all(|&count| count == 2));
        pcs.counts.insert(0, u32::MAX);
        pcs.note(0);
        assert_eq!(pcs.counts[&0], u32::MAX);
    }

    /// The fields of a queue at 0x1000 with `thread` at 0x2000 on the list
    /// `list` bytes into it, each case with one of them changed.
    #[test]
    fn a_wait_is_named_only_when_one_reading_of_the_queue_makes_sense() {
        const THREAD: u32 = 0x2000;
        let wait = |list: u32, valid: u32, change: (u32, u32)| {
            let mut bytes = vec![0u8; 0x4000];
            let mut live = fn64_runtime::RdramViewMut::from_storage(&mut bytes);
            for (at, word) in [
                (0x1008, valid),
                (0x100c, 0),
                (0x1010, 8),
                (0x1014, 0x8000_3000),
                (0x1000 + list, 0x8000_0000 | THREAD),
                change,
            ] {
                live.write_u32(RdramAddr::from_offset(at), word);
            }
            message_wait(RdramView::from_storage(&bytes), 0x8000_1000 + list, THREAD)
                .map(|wait| (wait.operation, wait.queue, wait.valid, wait.capacity))
        };
        let nothing = (0x3f00, 0);
        assert_eq!(wait(0, 0, nothing), Some(("receive", 0x8000_1000, 0, 8)));
        assert_eq!(wait(4, 8, nothing), Some(("send", 0x8000_1000, 8, 8)));
        // The messages end where RDRAM does.
        assert_eq!(wait(4, 8, (0x1014, 0x8000_3fe0)), Some(("send", 0x8000_1000, 8, 8)));
        // Behind another thread on the list.
        let mut bytes = vec![0u8; 0x4000];
        let mut live = fn64_runtime::RdramViewMut::from_storage(&mut bytes);
        live.write_u32(RdramAddr::from_offset(0x1000), 0x8000_2200);
        live.write_u32(RdramAddr::from_offset(0x2200), 0x8000_2000);
        assert!(is_listed(RdramView::from_storage(&bytes), 0x8000_1000, THREAD));
        for (list, valid, change) in [
            (0, 3, nothing),              // not empty
            (4, 3, nothing),              // not full
            (0, 0, (0x1010, 0)),          // no capacity
            (4, 8, (0x1010, 0xffff_fff8)), // a negative one
            (4, 8, (0x1008, 9)),          // more messages than fit
            (4, 8, (0x100c, 8)),          // first message past the end
            (4, 8, (0x1014, 0x0000_3000)), // no pointer to the messages
            (4, 8, (0x1014, 0x8000_3fe4)), // messages past the end of RDRAM
            (4, 8, (0x1004, 0x8000_2200)), // another thread on the list
        ] {
            assert_eq!(wait(list, valid, change), None, "{list} {valid} {change:x?}");
        }
    }
}
