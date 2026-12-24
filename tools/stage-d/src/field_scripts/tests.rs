use super::*;
use fn64_boot_harness::field_replay::ReplayClock;
use fn64_runtime::TimingRevision;
use serde_json::{json, Value};

/// Part of every path in these tests. No refusal may repeat it.
const PRIVATE: &str = "private-name";

pub struct Files(pub PathBuf);

impl Files {
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{PRIVATE}-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SCRIPT: &[u8] = b"[[0,0,0],[32768,20,-10],[32768,20,-10],[0,0,0],[4096,0,0]]";
const ROWS: u64 = 5;

fn image(tag: u8) -> Vec<u8> {
    let mut rom = vec![tag; 0x1000];
    rom[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
    rom
}

fn stamp(revision: TimingRevision) -> TimingStamp {
    TimingStamp::for_clock(&"a".repeat(64), [1; 32], ReplayClock::Rust(revision)).unwrap()
}

/// A valid table for `image(1)` with one part of it replaced.
fn table(script: &Path, change: impl FnOnce(&mut Value)) -> Value {
    let mut doc = json!({"schema": SCHEMA, "scripts": {sha256_hex(&image(1)): {
        "field_clock": "stage-d", "path": script, "sha256": sha256_hex(SCRIPT), "fields": ROWS,
        "timing_stamp": stamp(TimingRevision::PLAY),
        "start": {"save_type": "neutral", "save": "blank", "controller_pak": "none"},
    }}});
    change(&mut doc);
    doc
}

fn entry(doc: &mut Value) -> &mut Value {
    doc["scripts"].as_object_mut().unwrap().values_mut().next().unwrap()
}

/// Every refusal in this module passes through here.
pub fn named<T>(result: Result<T, Rejection>) -> Result<T, Rejection> {
    if let Err(why) = &result {
        assert!(!format!("{why} {why:?}").contains(PRIVATE), "{why}");
    }
    result
}

/// How a refusal names the script of `image(1)`.
fn script() -> Source {
    Source::Script(sha256_hex(&image(1))[..12].to_string())
}

struct Case {
    files: Files,
    script: PathBuf,
    rom: PathBuf,
}

impl Case {
    fn new(name: &str) -> Self {
        let files = Files::new(name);
        let (script, rom) = (files.write("script.json", SCRIPT), files.write("a.z64", &image(1)));
        Self { files, script, rom }
    }

    fn bind_text(&self, table: &[u8], fields: u64, mute: Option<u64>) -> Result<Bound, Rejection> {
        named(bind(&self.files.write("table.json", table), &self.rom, &self.files.0.join("out"), fields, mute))
    }

    fn bind(&self, change: impl FnOnce(&mut Value)) -> Result<Bound, Rejection> {
        self.bind_text(table(&self.script, change).to_string().as_bytes(), ROWS, None)
    }

    fn refused(&self, change: impl FnOnce(&mut Value)) -> Rejection {
        self.bind(change).err().expect("table accepted")
    }
}

#[test]
fn binding_names_the_table_the_script_and_the_game() {
    let case = Case::new("binding");
    let text = table(&case.script, |_| {}).to_string();
    let binding = case.bind_text(text.as_bytes(), ROWS, None).unwrap().binding;
    let rom = sha256_hex(&image(1));
    assert_eq!(
        serde_json::to_value(&binding).unwrap(),
        json!({"table_sha256": sha256_hex(text.as_bytes()), "script_sha256": sha256_hex(SCRIPT),
               "input_digest": rom, "field_clock": "stage-d", "fields": ROWS,
               "timing_stamp": stamp(TimingRevision::PLAY),
               "start": {"save_type": "neutral", "save": "blank", "controller_pak": "none"}})
    );
    assert!(binding.is_for(&rom) && !binding.is_for(&sha256_hex(&image(2))));
    // The key is the normalized image, so byte order does not matter.
    let swapped: Vec<u8> = image(1).as_chunks::<2>().0.iter().flat_map(|p| [p[1], p[0]]).collect();
    std::fs::write(&case.rom, swapped).unwrap();
    assert_eq!(case.bind_text(text.as_bytes(), ROWS, None).unwrap().binding, binding);
}

#[test]
fn another_game_is_refused() {
    let case = Case::new("game");
    std::fs::write(&case.rom, image(2)).unwrap();
    assert_eq!(case.refused(|_| {}), Rejection::NoScript { rom: sha256_hex(&image(2)) });
    std::fs::write(&case.rom, b"not a ROM").unwrap();
    assert!(matches!(case.refused(|_| {}), Rejection::Rom(_)));
}

#[test]
fn unknown_versions_clocks_and_fields_are_refused() {
    let case = Case::new("version");
    // A newer version is named as such even when it also brings new fields.
    let newer = |doc: &mut Value| (doc["schema"], doc["extra"]) = ("fn64.field-scripts.v3".into(), 1.into());
    assert_eq!(case.refused(newer), Rejection::UnknownSchema);
    for clock in ["k10", "shell", "Stage-D", ""] {
        let got = case.refused(|doc| entry(doc)["field_clock"] = clock.into());
        assert_eq!(got, Rejection::FieldClock(script()));
    }
    for key in ["field_clock", "path", "sha256", "fields", "start", "extra"] {
        let got = case.refused(|doc| {
            let entry = entry(doc).as_object_mut().unwrap();
            if entry.remove(key).is_none() {
                entry.insert(key.into(), 1.into());
            }
        });
        assert!(matches!(got, Rejection::Malformed(Source::Table, _)), "{key}: {got:?}");
    }
    assert!(matches!(case.refused(|doc| doc["extra"] = 1.into()), Rejection::Malformed(Source::Table, _)));
}

#[test]
fn a_table_from_before_timing_stamps_is_refused_by_name() {
    let case = Case::new("unstamped-table");
    let got = case.refused(|doc| {
        doc["schema"] = "fn64.field-scripts.v1".into();
        entry(doc).as_object_mut().unwrap().remove("timing_stamp");
    });
    assert_eq!(got, Rejection::UnstampedSchema);
    assert_eq!(
        got.to_string(),
        "table: fn64.field-scripts.v1 has no timing stamps; make fn64.field-scripts.v2 from a run of this build"
    );
}

#[test]
fn a_script_plays_only_under_the_stamp_it_was_made_with() {
    let case = Case::new("stamp");
    let run = stamp(TimingRevision::PLAY);
    let check = |change: &dyn Fn(&mut Value)| {
        let binding = case.bind(|doc| change(&mut entry(doc)["timing_stamp"])).unwrap().binding;
        named(binding.check_stamp(&run)).map_err(|why| why.to_string())
    };
    assert_eq!(check(&|_| {}), Ok(()));
    let again = "make it again from a run of this build";
    let name = script();
    for missing in [Ok(()), Err(())] {
        let binding = case
            .bind(|doc| match missing {
                Ok(()) => drop(entry(doc).as_object_mut().unwrap().remove("timing_stamp")),
                Err(()) => entry(doc)["timing_stamp"] = Value::Null,
            })
            .unwrap()
            .binding;
        let why = named(binding.check_stamp(&run)).unwrap_err();
        assert_eq!((&why, why.to_string()), (&Rejection::NoStamp(name.clone()), format!("{name} has no timing stamp; {again}")));
    }
    let other = stamp(if TimingRevision::PLAY == TimingRevision::Block { TimingRevision::Issue } else { TimingRevision::Block });
    let other = serde_json::to_value(other).unwrap()["timing_revision"].clone();
    let ours = TimingRevision::PLAY.name();
    assert_eq!(
        check(&|stamp| stamp["timing_revision"] = other.clone()),
        Err(format!(
            "{name} was made under another timing stamp: timing_revision {}, not {ours}; {again}",
            other.as_str().unwrap()
        ))
    );
    for (part, value) in [
        ("protocol", json!(u16::MAX)), ("policy_digest", json!("2".repeat(64))), ("raw_file_key", json!("b".repeat(12))),
    ] {
        let why = check(&|stamp| stamp[part] = value.clone()).unwrap_err();
        assert!(why.contains(&format!("stamp: {part} ")), "{why}");
    }
}

#[test]
fn a_table_gives_a_run_its_starting_save_and_pak() {
    let case = Case::new("start");
    let save = case.files.write("a.sav", &[1; 512]);
    let digest = sha256_hex(&[1; 512]);
    let start = json!({"save_type": "eeprom4k", "save": {"path": save, "sha256": digest}, "controller_pak": "blank"});
    let bound = case.bind(|doc| entry(doc)["start"] = start).unwrap();
    assert_eq!(bound.start.save_type, Some(fn64_runtime::SaveType::Eeprom4k));
    assert!(bound.start.controller_pak.is_some());
    assert_eq!(
        serde_json::to_value(&bound.binding).unwrap()["start"],
        json!({"save_type": "eeprom4k", "save": {"sha256": digest}, "controller_pak": "blank"})
    );
    // An entry no run asked for is held to the same form, but its files are not read.
    let other = |path: &str| {
        case.bind(|doc| {
            let mut second = entry(doc).clone();
            second["start"] = json!({"save_type": "sram", "save": {"path": path, "sha256": digest}, "controller_pak": "none"});
            doc["scripts"][&"c".repeat(64)] = second;
        })
    };
    assert!(other("/absent").is_ok());
    assert_eq!(other("absent").err(), Some(Rejection::ScriptPath(Source::Save("c".repeat(12)))));
}

#[test]
fn a_malformed_stamp_is_refused() {
    let case = Case::new("stamp-form");
    let refused = |change: &dyn Fn(&mut Value)| case.refused(|doc| change(&mut entry(doc)["timing_stamp"]));
    for (part, value) in [
        ("timing_revision", ""), ("timing_revision", "Block"), ("timing_revision", "a/b"), ("policy_digest", "11"),
        ("raw_file_key", "aaaaaaaaaaaaa"), ("raw_file_key", "AAAAAAAAAAAA"),
    ] {
        assert_eq!(refused(&|stamp| stamp[part] = value.into()), Rejection::StampForm(script()), "{part} {value}");
    }
    assert_eq!(refused(&|stamp| stamp["timing_revision"] = "a".repeat(33).into()), Rejection::StampForm(script()));
    let malformed: [&dyn Fn(&mut Value); 5] = [
        &|stamp| stamp["protocol"] = json!(65536),
        &|stamp| stamp["protocol"] = json!("1"),
        &|stamp| stamp["extra"] = json!(1),
        &|stamp| drop(stamp.as_object_mut().unwrap().remove("protocol")),
        &|stamp| *stamp = json!([1, "block", "1".repeat(64), "a".repeat(12)]),
    ];
    for (index, change) in malformed.into_iter().enumerate() {
        let got = refused(change);
        assert!(matches!(got, Rejection::Malformed(Source::Table, _)), "{index}: {got:?}");
    }
}

#[test]
fn malformed_entries_are_refused() {
    let case = Case::new("entries");
    for digest in ["A".repeat(64), "a".repeat(63), "g".repeat(64)] {
        assert_eq!(case.refused(|doc| entry(doc)["sha256"] = json!(digest)), Rejection::ScriptDigestForm(script()));
        let got = case.refused(|doc| {
            let value = entry(doc).take();
            doc["scripts"] = json!({ digest: value });
        });
        assert_eq!(got, Rejection::RomKey);
    }
    for path in ["a.json", "/a\0.json"] {
        assert_eq!(case.refused(|doc| entry(doc)["path"] = path.into()), Rejection::ScriptPath(script()));
    }
    for fields in [0, MAX_FIELDS + 1] {
        assert_eq!(case.refused(|doc| entry(doc)["fields"] = fields.into()), Rejection::Length(script(), fields));
    }
    for fields in [json!(-1), json!(5.0), json!("5")] {
        assert!(matches!(case.refused(|doc| entry(doc)["fields"] = fields.clone()), Rejection::Malformed(Source::Table, _)));
    }
    let array = case.refused(|doc| *entry(doc) = json!(["stage-d", "/a", "a".repeat(64), 5]));
    assert!(matches!(array, Rejection::Malformed(Source::Table, _)));
}

#[test]
fn a_game_listed_twice_is_refused() {
    let case = Case::new("twice");
    let text = table(&case.script, |_| {}).to_string();
    let row = serde_json::to_string(&table(&case.script, |_| {})["scripts"]).unwrap();
    let row = &row[1..row.len() - 1];
    let twice = text.replacen(row, &format!("{row},{row}"), 1);
    let got = case.bind_text(twice.as_bytes(), ROWS, None).err().unwrap();
    assert!(matches!(got, Rejection::Malformed(Source::Table, _)), "{got:?}");
}

/// Each script goes with its true digest and row count, so only its values can be at fault.
#[test]
fn out_of_range_and_malformed_rows_are_refused() {
    let case = Case::new("rows");
    let bind = |script: &str| {
        std::fs::write(&case.script, script).unwrap();
        let doc = table(&case.script, |doc| {
            (entry(doc)["sha256"], entry(doc)["fields"]) = (sha256_hex(script.as_bytes()).into(), 1.into());
        });
        case.bind_text(doc.to_string().as_bytes(), 1, None)
    };
    bind("[[65535,-128,127]]").unwrap();
    for bad in [
        "[[65536,0,0]]", "[[-1,0,0]]", "[[0,-129,0]]", "[[0,0,128]]", "[[0,0]]", "[[0,0,0,0]]", "[[0.5,0,0]]",
        "[[0,0,0]] x", "[]", "{}", "",
    ] {
        let got = bind(bad).err().unwrap_or_else(|| panic!("{bad} accepted"));
        assert!(got.to_string().starts_with(&format!("{} is malformed: ", script())), "{bad}: {got:?}");
    }
}

#[test]
fn a_changed_script_is_refused() {
    let case = Case::new("changed");
    let changed = String::from_utf8(SCRIPT.to_vec()).unwrap().replace("4096", "4097");
    std::fs::write(&case.script, &changed).unwrap();
    assert_eq!(case.refused(|_| {}), Rejection::ScriptDigest { found: sha256_hex(changed.as_bytes()) });
}

#[test]
fn the_driven_run_uses_every_row_and_muted_runs_the_opening_ones() {
    let case = Case::new("length");
    assert_eq!(
        case.refused(|doc| entry(doc)["fields"] = 6.into()),
        Rejection::RowCount { declared: 6, found: ROWS }
    );
    let text = table(&case.script, |_| {}).to_string();
    let run = |fields, mute| case.bind_text(text.as_bytes(), fields, mute).err();
    for fields in [ROWS - 1, ROWS + 1] {
        assert_eq!(run(fields, None), Some(Rejection::RunLength { run: fields, script: ROWS }));
    }
    assert_eq!(run(ROWS - 1, Some(0)), None);
    assert_eq!(run(ROWS, Some(0)), None);
    assert_eq!(run(ROWS + 1, Some(0)), Some(Rejection::RunLength { run: ROWS + 1, script: ROWS }));
    // A mute that starts there compares nothing, and would let a short run pass as a muted one.
    assert_eq!(run(ROWS, Some(ROWS - 2)), None);
    for (fields, from) in [(ROWS, ROWS - 1), (ROWS, ROWS), (ROWS - 1, ROWS), (ROWS, u64::MAX)] {
        assert_eq!(run(fields, Some(from)), Some(Rejection::Mute { from, run: fields }));
    }
}

#[test]
fn a_private_name_in_the_wrong_place_is_not_repeated() {
    let case = Case::new("misplaced");
    let planted = format!("/{PRIVATE}/{PRIVATE}.json");
    // `refused` checks the text.
    case.refused(|doc| doc["schema"] = json!(planted));
    case.refused(|doc| doc[&planted] = json!(1));
    case.refused(|doc| doc["scripts"] = json!(planted));
    case.refused(|doc| {
        let value = entry(doc).take();
        doc["scripts"] = json!({ planted.clone(): value });
    });
    case.refused(|doc| *entry(doc) = json!(planted));
    for key in ["field_clock", "path", "sha256", "fields", "timing_stamp", planted.as_str()] {
        case.refused(|doc| entry(doc)[key] = json!(planted));
    }
    for part in ["save_type", "save", "controller_pak", planted.as_str()] {
        case.refused(|doc| entry(doc)["start"][part] = json!(planted));
    }
    case.refused(|doc| entry(doc)["start"]["controller_pak"] = json!({"path": planted, "sha256": "a".repeat(64)}));
    for part in ["protocol", "timing_revision", "policy_digest", "raw_file_key", planted.as_str()] {
        case.refused(|doc| entry(doc)["timing_stamp"][part] = json!(planted));
    }
    let rows = json!([[planted, 0, 0]]).to_string();
    std::fs::write(&case.script, &rows).unwrap();
    case.refused(|doc| entry(doc)["sha256"] = sha256_hex(rows.as_bytes()).into());
    std::fs::remove_file(&case.rom).unwrap();
    assert_eq!(case.refused(|_| {}), Rejection::Unreadable(Source::Rom, ErrorKind::NotFound));
}

#[cfg(unix)]
#[test]
fn symlinks_are_refused_for_the_table_and_the_script_but_not_the_rom() {
    let case = Case::new("links");
    let link = |name: &str, target: &Path| {
        let link = case.files.0.join(name);
        std::os::unix::fs::symlink(target, &link).unwrap();
        link
    };
    let table = case.files.write("real.json", table(&case.script, |_| {}).to_string().as_bytes());
    let rom = link("rom-link", &case.rom);
    let absent = case.files.0.join("absent");
    assert!(bind(&table, &rom, &absent, ROWS, None).is_ok());
    for (index, target) in [&table, &absent, &case.files.0].into_iter().enumerate() {
        let linked = link(&format!("table-{index}"), target);
        assert_eq!(named(bind(&linked, &rom, &absent, ROWS, None)).err(), Some(Rejection::NotAFile(Source::Table)));
    }
    for (index, target) in [&case.script, &absent, &case.files.0].into_iter().enumerate() {
        let linked = link(&format!("script-{index}"), target);
        assert_eq!(case.refused(|doc| entry(doc)["path"] = json!(linked)), Rejection::NotAFile(script()));
    }
}

#[test]
fn oversized_and_irregular_files_are_refused_before_they_are_read() {
    let case = Case::new("size");
    let huge = case.files.write("huge.json", b"");
    std::fs::File::options().write(true).open(&huge).unwrap().set_len(1 << 40).unwrap();
    assert_eq!(named(bind(&huge, &case.rom, Path::new("/absent"), ROWS, None)).err(), Some(Rejection::TooLarge(Source::Table)));
    assert_eq!(case.refused(|doc| entry(doc)["path"] = json!(huge)), Rejection::TooLarge(script()));
    let dir = case.files.0.clone();
    assert_eq!(case.refused(|doc| entry(doc)["path"] = json!(dir)), Rejection::NotAFile(script()));
    let absent = dir.join("absent.json");
    let got = case.refused(|doc| entry(doc)["path"] = json!(absent));
    assert_eq!(got, Rejection::Unreadable(script(), ErrorKind::NotFound));
    struct Untouchable;
    impl std::io::Read for Untouchable {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("read before its size was checked")
        }
    }
    assert_eq!(read_at_most(Untouchable, MAX_FILE_BYTES + 1).unwrap(), None);
    assert_eq!(read_at_most(std::io::repeat(b' '), 1).unwrap(), None, "a file that grew after the check");
    // The limit itself is allowed, and the longest script fits under it.
    let edge = case.files.write("edge", &vec![b' '; MAX_FILE_BYTES as usize]);
    assert_eq!(read_bounded(&edge, &Source::Table).unwrap().len() as u64, MAX_FILE_BYTES);
    assert!("[65535,-128,-128],".len() as u64 * MAX_FIELDS < MAX_FILE_BYTES);
}

/// The numbers are written out so that a changed limit fails here: 15 minutes of 60 fields a second.
#[test]
fn a_script_may_have_54_000_rows_and_no_more() {
    let case = Case::new("longest");
    let bind = |rows: usize| {
        let widest = format!("[{}]", vec!["[65535,-128,-128]"; rows].join(","));
        std::fs::write(&case.script, &widest).unwrap();
        let doc = table(&case.script, |doc| {
            (entry(doc)["sha256"], entry(doc)["fields"]) = (sha256_hex(widest.as_bytes()).into(), rows.into());
        });
        case.bind_text(doc.to_string().as_bytes(), rows as u64, None).err()
    };
    assert_eq!(bind(54_000), None);
    assert_eq!(bind(54_001), Some(Rejection::Length(script(), 54_001)));
}

/// The form has no field numbers to be out of order: a row's place is its field.
#[test]
fn row_n_plays_at_field_n_and_equal_rows_are_one_hold() {
    let mut player = Case::new("order").bind(|_| {}).unwrap().player;
    let pad = |buttons, stick_x, stick_y| PadState { buttons, stick_x, stick_y };
    let rows = [pad(0, 0, 0), pad(32768, 20, -10), pad(32768, 20, -10), pad(0, 0, 0), pad(4096, 0, 0)];
    let mut holds = Vec::new();
    for (field, row) in rows.iter().enumerate() {
        let (played, hold) = player.pad_for(field as u64);
        assert_eq!(played, *row, "field {field}");
        holds.extend(hold);
    }
    let hold = |from_field, to_field, pad| Hold { from_field, to_field, pad, reason: Reason::Script };
    assert_eq!(holds, [hold(1, 3, rows[1]), hold(4, 5, rows[4])]);
}

#[test]
fn a_pump_may_cover_several_fields_only_while_the_delivered_pad_stays_the_same() {
    let case = Case::new("skip");
    let text = table(&case.script, |_| {}).to_string();
    let player = |mute| case.bind_text(text.as_bytes(), ROWS, mute).unwrap().player;
    let skipped = |field, skipped| Some(SkippedInput { field, skipped });
    let driven = player(None);
    assert_eq!(driven.skipped_input(0, 1), None);
    assert_eq!(driven.skipped_input(1, 2), None, "rows 1 and 2 are equal");
    assert_eq!(driven.skipped_input(0, 2), skipped(0, 1));
    assert_eq!(driven.skipped_input(1, 4), skipped(1, 3), "a neutral row counts");
    assert_eq!(player(Some(0)).skipped_input(0, 5), None, "the guest gets a neutral pad throughout");
    assert_eq!(player(Some(2)).skipped_input(1, 2), skipped(1, 2), "the mute itself was skipped");
}
