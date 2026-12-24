//! Random steps against a model that never asks the app what it should hold.
//!
//! The model starts empty and learns only from what the player did: which live
//! session a step displaced and which one it asked for. What the app offers and
//! what its files hold are read anew after every step and compared with it.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// Which exact session, and the in-game save in it.
type Session = (u64, InGameSave);

const NEWEST_KEPT: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    session: Session,
    /// Order of creation, or of the Load that moved it.
    order: u64,
    /// The app start that stored it.
    run: u32,
}

#[derive(Default)]
struct Model {
    undo: Vec<Entry>,
    redo: Vec<Entry>,
    /// Passed over by a step because the Controller Pak was on for one of the
    /// two sessions only: not offered until the next start. The first are undo
    /// entries, the second redo entries.
    parked: [Vec<Entry>; 2],
    slots: [Option<Session>; 4],
    /// The cartridge and Controller Pak bytes in the player's save files.
    files: InGameSave,
    /// Every in-game save a Load, Undo or Redo took out of the save files that
    /// no later step brought back.
    owed: BTreeSet<InGameSave>,
    pak_on: bool,
    order: u64,
    run: u32,
}

impl Model {
    fn entry(&mut self, session: Session) -> Entry {
        self.order += 1;
        Entry {
            session,
            order: self.order,
            run: self.run,
        }
    }

    fn fits(&self, session: Session) -> bool {
        (session.1 .1 != NO_PAK) == self.pak_on
    }

    fn in_files(&self, (cartridge, pak): InGameSave) -> bool {
        cartridge == self.files.0 && (pak == NO_PAK || pak == self.files.1)
    }

    /// `displaced` was live and `target` is now.
    fn replace_live(&mut self, displaced: Session, target: Session, pak_written: bool) {
        self.owed.insert(displaced.1);
        self.files.0 = target.1 .0;
        if pak_written && target.1 .1 != NO_PAK {
            self.files.1 = target.1 .1;
        }
        let owed = std::mem::take(&mut self.owed);
        self.owed = owed
            .into_iter()
            .filter(|save| !self.in_files(*save))
            .collect();
    }

    fn load(&mut self, displaced: Session, target: Session) {
        for undone in std::mem::take(&mut self.redo).into_iter().rev() {
            let moved = self.entry(undone.session);
            self.undo.push(Entry {
                run: undone.run,
                ..moved
            });
        }
        let safety = self.entry(displaced);
        self.undo.push(safety);
        self.replace_live(displaced, target, self.pak_on);
    }

    /// One Undo or Redo. `None` if there is nothing this session can step to.
    fn step(&mut self, undo: bool, displaced: Session) -> Option<Session> {
        let target = loop {
            let target = if undo { &mut self.undo } else { &mut self.redo }.pop()?;
            if self.fits(target.session) {
                break target;
            }
            self.parked[usize::from(!undo)].push(target);
        };
        let safety = self.entry(displaced);
        if undo { &mut self.redo } else { &mut self.undo }.push(safety);
        self.replace_live(displaced, target.session, self.pak_on);
        Some(target.session)
    }

    /// An Undo that stops after the restore: the cartridge file follows the
    /// restored session, the Pak file does not, and the entry stays.
    fn stopped_undo(&mut self, displaced: Session) -> bool {
        let fitting = self.undo.iter().rev().find(|held| self.fits(held.session));
        let Some(target) = fitting.copied() else {
            return false;
        };
        let safety = self.entry(displaced);
        self.redo.push(safety);
        self.replace_live(displaced, target.session, false);
        true
    }

    fn restart(&mut self, pak_on: bool) {
        let [undo, redo] = std::mem::take(&mut self.parked);
        for (stack, parked) in [(&mut self.undo, undo), (&mut self.redo, redo)] {
            stack.extend(parked);
            stack.sort_by_key(|entry| entry.order);
        }
        self.pak_on = pak_on;
        self.run += 1;
    }

    /// Compare with what the app offers. The only difference allowed is a
    /// missing entry past the newest 8 whose save an entry stored since the last
    /// start still holds; the model then forgets it too.
    fn accept_offered(&mut self, [undo, redo]: [Vec<Session>; 2], at: &str) {
        let mut gone = Vec::new();
        for (stack, offered) in [(&mut self.undo, undo), (&mut self.redo, redo)] {
            let len = stack.len();
            // From the newest, so that of equal entries the older one is gone.
            let mut offered = offered.iter().rev().peekable();
            for index in (0..len).rev() {
                if offered.next_if_eq(&&stack[index].session).is_none() {
                    assert!(
                        len - index > NEWEST_KEPT,
                        "{at}: one of the newest 8 is gone"
                    );
                    gone.push(stack.remove(index));
                }
            }
            assert_eq!(offered.next(), None, "{at}: unexpected entry or order");
        }
        for lost in gone {
            let copy = self
                .undo
                .iter()
                .chain(&self.redo)
                .any(|entry| entry.session.1 == lost.session.1 && entry.run == self.run);
            assert!(copy, "{at}: lost {lost:?}");
        }
    }

    fn assert_files(&self, history: &[Session], save_files: InGameSave, at: &str) {
        let [parked_undo, parked_redo] = &self.parked;
        let stacks = [&self.undo, &self.redo, parked_undo, parked_redo];
        let mut expected: Vec<Session> = stacks
            .into_iter()
            .flatten()
            .map(|entry| entry.session)
            .collect();
        let mut history = history.to_vec();
        expected.sort_unstable();
        history.sort_unstable();
        assert_eq!(history, expected, "{at}: history files");
        assert_eq!(save_files, self.files, "{at}: save files");
        for save in &self.owed {
            assert!(
                history.iter().any(|(_, held)| held == save),
                "{at}: lost {save:?}"
            );
        }
    }
}

fn session_of(payload: &[u8]) -> Session {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut hasher = DefaultHasher::new();
    payload.hash(&mut hasher);
    (hasher.finish(), save_in(payload))
}

fn live() -> Session {
    session_of(&capture_session().expect("live"))
}

/// Reads history files, inflating the same bytes only once.
#[derive(Default)]
struct Reader(BTreeMap<Vec<u8>, Session>);

impl Reader {
    fn read(&mut self, rig: &Rig, path: &Path) -> Session {
        let file = std::fs::read(path).expect("history file");
        *self.0.entry(file).or_insert_with_key(|file| {
            session_of(
                &fn64_session::save_states::decode_file(rig.slots.rom_sha256(), file)
                    .expect("intact history file"),
            )
        })
    }

    /// The entries behind the two buttons, oldest first.
    fn offered(&mut self, rig: &Rig, states: &SaveStates) -> [Vec<Session>; 2] {
        let ring = &states.undo;
        let undo = ring.entries().map(|held| ring.path_for(held.seq)).collect();
        let redo = ring
            .redo_entries()
            .map(|held| ring.redo_path_for(held.seq))
            .collect();
        [undo, redo]
            .map(|paths: Vec<PathBuf>| paths.iter().map(|path| self.read(rig, path)).collect())
    }
}

fn assert_buttons(states: &SaveStates, model: &Model, at: &str) {
    let snap = states.board().snapshot();
    let depths = (model.undo.len(), model.redo.len());
    assert_eq!((snap.undo_depth, snap.redo_depth), depths, "{at}");
    let banner = snap.undo_banner.as_ref();
    let buttons = banner.map_or((false, false), |b| (b.can_undo, b.can_redo));
    assert_eq!(buttons, (depths.0 > 0, depths.1 > 0), "{at}");
}

/// Press Redo, then Undo, until neither has anything left, with the Controller
/// Pak on and then off.
fn assert_owed_saves_are_reachable(rig: &Rig, mut states: SaveStates, model: &Model, at: &str) {
    let mut reached = BTreeSet::new();
    for pak_on in [true, false] {
        if !pak_on {
            states = restart_without_pak(rig, states);
        }
        reached.insert(live().1);
        while states.redo_load(None) {
            reached.insert(live().1);
        }
        while states.undo_load(None) {
            reached.insert(live().1);
        }
    }
    for save in &model.owed {
        let found = reached
            .iter()
            .any(|live| live.0 == save.0 && [NO_PAK, live.1].contains(&save.1));
        assert!(found, "{at}: never reached {save:?}");
    }
}

/// Play, in-game saves, Load, Undo, Redo, slot saves and real restarts. With
/// `faults`, some restarts turn the Controller Pak off and some stop an Undo
/// half way.
fn assert_model_holds(seeds: std::ops::RangeInclusive<u64>, faults: bool) {
    on_shell_session_thread(move || {
        let mut loads_with_redo = 0;
        let mut fault_counts = [0; 2];
        for seed in seeds {
            let mut rig = Rig::new(0x60 + seed as u8);
            let mut states = rig.open();
            let mut reader = Reader::default();
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut written = 0u32;
            let mut model = Model {
                files: (*b"FIRSTsav", 0),
                pak_on: true,
                ..Model::default()
            };
            rig.save_in_game(model.files);
            for step in 0..60 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let slot = ((rng >> 40) % 4) as usize;
                let op = match (rng >> 20) % 10 {
                    0 | 1 => "in-game save",
                    2 | 3 => "load",
                    4 | 5 => "undo",
                    6 => "redo",
                    7 => "slot save",
                    _ if faults && (rng >> 50) % 3 == 0 => "restart without Pak",
                    _ if faults && (rng >> 50) % 3 == 1 => "stopped undo",
                    _ => "restart",
                };
                let at = format!("seed {seed} step {step} {op}");
                let displaced = live();
                match op {
                    "in-game save" => {
                        written += 1;
                        let cartridge = format!("S{seed:02}N{written:04}");
                        model.files.0 = cartridge.as_bytes().try_into().unwrap();
                        if model.pak_on {
                            model.files.1 = (written % 3) as u8;
                            rig.save_in_game(model.files);
                        } else {
                            write_eeprom(model.files.0);
                            fn64_abi::flush_save().expect("flush in-game save");
                            play(3);
                        }
                    }
                    "load" => {
                        let loaded = states.load(StateSlot::ALL[slot], None);
                        let target = model.slots[slot].filter(|target| model.fits(*target));
                        assert_eq!(loaded, target.is_some(), "{at}");
                        if let Some(target) = target {
                            loads_with_redo += usize::from(!model.redo.is_empty());
                            model.load(displaced, target);
                            assert_eq!(live().0, target.0, "{at}");
                        }
                    }
                    "undo" | "redo" => {
                        let target = model.step(op == "undo", displaced);
                        let done = if op == "undo" {
                            states.undo_load(None)
                        } else {
                            states.redo_load(None)
                        };
                        assert_eq!(done, target.is_some(), "{at}");
                        if let Some(target) = target {
                            assert_eq!(live().0, target.0, "{at}");
                        }
                    }
                    "slot save" => {
                        states.save(StateSlot::ALL[slot], None);
                        states.finish();
                        model.slots[slot] = Some(live());
                    }
                    _ => {
                        if op == "stopped undo" {
                            let stopped = faults::undo_and_stop(&mut states);
                            assert_eq!(stopped, model.stopped_undo(displaced), "{at}");
                            fault_counts[0] += usize::from(stopped);
                        }
                        let pak_on = op != "restart without Pak";
                        fault_counts[1] += usize::from(!pak_on);
                        states = if pak_on {
                            rig.restart(states)
                        } else {
                            restart_without_pak(&rig, states)
                        };
                        model.restart(pak_on);
                    }
                }

                model.accept_offered(reader.offered(&rig, &states), &at);
                assert_buttons(&states, &model, &at);
                let history: Vec<Session> = rig
                    .history_files()
                    .iter()
                    .map(|path| reader.read(&rig, path))
                    .collect();
                model.assert_files(&history, rig.save_on_disk(), &at);
            }

            let at = format!("seed {seed} at the end");
            states = rig.restart(states);
            model.restart(true);
            model.accept_offered(reader.offered(&rig, &states), &at);
            assert_owed_saves_are_reachable(&rig, states, &model, &at);
        }
        assert!(loads_with_redo > 0, "no Load ran with undone states");
        assert!(
            !faults || fault_counts.iter().all(|count| *count > 0),
            "{fault_counts:?}"
        );
        println!("loads with undone states {loads_with_redo}, faults {fault_counts:?}");
    });
}

#[test]
fn random_history_seeds_1_to_4_never_lose_an_ingame_save() {
    assert_model_holds(1..=4, false);
}

#[test]
fn random_history_with_faults_seeds_1_to_4_never_lose_an_ingame_save() {
    assert_model_holds(1..=4, true);
}

#[test]
fn random_history_seeds_5_to_8_never_lose_an_ingame_save() {
    assert_model_holds(5..=8, false);
}

#[test]
fn random_history_with_faults_seeds_5_to_8_never_lose_an_ingame_save() {
    assert_model_holds(5..=8, true);
}

#[test]
fn random_history_seeds_9_to_12_never_lose_an_ingame_save() {
    assert_model_holds(9..=12, false);
}

#[test]
fn random_history_with_faults_seeds_9_to_12_never_lose_an_ingame_save() {
    assert_model_holds(9..=12, true);
}
