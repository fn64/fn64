//! Whole rooms of real guests. Every peer is its own process, because the
//! executable write barrier serves one session per process, and runs the
//! room's coordinator. The parent is the network: one tick is one video field,
//! and every packet has its own latency, so later input can overtake earlier.

use super::*;
use sha2::{Digest as _, Sha256};
use speculation::{Progress, SeatLog, Speculation, SpeculativeEngine, Step};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::ops::Range;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

// The crates share no dependency edge in either direction.
#[path = "../../../../fn64-net/src/room/speculation.rs"]
#[allow(dead_code)]
mod speculation;

const PEER: &str = "FN64_ROLLBACK_TEST_PEER";
const POLLS: u64 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guest {
    /// Every seat's pad reaches the AI buffer, EEPROM and all four motors.
    Plain,
    /// A seat that repeats its pad, as every wrong prediction does, sends the
    /// guest into an MMIO page.
    Crash,
    /// Some combined pads make the guest skip its next poll.
    Shift,
    /// Like `Plain`, with four Controller Paks in place of the motors.
    Paks,
}

const GUESTS: [Guest; 4] = [Guest::Plain, Guest::Crash, Guest::Shift, Guest::Paks];

fn install_guest(guest: Guest, seats: u32) {
    // One poll samples every seated controller, then writes an EEPROM block.
    let mut packet = [0xff; 64];
    for seat in 0..4 {
        // A single zero skips a channel that no one holds.
        let command: &[u8] = if seat < seats as usize {
            &[1, 4, 1]
        } else {
            &[0]
        };
        packet[7 * seat..7 * seat + command.len()].copy_from_slice(command);
    }
    packet[40..52].fill(0);
    packet[40..43].copy_from_slice(&[10, 1, 5]);
    packet[53] = 0xfe;
    packet[63] = 1;
    assert!(fn64_abi::recompiled::write_guest_physical(
        0x31_0000, &packet
    ));
    // The motor byte of the original packet now lies past its end.
    write_words(0x1a_0020, &[0xa27b_003e]);

    let mut code = vec![0x3c13_a030];
    if guest == Guest::Crash {
        for seat in 0..seats {
            code.extend([
                0x927a_0003 + 7 * seat, // this seat's button high byte
                0x927b_0080 + seat,
                0xa27a_0080 + seat,
                0x175b_0006, // changed
                0,
                0x1340_0004, // idle
                0,
                0x3c1a_a460,
                0x0340_0008,
                0,
            ]);
        }
    }
    for byte in [3, 4] {
        code.push(0x927a_0000 + byte);
        for seat in 1..seats {
            code.extend([0x927b_0000 + byte + 7 * seat, 0x035b_d026]);
        }
        code.push(0xa27a_0000 + byte);
    }
    if guest == Guest::Shift {
        code.extend([
            0x927b_0090,
            0xa260_0090,
            0x1760_0007, // skipped last time
            0,
            0x927a_0003,
            0x335a_0003,
            0x1740_0003,
            0x341b_0001,
            0x0800_1002, // original handler, without a poll
            0xa27b_0090,
        ]);
    }
    for port in 0..4 {
        let state = match guest {
            Guest::Paks => fn64_runtime::PortState::StandardControllerControllerPak,
            _ => fn64_runtime::PortState::StandardControllerRumblePak,
        };
        fn64_abi::set_controller_port_state(port, state);
        if guest == Guest::Paks {
            fn64_abi::attach_controller_pak(port, fn64_runtime::ControllerPak::new());
        }
    }
    code.extend(match guest {
        Guest::Paks => accessory_writes([0, 0], false),
        _ => accessory_writes([0xc0, 0x1b], true),
    });
    hook_poll_program(&code);
}

/// Every seat's high byte changes at every poll, so every late pad was
/// mispredicted. The low bits, which drive the motors, differ between seats
/// and do not cancel when the guest combines them.
fn held(poll: u64, port: Port) -> ContInput {
    let value = poll as u8 * (2 * port.wire_index() + 3);
    ContInput {
        button: u16::from_be_bytes([value, (poll >> port.index()) as u8]),
        stick_x: value as i8,
        stick_y: poll as i8,
    }
}

struct Engine {
    rollback: Rollback,
    guest: Guest,
    trace: Trace,
    installed: bool,
}

impl SpeculativeEngine for Engine {
    type Error = Error;

    fn window(&self) -> Range<u64> {
        let first = self.rollback.first.get();
        first..first + WINDOW_POLLS as u64
    }

    fn submit(&mut self, poll: u64, port: Port, pad: ContInput) -> Result<bool, Error> {
        self.rollback.submit(Poll::new(poll), port, pad)
    }

    fn advance(&mut self) -> Result<Progress, Error> {
        let stalled = |rollback: &Rollback| {
            let poll = rollback.unconfirmed().unwrap_or(rollback.next());
            Ok(Progress::Stalled(poll.get()))
        };
        match self.rollback.advance() {
            Ok(Boundary::Field) => Ok(Progress::Field),
            Ok(Boundary::Waiting(poll)) => {
                if !std::mem::replace(&mut self.installed, true) {
                    install_guest(self.guest, self.rollback.ports.len() as u32);
                }
                Ok(Progress::Waiting(poll.get()))
            }
            Ok(Boundary::Committed(poll)) => Ok(Progress::Committed(poll.get())),
            Ok(Boundary::Faulted(_)) => stalled(&self.rollback),
            Err(error) if self.rollback.awaits_input(&error) => stalled(&self.rollback),
            Err(error) => Err(error),
        }
    }

    fn drain_confirmed(&mut self, publish: &mut dyn FnMut(u64, SimulationStateDigest)) {
        let trace = &mut self.trace;
        self.rollback.drain_confirmed(|out| {
            publish(out.poll.get(), out.digest);
            if out.poll.get() < POLLS {
                trace.record(&out);
            }
        });
    }
}

#[derive(Default)]
struct Log {
    pads: [BTreeMap<u64, ContInput>; 4],
    local: Vec<Port>,
    sent: Vec<(u64, Port, ContInput)>,
    digests: u64,
}

impl SeatLog for Log {
    fn authority(&self, port: Port, poll: u64) -> Option<ContInput> {
        let pads = &self.pads[port.index()];
        // Nothing is ever removed, so a full prefix has no gap.
        let known = pads.range(..=poll).count() as u64 == poll + 1;
        known.then(|| pads[&poll])
    }

    fn local_input(&mut self, poll: u64, pads: Vec<ContInput>) {
        for (&port, pad) in self.local.iter().zip(pads) {
            assert_eq!(self.pads[port.index()].insert(poll, pad), None);
            self.sent.push((poll, port, pad));
        }
    }

    fn local_digest(&mut self, poll: u64, _: SimulationStateDigest) {
        assert_eq!(poll, self.digests);
        self.digests += 1;
    }
}

fn hash(bytes: impl IntoIterator<Item = u8>) -> String {
    let bytes: Vec<u8> = bytes.into_iter().collect();
    format!("{}-{:x}", bytes.len(), Sha256::digest(bytes))
}

/// The peer side. Without its variable this is an empty test.
#[test]
fn peer_process() {
    let Ok(config) = std::env::var(PEER) else {
        return;
    };
    let config: Vec<u8> = config.split(' ').map(|n| n.parse().unwrap()).collect();
    let [seats, me, guest, fields, delay] = config[..] else {
        panic!("malformed {PEER}");
    };
    on_session_thread(move || {
        let ports = ControllerPortSet::from_ports(Port::ALL.into_iter().take(seats.into()));
        // The reference is one process that holds every seat.
        let local: Vec<_> = match usize::from(me) {
            4 => ports.iter().collect(),
            seat => vec![Port::ALL[seat]],
        };
        let mut engine = Engine {
            rollback: boot_with(ports),
            guest: GUESTS[usize::from(guest)],
            trace: Trace::default(),
            installed: false,
        };
        engine.rollback.limit_fields(fields.into()).unwrap();
        let mut log = Log {
            local: local.clone(),
            ..Log::default()
        };
        let mut peer = Speculation::new(ports, ControllerPortSet::from_ports(local), delay);
        for line in std::io::stdin().lock().lines() {
            let line = line.unwrap();
            if line == "end" {
                break;
            }
            for packet in line.split_whitespace() {
                let [poll, port] = packet
                    .split(':')
                    .map(|n| n.parse::<u64>().unwrap())
                    .collect::<Vec<_>>()[..]
                else {
                    panic!("malformed packet");
                };
                let port = Port::ALL[port as usize];
                let pad = match poll < u64::from(delay) {
                    true => ContInput::default(),
                    false => held(poll, port),
                };
                assert_eq!(log.pads[port.index()].insert(poll, pad), None);
            }
            while !matches!(
                peer.step(&mut engine, &mut log, held).unwrap(),
                Step::Ran(Progress::Field) | Step::Stalled(_)
            ) {}
            assert_eq!(peer.released(), log.digests);
            let stats = peer.stats();
            let sent: Vec<_> = log
                .sent
                .drain(..)
                .map(|(n, p, _)| format!("{n}:{}", p.index()))
                .collect();
            println!(
                "\n@@{} {} {} {} | {}",
                peer.released(),
                stats.corrections,
                stats.stalls,
                u8::from(peer.stall().is_some()),
                sent.join(" ")
            );
        }
        let trace = engine.trace;
        let digests: Vec<_> = trace.digests.iter().map(|d| hash(*d.as_bytes())).collect();
        println!(
            "\n@@{}|{}|{}|{}|{:?}|{}|{}|{}",
            digests.join(","),
            hash(format!("{:?}", trace.audio).into_bytes()),
            hash(trace.pcm.iter().flat_map(|sample| sample.to_be_bytes())),
            trace.pcm.iter().filter(|&&sample| sample != 0).count(),
            trace.motors,
            hash(trace.saves.concat()),
            trace.saves.len(),
            trace
                .paks
                .iter()
                .map(|(port, image)| format!("{port}:{}", hash(image.iter().copied())))
                .collect::<Vec<_>>()
                .join(","),
        );
    });
}

struct Peer {
    child: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    status: [u64; 4],
}

impl Peer {
    fn start(config: [u8; 5]) -> Self {
        let name = concat!(module_path!(), "::peer_process");
        let (_, name) = name.split_once("::").unwrap();
        let config: Vec<_> = config.iter().map(u8::to_string).collect();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture"])
            .env(PEER, config.join(" "))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            to: child.stdin.take().unwrap(),
            from: BufReader::new(child.stdout.take().unwrap()),
            child,
            status: [0; 4],
        }
    }

    fn send(&mut self, line: &str) {
        writeln!(self.to, "{line}").unwrap();
    }

    fn answer(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert_ne!(self.from.read_line(&mut line).unwrap(), 0, "a peer died");
            if let Some(answer) = line.strip_prefix("@@") {
                return answer.trim_end().to_owned();
            }
        }
    }

    /// Returns the polls this peer sampled during the tick.
    fn tick_done(&mut self) -> Vec<(u64, u64)> {
        let answer = self.answer();
        let (status, sent) = answer.split_once('|').unwrap();
        let status: Vec<u64> = status
            .split_whitespace()
            .map(|n| n.parse().unwrap())
            .collect();
        self.status = status.try_into().unwrap();
        sent.split_whitespace()
            .map(|packet| {
                let (poll, port) = packet.split_once(':').unwrap();
                (poll.parse().unwrap(), port.parse().unwrap())
            })
            .collect()
    }

    fn finish(mut self) -> (String, [u64; 4]) {
        self.send("end");
        let trace = self.answer();
        std::io::copy(&mut self.from, &mut std::io::sink()).unwrap();
        assert!(self.child.wait().unwrap().success());
        (trace, self.status)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[derive(Debug, Default)]
struct Outcome {
    traces: Vec<String>,
    corrections: Vec<u64>,
    stalls: Vec<u64>,
    /// Packets by how many fields after their poll they became usable.
    late: BTreeMap<u64, u64>,
    overtaken: bool,
}

/// Play one room until every peer has published [`POLLS`] polls. `latency`
/// maps a poll, its seat and a random number to fields in transit. One is on
/// time, since pads are sampled `delay` polls ahead.
fn room(
    seats: u8,
    guest: Guest,
    fields: u8,
    delay: u8,
    latency: impl Fn(u64, u64, u64) -> u64,
) -> Outcome {
    let guest = GUESTS.iter().position(|&other| other == guest).unwrap() as u8;
    let mut peers: Vec<_> = (0..seats)
        .map(|me| Peer::start([seats, me, guest, fields, delay]))
        .collect();
    let mut outcome = Outcome::default();
    let mut transit: Vec<(u64, u64, usize, String)> = Vec::new();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for tick in 0.. {
        assert!(tick < 200, "the room never finished: {outcome:?}");
        transit.sort();
        for (to, peer) in peers.iter_mut().enumerate() {
            let due = transit.extract_if(.., |(at, _, target, _)| *target == to && *at <= tick);
            let due: Vec<_> = due.map(|(_, _, _, packet)| packet).collect();
            peer.send(&due.join(" "));
        }
        for from in 0..peers.len() {
            for (poll, seat) in peers[from].tick_done() {
                for to in (0..peers.len()).filter(|&to| to != from) {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    // Idle polls before the delay are never waited for.
                    let fields = match poll < u64::from(delay) {
                        true => 1,
                        false => latency(poll, seat, seed),
                    };
                    let prefix = format!(":{seat}");
                    let mut same = transit
                        .iter()
                        .filter(|(_, _, t, p)| *t == to && p.ends_with(&prefix));
                    outcome.overtaken |=
                        same.any(|(at, order, ..)| (*at, *order) > (tick + fields, seed));
                    *outcome
                        .late
                        .entry(fields.saturating_sub(delay.into()))
                        .or_default() += 1;
                    transit.push((tick + fields, seed, to, format!("{poll}:{seat}")));
                }
            }
        }
        if peers.iter().all(|peer| peer.status[0] >= POLLS) {
            break;
        }
    }
    for (trace, [_, corrections, stalls, stalled]) in peers.into_iter().map(Peer::finish) {
        assert_eq!(stalled, 0);
        outcome.traces.push(trace);
        outcome.corrections.push(corrections);
        outcome.stalls.push(stalls);
    }
    outcome
}

/// The same pads in one process that holds every seat and never predicts.
fn authority(seats: u8, guest: Guest, delay: u8) -> String {
    let guest = GUESTS.iter().position(|&other| other == guest).unwrap() as u8;
    let mut peer = Peer::start([seats, 4, guest, 0, delay]);
    while peer.status[0] < POLLS {
        peer.send("");
        peer.tick_done();
    }
    let (trace, [_, corrections, stalls, _]) = peer.finish();
    assert_eq!((corrections, stalls), (0, 0));
    // An exact match proves nothing unless the guest produced every effect.
    let fields: Vec<_> = trace.split('|').collect();
    let [digests, _, _, sounding, motors, _, saves, paks] = fields[..] else {
        panic!("malformed trace");
    };
    assert_eq!(digests.split(',').count() as u64, POLLS);
    assert_ne!(sounding, "0");
    assert!(saves.parse::<u64>().unwrap() > 4);
    for port in 0..4 {
        let (effects, event) = match GUESTS[usize::from(guest)] {
            Guest::Paks => (paks, format!("{port}:")),
            _ => (motors, format!("ControllerPort({port})")),
        };
        assert!(
            effects.matches(&event).count() > 4,
            "port {port}: {effects}"
        );
    }
    trace
}

fn assert_exact(outcome: &Outcome, reference: &str, context: &str) {
    for (peer, trace) in outcome.traces.iter().enumerate() {
        for (got, want) in trace.split('|').zip(reference.split('|')) {
            assert_eq!(got, want, "{context}, peer {peer}");
        }
        assert_eq!(trace, reference);
    }
    eprintln!(
        "{context}: late {:?}, corrections {:?}, stalls {:?}",
        outcome.late, outcome.corrections, outcome.stalls
    );
}

#[test]
fn rollback_rooms_correct_late_and_reordered_input() {
    for seats in [2, 4] {
        for guest in [Guest::Plain, Guest::Paks] {
            let reference = authority(seats, guest, 1);
            for fields in [1, 2] {
                let context = format!("{seats} peers, {guest:?}, {fields} fields");
                let got = room(seats, guest, fields, 1, |_, _, random| {
                    1 + random % (u64::from(fields) + 1)
                });
                assert_exact(&got, &reference, &context);
                assert!(got.overtaken);
                assert!(
                    (0..=fields.into()).all(|late| got.late[&late] > 0),
                    "{context}"
                );
                assert!(got.corrections.iter().all(|&count| count > 5), "{context}");
                assert!(got.stalls.iter().all(|&count| count == 0), "{context}");
            }
        }
    }
}

#[test]
fn rollback_rooms_survive_crashing_and_shifted_predictions() {
    for seats in [2, 4] {
        for guest in [Guest::Crash, Guest::Shift] {
            let reference = authority(seats, guest, 1);
            let context = format!("{seats} peers, {guest:?}");
            let got = room(seats, guest, 2, 1, |_, _, random| 1 + random % 3);
            assert_exact(&got, &reference, &context);
            assert!(got.corrections.iter().all(|&count| count > 3), "{context}");
            if guest == Guest::Crash {
                // A crashed prediction waits, like one at the horizon.
                assert!(got.stalls.iter().all(|&count| count > 0), "{context}");
            }
        }
    }
}

#[test]
fn rollback_rooms_wait_at_the_horizon_and_resume() {
    for seats in [2, 4] {
        let reference = authority(seats, Guest::Plain, 1);
        let got = room(seats, Guest::Plain, 2, 1, |poll, seat, _| {
            match (poll, seat) {
                (8, 1) => 9,
                _ => 1,
            }
        });
        assert_exact(&got, &reference, &format!("{seats} peers, 8 fields late"));
        for (peer, &stalls) in got.stalls.iter().enumerate() {
            // The late seat's own guest never waited for that pad.
            assert!(peer == 1 || (stalls > 0 && got.corrections[peer] > 0));
        }
    }
}

#[test]
fn rollback_rooms_without_the_capability_play_delayed_lockstep() {
    let delay = speculation::agreed_delay(2, speculation::negotiate(2, [2, 0]));
    assert_eq!(delay, 2);
    for seats in [2, 4] {
        let reference = authority(seats, Guest::Plain, delay);
        let got = room(seats, Guest::Plain, 0, delay, |_, _, random| 1 + random % 2);
        assert_exact(
            &got,
            &reference,
            &format!("{seats} peers, delayed lockstep"),
        );
        assert!(got
            .corrections
            .iter()
            .chain(&got.stalls)
            .all(|&count| count == 0));
    }
}
