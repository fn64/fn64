//! `--pad-from`: another process looks at the picture and says what the pad does.
//!
//! The probe stops between two fields, sends what is on the screen and waits. No emulated time
//! passes meanwhile, so how long the answer takes does not change the run, and the recorded pad
//! played as a field script gives the same one. The probe knows nothing of recipes or words
//! (`recipe.py`); these runs have a schema of their own that no scorer knows.

use crate::driver::{Driver, PadState, Reason, FIELDS_PER_SECOND};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::Duration;

pub const SCHEMA: &str = "fn64.stage-d.recipe-run.v1";
/// Longer than any reader takes; a reader that died is noticed at once.
const ANSWER_SECS: u64 = 60;
const MAX_ANSWER_BYTES: u64 = 4096;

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

/// One line back.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
enum Answer {
    /// Hold `pad` for `hold` fields and nothing after, then look again `look` fields from now.
    Pad { pad: (u16, i8, i8), hold: u64, look: u64 },
    /// Give the pad to the generic player until the next look, if there is one.
    Play { look: Option<u64> },
    Stop {},
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Connect(std::io::ErrorKind),
    Lost(std::io::ErrorKind),
    Gone,
    Answer,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(kind) => write!(f, "cannot reach the screen reader: {kind}"),
            Self::Lost(kind) => write!(f, "the screen reader did not answer: {kind}"),
            Self::Gone => f.write_str("the screen reader ended the connection"),
            Self::Answer => f.write_str("the screen reader's answer is not one of the known forms"),
        }
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

enum Now {
    Hold { pad: PadState, until: u64 },
    Play,
}

pub struct Live {
    stream: BufReader<Box<dyn Stream>>,
    /// Sees every field from the first, as in a muted run; its pad counts only while it plays.
    driver: Driver,
    drivers_reason: Reason,
    now: Now,
    next_look: Option<u64>,
}

impl Live {
    pub fn connect(socket: &Path, driver: Driver) -> Result<Self, Failure> {
        Ok(Self::over(open(socket).map_err(|e| Failure::Connect(e.kind()))?, driver))
    }

    fn over(stream: Box<dyn Stream>, driver: Driver) -> Self {
        Self {
            stream: BufReader::new(stream),
            driver,
            drivers_reason: Reason::Waiting,
            now: Now::Hold { pad: PadState::NEUTRAL, until: 0 },
            next_look: Some(FIELDS_PER_SECOND),
        }
    }

    pub fn driver(&mut self) -> &mut Driver {
        &mut self.driver
    }

    pub fn looks_at(&self, field: u64) -> bool {
        self.next_look.is_some_and(|next| field >= next)
    }

    /// Ask what to do from `look.field` on. False ends the run.
    pub fn ask(&mut self, look: &Look) -> Result<bool, Failure> {
        let mut line = serde_json::to_vec(look).expect("a look is plain JSON");
        line.push(b'\n');
        let lost = |e: std::io::Error| Failure::Lost(e.kind());
        self.stream.get_mut().write_all(&line).map_err(lost)?;
        let mut answer = String::new();
        (&mut self.stream).take(MAX_ANSWER_BYTES).read_line(&mut answer).map_err(lost)?;
        if answer.is_empty() {
            return Err(Failure::Gone);
        }
        let field = look.field;
        match serde_json::from_str(&answer).map_err(|_| Failure::Answer)? {
            Answer::Pad { pad: (buttons, stick_x, stick_y), hold, look } if look > 0 && hold <= look => {
                self.now = Now::Hold { pad: PadState { buttons, stick_x, stick_y }, until: field.saturating_add(hold) };
                self.next_look = Some(field.saturating_add(look));
            }
            Answer::Play { look } if look != Some(0) => {
                self.now = Now::Play;
                self.next_look = look.map(|look| field.saturating_add(look));
            }
            Answer::Stop {} => return Ok(false),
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
fn open(socket: &Path) -> std::io::Result<Box<dyn Stream>> {
    let stream = std::os::unix::net::UnixStream::connect(socket)?;
    let limit = Some(Duration::from_secs(ANSWER_SECS));
    stream.set_read_timeout(limit)?;
    stream.set_write_timeout(limit)?;
    Ok(Box::new(stream))
}

#[cfg(not(unix))]
fn open(_: &Path) -> std::io::Result<Box<dyn Stream>> {
    let _ = Duration::from_secs(ANSWER_SECS);
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::Policy;
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;

    struct Script {
        answers: Cursor<Vec<u8>>,
        asked: Rc<RefCell<Vec<u8>>>,
    }

    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.answers.read(buf)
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

    fn live(answers: &str) -> (Live, Rc<RefCell<Vec<u8>>>) {
        let asked = Rc::default();
        let policy = Policy::parse(include_str!("../policy/explore.toml")).unwrap();
        let script = Script { answers: Cursor::new(answers.into()), asked: Rc::clone(&asked) };
        (Live::over(Box::new(script), Driver::new(policy)), asked)
    }

    fn look(field: u64) -> Look<'static> {
        Look { rom: "ab", field, picture: None, changes: 1, reads: 2, sound: false }
    }

    #[test]
    fn a_pad_is_held_as_long_as_asked_and_then_let_go() {
        let (mut live, asked) = live("{\"pad\":{\"pad\":[16384,-3,4],\"hold\":2,\"look\":5}}\n");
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
        let (mut live, _) = live("{\"pad\":{\"pad\":[0,0,0],\"hold\":0,\"look\":2000}}\n{\"play\":{\"look\":null}}\n");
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
        assert!(!live.looks_at(u64::MAX));
    }

    #[test]
    fn only_a_known_answer_goes_on() {
        assert!(!live("{\"stop\":{}}\n").0.ask(&look(60)).unwrap());
        for bad in [
            "{}\n", "null\n", "press B\n", "{\"pad\":{\"pad\":[65536,0,0],\"hold\":1,\"look\":2}}\n",
            "{\"pad\":{\"pad\":[1,0,0],\"hold\":3,\"look\":2}}\n", "{\"pad\":{\"pad\":[1,0,0],\"hold\":0,\"look\":0}}\n",
            "{\"pad\":{\"pad\":[1,0,0],\"hold\":-1,\"look\":2}}\n", "{\"play\":{\"look\":0}}\n",
            "{\"play\":{\"look\":1,\"pad\":[1,0,0]}}\n", "{\"stop\":{}}{\"stop\":{}}\n",
        ] {
            assert_eq!(live(bad).0.ask(&look(60)), Err(Failure::Answer), "{bad}");
        }
        assert_eq!(live("").0.ask(&look(60)), Err(Failure::Gone));
        assert_eq!(live(&" ".repeat(5000)).0.ask(&look(60)), Err(Failure::Answer));
    }
}
