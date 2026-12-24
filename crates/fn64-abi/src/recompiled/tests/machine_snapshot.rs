use super::exception_forensics::execute;
use super::guest_exception::{child_output, CHILD};
use super::*;
#[cfg(unix)]
use crate::test_support::marked;
#[cfg(unix)]
use std::path::{Path, PathBuf};

const BASE: u64 = 0xffff_ffff_8000_0000;
const SH_R8_16_R4: u32 = 0xa488_0010;
const SW_R5_2_R4: u32 = 0xac85_0002;
const ERET: u32 = 0x4200_0018;
const FIELD_CYCLES: u64 = 1_000;

const AUDIO: GuestThread = GuestThread { at: 0x2000, id: 3, priority: 110, pc: 0x8000_1100, sp: 0x8000_4f00 };
const GAME: GuestThread = GuestThread { at: 0x2200, id: 5, priority: 10, pc: 0x8000_1200, sp: 0x8000_5f00 };
/// Empty, with GAME on its receivers' list.
const QUEUE: u32 = 0x3000;
/// Full, with AUDIO on its senders' list.
const FULL_QUEUE: u32 = 0x3040;
const THREAD_LIST_TAIL: u32 = 0x3080;
#[cfg(unix)]
const SWAP_TO: &str = "MACHINE_SNAPSHOT_TEST_SWAP_TO";

/// The fields a libultra dispatcher and this diagnostic read of an `OSThread`.
#[derive(Clone, Copy)]
struct GuestThread {
    at: u32,
    id: u32,
    priority: u32,
    pc: u32,
    sp: u32,
}

fn poke(bytes: &mut [u8], at: u32, word: u32) {
    let mut mem = Rdram::new(bytes);
    mem.store_w(BASE | u64::from(at), word);
}

impl GuestThread {
    fn create(self, bytes: &mut [u8]) {
        for (offset, word) in [
            (0x04, self.priority),
            (0x14, self.id),
            (0xf4, self.sp),
            (0x104, 0x8000_1000),
            (0x11c, self.pc),
        ] {
            poke(bytes, self.at + offset, word);
        }
    }

    /// The end of a libultra dispatch: mark the thread running, restore its
    /// context, ERET. `resumed` is where the ERET really goes.
    fn dispatch_to(self, resumed: u32, bytes: &mut [u8]) -> BlockRun {
        let mut ctx = RsContext::new();
        ctx.cop0_status = 1 << 1;
        ctx.cop0_epc = resumed.into();
        ctx.set_r(4, BASE | u64::from(self.at));
        ctx.set_r(8, 4);
        ctx.set_r(29, i64::from(self.sp as i32) as u64);
        execute(&[SH_R8_16_R4, ERET], &mut ctx, &mut Rdram::new(bytes))
    }

    fn dispatch(self, bytes: &mut [u8]) -> BlockRun {
        self.dispatch_to(self.pc, bytes)
    }
}

/// A message queue of eight whose list at `list` holds only `thread`.
fn block_on(thread: GuestThread, queue: u32, list: u32, valid: u32, bytes: &mut [u8]) {
    let kseg0 = |at: u32| 0x8000_0000 | at;
    for (at, word) in [
        (queue, kseg0(THREAD_LIST_TAIL)),
        (queue + 4, kseg0(THREAD_LIST_TAIL)),
        (queue + 8, valid),
        (queue + 0x0c, 0),
        (queue + 0x10, 8),
        (queue + 0x14, kseg0(0x3100)),
        (queue + list, kseg0(thread.at)),
        (thread.at, kseg0(THREAD_LIST_TAIL)),
        (thread.at + 0x08, kseg0(queue + list)),
    ] {
        poke(bytes, at, word);
    }
}

fn mmio(address: u64, value: u32) {
    assert!(crate::pi::write_raw_mmio_word(BASE | address, value));
}

fn start_pi(rdram: u32, len: u32) {
    mmio(0x2460_0000, rdram);
    mmio(0x2460_0004, 0x1000_0000);
    mmio(0x2460_000c, len - 1);
}

fn run_fields(fields: u64) {
    for _ in 0..fields {
        crate::advance_virtual_time(crate::sim_time() + FIELD_CYCLES);
    }
}

/// Two guest threads, an exception while a PI transfer runs, then nothing but
/// VI interrupts until a second and more has passed.
#[test]
fn machine_snapshots_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    fn64_diag::arm();
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    crate::load_rom(vec![0x5a; 0x4000]);
    let mut bytes = crate::test_support::process_lifetime_rdram();
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { crate::register_process_rdram(pointer, length) };
    crate::set_render_backend(Box::new(crate::test_support::CompleteRenderBackend), length);
    AUDIO.create(&mut bytes);
    GAME.create(&mut bytes);
    block_on(GAME, QUEUE, 0, 0, &mut bytes);
    block_on(AUDIO, FULL_QUEUE, 4, 8, &mut bytes);

    let mut runs = vec![
        AUDIO.dispatch(&mut bytes),
        AUDIO.dispatch(&mut bytes),
        GAME.dispatch(&mut bytes),
        // Not where the thread object says it stopped.
        AUDIO.dispatch_to(0x8000_1300, &mut bytes),
    ];
    start_pi(0x8000, 64);
    crate::advance_virtual_time(crate::next_device_deadline().expect("a PI deadline"));
    mmio(0x2480_0000, 0x9000);
    mmio(0x2480_0004, 0x1fc0_07c0);
    crate::advance_virtual_time(crate::next_device_deadline().expect("an SI deadline"));
    start_pi(0xa000, 128);

    let mut ctx = RsContext::new();
    ctx.set_r(4, BASE | 0x400);
    let run = execute(&[SW_R5_2_R4], &mut ctx, &mut Rdram::new(&mut bytes));
    let BlockExit::Fault(fault) = run.exit else {
        panic!("expected a fault, got {run:?}");
    };
    super::super::enter_guest_exception(fault, &mut ctx, &Rdram::new(&mut bytes));
    runs.push(run);
    crate::advance_virtual_time(crate::next_device_deadline().expect("a PI deadline"));

    mmio(0x2440_000c, 2);
    mmio(0x2440_0018, 525);
    crate::vi::arm_vi_retrace(FIELD_CYCLES);
    run_fields(10);
    let mut mem = Rdram::new(&mut bytes);
    mem.store_h(BASE | u64::from(GAME.at + 0x10), 8);
    runs.push(AUDIO.dispatch(&mut bytes));
    run_fields(50);
    for _ in 0..10 {
        runs.push(GAME.dispatch(&mut bytes));
        runs.push(AUDIO.dispatch(&mut bytes));
    }
    for thread in [GAME, AUDIO] {
        Rdram::new(&mut bytes).store_h(BASE | u64::from(thread.at + 0x10), 8);
    }
    for pc in [0x8000_1400, 0x8000_1404, 0x8000_1400] {
        super::super::machine_snapshot::checkpoint(&ctx, GuestPc::new(pc));
    }
    // The first field still sees the transfers above, so this one is the 60th
    // without any.
    run_fields(1);
    run_fields(9);
    // Activity after the last switch: the switches kept from around the
    // activity before it say nothing about this one.
    mmio(0x2480_0000, 0x9000);
    mmio(0x2480_0004, 0x1fc0_07c0);

    println!(
        "\nGUEST {runs:?} {:?} {:x?} time={} epoch={:?} devices={:?} scheduled={:?}",
        ctx.evidence_snapshot_v1(),
        sha2::Sha256::digest(&bytes),
        crate::sim_time(),
        fn64_cpu_runtime::guest_write_epoch(),
        with_host(|host| host.device_fabric.snapshot()),
        with_host(|host| host.device_fabric.scheduled_events().collect::<Vec<_>>()),
    );
    println!("\nRDRAM {:x?}", sha2::Sha256::digest(&bytes));
    crate::prepare_process_exit();
}

/// Replaces the snapshot folder by a link to another one, then ends the run.
#[cfg(unix)]
#[test]
fn folder_swap_child() {
    if !crate::diag_env::diag_env_present(CHILD) {
        return;
    }
    let bytes = crate::test_support::process_lifetime_rdram_with_len(0x1_0000);
    let (pointer, length) = (bytes.as_mut_ptr(), bytes.len());
    unsafe { crate::register_process_rdram(pointer, length) };
    let folder = PathBuf::from(crate::diag_env::diag_env("FN64_EXC_SNAPSHOTS").unwrap());
    std::fs::rename(&folder, folder.with_extension("moved")).unwrap();
    std::os::unix::fs::symlink(crate::diag_env::diag_env(SWAP_TO).unwrap(), &folder).unwrap();
    crate::prepare_process_exit();
}

/// A new folder for one test, in the system's temporary folder: this crate's
/// own is inside the checkout, which the switch refuses.
#[cfg(unix)]
fn folder(name: &str, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = std::env::temp_dir().join(format!("fn64-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[cfg(unix)]
fn read(folder: &Path, name: &str) -> String {
    std::fs::read_to_string(folder.join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// The rows of `"name":[...]`, which are written one to a line.
#[cfg(unix)]
fn rows<'a>(json: &'a str, name: &str) -> Vec<&'a str> {
    let (_, list) = json.split_once(&format!("\n\"{name}\":[")).expect("the list");
    let mut rows: Vec<&str> = list.lines().skip(1).take_while(|line| line.starts_with(' ')).collect();
    let last = rows.last_mut().expect("a row");
    *last = last.rsplit_once(']').expect("the end of the list").0;
    rows.iter().map(|row| row.trim().trim_end_matches(',')).collect()
}

#[cfg(unix)]
#[test]
fn snapshots_say_what_the_machine_was_doing_and_change_nothing_the_guest_sees() {
    use std::os::unix::fs::PermissionsExt as _;
    const CHILD_TEST: &str = "machine_snapshot::machine_snapshots_child";
    let folder = folder("snapshots", 0o700);
    let (off, _) = child_output(CHILD_TEST, &[]);
    let (on, stderr) = child_output(
        CHILD_TEST,
        &[
            ("FN64_EXC_RAM_WATCH", "0x0..0x800000"),
            ("FN64_EXC_SNAPSHOTS", folder.to_str().unwrap()),
        ],
    );
    assert_eq!(marked(&off, "GUEST "), marked(&on, "GUEST "));

    let mut files: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            assert_eq!(entry.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            entry.file_name().into_string().unwrap()
        })
        .collect();
    files.sort();
    let expected = ["001-AdES", "002-stall", "003-end"].map(|name| {
        ["json", "rdram", "writers.tsv"].map(|suffix| format!("{name}.{suffix}"))
    });
    assert_eq!(files, expected.concat(), "{stderr}");

    let fault = read(&folder, "001-AdES.json");
    assert!(fault.contains(r#""kind":"AdES","at":"#), "{fault}");
    assert!(fault.contains(r#""exception":{"code":"00000005","epc":"80007000","pc":"80007000","badvaddr":"ffffffff80000402""#), "{fault}");
    // The last ERET resumed something else than the thread object says, so who
    // runs now is not known.
    assert!(fault.contains(r#""running":null,"last_confirmed":"80002200","unnamed_returns":1"#), "{fault}");
    let threads = rows(&fault, "threads");
    assert!(threads[0].contains(r#""state":4,"#) && threads[0].ends_with(r#""wait":null}"#), "{threads:?}");
    let switches = rows(&fault, "switches");
    let [first, second] = switches[..] else {
        panic!("{switches:#?}");
    };
    assert!(first.ends_with(r#""from":null,"to":"80002000","id":3,"priority":110,"pc":"80001100","sp":"80004f00"}"#), "{first}");
    assert!(second.ends_with(r#""from":"80002000","to":"80002200","id":5,"priority":10,"pc":"80001200","sp":"80005f00"}"#), "{second}");
    let operations = rows(&fault, "operations");
    let [done, si, running] = operations[..] else {
        panic!("{operations:#?}");
    };
    let transfer = |rdram: &str, len: u32| {
        format!(r#","kind":"ToRdram","space":"rom","offset":"00000000","rdram":"{rdram}","len":{len}}}"#)
    };
    assert!(done.starts_with(r#"{"device":"pi","start":0,"#) && done.ends_with(&transfer("00008000", 64)));
    assert!(!done.contains("null"), "{done}");
    assert!(si.starts_with(r#"{"device":"si""#) && !si.contains("null"), "{si}");
    assert!(running.contains(r#""end":null"#) && running.ends_with(&transfer("0000a000", 128)), "{running}");
    assert!(rows(&fault, "scheduled").iter().any(|row| row.ends_with(r#""event":"Pi"}"#)));
    let edges = rows(&fault, "interrupts");
    assert!(edges.iter().any(|row| row.ends_with(r#""source":"Pi","raised":true}"#)), "{edges:?}");
    let writers = read(&folder, "001-AdES.writers.tsv");
    assert!(writers.starts_with("start\tend\twriter\tpc\tfield\tthread\tfirst_seq\tlast_seq\n"));
    let dma = writers.lines().find(|line| line.contains("pi_dma")).expect("the PI transfer");
    assert!(dma.starts_with("00008000\t00008040\tpi_dma\t-\t0\t-\t"), "{dma}");

    let stall = read(&folder, "002-stall.json");
    assert!(stall.contains(r#""kind":"stall""#) && stall.contains(r#""fields_without_activity":60,"#), "{stall}");
    let threads = rows(&stall, "threads");
    assert!(threads[1].contains(r#""thread":"80002200","id":5,"priority":10,"state":8,"pc":"80001200""#), "{threads:?}");
    assert!(threads[1].ends_with(r#""list":"80003000","wait":{"queue":"80003000","on":"receive","valid":0,"capacity":8}}"#), "{threads:?}");
    assert!(threads[0].ends_with(r#""list":"80003044","wait":{"queue":"80003040","on":"send","valid":8,"capacity":8}}"#), "{threads:?}");
    let switches = rows(&stall, "switches");
    assert!(switches[2].contains(r#""from":null,"to":"80002000""#), "{switches:#?}");
    assert!(switches[3].contains(r#""from":"80002000","to":"80002200""#), "{switches:#?}");
    assert!(stall.contains(r#""cpu":{"at":67536,"field":60,"pc":"80001400","status":"00000002","cause":"00000014","epc":"80007000","#), "{stall}");
    assert_eq!(rows(&stall, "pcs_last_field"), [r#"["80001400",2]"#, r#"["80001404",1]"#]);
    // 23 in all; the ring was set aside 16 after the last activity.
    assert_eq!(rows(&stall, "switches").len(), 23);
    assert_eq!(rows(&stall, "switches_at_last_activity"), rows(&stall, "switches")[..18]);
    assert!(!rows(&stall, "operations").iter().any(|row| row.contains("\"end\":null")));

    let end = read(&folder, "003-end.json");
    assert_eq!(rows(&end, "switches").len(), 23);
    assert!(end.contains("\n\"switches_at_last_activity\":[]"), "{end}");

    let image = std::fs::read(folder.join("003-end.rdram")).unwrap();
    let digest = format!("{:x?}", sha2::Sha256::digest(&image));
    assert_eq!(marked(&on, "RDRAM "), digest);
    std::fs::remove_dir_all(folder).unwrap();
}

/// A folder that will not do turns the snapshots off and says why. The run
/// goes on, and nothing is written there.
#[cfg(unix)]
#[test]
fn a_snapshot_folder_must_be_private_empty_and_outside_a_checkout() {
    let open = folder("snapshots-open", 0o755);
    let used = folder("snapshots-used", 0o700);
    std::fs::write(used.join("file"), "").unwrap();
    let missing = used.join("missing");
    for (value, reason) in [
        (open.as_path(), "chmod 700"),
        (&used, "not empty"),
        (&missing, "cannot be opened"),
        (Path::new(env!("CARGO_MANIFEST_DIR")), "git checkout"),
    ] {
        let value = value.to_str().unwrap();
        let (_, stderr) = child_output("machine_snapshot::machine_snapshots_child", &[("FN64_EXC_SNAPSHOTS", value)]);
        let warning = stderr
            .lines()
            .find(|line| line.contains("FN64_EXC_SNAPSHOTS is off"))
            .unwrap_or_else(|| panic!("{value}: {stderr}"));
        assert!(warning.contains(reason) && !warning.contains(value), "{warning}");
        assert!(!stderr.contains("snapshot 001"), "{stderr}");
    }
    assert_eq!(std::fs::read_dir(&open).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&used).unwrap().count(), 1);
    for folder in [open, used] {
        std::fs::remove_dir_all(folder).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn snapshots_stay_in_the_folder_that_was_checked() {
    let folder = folder("snapshots-swapped", 0o700);
    let checkout = self::folder("snapshots-checkout", 0o700);
    std::fs::write(checkout.join(".git"), "gitdir: elsewhere").unwrap();
    let moved = folder.with_extension("moved");
    let _ = std::fs::remove_dir_all(&moved);
    let (_, stderr) = child_output(
        "machine_snapshot::folder_swap_child",
        &[("FN64_EXC_SNAPSHOTS", folder.to_str().unwrap()), (SWAP_TO, checkout.to_str().unwrap())],
    );
    assert_eq!(std::fs::read_dir(&checkout).unwrap().count(), 1, "{stderr}");
    assert_eq!(std::fs::read_dir(&moved).unwrap().count(), 3, "{stderr}");
    // Without a census the end is still written, and the notice says so.
    assert!(stderr.contains("no exception samples") && !stderr.contains("nothing will be written"), "{stderr}");
    std::fs::remove_file(folder).unwrap();
    for folder in [checkout, moved] {
        std::fs::remove_dir_all(folder).unwrap();
    }
}

/// The folder is one that would do on Unix.
#[cfg(not(unix))]
#[test]
fn snapshots_are_off_where_no_folder_can_be_checked() {
    let folder = std::env::temp_dir().join(format!("fn64-snapshots-unchecked-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    let (_, stderr) = child_output(
        "machine_snapshot::machine_snapshots_child",
        &[("FN64_EXC_RAM_WATCH", "0x0..0x800000"), ("FN64_EXC_SNAPSHOTS", folder.to_str().unwrap())],
    );
    assert!(stderr.contains("FN64_EXC_SNAPSHOTS is off: its folder cannot be checked for privacy"), "{stderr}");
    assert!(stderr.contains("[exception-forensics] vector_writes="), "the RAM watch is on: {stderr}");
    std::fs::remove_dir(folder).expect("still empty");
}
