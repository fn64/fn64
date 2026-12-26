//! Two made-up screens of words for the synthetic cartridge, and runs whose pad comes from a reader.

use super::synthetic::{cartridge, divergence, rows, start_from, starting_files, Lab, Row, Seed};
use super::*;
use serde_json::{json, Value};
use std::io::{BufRead as _, BufReader};
use std::os::unix::net::{UnixListener, UnixStream};

/// Where each page's 320x240 16-bit picture is in the boot bank, as a physical address.
pub const PAGES: [(u32, &[&str]); 2] =
    [(0x4_0000, &["THE LAMP IS OUT", "GO ON WITHOUT LIGHT"]), (0x8_0000, &["PICK A DOOR", "RED DOOR", "BLUE DOOR"])];

/// Five by seven dots a letter, a row per digit pair, A to Z.
const LETTERS: [u64; 26] = [
    0x0e11111f111111, 0x1e11111e11111e, 0x0e11101010110e, 0x1e11111111111e, 0x1f10101e10101f, 0x1f10101e101010,
    0x0e11101713110f, 0x1111111f111111, 0x0e04040404040e, 0x0702020202120c, 0x11121418141211, 0x1010101010101f,
    0x111b1515111111, 0x11111915131111, 0x0e11111111110e, 0x1e11111e101010, 0x0e11111115120d, 0x1e11111e141211,
    0x0f10100e01011e, 0x1f040404040404, 0x1111111111110e, 0x11111111110a04, 0x1111111515150a, 0x11110a040a1111,
    0x1111110a040404, 0x1f01020408101f,
];

/// White words, twice their dots, on dark blue.
pub fn picture(lines: &[&str]) -> Vec<u8> {
    let mut pixels = vec![0x0011u16; 320 * 240];
    for (row, line) in lines.iter().enumerate() {
        for (column, letter) in line.bytes().enumerate().filter(|(_, letter)| *letter != b' ') {
            let dots = LETTERS[usize::from(letter - b'A')];
            for (y, x) in (0..14).flat_map(|y| (0..10).map(move |x| (y, x))) {
                if dots >> (8 * (6 - y / 2) + 4 - x / 2) & 1 == 1 {
                    pixels[(60 + 40 * row + y) * 320 + 40 + 12 * column + x] = 0xffff;
                }
            }
        }
    }
    pixels.into_iter().flat_map(u16::to_be_bytes).collect()
}

/// What a fake reader does with the look it was sent.
enum Say {
    /// An answer in the known form, to this look.
    Line(Value),
    Raw(&'static str),
    HangUp,
}

fn pad(buttons: u16, hold: u64, look: u64) -> Say {
    Say::Line(json!({"pad": {"pad": [buttons, 0, 0], "hold": hold, "look": look}}))
}

fn play(look: u64) -> Say {
    Say::Line(json!({"play": {"look": look}}))
}

fn serve(listener: UnixListener, mut say: impl FnMut(&Value) -> Say) -> Vec<Value> {
    let (stream, _) = listener.accept().unwrap();
    let mut answers: UnixStream = stream.try_clone().unwrap();
    let mut looks = Vec::new();
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        looks.push(serde_json::from_str(&line).unwrap());
        let text = match say(looks.last().unwrap()) {
            Say::Line(mut value) => {
                let kind = value.as_object_mut().unwrap().values_mut().next().unwrap();
                kind["field"] = looks.last().unwrap()["field"].clone();
                format!("{value}\n")
            }
            Say::Raw(text) => text.to_string(),
            Say::HangUp => break,
        };
        if answers.write_all(text.as_bytes()).is_err() {
            break;
        }
    }
    looks
}

type Outcome = ((i32, Option<Value>, String), Vec<Value>);

fn run_with(lab: &Lab, out: &str, fields: usize, extra: &[&str], say: impl FnMut(&Value) -> Say + Send) -> Outcome {
    // A socket's path is short, and the lab's folder may not be.
    let socket = std::env::temp_dir().join(format!("sd{}{out}", std::process::id()));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let files = [("start.json", r#"{"save_type": "neutral", "save": "blank", "accessory": "blank"}"#),
                 ("policy.toml", include_str!("../policy/explore.toml")),
                 // Stands for ffmpeg: keeps what it is given, so equal pictures are equal files.
                 ("ffmpeg", "#!/bin/sh\nfor last; do :; done\ncat > \"$last\"\n")];
    for (name, text) in files {
        std::fs::write(lab.at(name), text).unwrap();
    }
    let runs = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(lab.at("ffmpeg"), runs).unwrap();
    let (policy, start, ffmpeg) = (lab.at("policy.toml"), lab.at("start.json"), lab.at("ffmpeg"));
    let given = ["--policy", &policy, "--start", &start, "--ffmpeg", &ffmpeg, "--pad-from", socket.to_str().unwrap()];
    let outcome = std::thread::scope(|scope| {
        let reader = scope.spawn(|| serve(listener, say));
        let ran = lab.probe(out, fields, &[&given[..], extra].concat());
        // A probe that never connected must not leave the reader waiting.
        drop(UnixStream::connect(&socket));
        (ran, reader.join().unwrap())
    });
    std::fs::remove_file(&socket).unwrap();
    outcome
}

/// Presses B on the first page and A on the second, by the pictures alone, then lets go or plays.
fn by_picture(then: fn() -> Say) -> impl FnMut(&Value) -> Say + Send {
    let pages = PAGES.map(|(_, lines)| {
        let mut latest = Vec::new();
        let rgba: Vec<u8> = picture(lines).as_chunks::<2>().0.iter().flat_map(|p| rgba(u16::from_be_bytes(*p))).collect();
        capture::scale_to_output(&rgba, 320, 240, &mut latest);
        latest
    });
    move |look| {
        let shown = look["picture"].as_str().map(|path| std::fs::read(path).unwrap()).unwrap_or_default();
        match pages.iter().position(|page| alike(page, &shown)) {
            Some(0) => pad(0x4000, 6, 36),
            Some(_) => pad(0x8000, 6, 36),
            None => then(),
        }
    }
}

fn rgba(pixel: u16) -> [u8; 4] {
    let part = |shift: u16| ((pixel >> shift & 31) << 3) as u8;
    [part(11), part(6), part(1), 255]
}

/// Scanout moves the picture by a line or two and thins its strokes. Another page's words differ in
/// more dots than a page has.
fn alike(page: &[u8], shown: &[u8]) -> bool {
    let light = |picture: &[u8]| picture.iter().step_by(4).map(|&red| red > 160).collect::<Vec<_>>();
    let (page, shown) = (light(page), light(shown));
    let words = page.iter().filter(|&&lit| lit).count();
    let differ = page.iter().zip(&shown).filter(|(a, b)| a != b).count();
    page.len() == shown.len() && differ < words
}

fn played_rows(run: &Value, fields: usize) -> Vec<Row> {
    let mut script = rows(fields, &[]);
    for hold in run["trace"]["holds"].as_array().unwrap() {
        let int = |value: &Value| value.as_i64().unwrap();
        for row in &mut script[int(&hold["from"]) as usize..int(&hold["to"]) as usize] {
            *row = (int(&hold["buttons"]) as u16, int(&hold["stick"][0]) as i8, int(&hold["stick"][1]) as i8);
        }
    }
    script
}

#[test]
fn a_reader_leads_the_guest_by_its_pictures_and_the_same_pad_as_a_script_gives_the_same_run() {
    let lab = Lab::with("led", cartridge(None, Seed::Pages));
    let slow = std::time::Duration::from_millis(150);
    let mut quick = by_picture(|| play(300));
    let mut late = by_picture(|| play(300));
    let ((code, led, stderr), looks) = run_with(&lab, "led", 330, &[], |look| quick(look));
    assert_eq!(code, 0, "{stderr}");
    let led = led.unwrap();
    assert_eq!(led["schema"], "fn64.stage-d.recipe-run.v1");
    assert_eq!(led["policy"], "explore-v3+recipe");
    assert!(led["policy_sha256"].as_str().unwrap().starts_with("recipe:"));
    assert_eq!(led["power_on"]["accessory"], "blank");
    assert!(led.get("field_script").is_none() && led.get("stopped_by_reader").is_none());
    let presses = |run: &Value| run["trace"]["holds"].as_array().unwrap().clone();
    let press = |from: u64, buttons: u16| {
        json!({"from": from, "to": from + 6, "buttons": buttons, "stick": [0, 0], "reason": "recipe", "reads": 6})
    };
    assert_eq!(presses(&led)[..2], [press(60, 0x4000), press(96, 0x8000)]);
    assert!(presses(&led).len() > 3 && presses(&led)[2]["reason"] != "recipe", "the generic player goes on");
    assert_eq!(looks.iter().map(|look| look["field"].as_u64().unwrap()).collect::<Vec<_>>(), [60, 96, 132]);
    assert!(looks.iter().all(|look| look["reads"].as_u64().unwrap() > 30), "{looks:?}");
    assert!(looks[2]["changes"].as_u64().unwrap() > 20, "{looks:?}");

    // An answer that takes its time is the same answer.
    let ((_, waited, _), _) = run_with(&lab, "late", 330, &[], |look| {
        std::thread::sleep(slow);
        late(look)
    });
    let waited = waited.unwrap();
    assert_eq!((&waited["trace"], &waited["final_state"]), (&led["trace"], &led["final_state"]));

    let table = lab.changed_table("scripted", &played_rows(&led, 330), |entry| {
        entry["timing_stamp"] = led["timing_stamp"].clone();
        entry["start"]["accessory"] = json!("blank");
    });
    let (code, scripted, stderr) = lab.probe("scripted", 330, &["--field-scripts", &table]);
    assert_eq!(code, 0, "{stderr}");
    let scripted = scripted.unwrap();
    assert_eq!(divergence(&led, &scripted), None);
    assert_eq!(led["final_state"], scripted["final_state"]);
    assert_eq!(led["trace"]["polls"], scripted["trace"]["polls"]);
}

#[test]
fn a_reader_can_end_the_run_and_sees_one_picture_once() {
    let lab = Lab::with("ended", cartridge(None, Seed::Pages));
    let ((code, record, stderr), looks) = run_with(&lab, "ended", 330, &[], |look| {
        if look["field"] == 240 { Say::Line(json!({"stop": {}})) } else { pad(0, 0, 60) }
    });
    assert_eq!(code, 0, "{stderr}");
    let record = record.unwrap();
    assert_eq!((&record["stopped_by_reader"], &record["vi_fields"], &record["crash"]), (&json!(240), &json!(240), &Value::Null));
    assert_eq!(record["trace"]["holds"], json!([]));
    assert_eq!(looks.len(), 4);
    assert!(looks.iter().all(|look| look["picture"] == looks[0]["picture"]) && looks[3]["changes"] == 0, "{looks:?}");
    let pictures = |dir: &str| std::fs::read_dir(lab.at(dir)).unwrap().filter(|entry| {
        entry.as_ref().unwrap().file_name().to_str().unwrap().starts_with("look-")
    }).count();
    assert_eq!(pictures("ended"), 1);
}

#[test]
fn a_wrong_answer_or_none_is_a_harness_failure() {
    let lab = Lab::with("failed", cartridge(None, Seed::Pages));
    type Reader = fn() -> Say;
    let readers: [(&str, Reader, &str); 2] = [
        ("wrong", || Say::Raw("press B\n"), "not one of the known forms"),
        ("gone", || Say::HangUp, "the screen reader"),
    ];
    for (name, reader, why) in readers {
        let ((code, record, stderr), _) = run_with(&lab, name, 330, &[], move |_| reader());
        assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{name}: {stderr}");
        let record = record.unwrap();
        assert_eq!((&record["schema"], &record["crash"]), (&json!("fn64.stage-d.recipe-run.v1"), &Value::Null));
        assert!(record["harness_failure"].as_str().unwrap().contains(why), "{record}");
        assert!(record.get("trace").is_none());
    }
    // The picture cannot be made: not the game's crash either, also when a snapshot comes before the first look.
    for (name, more) in [("no-encoder", &[][..]), ("no-encoder-snap", &["--snap-every-s", "1"])] {
        let options = [&["--ffmpeg", "/nowhere/ffmpeg"], more].concat();
        let ((code, record, stderr), looks) = run_with(&lab, name, 330, &options, |_| pad(0, 0, 60));
        let record = record.unwrap();
        assert_eq!((code, &record["crash"]), (field_scripts::HARNESS_FAILURE_EXIT, &Value::Null), "{name}: {stderr}");
        assert_eq!(record["harness_failure"], "the picture was not written: entity not found");
        assert!(record.get("trace").is_none() && looks.is_empty());
    }
    // Nobody listens.
    std::fs::write(lab.at("nobody"), "").unwrap();
    let (policy, start, ffmpeg, nobody) = (lab.at("policy.toml"), lab.at("start.json"), lab.at("ffmpeg"), lab.at("nobody"));
    let given = ["--policy", &policy, "--start", &start, "--ffmpeg", &ffmpeg, "--pad-from", &nobody];
    let (code, record, _) = lab.probe("nobody-run", 60, &given);
    assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT);
    assert!(record.unwrap()["harness_failure"].as_str().unwrap().contains("cannot reach the screen reader"));
}

#[test]
fn a_pump_that_runs_past_the_end_of_a_press_or_a_look_is_a_harness_failure_not_a_result() {
    // From field 70 or so one pump covers several fields, so it cannot end at each of two in a row.
    let lab = Lab::with("live-burst", cartridge(Some(70), Seed::One));
    for (name, reader) in [
        ("press", (|due| pad(0x4000, due - 60, 200)) as fn(u64) -> Say),
        ("look", |due| pad(0, 0, due - 60)),
        ("play", |due| play(due - 60)),
    ] {
        let mut passed = 0;
        for due in [90, 91] {
            let out = format!("{name}-{due}");
            let ((code, record, stderr), looks) = run_with(&lab, &out, 120, &[], |look| {
                if look["field"] == 60 { reader(due) } else { pad(0, 0, 200) }
            });
            let record = record.unwrap();
            if code == 0 {
                let ended = looks.get(1).map_or_else(|| record["trace"]["holds"][0]["to"].clone(), |look| look["field"].clone());
                assert_eq!(ended, due, "{out}: {record}");
                continue;
            }
            assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{out}: {stderr}");
            let why = record["harness_failure"].as_str().unwrap();
            assert!(why.contains(&format!("ran past field {due}, where the reader's pad ended or a look was due")), "{why}");
            assert!(record.get("trace").is_none() && record["crash"].is_null() && looks.len() == 1, "{out}");
            passed += 1;
        }
        assert!(passed > 0, "{name}: no pump ran past either field");
    }
}

#[test]
fn a_reader_needs_a_new_folder_that_is_only_its_owners() {
    let lab = Lab::with("reader-twice", cartridge(None, Seed::Pages));
    let ((code, _, stderr), looks) = run_with(&lab, "once", 120, &[], |_| pad(0, 0, 200));
    assert_eq!((code, looks.len()), (0, 1), "{stderr}");
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(lab.at("once")).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o700);
    let picture = lab.dir.join("once/look-00060.png");
    std::fs::write(&picture, "from before").unwrap();
    let (policy, start) = (lab.at("policy.toml"), lab.at("start.json"));
    let given = ["--policy", &policy, "--start", &start, "--ffmpeg", "none", "--pad-from", "nobody"];
    let (code, _, stderr) = lab.probe("once", 120, &given);
    assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT);
    assert!(stderr.contains("out-dir refused: no new folder there"), "{stderr}");
    assert!(!stderr.contains(lab.dir.to_str().unwrap()), "{stderr}");
    assert_eq!(std::fs::read(picture).unwrap(), b"from before");
}

#[test]
fn a_start_or_an_option_that_does_not_fit_is_refused_before_anything_is_written() {
    let lab = Lab::with("unfit", cartridge(None, Seed::Pages));
    std::fs::write(lab.at("policy.toml"), include_str!("../policy/explore.toml")).unwrap();
    let (policy, start) = (lab.at("policy.toml"), lab.at("start.json"));
    let given = ["--policy", &policy, "--ffmpeg", "none", "--pad-from", "nobody", "--start", &start];
    std::fs::create_dir(lab.at("out")).unwrap();
    for (key, bytes) in starting_files() {
        let file = lab.dir.join("out/run.json");
        std::fs::write(&file, &bytes).unwrap();
        std::fs::write(&start, start_from(key, &file, &bytes).to_string()).unwrap();
        let (code, _, stderr) = lab.probe("out", 60, &given);
        assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{key}: {stderr}");
        assert!(stderr.contains("the file is in the run's output directory"), "{key}: {stderr}");
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "{key}");
    }
    let blank = json!({"save_type": "neutral", "save": "blank", "accessory": "none"});
    for start_file in [json!({}), json!({"schema": "x", "start": blank}), json!([blank])] {
        std::fs::write(&start, start_file.to_string()).unwrap();
        let (code, _, stderr) = lab.probe("new", 60, &given);
        assert_eq!(code, field_scripts::HARNESS_FAILURE_EXIT, "{start_file}: {stderr}");
        assert!(stderr.contains("[stage-d] start refused: start"), "{start_file}: {stderr}");
    }
    std::fs::write(&start, blank.to_string()).unwrap();
    let alone = |but: &str| given.chunks(2).filter(|pair| pair[0] != but).flatten().copied().collect::<Vec<_>>();
    let more = |option: &[&'static str]| [&given[..], option].concat();
    let (other, needs) = ("takes no other player", "need each other");
    let options = [
        (alone("--start"), needs), (alone("--pad-from"), needs), (alone("--ffmpeg"), "--pad-from needs --ffmpeg"),
        (more(&["--mute-from-s", "1"]), other), (more(&["--save-type", "sram"]), other),
        (more(&["--save-dir", "saves"]), other),
    ];
    for (options, why) in options {
        let (code, _, stderr) = lab.probe("new", 60, &options);
        assert!(code != 0 && stderr.contains(why), "{options:?}: {stderr}");
    }
    assert!(!lab.dir.join("new").exists());
}
