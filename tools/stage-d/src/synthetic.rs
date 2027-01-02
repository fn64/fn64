//! The whole probe on a synthetic cartridge, each run in a process of its own: the probe exits
//! the process, and its boot owners are process-wide.
//!
//! The guest reads the controller once per field over raw SI DMA, folds the answer into a running
//! value and draws that value, so every frame depends on every earlier input. No game content.

use super::synthetic_pages::PAGES;
use super::*;
use serde_json::{json, Value};
use std::process::Command;

const ENTRY: u32 = 0x8000_0400;
const HANDLER: u32 = 0x8000_4000;
const ROM_START: u32 = 0x1000;
const BANK_LEN: u32 = 0x10_0000;
const VI_COUNT: u32 = 0x8011_0000;
const PIF_BLOCK: u32 = 0x0012_0000;
const FRAMEBUFFER: u32 = 0x0020_0000;
const SAVE_COPY: u32 = 0x0013_0000;
const CHILD_ARGS: &str = "STAGE_D_SYNTHETIC_CHILD_ARGS";
/// Set, the child panics at boot; "locked" does it where the panic hook cannot read the run.
const CHILD_PANICS: &str = "STAGE_D_SYNTHETIC_CHILD_PANICS";
const CHILD_APP_PORTS: &str = "STAGE_D_SYNTHETIC_CHILD_APP_PORTS";

const ZERO: u32 = 0;
const T0: u32 = 8;
const T1: u32 = 9;
const T2: u32 = 10;
const T3: u32 = 11;
const S0: u32 = 16;
const S1: u32 = 17;
const S2: u32 = 18;
const S3: u32 = 19;
const K0: u32 = 26;
const K1: u32 = 27;
const NOP: u32 = 0;
const ERET: u32 = 0x4200_0018;

fn imm(op: u32, rs: u32, rt: u32, value: i32) -> u32 {
    op << 26 | rs << 21 | rt << 16 | (value as u32 & 0xffff)
}
fn lui(rt: u32, high: u32) -> u32 { imm(15, 0, rt, high as i32) }
fn ori(rt: u32, rs: u32, low: u32) -> u32 { imm(13, rs, rt, low as i32) }
fn andi(rt: u32, rs: u32, mask: u32) -> u32 { imm(12, rs, rt, mask as i32) }
fn addiu(rt: u32, rs: u32, value: i32) -> u32 { imm(9, rs, rt, value) }
fn lw(rt: u32, at: i32, rs: u32) -> u32 { imm(35, rs, rt, at) }
fn sw(rt: u32, at: i32, rs: u32) -> u32 { imm(43, rs, rt, at) }
fn beq(rs: u32, rt: u32, words: i32) -> u32 { imm(4, rs, rt, words) }
fn bne(rs: u32, rt: u32, words: i32) -> u32 { imm(5, rs, rt, words) }
fn addu(rd: u32, rs: u32, rt: u32) -> u32 { rs << 21 | rt << 16 | rd << 11 | 33 }
fn and(rd: u32, rs: u32, rt: u32) -> u32 { rs << 21 | rt << 16 | rd << 11 | 36 }
fn or(rd: u32, rs: u32, rt: u32) -> u32 { rs << 21 | rt << 16 | rd << 11 | 37 }
fn sll(rd: u32, rt: u32, bits: u32) -> u32 { rt << 16 | rd << 11 | bits << 6 }
fn srl(rd: u32, rt: u32, bits: u32) -> u32 { rt << 16 | rd << 11 | bits << 6 | 2 }
fn mfc0(rt: u32, rd: u32) -> u32 { 16 << 26 | rt << 16 | rd << 11 }
fn mtc0(rt: u32, rd: u32) -> u32 { 16 << 26 | 4 << 21 | rt << 16 | rd << 11 }
fn jump(target: u32) -> u32 { 2 << 26 | (target >> 2 & 0x03ff_ffff) }

fn store(code: &mut Vec<u32>, address: u32, value: u32) {
    code.extend([
        lui(T0, address >> 16),
        ori(T0, T0, address & 0xffff),
        lui(T1, value >> 16),
        ori(T1, T1, value & 0xffff),
        sw(T1, 0, T0),
    ]);
}

/// Start one SI DMA between `PIF_BLOCK + offset` and PIF RAM, then wait for it.
fn si_dma(code: &mut Vec<u32>, offset: u32, start_register: u32) {
    store(code, 0xa480_0000, PIF_BLOCK + offset);
    store(code, 0xa480_0000 + start_register, 0x1fc0_07c0);
    code.extend([lui(T0, 0xa480), lw(T1, 0x18, T0), andi(T1, T1, 3), bne(T1, ZERO, -3), NOP]);
    code.push(sw(ZERO, 0x18, T0));
}

/// Wait for the next field, then read the pad into T3.
fn read_pad_next_field(code: &mut Vec<u32>) {
    code.extend([lw(T2, 0, S0), lw(T1, 0, S0), beq(T1, T2, -2), NOP]);
    si_dma(code, 0, 0x10);
    si_dma(code, 0x40, 0x04);
    code.extend([lui(T0, 0xa000 + (PIF_BLOCK >> 16)), lw(T3, 0x44, T0)]);
}

/// Where the guest's running value starts.
#[derive(Clone, Copy, PartialEq)]
pub enum Seed {
    One,
    /// CP0 Count, as games seed their random numbers.
    Count,
    /// The first word of the cartridge's SRAM and the last words port 1's accessory answers for its
    /// last page and for the block that tells what it is.
    Saves,
    /// One, after a page of words that waits for B and another that waits for A.
    Pages,
}

/// `burst_at` shrinks each field to ~62 cycles once that many have passed and stalls one
/// instruction on a cartridge ROM read (~194 cycles), so even an event-horizon-clamped
/// pump spans several fields.
fn boot_code(burst_at: Option<i32>, seed: Seed) -> Vec<u32> {
    let mut code = Vec::new();
    store(&mut code, 0x8000_0180, jump(HANDLER));
    store(&mut code, 0x8000_0184, NOP);
    // 320x240 16-bit NTSC scanout, interrupt on half-line 2.
    for (register, value) in [
        (0x00, 0x3202), (0x04, FRAMEBUFFER), (0x08, 320), (0x0c, 2), (0x14, 0x03e5_2239), (0x18, 0x20d),
        (0x1c, 0xc15), (0x20, 0x0c15_0c15), (0x24, 0x006c_02ec), (0x28, 0x0025_01ff), (0x2c, 0x000e_0204),
        (0x30, 0x200), (0x34, 0x400),
    ] {
        store(&mut code, 0xa440_0000 + register, value);
    }
    // One "read controller" command on channel 0; the answer lands in word 1.
    for (index, word) in [0xff01_0401, 0xffff_ffff, 0xfe00_0000].into_iter().enumerate() {
        store(&mut code, 0xa000_0000 + PIF_BLOCK + 4 * index as u32, word);
    }
    store(&mut code, 0xa000_0000 + PIF_BLOCK + 60, 1);
    code.push(ori(S1, ZERO, 1));
    if seed == Seed::Saves {
        store(&mut code, 0xa460_0000, SAVE_COPY);
        store(&mut code, 0xa460_0004, 0x0800_0000);
        store(&mut code, 0xa460_000c, 7);
        code.extend([lui(T0, 0xa460), lw(T1, 0x10, T0), andi(T1, T1, 3), bne(T1, ZERO, -3), NOP]);
        store(&mut code, 0xa460_0010, 2);
        code.extend([lui(T0, 0xa000 + (SAVE_COPY >> 16)), lw(T1, 0, T0), addu(S1, S1, T1)]);
        // "Read accessory" commands for blocks 0x7fe0 and 0x8000. An address carries a 5-bit checksum.
        for command in [[0x0321_027f, 0xecff_ffff], [0x0321_0280, 0x01ff_ffff]] {
            for (index, word) in command.into_iter().chain([u32::MAX; 7]).enumerate() {
                store(&mut code, 0xa000_0000 + PIF_BLOCK + 0x80 + 4 * index as u32, word);
            }
            store(&mut code, 0xa000_0000 + PIF_BLOCK + 0x80 + 36, 0xffff_fe00);
            store(&mut code, 0xa000_0000 + PIF_BLOCK + 0x80 + 60, 1);
            si_dma(&mut code, 0x80, 0x10);
            si_dma(&mut code, 0xc0, 0x04);
            code.extend([lui(T0, 0xa000 + (PIF_BLOCK >> 16)), lw(T1, 0xc0 + 36, T0), addu(S1, S1, T1)]);
        }
    }
    store(&mut code, 0xa430_000c, 0x80); // unmask VI
    code.extend([lui(S0, VI_COUNT >> 16), ori(T1, ZERO, 0x0401), mtc0(T1, 12)]);
    if seed == Seed::Count {
        code.push(mfc0(S1, 9));
    }
    if seed == Seed::Pages {
        for ((picture, _), button) in PAGES.into_iter().zip([0x4000, 0x8000]) {
            store(&mut code, 0xa440_0004, picture);
            let wait = code.len();
            read_pad_next_field(&mut code);
            code.extend([lui(T1, button), and(T1, T3, T1)]);
            let back = wait as i32 - code.len() as i32 - 1;
            code.extend([beq(T1, ZERO, back), NOP]);
        }
        store(&mut code, 0xa440_0004, FRAMEBUFFER);
    }
    let top = code.len();
    read_pad_next_field(&mut code);
    code.extend([
        // value = rotate(value, 5) + pad + 1
        sll(T1, S1, 5),
        srl(T2, S1, 27),
        or(S1, T1, T2),
        addu(S1, S1, T3),
        addiu(S1, S1, 1),
        // Draw it over eight lines.
        lui(S2, 0xa000 + (FRAMEBUFFER >> 16)),
        ori(S2, S2, 640 * 40),
        ori(S3, ZERO, 160 * 8),
        sw(S1, 0, S2),
        addiu(S3, S3, -1),
        bne(S3, ZERO, -3),
        addiu(S2, S2, 4),
    ]);
    if let Some(at) = burst_at {
        let mut shrink = Vec::new();
        // Keep half-line 2 reachable in the shortest odd field that includes it.
        store(&mut shrink, 0xa440_0018, 3);
        // (3 + 1) * (15 + 1) VI ticks per two fields (~62 CPU cycles/field).
        store(&mut shrink, 0xa440_001c, 15);
        // Spin on an uncached PI cartridge ROM read (~194 cycles > 3 * 62-cycle fields)
        // so every subsequent pump spans several VI fields even when block slices clamp
        // to `event_horizon()`.
        shrink.extend([lui(T0, 0xb000), lw(T1, 0, T0), beq(ZERO, ZERO, -2), NOP]);
        code.extend([lw(T1, 0, S0), addiu(T1, T1, -at), bne(T1, ZERO, shrink.len() as i32 + 1), NOP]);
        code.extend(shrink);
    }
    let back = top as i32 - code.len() as i32 - 1;
    code.extend([beq(ZERO, ZERO, back), NOP]);
    code
}

pub fn cartridge(burst_at: Option<i32>, seed: Seed) -> Vec<u8> {
    let mut rom = vec![0; (ROM_START + BANK_LEN) as usize];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
    rom[0x3b..0x3f].copy_from_slice(b"NTSE");
    // Count the VI interrupt and acknowledge it.
    let handler = vec![
        lui(K0, VI_COUNT >> 16), lw(K1, 0, K0), addiu(K1, K1, 1), sw(K1, 0, K0),
        lui(K0, 0xa440), sw(ZERO, 0x10, K0), ERET, NOP,
    ];
    for (address, code) in [(ENTRY, boot_code(burst_at, seed)), (HANDLER, handler)] {
        for (index, word) in code.into_iter().enumerate() {
            let at = (address - ENTRY + ROM_START) as usize + index * 4;
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
    }
    if seed == Seed::Pages {
        for (address, lines) in PAGES {
            let at = (address - (ENTRY & 0x1fff_ffff) + ROM_START) as usize;
            let picture = super::synthetic_pages::picture(lines);
            rom[at..at + picture.len()].copy_from_slice(&picture);
        }
    }
    rom
}

#[test]
#[ignore = "the tests below start it with arguments"]
fn synthetic_child() {
    let Ok(args) = std::env::var(CHILD_ARGS) else { return };
    let args: Vec<String> = serde_json::from_str(&args).unwrap();
    run(parse_args(args), |rom, options| {
        let rom = fn64_discover_core::rom::normalize(&rom).unwrap().bytes.to_vec();
        match std::env::var(CHILD_PANICS).as_deref() {
            Ok("locked") => with_run(|_| panic!("synthetic panic")),
            Ok(_) => panic!("synthetic panic"),
            Err(_) => {}
        }
        let prepared = fn64_session::PreparedRom::from_boot_bank_for_test(
            rom, ROM_START, ROM_START + BANK_LEN, ENTRY, fn64_session::DiscoverOptions::default(),
        );
        let info = fn64_session::headless::boot_prepared(prepared, options, None);
        if std::env::var_os(CHILD_APP_PORTS).is_some() {
            // What the shell does with port 1 when a player's game starts.
            fn64_boot_harness::sync_pif_ports(0, 0b0001, 1, fn64_abi::set_controller_port_state);
        }
        info
    });
    std::process::exit(0);
}

pub struct Lab {
    pub dir: PathBuf,
    rom: Vec<u8>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub type Row = (u16, i8, i8);

impl Lab {
    fn new(name: &str) -> Self {
        Self::with(name, cartridge(None, Seed::One))
    }

    pub fn with(name: &str, rom: Vec<u8>) -> Self {
        let dir = std::env::temp_dir().join(format!("fn64-stage-d-synthetic-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rom.z64"), &rom).unwrap();
        Self { dir, rom }
    }

    /// Whoever reads the ROM first gets it as it is; every later reader gets `then`.
    fn change_rom_after_one_read(&self, then: &[u8]) -> std::thread::JoinHandle<()> {
        let [path, pipe, other] = ["rom.z64", "pipe", "then.z64"].map(|name| self.dir.join(name));
        assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        std::fs::write(&other, then).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&pipe, &path).unwrap();
        let (first, scratch) = (self.rom.clone(), self.dir.join("link"));
        std::thread::spawn(move || {
            // Opens once the reader has, and the reader waits for the end of the file.
            let mut pipe = std::fs::File::options().write(true).open(pipe).unwrap();
            std::os::unix::fs::symlink(&other, &scratch).unwrap();
            std::fs::rename(&scratch, &path).unwrap();
            pipe.write_all(&first).unwrap();
        })
    }

    pub fn at(&self, name: &str) -> String {
        self.dir.join(name).to_str().unwrap().to_string()
    }

    /// Exit code, `run.json` if there is one, and stderr.
    pub fn probe(&self, out: &str, fields: usize, extra: &[&str]) -> (i32, Option<Value>, String) {
        self.probe_with(out, fields, extra, &[])
    }

    fn probe_with(
        &self,
        out: &str,
        fields: usize,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> (i32, Option<Value>, String) {
        let seconds = (fields as f64 / driver::FIELDS_PER_SECOND as f64).to_string();
        let mut args = vec!["--rom".to_string(), self.at("rom.z64"), "--out-dir".into(), self.at(out)];
        args.extend(["--seconds".to_string(), seconds]);
        args.extend(extra.iter().map(|s| s.to_string()));
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture", "synthetic::synthetic_child"])
            .env(CHILD_ARGS, serde_json::to_string(&args).unwrap())
            .env("RUST_MIN_STACK", (64 << 20).to_string())
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let record = std::fs::read(self.dir.join(out).join("run.json")).ok();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code().unwrap_or(-1), record.and_then(|r| serde_json::from_slice(&r).ok()), stderr)
    }

    /// The stamp of a plain run of the synthetic cartridge.
    fn stamp(&self) -> Value {
        let words: Vec<u32> = self.rom[ROM_START as usize..(ROM_START + BANK_LEN) as usize]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|w| u32::from_be_bytes(*w))
            .collect();
        let inferred = fn64_discover_core::host_bindings::infer_cartridge_save_chip(&words, ENTRY, &[]);
        let save_type = match inferred.chip.save_type() {
            Some(ty) => format!("{ty:?}"),
            None => "None".to_owned(),
        };
        let power_on = PowerOn { save_type, save: Held::Blank, accessory: Held::None };
        json!(power_on.stamp(&save_manifest::sha256_hex(&self.rom), false, None))
    }

    /// Bind `rows` to the synthetic cartridge; returns the table's path.
    fn table(&self, name: &str, rows: &[Row]) -> String {
        self.changed_table(name, rows, |_| {})
    }

    pub fn changed_table(&self, name: &str, rows: &[Row], change: impl FnOnce(&mut Value)) -> String {
        let script = serde_json::to_vec(rows).unwrap();
        std::fs::write(self.at(&format!("{name}-rows.json")), &script).unwrap();
        let rom = save_manifest::sha256_hex(&self.rom);
        let mut entry = json!({
            "field_clock": field_scripts::FIELD_CLOCK, "path": self.at(&format!("{name}-rows.json")),
            "sha256": save_manifest::sha256_hex(&script), "fields": rows.len(),
            "timing_stamp": self.stamp(),
            "start": {"save_type": "neutral", "save": "blank", "accessory": "none"},
        });
        change(&mut entry);
        let table = json!({"schema": field_scripts::SCHEMA, "scripts": {rom: entry}});
        std::fs::write(self.at(&format!("{name}.json")), table.to_string()).unwrap();
        self.at(&format!("{name}.json"))
    }

    fn scripted(&self, name: &str, rows: &[Row]) -> Value {
        let (code, record, stderr) =
            self.probe(&format!("out-{name}"), rows.len(), &["--field-scripts", &self.table(name, rows)]);
        assert_eq!(code, 0, "{stderr}");
        record.expect("run.json")
    }
}

pub fn divergence(a: &Value, b: &Value) -> Option<usize> {
    let frames = |run: &Value| run["trace"]["frame"].as_array().unwrap().clone();
    let (a, b) = (frames(a), frames(b));
    assert_eq!(a.len(), b.len());
    (0..a.len()).find(|&f| a[f] != b[f])
}

pub fn rows(fields: usize, presses: &[(usize, Row)]) -> Vec<Row> {
    let mut rows = vec![(0, 0, 0); fields];
    for &(field, row) in presses {
        rows[field] = row;
    }
    rows
}

#[test]
fn one_script_played_twice_gives_the_same_fields_and_final_state() {
    let lab = Lab::new("script-twice");
    let mut script = rows(240, &[(61, (0x1000, 0, 0)), (150, (0x8000, -128, 127))]);
    for (field, row) in script.iter_mut().enumerate().skip(90).take(30) {
        *row = (0x0100, field as i8, 0);
    }
    let [a, b] = ["a", "b"].map(|name| lab.scripted(name, &script));
    assert_eq!(a["vi_fields"], 240);
    assert_eq!(a["trace"], b["trace"]);
    assert_eq!(a["final_state"], b["final_state"]);
    assert_eq!(a["final_state"]["rdram_sha256"].as_str().unwrap().len(), 64);

    let digest = save_manifest::sha256_hex(&serde_json::to_vec(&script).unwrap());
    for run in [&a, &b] {
        assert_eq!(run["field_script"]["script_sha256"], json!(digest));
        assert_eq!((&run["policy"], &run["policy_sha256"]), (&json!("field-script"), &json!(digest)));
        assert_eq!(run["crash"], Value::Null);
    }
    // The comparison is worth something only if the guest notices the script.
    script[230].0 ^= 1;
    let other = lab.scripted("c", &script);
    assert!(divergence(&a, &other).is_some_and(|field| field >= 230));
    assert_ne!(a["final_state"], other["final_state"]);
}

#[test]
fn a_clock_shift_starts_the_guest_later_and_marks_the_record() {
    let lab = Lab::with("shift", cartridge(None, Seed::Count));
    let table = lab.table("t", &rows(60, &[]));
    let run = |out: &str, shift: &[&str]| {
        let (code, record, stderr) = lab.probe(out, 60, &[&["--field-scripts", &table], shift].concat());
        assert_eq!(code, 0, "{stderr}");
        record.unwrap()
    };
    let plain = run("plain", &[]);
    assert!(plain.get("diag_clock_shift").is_none());
    let [seven, again, eight] =
        [("a", "7"), ("b", "7"), ("c", "8")].map(|(out, ticks)| run(out, &["--diag-clock-shift", ticks]));
    assert_eq!((&seven["trace"], &seven["final_state"]), (&again["trace"], &again["final_state"]));
    assert!(divergence(&plain, &seven).is_some() && divergence(&seven, &eight).is_some());
    // The synthetic boot code is not a measured build, so its default Count is 0.
    assert_eq!(seven["diag_clock_shift"], json!({"ticks": 7, "entry_count": 7}));
    assert_eq!(seven["policy"], "field-script+clock-shift-7");
    let digest = plain["policy_sha256"].as_str().unwrap();
    assert_eq!(seven["policy_sha256"], json!(format!("clock-shift-7:{digest}")));
}

#[test]
fn every_record_of_a_shifted_run_has_the_schema_no_scorer_knows() {
    let lab = Lab::with("shift-ends", cartridge(Some(30), Seed::One));
    let changing: Vec<Row> = (0..120).map(|field| (field, 0, 0)).collect();
    let table = lab.table("changing", &changing);
    let policy = lab.at("policy.toml");
    std::fs::write(&policy, include_str!("../policy/explore.toml")).unwrap();
    let ends = [
        ("generic", ["--policy", &policy], None, 0),
        ("skipped", ["--field-scripts", &table], None, field_scripts::HARNESS_FAILURE_EXIT),
        ("panic", ["--policy", &policy], Some((CHILD_PANICS, "free")), 3),
        ("locked", ["--policy", &policy], Some((CHILD_PANICS, "locked")), 3),
    ];
    for (name, player, env, exit) in ends {
        for (shift, schema) in [(&[][..], SCHEMA), (&["--diag-clock-shift", "7"], SHIFTED_SCHEMA)] {
            let out = format!("{name}-{}", shift.len());
            let (code, record, stderr) = lab.probe_with(&out, 120, &[&player, shift].concat(), env.as_slice());
            assert_eq!(code, exit, "{out}: {stderr}");
            let record = record.expect("run.json");
            assert_eq!(record["schema"], schema, "{out}");
            // Only the writer that could not read the run leaves its ROM and trace out.
            assert_eq!(record.get("trace").is_some(), ["generic", "panic"].contains(&name), "{out}");
            assert_eq!(record["crash"].is_object(), exit == 3, "{out}");
        }
    }
}

#[test]
fn a_record_says_what_its_run_began_with_and_is_stamped_with_it() {
    let lab = Lab::new("stamped");
    let policy = lab.at("policy.toml");
    std::fs::write(&policy, include_str!("../policy/explore.toml")).unwrap();
    let run = |out: &str, extra: &[&str]| {
        let (code, record, stderr) = lab.probe(out, 2, &[&["--policy", policy.as_str()], extra].concat());
        assert_eq!(code, 0, "{stderr}");
        let record = record.unwrap();
        (record["power_on"].clone(), record["timing_stamp"].clone())
    };
    let began = |save_type: &str, save: Value, pak: Value| json!({"save_type": save_type, "save": save, "accessory": pak});
    let (plain, stamp) = run("plain", &[]);
    assert_eq!(plain, began("None", json!("blank"), json!("none")));
    let rom = save_manifest::sha256_hex(&lab.rom);
    assert_eq!(stamp["raw_file_key"], json!(rom[..12]));
    assert_eq!(stamp["timing_revision"], fn64_boot_harness::field_replay::TIMING_REVISION);
    assert_eq!(run("again", &[]).1, stamp);

    let saves = lab.at("saves");
    let kept = ["--save-dir", saves.as_str(), "--controller-pak"];
    // The files hold the same as no files do, so only the pak being there is new.
    let (blank, with_pak) = run("blank", &kept);
    assert_eq!(blank, began("None", json!("blank"), json!("blank")));
    let save = vec![1; fn64_runtime::SaveType::SramBanked.byte_len()];
    let path = save_file::save_path_for_sha(std::path::Path::new(&saves), &rom);
    std::fs::write(&path, &save).unwrap();
    let kept_sram = ["--save-dir", saves.as_str(), "--controller-pak", "--save-type", "sram"];
    let (written, from_save) = run("written", &kept_sram);
    assert_eq!(written, began("SramBanked", json!({"sha256": save_manifest::sha256_hex(&save)}), json!("blank")));
    let (forced, eeprom) = run("forced", &["--save-type", "eeprom4k"]);
    assert_eq!(forced["save_type"], "Eeprom4k");
    let (_, shifted) = run("shifted", &["--diag-clock-shift", "7"]);
    // A declared pak is attached blank by the policy that may use it, and has the same stamp.
    std::fs::write(&policy, include_str!("../policy/explore-v4.toml")).unwrap();
    let chips = json!({"schema": "fn64.save-chips.v1", "carts": {&rom: {"controller_pak": true}}});
    std::fs::write(lab.at("chips.json"), chips.to_string()).unwrap();
    assert_eq!(run("declared", &["--save-chips", &lab.at("chips.json")]), (blank, with_pak.clone()));

    let stamps = [stamp, with_pak, from_save, eeprom, shifted].map(|stamp| stamp["policy_digest"].to_string());
    assert_eq!(stamps.iter().collect::<std::collections::BTreeSet<_>>().len(), 5, "{stamps:?}");
}

#[test]
fn default_pak_no_save_attaches_blank_pak_only_for_save_free_roms() {
    let lab = Lab::new("default-pak-nosave");
    let policy = lab.at("policy.toml");
    std::fs::write(&policy, include_str!("../policy/explore.toml")).unwrap();

    // 1. Save-free ROM (`save_type == "None"`): `--default-pak no-save` attaches a blank Controller Pak
    // and records `pi_dma` once per second; omitting it (or `--default-pak none`) leaves accessory none.
    let (code, plain, stderr) = lab.probe("plain", 120, &["--policy", &policy]);
    assert_eq!(code, 0, "{stderr}");
    let plain = plain.unwrap();
    assert_eq!(plain["power_on"], json!({"save_type": "None", "save": "blank", "accessory": "none"}));
    assert_eq!(plain["trace"]["pi_dma"].as_array().unwrap().len(), 2);

    let (code, auto_pak, stderr) =
        lab.probe("auto-pak", 120, &["--policy", &policy, "--default-pak", "no-save"]);
    assert_eq!(code, 0, "{stderr}");
    let auto_pak = auto_pak.unwrap();
    assert_eq!(auto_pak["power_on"], json!({"save_type": "None", "save": "blank", "accessory": "blank"}));
    assert_ne!(auto_pak["timing_stamp"], plain["timing_stamp"]);

    let (code, explicit_none, stderr) =
        lab.probe("explicit-none", 60, &["--policy", &policy, "--default-pak", "none"]);
    assert_eq!(code, 0, "{stderr}");
    let explicit_none = explicit_none.unwrap();
    assert_eq!(explicit_none["power_on"]["accessory"], "none");
    assert_eq!(explicit_none["timing_stamp"], plain["timing_stamp"]);

    // 2. Negative control: Cart-RAM-present ROMs (inferred SRAM, or explicit EEPROM / Flash)
    // do NOT receive an unsolicited Controller Pak even when `--default-pak no-save` is passed.
    for (name, save_flag, expected_save) in [
        ("eeprom4k", "eeprom4k", "Eeprom4k"),
        ("flash", "flash", "FlashRam"),
        ("sram", "sram", "SramBanked"),
    ] {
        let (code, rec, stderr) = lab.probe(
            name,
            60,
            &["--policy", &policy, "--save-type", save_flag, "--default-pak", "no-save"],
        );
        assert_eq!(code, 0, "{name}: {stderr}");
        let rec = rec.unwrap();
        assert_eq!(rec["power_on"]["save_type"], expected_save, "{name}");
        assert_eq!(rec["power_on"]["accessory"], "none", "{name} must not get unsolicited pak");
    }

    // 3. Inferred SRAM ROM (`Seed::Saves` performs SRAM PI DMA and reads Joybus accessory):
    // `--default-pak no-save` leaves accessory `none` and matches the trace without the flag.
    let sram_lab = Lab::with("default-pak-inferred-sram", cartridge(None, Seed::Saves));
    let sram_policy = sram_lab.at("policy.toml");
    std::fs::write(&sram_policy, include_str!("../policy/explore.toml")).unwrap();
    let (c1, base_sram, e1) = sram_lab.probe("base", 60, &["--policy", &sram_policy]);
    assert_eq!(c1, 0, "{e1}");
    let (c2, auto_sram, e2) =
        sram_lab.probe("auto", 60, &["--policy", &sram_policy, "--default-pak", "no-save"]);
    assert_eq!(c2, 0, "{e2}");
    let (base_sram, auto_sram) = (base_sram.unwrap(), auto_sram.unwrap());
    assert_eq!(auto_sram["power_on"]["save_type"], "SramBanked");
    assert_eq!(auto_sram["power_on"]["accessory"], "none");
    assert_eq!(auto_sram["timing_stamp"], base_sram["timing_stamp"]);
    assert_eq!(auto_sram["trace"], base_sram["trace"]);
}

#[test]
fn a_script_with_another_stamp_plays_only_when_asked_and_is_never_a_result() {
    let lab = Lab::new("stamps");
    let ours = lab.stamp();
    let with = |part: &str, value: Value| {
        let mut stamp = ours.clone();
        stamp[part] = value;
        stamp
    };
    let other_revision = if ours["timing_revision"] == "block" { "issue" } else { "block" };
    for (name, stamp, why) in [
        ("revision", with("timing_revision", other_revision.into()), "timing_revision"),
        ("protocol", with("protocol", 0.into()), "protocol"),
        ("policy", with("policy_digest", "0".repeat(64).into()), "policy_digest"),
        ("file", with("raw_file_key", "0".repeat(12).into()), "raw_file_key"),
        ("none", Value::Null, "has no timing stamp"),
        ("same", ours.clone(), ""),
    ] {
        let table = lab.changed_table(name, &rows(2, &[]), |entry| entry["timing_stamp"] = stamp.clone());
        let given = ["--field-scripts", table.as_str()];
        let (code, record, stderr) = lab.probe(&format!("{name}-run"), 2, &[&given[..], &["--rcp-trace", "0:1"]].concat());
        if name == "same" {
            assert_eq!((code, &record.unwrap()["schema"]), (0, &json!(SCHEMA)), "{stderr}");
        } else {
            assert_eq!((code, record), (field_scripts::HARNESS_FAILURE_EXIT, None), "{name}: {stderr}");
            assert!(stderr.contains("field-scripts refused: script ") && stderr.contains(why), "{name}: {stderr}");
            assert!(!lab.dir.join(format!("{name}-run/rcp-trace.log")).exists());
        }
        // Asked for, every one plays, and even a script that would have been accepted is no result.
        let asked = [&given[..], &["--diag-unchecked-stamp"]].concat();
        let (code, record, stderr) = lab.probe(&format!("{name}-asked"), 2, &asked);
        assert_eq!(code, 0, "{stderr}");
        let record = record.unwrap();
        assert_eq!(record["schema"], UNCHECKED_SCHEMA);
        assert_eq!((&record["field_script"]["timing_stamp"], &record["timing_stamp"]), (&stamp, &ours));
        assert_eq!(record["policy"], "field-script+unchecked-stamp");
        assert!(record["policy_sha256"].as_str().unwrap().starts_with("unchecked-stamp:"));
    }
}

#[test]
fn the_guest_starts_with_the_save_and_pak_the_script_names_every_time() {
    let lab = Lab::with("starts", cartridge(None, Seed::Saves));
    let write = |name: &str, bytes: &[u8]| {
        std::fs::write(lab.at(name), bytes).unwrap();
        json!({"path": lab.at(name), "sha256": save_manifest::sha256_hex(bytes)})
    };
    let sram = |byte| vec![byte; fn64_runtime::SaveType::SramBanked.byte_len()];
    let mut used_pak = fn64_runtime::ControllerPak::new().raw_image().to_vec();
    *used_pak.last_mut().unwrap() ^= 0x5a;
    let (one, two, pak) = (write("one.sav", &sram(1)), write("two.sav", &sram(2)), write("used.mpk", &used_pak));
    let held = |given: &Value| match &given["sha256"] {
        Value::String(sha) => json!({"sha256": sha}),
        _ => given.clone(),
    };
    let starts = [
        ("plain", "neutral", json!("blank"), json!("none")),
        ("rumble", "neutral", json!("blank"), json!("rumble")),
        ("one", "sram", one.clone(), json!("none")),
        ("two", "sram", two, json!("none")),
        ("blank-pak", "sram", json!("blank"), json!("blank")),
        ("used-pak", "neutral", json!("blank"), pak.clone()),
        ("both", "sram", one, pak),
    ];
    let runs = starts.map(|(name, save_type, save, pak)| {
        // The diagnostic says which stamp such a run has; the script then plays with it.
        let start = json!({"save_type": save_type, "save": save, "accessory": pak});
        let unstamped = lab.changed_table(name, &rows(30, &[]), |entry| entry["start"] = start.clone());
        let given = ["--field-scripts", unstamped.as_str()];
        if name != "plain" {
            let (code, record, stderr) = lab.probe(&format!("{name}-refused"), 30, &given);
            assert_eq!((code, record), (field_scripts::HARNESS_FAILURE_EXIT, None), "{stderr}");
            assert!(stderr.contains("policy_digest"), "{stderr}");
        }
        let (_, asked, _) = lab.probe(&format!("{name}-asked"), 30, &[&given[..], &["--diag-unchecked-stamp"]].concat());
        let stamp = asked.unwrap()["timing_stamp"].clone();
        let table = lab.changed_table(name, &rows(30, &[]), |entry| {
            (entry["start"], entry["timing_stamp"]) = (start.clone(), stamp);
        });
        let [first, again] = ["first", "again"].map(|out| {
            let (code, record, stderr) = lab.probe(&format!("{name}-{out}"), 30, &["--field-scripts", &table]);
            assert_eq!(code, 0, "{name}: {stderr}");
            record.unwrap()
        });
        assert_eq!((&first["trace"], &first["final_state"]), (&again["trace"], &again["final_state"]), "{name}");
        let (save, pak) = (held(&save), held(&pak));
        assert_eq!(first["schema"], SCHEMA);
        assert_eq!(first["field_script"]["start"], json!({"save_type": save_type, "save": save, "accessory": pak}));
        assert_eq!(first["power_on"], json!({"save_type": "SramBanked", "save": save, "accessory": pak}));
        assert!(first.get("save_type_override").is_none() && first["save"].is_null());
        (name, first)
    });
    for (i, (name, run)) in runs.iter().enumerate() {
        for (other, earlier) in &runs[..i] {
            assert!(divergence(run, earlier).is_some(), "the guest saw no difference between {name} and {other}");
            assert_ne!(run["timing_stamp"], earlier["timing_stamp"], "{name} {other}");
        }
    }
    // The guest gets the answers it gets in the app.
    let table = lab.table("app", &rows(30, &[]));
    let (code, app, stderr) = lab.probe_with("app", 30, &["--field-scripts", &table], &[(CHILD_APP_PORTS, "1")]);
    assert_eq!(code, 0, "{stderr}");
    let (app, rumble) = (app.unwrap(), &runs[1].1);
    assert_eq!((&app["trace"], &app["final_state"]), (&rumble["trace"], &rumble["final_state"]));
}

#[test]
fn the_boot_opens_the_save_device_the_script_names() {
    let lab = Lab::new("device");
    for (named, booted) in [
        ("neutral", "None"),
        ("none", "None"),
        ("eeprom4k", "Eeprom4k"),
        ("flash", "FlashRam"),
    ] {
        let table = lab.changed_table(named, &rows(2, &[]), |entry| entry["start"]["save_type"] = named.into());
        let (code, record, stderr) = lab.probe(named, 2, &["--field-scripts", &table, "--diag-unchecked-stamp"]);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(record.unwrap()["power_on"]["save_type"], booted);
    }
    // `none` authoritatively overrides an inferred SRAM cartridge to save-free.
    let mut sram_rom = cartridge(None, Seed::One);
    let mut unreachable_sram = Vec::new();
    store(&mut unreachable_sram, 0xa460_0004, 0x0800_0000);
    store(&mut unreachable_sram, 0xa460_000c, 7);
    for (i, word) in unreachable_sram.iter().enumerate() {
        let at = (ROM_START + 0x8000) as usize + i * 4;
        sram_rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
    }
    let sram_lab = Lab::with("device-sram-none", sram_rom);
    for (named, booted) in [("neutral", "SramBanked"), ("none", "None")] {
        let table = sram_lab.changed_table(named, &rows(2, &[]), |entry| entry["start"]["save_type"] = named.into());
        let (code, record, stderr) = sram_lab.probe(named, 2, &["--field-scripts", &table, "--diag-unchecked-stamp"]);
        assert_eq!(code, 0, "{named}: {stderr}");
        assert_eq!(record.unwrap()["power_on"]["save_type"], booted);
    }
}

#[test]
fn a_starting_save_that_is_not_the_named_one_is_refused_before_anything_is_written() {
    let lab = Lab::new("wrong-start");
    std::fs::write(lab.at("a.sav"), vec![1; fn64_runtime::SaveType::SramBanked.byte_len()]).unwrap();
    let table = lab.changed_table("t", &rows(2, &[]), |entry| {
        entry["start"] = json!({"save_type": "sram", "save": {"path": lab.at("a.sav"), "sha256": "0".repeat(64)},
                                "accessory": "none"});
    });
    let (code, record, stderr) = lab.probe("out", 2, &["--field-scripts", &table]);
    assert_eq!((code, record), (field_scripts::HARNESS_FAILURE_EXIT, None), "{stderr}");
    assert!(stderr.contains("field-scripts refused: starting save ") && !stderr.contains("a.sav"), "{stderr}");
    assert!(!lab.dir.join("out").exists());
}

#[test]
fn row_n_reaches_the_guest_at_field_n() {
    let lab = Lab::new("order");
    let neutral = lab.scripted("neutral", &rows(120, &[]));
    assert_eq!(neutral["trace"]["holds"], json!([]));
    let lag: Vec<usize> = [60, 61, 90]
        .into_iter()
        .map(|field| {
            let run = lab.scripted(&format!("at-{field}"), &rows(120, &[(field, (0x8000, 0, 0))]));
            let hold = json!({"from": field, "to": field + 1, "buttons": 0x8000, "stick": [0, 0],
                              "reason": "script", "reads": 1});
            assert_eq!(run["trace"]["holds"], json!([hold]));
            divergence(&neutral, &run).expect("the guest draws its input") - field
        })
        .collect();
    assert!(lag[0] <= 2 && lag.iter().all(|&l| l == lag[0]), "{lag:?}");
}

#[test]
fn a_generic_run_replayed_as_a_script_is_the_same_run() {
    let lab = Lab::new("generic");
    // The shipped policy, with its waits shortened to fit both phases into eight seconds.
    let policy = include_str!("../policy/explore.toml")
        .lines()
        .map(|line| match line.split(' ').next() {
            Some("first_input_s") => "first_input_s = 0.5",
            Some("menu_until_s") => "menu_until_s = 3.0",
            _ => line,
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(lab.at("policy.toml"), policy).unwrap();
    let (code, generic, stderr) = lab.probe("generic", 480, &["--policy", &lab.at("policy.toml")]);
    assert_eq!(code, 0, "{stderr}");
    let mut generic = generic.unwrap();
    for key in ["field_script", "final_state", "harness_failure"] {
        assert!(generic.get(key).is_none(), "{key} in a generic record");
    }

    let mut script = rows(480, &[]);
    for hold in generic["trace"]["holds"].as_array().unwrap() {
        let int = |value: &Value| value.as_i64().unwrap();
        for row in &mut script[int(&hold["from"]) as usize..(int(&hold["to"]) as usize).min(480)] {
            *row = (int(&hold["buttons"]) as u16, int(&hold["stick"][0]) as i8, int(&hold["stick"][1]) as i8);
        }
    }
    // The stamp comes from the run itself, as `script_from_run.py` takes it.
    let table = lab.changed_table("scripted", &script, |entry| entry["timing_stamp"] = generic["timing_stamp"].clone());
    let (code, scripted, stderr) = lab.probe("scripted", 480, &["--field-scripts", &table]);
    assert_eq!(code, 0, "{stderr}");
    let mut scripted = scripted.unwrap();
    for run in [&mut generic, &mut scripted] {
        let holds = run["trace"]["holds"].as_array_mut().unwrap();
        assert!(holds.len() > 4, "{}", holds.len());
        for hold in holds {
            hold["reason"] = Value::Null;
            // A hold still open at the end keeps the length the player planned for it.
            hold["to"] = hold["to"].as_i64().unwrap().min(480).into();
        }
    }
    assert_eq!(generic["trace"], scripted["trace"]);
}

#[test]
fn muting_a_script_matches_it_up_to_the_mute_and_a_neutral_script_after() {
    let lab = Lab::new("mute");
    let script = rows(180, &[(30, (0x1000, 0, 0)), (150, (0x8000, 0, 0))]);
    let driven = lab.scripted("driven", &script);
    let table = lab.at("driven.json");
    let muted = |out, seconds| {
        let (code, record, stderr) = lab.probe(out, 180, &["--field-scripts", &table, "--mute-from-s", seconds]);
        assert_eq!(code, 0, "{stderr}");
        record.unwrap()
    };
    let control = muted("control", "0");
    assert_eq!(divergence(&control, &lab.scripted("neutral", &rows(180, &[]))), None);
    assert!(divergence(&control, &driven).is_some_and(|field| (30..=32).contains(&field)));
    let probe = muted("probe", "2");
    assert!(divergence(&probe, &driven).is_some_and(|field| (150..=152).contains(&field)));
}

#[test]
fn a_refused_script_leaves_no_output_directory() {
    let lab = Lab::new("refused");
    let table = lab.table("t", &rows(60, &[]));
    let mut rom = lab.rom.clone();
    rom[0x3f] = 1;
    std::fs::write(lab.at("rom.z64"), rom).unwrap();
    let (code, record, stderr) = lab.probe("out", 60, &["--field-scripts", &table]);
    assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{stderr}");
    assert!(stderr.contains("field-scripts refused: the table has no script"), "{stderr}");
    assert!(!stderr.contains(lab.dir.to_str().unwrap()) && !stderr.contains("rom.z64"), "{stderr}");
    assert!(record.is_none() && !lab.dir.join("out").exists());
}

#[test]
fn a_rom_that_changed_after_its_script_was_bound_is_refused() {
    let mut other = cartridge(None, Seed::One);
    other[0x3f] ^= 1;
    // The same game in another byte order has the script's key, but is another file.
    let reordered = rom_in_byte_pairs();
    for (name, then, why) in [
        ("other", other, "the ROM changed after its script was bound"),
        ("reordered", reordered, "raw_file_key"),
    ] {
        let lab = Lab::new(&format!("swapped-{name}"));
        let table = lab.table("t", &rows(60, &[]));
        let change = lab.change_rom_after_one_read(&then);
        let (code, record, stderr) = lab.probe("out", 60, &["--field-scripts", &table, "--rcp-trace", "0:1"]);
        change.join().unwrap();
        assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{stderr}");
        assert!(stderr.contains("field-scripts refused: ") && stderr.contains(why), "{stderr}");
        assert!(record.is_none());
        // The trace is never opened over an old one, so a refusal must not leave one behind.
        assert!(!lab.dir.join("out/rcp-trace.log").exists());
    }
}

/// The plain cartridge's file with each pair of bytes swapped.
fn rom_in_byte_pairs() -> Vec<u8> {
    cartridge(None, Seed::One).as_chunks::<2>().0.iter().flat_map(|p| [p[1], p[0]]).collect()
}

#[test]
fn the_stamp_names_the_rom_file_that_booted_not_a_later_one() {
    let lab = Lab::new("one-read");
    let policy = lab.at("policy.toml");
    std::fs::write(&policy, include_str!("../policy/explore.toml")).unwrap();
    let change = lab.change_rom_after_one_read(&cartridge(None, Seed::Count));
    let (code, record, stderr) = lab.probe("out", 2, &["--policy", &policy]);
    change.join().unwrap();
    assert_eq!(code, 0, "{stderr}");
    let record = record.unwrap();
    // The file is in the normalized byte order, so both digests are of the same bytes.
    let rom = save_manifest::sha256_hex(&lab.rom);
    assert_eq!((&record["rom_sha256"], &record["timing_stamp"]["raw_file_key"]), (&json!(rom), &json!(rom[..12])));
}

#[test]
fn a_run_refuses_a_mismatched_short_save_without_modifying_it() {
    let lab = Lab::new("short-save");
    let (policy, saves) = (lab.at("policy.toml"), lab.at("saves"));
    std::fs::write(&policy, include_str!("../policy/explore.toml")).unwrap();
    let path = save_file::save_path_for_sha(std::path::Path::new(&saves), &save_manifest::sha256_hex(&lab.rom));
    std::fs::create_dir_all(&saves).unwrap();
    let original = vec![1u8; 511];
    std::fs::write(&path, &original).unwrap();
    let (code, _record, stderr) =
        lab.probe("out", 2, &["--policy", &policy, "--save-dir", &saves, "--save-type", "eeprom4k"]);
    assert_ne!(code, 0, "mismatched short save must be refused: {stderr}");
    assert!(stderr.contains("preserved untouched"), "{stderr}");
    assert_eq!(std::fs::read(&path).unwrap(), original, "existing short save must remain untouched");
}

#[test]
fn a_starting_file_the_run_would_write_over_is_refused_and_kept() {
    type Place = fn(&std::path::Path, &std::path::Path);
    let places: [(&str, &str, Place); 5] = [
        ("named", "out/run.json", |_, _| {}),
        ("inside", "out/deeper/a.sav", |_, _| {}),
        ("hard-link", "kept", |file, out| std::fs::hard_link(file, out.join("run.json.tmp")).unwrap()),
        ("symlink", "kept", |file, out| std::os::unix::fs::symlink(file, out.join("snap-00060.png")).unwrap()),
        ("apart", "kept", |_, out| std::fs::write(out.join("run.json.tmp"), "left over").unwrap()),
    ];
    for (name, at, place) in places {
        for (key, bytes) in &starting_files() {
            let lab = Lab::new(&format!("output-{name}-{key}"));
            let (file, out) = (lab.dir.join(at), lab.dir.join("out"));
            std::fs::create_dir_all(out.join("deeper")).unwrap();
            std::fs::write(&file, bytes).unwrap();
            place(&file, &out);
            let table = lab.changed_table("t", &rows(2, &[]), |entry| entry["start"] = start_from(key, &file, bytes));
            let (code, _, stderr) = lab.probe("out", 2, &["--field-scripts", &table, "--diag-unchecked-stamp"]);
            assert_eq!(&std::fs::read(&file).unwrap(), bytes, "{name} {key}");
            if name == "apart" {
                assert_eq!(code, 0, "{stderr}");
                continue;
            }
            assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{name} {key}: {stderr}");
            assert!(stderr.contains("the run's output directory") && !stderr.contains("kept"), "{stderr}");
        }
    }
}

/// A save and a pak, each a valid starting file.
pub fn starting_files() -> [(&'static str, Vec<u8>); 2] {
    let mut pak = fn64_runtime::ControllerPak::new().raw_image().to_vec();
    *pak.last_mut().unwrap() ^= 0x5a;
    [("save", vec![1; fn64_runtime::SaveType::SramBanked.byte_len()]), ("accessory", pak)]
}

pub fn start_from(key: &str, file: &std::path::Path, bytes: &[u8]) -> Value {
    let mut start = json!({"save_type": "sram", "save": "blank", "accessory": "none"});
    start[key] = json!({"path": file, "sha256": save_manifest::sha256_hex(bytes)});
    start
}

#[test]
fn an_output_path_that_only_resolves_once_made_is_refused_for_a_starting_file() {
    for (key, bytes) in starting_files() {
        let lab = Lab::new(&format!("output-parent-{key}"));
        let file = lab.dir.join("run.json");
        std::fs::write(&file, &bytes).unwrap();
        let table = lab.changed_table("t", &rows(2, &[]), |entry| entry["start"] = start_from(key, &file, &bytes));
        let given = ["--field-scripts", &table, "--diag-unchecked-stamp"];
        for (out, why) in [("new/..", "does not exist and its path has a"), ("run.json/out", "directory is unreadable")] {
            let (code, _, stderr) = lab.probe(out, 2, &given);
            assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{key} {out}: {stderr}");
            assert!(stderr.contains(why), "{key} {out}: {stderr}");
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "{key} {out}");
            assert!(!lab.dir.join("new").exists());
        }
        // Any other new directory is fine, and so is `..` for a run that starts from no file.
        assert_eq!(lab.probe("new/out", 2, &given).0, 0);
        let blank = lab.changed_table("blank", &rows(2, &[]), |_| ());
        assert_eq!(lab.probe("other/../out", 2, &["--field-scripts", &blank]).0, 0);
    }
}

#[test]
fn another_entrys_starting_file_is_kept_too() {
    for (key, bytes) in starting_files() {
        let lab = Lab::new(&format!("output-other-{key}"));
        let file = lab.dir.join("out/run.json");
        std::fs::create_dir_all(lab.dir.join("out")).unwrap();
        std::fs::write(&file, &bytes).unwrap();
        let table = lab.table("t", &rows(2, &[]));
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&table).unwrap()).unwrap();
        let mut other = doc["scripts"].as_object().unwrap().values().next().unwrap().clone();
        other["start"] = start_from(key, &file, &bytes);
        doc["scripts"]["c".repeat(64)] = other;
        std::fs::write(&table, doc.to_string()).unwrap();
        let (code, _, stderr) = lab.probe("out", 2, &["--field-scripts", &table]);
        assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{key}: {stderr}");
        assert!(stderr.contains("cccccccccccc: the file is in the run's output directory"), "{key}: {stderr}");
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "{key}");
    }
}

#[test]
fn a_run_cut_off_by_its_time_limit_has_no_final_state() {
    let lab = Lab::new("cut-off");
    let table = lab.table("t", &rows(60, &[]));
    let (code, record, stderr) = lab.probe("out", 60, &["--field-scripts", &table, "--timeout-secs", "0"]);
    assert_eq!(code, 0, "{stderr}");
    let record = record.expect("run.json");
    assert_eq!((&record["timed_out"], &record["crash"]), (&json!(true), &Value::Null));
    assert!(record["field_script"].is_object() && record.get("final_state").is_none(), "{record}");
}

#[test]
fn a_pump_that_skips_a_scripted_change_is_a_harness_failure_not_a_result() {
    let lab = Lab::with("skip", cartridge(Some(30), Seed::One));
    // Without a change to miss, the same pumps are fine.
    assert_eq!(lab.scripted("held", &[(0x0100, 5, 5); 120])["vi_fields"], 120);

    let changing: Vec<Row> = (0..120).map(|field| (field, 0, 0)).collect();
    let table = lab.table("changing", &changing);
    let (code, record, stderr) =
        lab.probe("changing", 120, &["--field-scripts", &table, "--rcp-trace", "0:120"]);
    assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{stderr}");
    let record = record.expect("run.json");
    let keys: Vec<&String> = record.as_object().unwrap().keys().collect();
    assert_eq!(
        keys,
        ["crash", "field_script", "harness_failure", "power_on", "rom_sha256", "schema", "timing_stamp"],
        "no trace to score"
    );
    assert!(record["timing_stamp"].is_object() && record["power_on"].is_object(), "{record}");
    assert_eq!(record["crash"], Value::Null);
    let failure = record["harness_failure"].as_str().unwrap();
    assert!(failure.contains("whose scripted pad differs"), "{record}");
    // The pump that failed is the one worth tracing.
    let field = failure.strip_prefix("one pump from field ").and_then(|rest| rest.split(' ').next()).unwrap();
    let trace = std::fs::read_to_string(lab.dir.join("changing/rcp-trace.log")).unwrap();
    assert!(trace.contains(&format!("\npump={field} ")), "no history of field {field}");
    assert_eq!(record["field_script"]["input_digest"], record["rom_sha256"]);
}

#[cfg(feature = "play-checks")]
#[test]
#[ignore = "requires the shell test executable with play-recording"]
fn desktop_pump_matches_the_script_probe() {
    let shell = std::env::var_os("FN64_SHELL_TEST_BIN").expect("shell test binary");
    let lab = Lab::with("desktop", cartridge(None, Seed::Count));
    let pads = rows(24, &[(2, (0x8000, -41, 67)), (10, (0x1000, 9, -8))]);
    let mut connected = pads.clone();
    // The test shell unplugs at 3 and reconnects at 10. No stale input may leak through.
    connected[3..10].fill((0x1000, 9, -8));
    std::fs::write(lab.at("desktop-rows.json"), serde_json::to_vec(&connected).unwrap()).unwrap();
    let desktop = |lab: &Lab, test: &str| {
        let child = Command::new(&shell)
            .args(["--ignored", "--exact", "--nocapture", &format!("game::recording::synthetic_{test}")])
            .current_dir(&lab.dir)
            .env("RUST_MIN_STACK", (64 << 20).to_string())
            .output().unwrap();
        assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stderr));
        let log = std::fs::read_to_string(lab.at("play.jsonl")).unwrap();
        serde_json::from_str::<Value>(log.lines().last().unwrap()).unwrap()
    };
    for (test, reason) in [("second_pad", "second_controller"), ("failed_exit", "error")] {
        let stopped = Lab::with(test, lab.rom.clone());
        std::fs::write(stopped.at("desktop-rows.json"), serde_json::to_vec(&connected[..4]).unwrap()).unwrap();
        let footer = desktop(&stopped, test);
        assert_eq!(footer["end"], reason);
        assert_eq!(footer["fields"], 4);
    }
    assert_eq!(desktop(&lab, "desktop")["end"], "complete");
    let convert = |args: &[&str]| {
        let output = Command::new("python3")
            .arg("-B").arg(concat!(env!("CARGO_MANIFEST_DIR"), "/script_from_flight.py"))
            .args(["play.jsonl", "--out", "scripts"]).args(args)
            .current_dir(&lab.dir).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    convert(&[]);
    let table = lab.at("scripts/table.json");
    let decoded: Vec<Row> = serde_json::from_slice(&std::fs::read(
        lab.at(&format!("scripts/{}.json",&save_manifest::sha256_hex(&lab.rom)[..12]))
    ).unwrap()).unwrap();
    assert_eq!(pads, decoded);
    for out in ["first", "second"] {
        let (exit, run, err) = lab.probe(out, pads.len(), &["--field-scripts", &table]);
        assert_eq!(exit, 0, "{err}");
        let run = run.unwrap();
        assert!(run["trace"]["polls"].as_array().unwrap().iter().any(|p| p != 0));
        assert!(run["trace"]["frame"].as_array().unwrap().iter().any(|p| p != ""));
        convert(&["--compare", out]);
    }
}
