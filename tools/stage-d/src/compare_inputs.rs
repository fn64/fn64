//! Compare controller decisions on saved observations. No boot, scoring or ROM access.
mod accessory;
mod driver;

use driver::{Driver, FieldObservation, Policy};
use serde::Deserialize;
use std::io::{self, BufRead};
use std::path::Path;

#[derive(Deserialize)]
struct Capture {
    policy: String,
    policy_sha256: String,
    rom_sha256: String,
    vi_fields: usize,
    mute_from: Option<u64>,
    trace: Trace,
}

#[derive(Deserialize)]
struct Trace {
    holds: Vec<Recorded>,
    flags: Vec<u8>,
    frame: Vec<String>,
    polls: Vec<u16>,
    ai_buffers: Vec<u64>,
    audio_nonzero: Vec<u64>,
    si_dma: Vec<u64>,
}

#[derive(Deserialize, PartialEq)]
struct Recorded {
    from: u64,
    to: u64,
    buttons: u16,
    stick: [i8; 2],
}

fn compare(run: Capture, old: &Policy, new: &Policy, chips: &[u8]) -> String {
    let t = run.trace;
    let n = run.vi_fields;
    if run.policy_sha256 != old.sha256_hex
        || run.policy != old.name
        || n == 0
        || t.frame.len() != n
        || t.flags.len() != n
        || t.polls.len() != n
        || t.si_dma.len() != n / 60
        || t.ai_buffers.len() != n / 60
        || t.audio_nonzero.len() != n / 60
    {
        return "unknown".into();
    }
    let old_pak = accessory::Table::parse(chips)
        .expect("invalid accessory table")
        .bind(&run.rom_sha256, old)
        .controller_pak;
    let new_pak = accessory::Table::parse(chips)
        .expect("invalid accessory table")
        .bind(&run.rom_sha256, new)
        .controller_pak;
    if old_pak != new_pak {
        return "accessory".into();
    }
    let mut control = Driver::new(old.clone());
    let mut candidate = Driver::new(new.clone());
    let mut recorded = t.holds.into_iter();
    let mut change = None;
    for i in 0..n {
        let field = i as u64;
        let (pad, hold) = control.pad_for(field);
        if let Some(h) = hold {
            let expected = Recorded {
                from: h.from_field,
                to: h.to_field,
                buttons: h.pad.buttons,
                stick: [h.pad.stick_x, h.pad.stick_y],
            };
            if recorded.next() != Some(expected) {
                return "unknown".into();
            }
        }
        let second_end = (i + 1) % 60 == 0;
        let obs = FieldObservation {
            polled: t.polls[i] != 0,
            frame_changed: t.flags[i] & 1 != 0,
            lit_hash: (t.flags[i] & 2 != 0)
                .then(|| u64::from_str_radix(&t.frame[i], 16).expect("frame hash")),
            visual: None,
            si_total: second_end.then(|| t.si_dma[i / 60]),
            audible: second_end && t.audio_nonzero[i / 60] > 0,
            audio_nonzero_total: second_end.then(|| t.audio_nonzero[i / 60]),
            ai_buffers_total: second_end.then(|| t.ai_buffers[i / 60]),
        };
        control.observe(field, obs);
        if change.is_none() && run.mute_from.is_none_or(|mute| field < mute) {
            let (other, start) = candidate.pad_for(field);
            if other != pad {
                change = Some(format!(
                    "{}@{field}",
                    start.map_or("neutral".into(), |h| format!("{:?}", h.reason))
                ));
            }
            candidate.observe(field, obs);
        }
    }
    if recorded.next().is_some() {
        return "unknown".into();
    }
    change.unwrap_or_else(|| "identical".into())
}

fn main() {
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String> = None;
    let mut chips_path: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--old" => old_path = Some(args.next().expect("missing path after --old")),
            "--new" => new_path = Some(args.next().expect("missing path after --new")),
            _ => {
                assert!(chips_path.is_none(), "unexpected extra argument `{arg}`");
                chips_path = Some(arg);
            }
        }
    }
    let old_text = old_path.map_or_else(
        || include_str!("../policy/explore.toml").to_string(),
        |p| std::fs::read_to_string(&p).expect("failed to read --old policy"),
    );
    let new_text = new_path.map_or_else(
        || include_str!("../policy/explore-v4.toml").to_string(),
        |p| std::fs::read_to_string(&p).expect("failed to read --new policy"),
    );
    let old = Policy::parse(&old_text).unwrap();
    let new = Policy::parse(&new_text).unwrap();
    let chips = std::fs::read(chips_path.expect("supply save-chips table")).unwrap();
    for line in io::stdin().lock().lines() {
        let file = line.unwrap();
        let bytes = std::fs::read(Path::new(&file)).unwrap();
        let result = serde_json::from_slice(&bytes)
            .map_or_else(|_| "unknown".into(), |run| compare(run, &old, &new, &chips));
        println!("{result}");
    }
}
