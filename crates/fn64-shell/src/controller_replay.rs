//! A controller route uses the successful Joybus read on each physical port as its clock.

use fn64_boot_harness::{parse_controller_input_schedule, ControllerInputSchedule};
use fn64_runtime::{ContInput, ControllerPort, ControllerReadOrdinal};
use std::{cell::RefCell, io, path::Path, rc::Rc};

struct Replay {
    schedule: ControllerInputSchedule,
    reads: [u64; 4],
    nonneutral_reads: [u64; 4],
    last: [Option<ContInput>; 4],
}

impl Replay {
    fn new(schedule: ControllerInputSchedule) -> Self {
        Self {
            schedule,
            reads: [0; 4],
            nonneutral_reads: [0; 4],
            last: [None; 4],
        }
    }

    fn read(&mut self, port: ControllerPort) -> ContInput {
        let index = port.index();
        let ordinal = self.reads[index];
        let input = self
            .schedule
            .input_for_typed_read(port, ControllerReadOrdinal::new(ordinal));
        self.reads[index] += 1;
        self.nonneutral_reads[index] += u64::from(input != ContInput::default());
        if self.last[index] != Some(input) || ordinal.is_multiple_of(300) {
            eprintln!("[fn64-route] consumed port={index} read={ordinal} buttons={:#06x} stick=({},{}) total_reads={} nonneutral_reads={}",
                input.button, input.stick_x, input.stick_y, self.reads[index], self.nonneutral_reads[index]);
        }
        self.last[index] = Some(input);
        input
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        eprintln!(
            "[fn64-route] final reads={:?} nonneutral_reads={:?}",
            self.reads, self.nonneutral_reads
        );
    }
}

pub struct InstalledReplay {
    _guard: fn64_abi::ControllerReadOverride,
    #[cfg(any(fn64_game_linked, fn64_runtime_rom))]
    replay: Rc<RefCell<Replay>>,
}

#[cfg(any(fn64_game_linked, fn64_runtime_rom))]
impl InstalledReplay {
    pub fn reads(&self, port: ControllerPort) -> u64 {
        self.replay.borrow().reads[port.index()]
    }

    pub fn last_read(&self, port: ControllerPort) -> Option<ContInput> {
        self.replay.borrow().last[port.index()]
    }
}

pub fn install(path: &Path) -> io::Result<InstalledReplay> {
    let schedule = parse_controller_input_schedule(&std::fs::read(path)?)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let driven = schedule.driven_ports();
    eprintln!(
        "[fn64-route] schedule={} sha256={} phases={} ports={driven:?}",
        path.display(),
        schedule.source_sha256_hex(),
        schedule.phases().len()
    );
    let source = Rc::new(RefCell::new(Replay::new(schedule)));
    #[cfg(any(fn64_game_linked, fn64_runtime_rom))]
    let replay = Rc::clone(&source);
    let guard = fn64_abi::ControllerReadOverride::install(driven, move |port| {
        source.borrow_mut().read(port)
    });
    Ok(InstalledReplay {
        _guard: guard,
        #[cfg(any(fn64_game_linked, fn64_runtime_rom))]
        replay,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_reads_drive_both_edges_independently_per_port() {
        let schedule = parse_controller_input_schedule(
            b"fn64.controller-input-schedule.v1\n0 1 2 8000 -23 44\n1 0 1 1000 0 0\n2 0 2 0000 0 0\n",
        ).unwrap();
        assert_eq!(schedule.driven_ports(), [true, true, false, false]);
        let mut replay = Replay::new(schedule);
        let [p1, p2, _, _] = ControllerPort::ALL;
        assert_eq!(replay.read(p1), ContInput::default());
        assert_eq!(replay.read(p2).button, 0x1000);
        assert_eq!(
            replay.read(p1),
            ContInput {
                button: 0x8000,
                stick_x: -23,
                stick_y: 44
            }
        );
        assert_eq!(replay.read(p1), ContInput::default());
        assert_eq!(replay.read(p2), ContInput::default());
        assert_eq!(replay.reads, [3, 2, 0, 0]);
        assert_eq!(replay.nonneutral_reads, [1, 1, 0, 0]);
    }

    #[test]
    fn invalid_schedule_is_rejected_before_an_override_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("game.schedule");
        std::fs::write(&file, b"wrong schema").unwrap();
        assert_eq!(
            install(&file).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
