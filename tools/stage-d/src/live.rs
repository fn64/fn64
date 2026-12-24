//! `--pad-from`: another process looks at the picture and says what the pad does.
//!
//! The probe stops between two fields, sends what is on the screen and waits. No emulated time
//! passes meanwhile, so how long the answer takes does not change the run, and the recorded pad
//! played as a field script gives the same one. The probe knows nothing of recipes or words
//! (`recipe.py`); these runs have a schema of their own that no scorer knows.

use crate::driver::{Driver, PadState, Reason, FIELDS_PER_SECOND};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub const SCHEMA: &str = "fn64.stage-d.recipe-run.v1";
/// For one question and its answer together. Longer than any reader takes; a reader that died is
/// noticed at once.
const EXCHANGE: Duration = Duration::from_secs(60);
const MAX_ANSWER_BYTES: usize = 4096;

/// One line to the reader. The counts are since the last one.
#[derive(Serialize)]
pub struct Look<'a> {
    /// The normalized ROM's SHA-256.
    pub rom: &'a str,
    pub field: u64,
    /// `None` before the first picture. The path of an earlier look means that same picture.
    pub picture: Option<&'a Path>,
    /// Fields whose picture was a new one.
    pub changes: u64,
    /// Times the guest read the controller.
    pub reads: u64,
    pub sound: bool,
}

/// One line back. `field` is the look's, so an answer to another look is not taken for this one's.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
enum Answer {
    /// Hold `pad` for `hold` fields and nothing after, then look again `look` fields from now.
    Pad { field: u64, pad: (u16, i8, i8), hold: u64, look: u64 },
    /// Give the pad to the generic player until the next look.
    Play { field: u64, look: u64 },
    Stop { field: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Connect(ErrorKind),
    Lost(ErrorKind),
    Gone,
    Answer,
    Picture(ErrorKind),
    /// One pump ran past the field where the reader's pad or its next look was due.
    Passed { from: u64, due: u64 },
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(kind) => write!(f, "cannot reach the screen reader: {kind}"),
            Self::Lost(kind) => write!(f, "the screen reader did not answer: {kind}"),
            Self::Gone => f.write_str("the screen reader ended the connection"),
            Self::Answer => f.write_str("the screen reader's answer is not one of the known forms"),
            // `recipe_lab.py` tells this failure from the others by its first words.
            Self::Picture(kind) => write!(f, "the picture was not written: {kind}"),
            Self::Passed { from, due } => {
                write!(f, "one pump from field {from} ran past field {due}, where the reader's pad ended or a look was due")
            }
        }
    }
}

trait Stream: Read + Write {
    /// How long the next read or write may take.
    fn allow(&self, time: Duration) -> std::io::Result<()>;
}

enum Now {
    Hold { pad: PadState, until: u64 },
    Play,
}

pub struct Live {
    stream: Box<dyn Stream>,
    patience: Duration,
    /// Sees every field from the first, as in a muted run; its pad counts only while it plays.
    driver: Driver,
    drivers_reason: Reason,
    now: Now,
    next_look: u64,
}

impl Live {
    pub fn connect(socket: &Path, driver: Driver) -> Result<Self, Failure> {
        Ok(Self::over(open(socket).map_err(|e| Failure::Connect(e.kind()))?, driver))
    }

    fn over(stream: Box<dyn Stream>, driver: Driver) -> Self {
        Self {
            stream,
            patience: EXCHANGE,
            driver,
            drivers_reason: Reason::Waiting,
            now: Now::Hold { pad: PadState::NEUTRAL, until: 0 },
            next_look: FIELDS_PER_SECOND,
        }
    }

    pub fn driver(&mut self) -> &mut Driver {
        &mut self.driver
    }

    pub fn looks_at(&self, field: u64) -> bool {
        field >= self.next_look
    }

    /// Whether a pump of `delta` fields left out something the reader asked for: its pad is given to
    /// the guest, and it is asked again, only between two pumps.
    pub fn passed(&self, field: u64, delta: u64) -> Result<(), Failure> {
        let release = match self.now {
            Now::Hold { pad, until } if pad != PadState::NEUTRAL => until,
            _ => self.next_look,
        };
        let missed = [release, self.next_look].into_iter().filter(|due| (field + 1..field + delta).contains(due)).min();
        missed.map_or(Ok(()), |due| Err(Failure::Passed { from: field, due }))
    }

    /// Send one line and take the whole line that answers it, both within `patience`.
    fn exchange(&mut self, line: &[u8]) -> Result<Vec<u8>, Failure> {
        let until = Instant::now() + self.patience;
        let lost = |e: std::io::Error| Failure::Lost(e.kind());
        let allow = |stream: &dyn Stream| match until.saturating_duration_since(Instant::now()) {
            Duration::ZERO => Err(Failure::Lost(ErrorKind::TimedOut)),
            left => stream.allow(left).map_err(lost),
        };
        let mut unsent = line;
        while !unsent.is_empty() {
            allow(&*self.stream)?;
            match self.stream.write(unsent) {
                Ok(0) => return Err(Failure::Gone),
                Ok(sent) => unsent = &unsent[sent..],
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(lost(e)),
            }
        }
        let mut answer = Vec::new();
        while answer.last() != Some(&b'\n') {
            allow(&*self.stream)?;
            let mut part = [0; MAX_ANSWER_BYTES];
            match self.stream.read(&mut part) {
                Ok(0) if answer.is_empty() => return Err(Failure::Gone),
                Ok(0) => return Err(Failure::Answer),
                Ok(read) => answer.extend_from_slice(&part[..read]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(lost(e)),
            }
            if answer.len() > MAX_ANSWER_BYTES {
                return Err(Failure::Answer);
            }
        }
        Ok(answer)
    }

    /// Ask what to do from `look.field` on. False ends the run.
    pub fn ask(&mut self, look: &Look) -> Result<bool, Failure> {
        let mut line = serde_json::to_vec(look).expect("a look is plain JSON");
        line.push(b'\n');
        let answer = self.exchange(&line)?;
        // A second line in the same answer is refused here too: it is no JSON value's end.
        match serde_json::from_slice(&answer).map_err(|_| Failure::Answer)? {
            Answer::Pad { field, pad: (buttons, stick_x, stick_y), hold, look: next }
                if field == look.field && next > 0 && hold <= next =>
            {
                self.now = Now::Hold { pad: PadState { buttons, stick_x, stick_y }, until: field.saturating_add(hold) };
                self.next_look = field.saturating_add(next);
            }
            Answer::Play { field, look: next } if field == look.field && next > 0 => {
                self.now = Now::Play;
                self.next_look = field.saturating_add(next);
            }
            Answer::Stop { field } if field == look.field => return Ok(false),
            _ => return Err(Failure::Answer),
        }
        Ok(true)
    }

    pub fn pad_for(&mut self, field: u64) -> PadState {
        let (drivers, started) = self.driver.pad_for(field);
        if let Some(hold) = started {
            self.drivers_reason = hold.reason;
        }
        match self.now {
            Now::Play => drivers,
            Now::Hold { pad, until } if field < until => pad,
            Now::Hold { .. } => PadState::NEUTRAL,
        }
    }

    /// Why the pad is what `pad_for` last said.
    pub fn reason(&self) -> Reason {
        match self.now {
            Now::Play => self.drivers_reason,
            Now::Hold { .. } => Reason::Recipe,
        }
    }
}

#[cfg(unix)]
impl Stream for std::os::unix::net::UnixStream {
    fn allow(&self, time: Duration) -> std::io::Result<()> {
        self.set_read_timeout(Some(time))?;
        self.set_write_timeout(Some(time))
    }
}

#[cfg(unix)]
fn open(socket: &Path) -> std::io::Result<Box<dyn Stream>> {
    Ok(Box::new(std::os::unix::net::UnixStream::connect(socket)?))
}

#[cfg(not(unix))]
fn open(_: &Path) -> std::io::Result<Box<dyn Stream>> {
    Err(ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Policy;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    struct Script {
        /// What each read finds, or its first bytes.
        answers: VecDeque<Vec<u8>>,
        asked: Rc<RefCell<Vec<u8>>>,
    }

    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(mut answer) = self.answers.pop_front() else { return Ok(0) };
            let left = answer.split_off(answer.len().min(buf.len()));
            if !left.is_empty() {
                self.answers.push_front(left);
            }
            buf[..answer.len()].copy_from_slice(&answer);
            Ok(answer.len())
        }
    }

    impl Write for Script {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.asked.borrow_mut().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Stream for Script {
        fn allow(&self, _: Duration) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn live(answer: &str) -> (Live, Rc<RefCell<Vec<u8>>>) {
        live_with(&[answer])
    }

    fn live_with(answers: &[&str]) -> (Live, Rc<RefCell<Vec<u8>>>) {
        let asked = Rc::default();
        let policy = Policy::parse(include_str!("../policy/explore.toml")).unwrap();
        let script = Script { answers: answers.iter().map(|&answer| answer.into()).collect(), asked: Rc::clone(&asked) };
        (Live::over(Box::new(script), Driver::new(policy)), asked)
    }

    fn look(field: u64) -> Look<'static> {
        Look { rom: "ab", field, picture: None, changes: 1, reads: 2, sound: false }
    }

    #[test]
    fn a_pad_is_held_as_long_as_asked_and_then_let_go() {
        let (mut live, asked) = live("{\"pad\":{\"field\":60,\"pad\":[16384,-3,4],\"hold\":2,\"look\":5}}\n");
        assert!(!live.looks_at(59) && live.looks_at(60));
        assert_eq!((live.pad_for(59), live.reason()), (PadState::NEUTRAL, Reason::Recipe));
        assert!(live.ask(&look(60)).unwrap());
        assert_eq!(asked.borrow().as_slice(), b"{\"rom\":\"ab\",\"field\":60,\"picture\":null,\"changes\":1,\"reads\":2,\"sound\":false}\n");
        let pressed = PadState { buttons: 0x4000, stick_x: -3, stick_y: 4 };
        let pads: Vec<_> = (60..65).map(|field| live.pad_for(field)).collect();
        assert_eq!(pads, [pressed, pressed, PadState::NEUTRAL, PadState::NEUTRAL, PadState::NEUTRAL]);
        assert!(!live.looks_at(64) && live.looks_at(65));
    }

    #[test]
    fn the_generic_player_gets_the_pad_only_when_told() {
        let (mut live, _) = live_with(&[
            "{\"pad\":{\"field\":60,\"pad\":[0,0,0],\"hold\":0,\"look\":2000}}\n", "{\"play\":{\"field\":2060,\"look\":5000}}\n",
        ]);
        let policy = Policy::parse(include_str!("../policy/explore.toml")).unwrap();
        let mut alone = Driver::new(policy);
        live.ask(&look(60)).unwrap();
        for field in 60..4000 {
            if live.looks_at(field) {
                assert_eq!(field, 2060);
                live.ask(&look(field)).unwrap();
            }
            let own = alone.pad_for(field).0;
            assert_eq!(live.pad_for(field), if field < 2060 { PadState::NEUTRAL } else { own }, "{field}");
        }
    }

    #[test]
    fn a_pump_may_not_run_past_the_end_of_a_press_or_a_look() {
        let passed = |live: &Live, field, delta| match live.passed(field, delta) {
            Err(Failure::Passed { from, due }) => Some((from, due)),
            other => {
                assert_eq!(other, Ok(()));
                None
            }
        };
        let (mut held, _) = live("{\"pad\":{\"field\":60,\"pad\":[16384,0,0],\"hold\":6,\"look\":36}}\n");
        assert_eq!((passed(&held, 58, 2), passed(&held, 59, 2)), (None, Some((59, 60))));
        held.ask(&look(60)).unwrap();
        // The pad is let go at 66 and the next look is at 96.
        assert_eq!((passed(&held, 65, 1), passed(&held, 65, 2), passed(&held, 60, 30)), (None, Some((65, 66)), Some((60, 66))));
        assert_eq!((passed(&held, 66, 30), passed(&held, 94, 2), passed(&held, 95, 2)), (None, None, Some((95, 96))));
        // Nothing is let go when nothing was held, and the generic player holds what it likes.
        for answer in ["{\"pad\":{\"field\":60,\"pad\":[0,0,0],\"hold\":6,\"look\":36}}\n", "{\"play\":{\"field\":60,\"look\":36}}\n"] {
            let (mut quiet, _) = live(answer);
            quiet.ask(&look(60)).unwrap();
            assert_eq!((passed(&quiet, 60, 36), passed(&quiet, 60, 37)), (None, Some((60, 96))), "{answer}");
        }
    }

    #[test]
    fn only_a_known_answer_to_this_look_goes_on() {
        assert!(!live("{\"stop\":{\"field\":60}}\n").0.ask(&look(60)).unwrap());
        let known = "{\"pad\":{\"field\":60,\"pad\":[1,0,0],\"hold\":1,\"look\":2}}";
        assert!(live(&format!("{known}\n")).0.ask(&look(60)).unwrap());
        for bad in [
            "{}\n", "null\n", "press B\n", "{\"pad\":{\"field\":60,\"pad\":[65536,0,0],\"hold\":1,\"look\":2}}\n",
            "{\"pad\":{\"field\":60,\"pad\":[1,0,0],\"hold\":3,\"look\":2}}\n",
            "{\"pad\":{\"field\":60,\"pad\":[1,0,0],\"hold\":0,\"look\":0}}\n",
            "{\"pad\":{\"field\":60,\"pad\":[1,0,0],\"hold\":-1,\"look\":2}}\n",
            // Another look's answer, or one that does not say whose it is.
            "{\"pad\":{\"field\":30,\"pad\":[1,0,0],\"hold\":1,\"look\":2}}\n", "{\"pad\":{\"pad\":[1,0,0],\"hold\":1,\"look\":2}}\n",
            "{\"play\":{\"field\":61,\"look\":60}}\n", "{\"stop\":{\"field\":0}}\n", "{\"stop\":{}}\n",
            // When to look again is never left out.
            "{\"play\":{\"field\":60}}\n", "{\"play\":{\"field\":60,\"look\":null}}\n", "{\"play\":{\"field\":60,\"look\":0}}\n",
            "{\"play\":{\"field\":60,\"look\":1,\"pad\":[1,0,0]}}\n",
            // More than one line, or less.
            &format!("{known}\n{known}\n"), &format!("{known}{known}\n"), known,
            &format!("{known}{}\n", " ".repeat(MAX_ANSWER_BYTES)), &format!("{known}{}x", " ".repeat(MAX_ANSWER_BYTES - known.len())),
        ] {
            assert_eq!(live(bad).0.ask(&look(60)), Err(Failure::Answer), "{bad}");
        }
        assert_eq!(live("").0.ask(&look(60)), Err(Failure::Gone));
    }

    #[cfg(unix)]
    #[test]
    fn one_time_limit_covers_a_question_and_its_answer() {
        use std::os::unix::net::UnixStream;
        let patience = Duration::from_secs(1);
        let live = |stream| {
            let policy = Policy::parse(include_str!("../policy/explore.toml")).unwrap();
            Live { patience, ..Live::over(Box::new(stream), Driver::new(policy)) }
        };
        let late = Err(Failure::Lost(ErrorKind::TimedOut));
        let wait = |live: &mut Live| {
            let began = Instant::now();
            // The system's word for a read or write that took too long is not the same everywhere.
            let answer = live.ask(&look(60)).map_err(|failure| match failure {
                Failure::Lost(ErrorKind::WouldBlock) => Failure::Lost(ErrorKind::TimedOut),
                other => other,
            });
            (answer, began.elapsed())
        };
        // Nothing comes; one byte comes, then nothing; each byte comes soon after the one before.
        for (gap, bytes) in [(patience, 0), (patience * 7 / 10, 1), (patience / 10, 22)] {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            let slow = std::thread::spawn(move || {
                for byte in &b"{\"stop\":{\"field\":60}}\n"[..bytes] {
                    std::thread::sleep(gap);
                    if theirs.write_all(&[*byte]).is_err() {
                        break;
                    }
                }
                theirs
            });
            let (answer, took) = wait(&mut live(ours));
            let in_time = patience..patience * 3 / 2;
            assert!(answer == late && in_time.contains(&took), "{bytes} bytes: {answer:?} after {took:?}");
            slow.join().unwrap();
        }
    }
}
