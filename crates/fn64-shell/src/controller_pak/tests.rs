use super::*;
use std::cell::Cell;
use std::collections::BTreeSet;

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const MAX_IMAGES: usize = SESSION_COPIES + 3;
/// The pak byte of an image nobody has written.
const FORMATTED: u8 = 0xff;

fn image(value: u8) -> Vec<u8> {
    let mut image = fn64_runtime::ControllerPak::new().raw_image().to_vec();
    image[0x4000] = value;
    image
}

fn millis(millis: u64) -> EmulatedInstant {
    EmulatedInstant::new(millis * fn64_runtime::CPU_CLOCK_HZ / 1000)
}

/// Open again what this process has just closed. Interleaving: another test
/// thread forks a child while the lock is held, and until that child execs, its
/// copy of the descriptor holds the lock after the drop.
pub(crate) fn once_released<T>(mut open: impl FnMut() -> T, in_use: impl Fn(&T) -> bool) -> T {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let opened = open();
        if !in_use(&opened) || std::time::Instant::now() >= deadline {
            return opened;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

pub(crate) fn open_released(
    saves_dir: &Path,
    rom_sha256: &str,
) -> io::Result<(ControllerPakFile, fn64_runtime::ControllerPak)> {
    once_released(
        || ControllerPakFile::open(saves_dir, rom_sha256),
        |opened| {
            opened
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
        },
    )
}

#[test]
fn a_failing_pak_warns_until_it_saves_again_and_says_so_once() {
    let board = SaveStateBoard::default();
    let mut watch = FlushWatch::default();
    let refused = || Err(io::Error::other("/saves/game.p1.mpk: disk full"));

    let warning = || {
        let warnings = board.snapshot().warnings;
        warnings.get(&Warning::PakNotSaving).cloned()
    };
    watch.note(Ok(()), &board);
    assert_eq!((warning(), board.take_notice()), (None, None));
    for _ in 0..2 {
        for _ in 0..3 {
            watch.note(refused(), &board);
            assert_eq!(warning().as_deref(), Some(NOT_SAVING));
            assert_eq!(board.take_notice(), None);
        }
        watch.note(Ok(()), &board);
        assert_eq!(warning(), None);
        let notice = board.take_notice().expect("notice");
        assert_eq!((notice.text.as_str(), notice.failed), (SAVING_AGAIN, false));
        watch.note(Ok(()), &board);
        assert_eq!(board.take_notice(), None);
    }
}

struct Rig(tempfile::TempDir);

impl Rig {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn open(&self) -> ControllerPakFile {
        self.open_with_pak().0
    }

    fn open_with_pak(&self) -> (ControllerPakFile, fn64_runtime::ControllerPak) {
        open_released(self.0.path(), SHA).unwrap()
    }

    fn pak(&self) -> PathBuf {
        self.0.path().join(format!("{SHA}.p1.mpk"))
    }

    fn on_disk(&self) -> u8 {
        value(&self.pak())
    }

    fn copies(&self) -> PathBuf {
        self.0.path().join(format!("{SHA}.p1.copies"))
    }

    fn copy(&self, name: &str) -> Option<u8> {
        let path = self.copies().join(name);
        path.exists().then(|| value(&path))
    }

    /// The session copies' values, oldest first.
    fn sessions(&self) -> Vec<u8> {
        let mut numbers: Vec<u32> = PinnedDir::open(&self.copies())
            .and_then(|dir| dir.names())
            .unwrap()
            .iter()
            .filter_map(|name| session_number(name))
            .collect();
        numbers.sort_unstable();
        numbers
            .into_iter()
            .map(|number| value(&self.copies().join(session_name(number))))
            .collect()
    }

    /// One session that writes each value in a burst of its own.
    fn play(&self, values: &[u8]) {
        let file = self.open();
        for (second, value) in values.iter().enumerate() {
            let at = millis(second as u64 * 10_000);
            file.write_image_at(&image(*value), at).unwrap();
        }
    }
}

fn value(path: &Path) -> u8 {
    let bytes = fs::read(path).unwrap();
    assert_eq!(bytes, image(bytes[0x4000]), "{}", path.display());
    bytes[0x4000]
}

#[test]
fn a_session_copy_is_the_file_from_before_the_session() {
    let rig = Rig::new();
    rig.play(&[1, 2]);
    assert_eq!(rig.sessions(), [FORMATTED], "there was no earlier file");
    rig.play(&[3, 4, 5]);
    assert_eq!(rig.sessions(), [FORMATTED, 2]);
    rig.play(&[]);
    assert_eq!(
        rig.sessions(),
        [FORMATTED, 2],
        "a session that writes nothing keeps nothing"
    );
    rig.play(&[6]);
    assert_eq!(rig.sessions(), [FORMATTED, 2, 5]);
    assert_eq!(rig.on_disk(), 6);
}

#[test]
fn the_last_five_session_copies_that_differ_stay() {
    let rig = Rig::new();
    for value in 1..=9 {
        rig.play(&[value]);
    }
    assert_eq!(rig.sessions(), [4, 5, 6, 7, 8]);
    rig.play(&[6]);
    rig.play(&[10]);
    assert_eq!(
        rig.sessions(),
        [5, 7, 8, 9, 6],
        "a repeated pak counts once, as the newest"
    );
}

/// The gap is measured from the last write, so a long save that keeps writing
/// is one burst however long it takes.
#[test]
fn two_seconds_without_a_write_end_a_burst() {
    let rig = Rig::new();
    rig.play(&[1]);
    let file = rig.open();
    let write = |value, at| file.write_image_at(&image(value), millis(at)).unwrap();
    for (value, at) in [(2, 0), (3, 1_999), (4, 3_998), (5, 5_997)] {
        write(value, at);
        assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(1), "at {at} ms");
    }
    write(6, 7_997);
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(5));
    write(7, 8_997);
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(5));
    // Loading a save state put the clock back.
    write(8, 500);
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(7));
}

#[test]
fn a_crash_in_the_middle_of_a_save_leaves_the_last_good_pak() {
    const HALF_WRITTEN: u8 = 0xEE;
    let rig = Rig::new();
    rig.play(&[1]);
    let file = rig.open();
    file.write_image_at(&image(2), millis(0)).unwrap();
    file.write_image_at(&image(3), millis(60_000)).unwrap();
    file.write_image_at(&image(0xED), millis(120_000)).unwrap();
    file.write_image_at(&image(HALF_WRITTEN), millis(120_016))
        .unwrap();
    drop(file);

    assert_eq!(rig.on_disk(), HALF_WRITTEN);
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(3));

    // The next session repairs the pak and saves over it, more than once.
    rig.play(&[4, 5, 6]);
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(5));
    assert_eq!(rig.copy(BEFORE_LAST_SAVE_EARLIER_SESSION), Some(3));
    assert_eq!(rig.sessions(), [FORMATTED, 1, HALF_WRITTEN]);
}

thread_local! {
    static READS_LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    static MOST_IMAGES: Cell<usize> = const { Cell::new(0) };
}

fn counting_read_back(staged: &Staged) -> io::Result<Vec<u8>> {
    let images = staged.dir().names().unwrap().len();
    MOST_IMAGES.set(MOST_IMAGES.get().max(images));
    let left = READS_LEFT.get();
    READS_LEFT.set(left.saturating_sub(1));
    if left == 0 {
        // What a full or failing disk gives back.
        return Ok(Vec::new());
    }
    staged.read()
}

/// Stop a session's first write at each copy in turn.
#[test]
fn a_failed_copy_keeps_the_file_and_every_copy_it_would_have_replaced() {
    let good: BTreeSet<u8> = [2, 3, 4, 5, 6, 7].into();
    let mut failures = 0;
    loop {
        let rig = Rig::new();
        for value in 1..=6 {
            rig.play(&[value]);
        }
        rig.play(&[7, 8]);
        assert_eq!(rig.sessions(), [2, 3, 4, 5, 6]);
        assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(7));

        let mut file = rig.open();
        file.read_back = counting_read_back;
        READS_LEFT.set(failures);
        let written = file.write_image_at(&image(9), millis(0));
        READS_LEFT.set(usize::MAX);
        if written.is_ok() {
            break;
        }
        failures += 1;

        assert_eq!(rig.on_disk(), 8, "the file is not replaced");
        let kept: BTreeSet<u8> = fs::read_dir(rig.copies())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| value(&path))
            .collect();
        let newest: BTreeSet<u8> = good.iter().copied().filter(|value| *value > 2).collect();
        assert!(kept.is_superset(&newest), "{kept:?}");
        assert!(kept.contains(&2) || kept.contains(&8), "{kept:?}");

        // The disk recovers and the same write goes through.
        file.write_image_at(&image(9), millis(16)).unwrap();
        assert_eq!(rig.on_disk(), 9);
        assert_eq!(rig.sessions(), [3, 4, 5, 6, 8]);
        assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(8));
        assert_eq!(rig.copy(BEFORE_LAST_SAVE_EARLIER_SESSION), Some(7));
    }
    assert_eq!(failures, 3, "session, earlier session, before save");
    assert_eq!(MOST_IMAGES.get(), MAX_IMAGES);
}

#[test]
fn a_copy_that_cannot_be_made_or_read_keeps_the_file() {
    let rig = Rig::new();
    rig.play(&[1]);
    fs::remove_dir_all(rig.copies()).unwrap();
    fs::write(rig.copies(), b"in the way").unwrap();
    let file = rig.open();
    assert!(file.write_image_at(&image(2), millis(0)).is_err());
    assert_eq!(rig.on_disk(), 1);
    fs::remove_file(rig.copies()).unwrap();
    file.write_image_at(&image(2), millis(16)).unwrap();
    drop(file);

    let newest = rig.copies().join("session-00000001.mpk");
    fs::remove_file(&newest).unwrap();
    fs::create_dir(&newest).unwrap();
    let file = rig.open();
    assert!(file.write_image_at(&image(3), millis(0)).is_err());
    assert_eq!(rig.on_disk(), 2);
}

#[test]
fn a_new_pak_never_replaces_a_file_that_appeared() {
    let rig = Rig::new();
    let file = rig.open();
    assert!(!rig.pak().exists(), "opening creates no pak file");
    fs::write(rig.pak(), image(7)).unwrap();
    for _ in 0..2 {
        let error = file.write_image_at(&image(1), millis(0)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(rig.on_disk(), 7);
    }
}

#[test]
fn what_the_game_writes_reaches_the_file_on_emulated_time() {
    let rig = Rig::new();
    rig.play(&[1]);
    let (file, pak) = rig.open_with_pak();
    fn64_abi::attach_controller_pak(0, pak);
    file.flush_port_one().unwrap();
    assert_eq!(
        rig.sessions(),
        [FORMATTED],
        "nothing changed, so nothing is copied"
    );

    fn64_abi::attach_controller_pak(0, {
        let mut pak = fn64_runtime::ControllerPak::from_raw_image(image(1).into()).unwrap();
        pak.raw_write_block(0x4000, &[2; fn64_runtime::pfs::PFS_BLOCK_SIZE])
            .unwrap();
        pak
    });
    file.flush_port_one().unwrap();
    assert_eq!(fs::read(rig.pak()).unwrap()[0x4000], 2);
    assert_eq!(rig.sessions(), [FORMATTED, 1]);
}

#[test]
fn a_first_save_that_never_pauses_still_leaves_the_formatted_pak() {
    let rig = Rig::new();
    let file = rig.open();
    for value in 1..=25 {
        let at = millis(1_900 * u64::from(value));
        file.write_image_at(&image(value), at).unwrap();
    }
    assert_eq!(rig.on_disk(), 25);
    assert_eq!(rig.sessions(), [FORMATTED]);
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(FORMATTED));
}

#[test]
fn an_interrupted_cleanup_is_finished_by_the_next_session() {
    let rig = Rig::new();
    for value in 1..=7 {
        rig.play(&[value]);
    }
    // The sixth copy was published and nothing older was removed yet.
    fs::write(rig.copies().join("session-00000008.mpk"), image(7)).unwrap();
    let torn = rig.copies().join(".session-00000008.mpk.123.4.tmp");
    fs::write(&torn, b"torn").unwrap();
    rig.play(&[8, 9]);
    assert_eq!(rig.sessions(), [3, 4, 5, 6, 7]);
    assert_eq!(fs::read_dir(rig.copies()).unwrap().count(), MAX_IMAGES - 1);
}

#[test]
fn unfinished_replacements_of_this_pak_are_removed_and_nothing_else() {
    let rig = Rig::new();
    rig.play(&[1]);
    let name = format!("{SHA}.p1.mpk");
    let other = SHA.replace('0', "f");
    let ours = [format!(".{name}.123.4.tmp")];
    let not_ours = [
        format!("{name}.new"),
        format!(".{other}.p1.mpk.123.4.tmp"),
        format!(".{name}.mine.4.tmp"),
        format!("{name}.pre-load.bak"),
    ];
    for file in ours.iter().chain(&not_ours) {
        fs::write(rig.0.path().join(file), b"torn").unwrap();
    }
    rig.open();
    assert!(ours.iter().all(|file| !rig.0.path().join(file).exists()));
    assert!(not_ours.iter().all(|file| rig.0.path().join(file).exists()));
    assert_eq!(rig.on_disk(), 1);
}

#[test]
fn only_a_whole_number_of_banks_is_a_pak() {
    let rig = Rig::new();
    let bank = fn64_runtime::pfs::PFS_BANK_CAPACITY;
    for len in [1, bank - 1, bank + 1, bank * 64] {
        let bytes = vec![0x55; len];
        fs::write(rig.pak(), &bytes).unwrap();
        assert!(open_released(rig.0.path(), SHA).is_err(), "{len} bytes");
        assert_eq!(fs::read(rig.pak()).unwrap(), bytes);
    }
    // One this app cannot make sense of is the game's to judge.
    let bytes = vec![0x55; bank];
    fs::write(rig.pak(), &bytes).unwrap();
    let (_, pak) = rig.open_with_pak();
    assert_eq!(pak.raw_image(), bytes);
}

/// Only a missing file is a new pak: an empty one was somebody's.
#[test]
fn an_empty_file_is_no_new_pak() {
    let rig = Rig::new();
    fs::write(rig.pak(), b"").unwrap();
    let error = open_released(rig.0.path(), SHA).err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(rig.pak()).unwrap(), b"");
    assert!(!rig.copies().exists());
}

#[test]
fn files_with_names_fn64_does_not_give_stay_in_the_folder_of_copies() {
    let rig = Rig::new();
    rig.play(&[1]);
    let theirs = [
        "session-1.mpk",
        "session-00000000.mpk",
        "session-000000002.mpk",
        "session-+0000002.mpk",
        "session-00000002.mpk.bak",
        "best run.mpk",
    ]
    .map(|name| rig.copies().join(name));
    for (at, path) in theirs.iter().enumerate() {
        fs::write(path, image(200 + at as u8)).unwrap();
    }
    for value in 2..=9 {
        rig.play(&[value]);
    }
    assert_eq!(rig.sessions(), [4, 5, 6, 7, 8]);
    for (at, path) in theirs.iter().enumerate() {
        assert_eq!(value(path), 200 + at as u8);
    }
}

#[test]
fn a_copy_with_the_highest_number_stops_the_write() {
    let rig = Rig::new();
    rig.play(&[1]);
    let highest = rig.copies().join(session_name(u32::MAX));
    fs::write(&highest, image(200)).unwrap();
    let file = rig.open();
    let error = file.write_image_at(&image(2), millis(0)).unwrap_err();
    assert!(error.to_string().contains("no number is left"), "{error}");
    assert_eq!((rig.on_disk(), value(&highest)), (1, 200));
    fs::remove_file(&highest).unwrap();
    file.write_image_at(&image(2), millis(16)).unwrap();
    assert_eq!(rig.on_disk(), 2);
}

#[test]
fn a_recovery_copy_goes_to_the_first_folder_that_takes_it() {
    let rig = Rig::new();
    let mut file = rig.open();
    let at = UNIX_EPOCH + std::time::Duration::from_secs(1_000);
    let folders = [rig.0.path().join("one"), rig.0.path().join("two")];
    fs::write(&folders[0], b"in the way").unwrap();
    let expected = folders[1].join(format!("{SHA}.p1.unsaved-1000.mpk"));

    file.read_back = |_| Ok(Vec::new());
    let error = file.rescue_to(&folders, &image(1), at).unwrap_err();
    assert!(error.to_string().contains("does not match"), "{error}");
    assert_eq!(fs::read_dir(&folders[1]).unwrap().count(), 0);

    file.read_back = Staged::read;
    let later = at + std::time::Duration::from_secs(60);
    for (now, wanted) in [(at, 1), (later, 1), (later, 2)] {
        let path = file.rescue_to(&folders, &image(wanted), now).unwrap();
        assert_eq!((path.as_path(), value(&path)), (expected.as_path(), wanted));
    }
    assert_eq!(fs::read_dir(&folders[1]).unwrap().count(), 1);
    assert_eq!(fs::read(&folders[0]).unwrap(), b"in the way");

    // A copy that is gone is no copy.
    fs::remove_file(&expected).unwrap();
    file.rescue_to(&folders, &image(2), later).unwrap();
    assert_eq!(value(&expected), 2);

    // What another program put there stays, and the changes go elsewhere.
    fs::write(&expected, b"another program's").unwrap();
    let path = file.rescue_to(&folders, &image(3), later).unwrap();
    assert_eq!(path, folders[1].join(format!("{SHA}.p1.unsaved-1060.mpk")));
    assert_eq!(value(&path), 3);
    assert_eq!(fs::read(&expected).unwrap(), b"another program's");
    fs::write(&expected, image(2)).unwrap();

    // With no place left, the error says why for every one that was tried.
    fs::write(&path, b"another program's").unwrap();
    let blocked = [folders[0].clone(), folders[0].join("below a file")];
    let error = file.rescue_to(&blocked, &image(4), later).unwrap_err();
    let error = error.to_string();
    assert!(error.contains(path.to_str().unwrap()), "{error}");
    for folder in &blocked {
        assert!(error.contains(folder.to_str().unwrap()), "{error}");
    }

    // Another session in the same second does not replace it.
    drop(file);
    let second = rig.open();
    assert!(second.rescue_to(&folders[1..], &image(3), at).is_err());
    assert_eq!(value(&expected), 2);
    assert!(!rig.pak().exists());
}

/// A pak whose last change no file has.
pub(crate) fn unsaved_pak(value: u8) -> fn64_runtime::ControllerPak {
    let mut pak = fn64_runtime::ControllerPak::from_raw_image(image(1).into()).unwrap();
    pak.raw_write_block(0x4000, &[value; fn64_runtime::pfs::PFS_BLOCK_SIZE])
        .unwrap();
    pak
}

/// The player is kept once, reads where the copy is, and loses nothing.
#[test]
fn quitting_with_an_unsaved_pak_puts_a_copy_beside_the_saves_folder() {
    let dir = tempfile::tempdir().unwrap();
    let saves = dir.path().join("saves");
    fs::create_dir(&saves).unwrap();
    let (file, _) = ControllerPakFile::open(&saves, SHA).unwrap();
    file.write_image_at(&image(1), millis(0)).unwrap();
    fn64_abi::attach_controller_pak(0, unsaved_pak(2));
    let aside = dir.path().join("aside");
    fs::rename(file.path(), &aside).unwrap();
    fs::write(file.path(), image(9)).unwrap();

    let board = SaveStateBoard::default();
    let mut watch = FlushWatch::default();
    assert!(
        !watch.before_quit(&file, &board, &Read::default()),
        "nobody was told before, not even that it does not save"
    );
    assert!(!board.has_warning(Warning::PakNotSaving));
    let copies: Vec<PathBuf> = fs::read_dir(dir.path().join("recovered"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [copy] = &copies[..] else {
        panic!("one copy: {copies:?}");
    };
    assert_eq!(fs::read(copy).unwrap()[0x4000], 2);
    let told = board.snapshot().warnings[&Warning::PakRescued].clone();
    assert!(told.contains(copy.to_str().unwrap()), "{told}");
    assert_eq!(value(file.path()), 9, "the other program's file stays");
    let error = file.flush_or_rescue().unwrap_err();
    assert!(error.contains(copy.to_str().unwrap()), "{error}");

    // The game went on and saved again, and the player had moved the copy.
    fn64_abi::attach_controller_pak(0, unsaved_pak(3));
    let moved = dir.path().join("moved");
    fs::rename(copy, &moved).unwrap();
    let error = file.flush_or_rescue().unwrap_err();
    assert!(error.contains(copy.to_str().unwrap()), "{error}");
    assert_eq!(fs::read(copy).unwrap()[0x4000], 3);
    assert_eq!(fs::read(&moved).unwrap()[0x4000], 2);

    let read = Read::all_of(&board);
    assert!(watch.before_quit(&file, &board, &read), "the player knows");

    // The file is back when the player quits, and is tried once more.
    fs::rename(&aside, file.path()).unwrap();
    assert!(watch.before_quit(&file, &board, &read));
    assert!(board.snapshot().warnings.is_empty());
    assert_eq!(board.take_notice().expect("notice").text, SAVING_AGAIN);
    assert_eq!(fs::read(file.path()).unwrap()[0x4000], 3);
    file.flush_or_rescue().unwrap();

    fn64_abi::attach_controller_pak(0, unsaved_pak(4));
    fs::write(file.path(), image(9)).unwrap();
    let read = Read::all_of(&board);
    assert!(!watch.before_quit(&file, &board, &read), "new trouble");
}

/// The player read where the copy is, and now there cannot be one.
#[cfg(unix)]
#[test]
fn a_copy_that_can_no_longer_be_made_is_asked_about_again() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let saves = dir.path().join("saves");
    fs::create_dir(&saves).unwrap();
    let (mut file, _) = ControllerPakFile::open(&saves, SHA).unwrap();
    file.recovery[1] = dir.path().join("no such folder").join("copies");
    file.write_image_at(&image(1), millis(0)).unwrap();
    fn64_abi::attach_controller_pak(0, unsaved_pak(2));
    fs::write(file.path(), image(9)).unwrap();

    let board = SaveStateBoard::default();
    let mut watch = FlushWatch::default();
    assert!(!watch.before_quit(&file, &board, &Read::default()));
    let read = Read::all_of(&board);
    let recovered = dir.path().join("recovered");
    fn64_abi::attach_controller_pak(0, unsaved_pak(3));
    let mode = |mode| fs::set_permissions(&recovered, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    let leaves = watch.before_quit(&file, &board, &read);
    mode(0o700);
    let told = board.snapshot().warnings[&Warning::PakRescued].clone();
    assert!(told.contains("couldn't put a copy anywhere"), "{told}");
    assert!(!leaves, "nobody has read that");
}

/// Nothing at the path of the last copy can hold up the player who quits.
#[cfg(unix)]
#[test]
fn a_recovery_copy_replaced_by_something_odd_is_left_and_never_waited_for() {
    fn pipe(path: &Path) {
        let made = std::process::Command::new("mkfifo").arg(path).status();
        assert!(made.unwrap().success());
    }
    fn link(to: &Path, path: &Path) {
        std::os::unix::fs::symlink(to, path).unwrap();
    }
    let odd: [(&str, fn(&Path)); 5] = [
        ("a pipe", pipe),
        ("a link to a pipe", |path| {
            pipe(&path.with_extension("pipe"));
            link(&path.with_extension("pipe"), path);
        }),
        ("a link to a file without an end", |path| {
            link(Path::new("/dev/zero"), path);
        }),
        ("a folder", |path| fs::create_dir(path).unwrap()),
        ("a pipe in place of its folder", |path| {
            let folder = path.parent().unwrap();
            fs::remove_dir(folder).unwrap();
            pipe(folder);
        }),
    ];
    let (done, finished) = std::sync::mpsc::channel();
    // Not joined, so that a copy that waits fails this test instead of hanging it.
    std::thread::spawn(move || {
        for (what, make) in odd {
            let rig = Rig::new();
            let file = rig.open();
            let folders = [rig.0.path().join("one"), rig.0.path().join("two")];
            let at = |second| UNIX_EPOCH + std::time::Duration::from_secs(second);
            let first = file.rescue_to(&folders, &image(1), at(1_000)).unwrap();
            fs::remove_file(&first).unwrap();
            make(&first);
            let kind = || {
                fs::symlink_metadata(&first)
                    .ok()
                    .map(|there| there.file_type())
            };
            let before = kind();
            for (second, pak) in [(1_001, 1), (1_002, 2)] {
                let path = file.rescue_to(&folders, &image(pak), at(second)).unwrap();
                assert_ne!(path, first, "{what}");
                assert_eq!(value(&path), pak, "{what}");
            }
            assert_eq!(kind(), before, "{what}");
        }
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("every copy is made without waiting");
}

/// Past the size limit, fn64 cannot tell what it would replace or drop.
#[test]
fn a_copy_over_the_size_limit_is_left_alone() {
    let rig = Rig::new();
    let file = rig.open();
    file.write_image_at(&image(1), millis(0)).unwrap();
    let copies = Copies::open(&file.file, &file.copies, Staged::read).unwrap();
    let mut large = vec![7; fn64_boot_harness::pinned_dir::MAX_FILE_BYTES + 2];
    let mut write = |name: &str, last| {
        *large.last_mut().unwrap() = last;
        let path = rig.copies().join(name);
        fs::write(&path, &large).unwrap();
        (path, large.clone())
    };
    // The two session copies differ only past the limit.
    let theirs = [
        write(BEFORE_LAST_SAVE, 1),
        write(&session_name(8), 2),
        write(&session_name(9), 3),
    ];
    assert!(copies.keep_before_save(&image(2)).is_err());
    assert!(copies.prune().is_err());
    for (path, bytes) in theirs {
        assert!(fs::read(&path).unwrap() == bytes, "{}", path.display());
    }
}

fn capitals_are_the_same(rig: &Rig) -> bool {
    let name = format!("{SHA}.p1.mpk").to_uppercase();
    rig.0.path().join(name).exists()
}

/// Another program, such as one that syncs a folder, puts a file or a new
/// version there once fn64's own is written but has no name yet.
#[test]
fn a_copy_another_program_changes_during_the_write_stays() {
    thread_local! {
        static MEANWHILE: Cell<Option<PathBuf>> = const { Cell::new(None) };
    }
    let meanwhile: ReadBack = |staged| {
        if let Some(path) = MEANWHILE.take() {
            fs::write(path, image(200)).unwrap();
        }
        staged.read()
    };
    for name in [BEFORE_LAST_SAVE, BEFORE_LAST_SAVE_EARLIER_SESSION] {
        for older in [None, Some(40)] {
            for their_name in [name.to_owned(), name.to_uppercase()] {
                let rig = Rig::new();
                let file = rig.open();
                file.write_image_at(&image(1), millis(0)).unwrap();
                let path = rig.copies().join(name);
                let theirs = rig.copies().join(&their_name);
                let _ = fs::remove_file(&path);
                if let Some(older) = older {
                    fs::write(&path, image(older)).unwrap();
                }
                let one_name = their_name == name || capitals_are_the_same(&rig);
                let copies = Copies::open(&file.file, &file.copies, meanwhile).unwrap();
                MEANWHILE.set(Some(theirs.clone()));
                let published = copies.publish(&image(2), name);
                let case = format!("{their_name}, older {older:?}: {published:?}");
                assert_eq!(published.is_err(), one_name, "{case}");
                assert_eq!(value(&theirs), 200, "{case}");
                if !one_name {
                    assert_eq!(value(&path), 2, "{case}");
                }
                assert!(
                    PinnedDir::open(&rig.copies())
                        .unwrap()
                        .names()
                        .unwrap()
                        .iter()
                        .all(|name| !name.to_str().unwrap().ends_with(".tmp")),
                    "{case}"
                );
            }
        }
    }
}

/// The player's own files can have a copy's name in capitals. Where that is the
/// same name to the disk, they stay all the same.
#[test]
fn a_file_with_a_copys_name_in_capitals_is_never_replaced() {
    for name in [
        session_name(1).as_str(),
        BEFORE_LAST_SAVE,
        BEFORE_LAST_SAVE_EARLIER_SESSION,
    ] {
        let rig = Rig::new();
        rig.play(&[1]);
        fs::remove_dir_all(rig.copies()).unwrap();
        fs::create_dir(rig.copies()).unwrap();
        let theirs = rig.copies().join(name.to_uppercase());
        fs::write(&theirs, image(200)).unwrap();
        let in_the_way = rig.copies().join(name).exists() && name != session_name(1);
        for value in [2, 3] {
            let file = rig.open();
            let stored = file.write_image_at(&image(value), millis(0));
            // The earlier session's copy is first needed by the second session.
            let refused = in_the_way && (name == BEFORE_LAST_SAVE || value == 3);
            assert_eq!(stored.is_err(), refused, "{name} {value}: {stored:?}");
        }
        assert_eq!(value(&theirs), 200, "{name}");
        let listed = PinnedDir::open(&rig.copies()).unwrap().names().unwrap();
        assert!(
            listed.contains(&OsString::from(name.to_uppercase())),
            "{listed:?}"
        );
        // Even when it already holds what the copy would.
        let file = rig.open();
        let copies = Copies::open(&file.file, &file.copies, Staged::read).unwrap();
        let published = copies.publish(&image(200), name);
        let case = format!("{name}: {published:?}");
        assert_eq!(published.is_err(), capitals_are_the_same(&rig), "{case}");
    }
}

/// Interleaving: A has read the pak and is about to copy it. A's lock file is
/// replaced, and B, in the same folder, saves twice and stops in the middle of
/// the second save. Then A goes on, with an image older than B's copies.
#[test]
fn a_session_that_lost_its_lock_changes_no_copy() {
    let rig = Rig::new();
    let a = rig.open();
    a.write_image_at(&image(1), millis(0)).unwrap();
    let read = a.read_image().unwrap().unwrap();
    let copies = Copies::open(&a.file, &a.copies, Staged::read).unwrap();

    fs::remove_file(rig.0.path().join(format!("{SHA}.p1.mpk.lock"))).unwrap();
    let b = rig.open();
    b.write_image_at(&image(50), millis(0)).unwrap();
    b.write_image_at(&image(51), millis(10_000)).unwrap();
    let unfinished = rig.copies().join(format!(".{BEFORE_LAST_SAVE}.1.0.tmp"));
    fs::write(&unfinished, b"half").unwrap();
    let sessions = rig.sessions();

    assert!(copies.keep_before_save(&read).is_err());
    assert!(copies.keep_session_start(&read).is_err());
    assert!(copies.add_session_copy(&read, 0).is_err());
    assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(50));
    assert_eq!(rig.sessions(), sessions);
    assert!(unfinished.exists(), "B may still be writing it");
    assert_eq!(rig.on_disk(), 51);
}

/// The same, with a copy that the cleanup would drop.
#[test]
fn a_session_that_lost_its_lock_removes_no_copy() {
    let rig = Rig::new();
    let a = rig.open();
    a.write_image_at(&image(1), millis(0)).unwrap();
    let twin = rig.copies().join(session_name(2));
    fs::copy(rig.copies().join(session_name(1)), &twin).unwrap();
    let copies = Copies::open(&a.file, &a.copies, Staged::read).unwrap();
    fs::remove_file(rig.0.path().join(format!("{SHA}.p1.mpk.lock"))).unwrap();
    let _b = rig.open();
    assert!(copies.prune().is_err());
    assert_eq!(rig.sessions().len(), 2);
}

/// Every one of these is a file this session did not open.
#[test]
fn a_pak_another_program_touched_is_left_alone() {
    type Change = fn(&Rig);
    let changes: [(&str, Change, Option<u8>); 2] = [
        (
            "changed",
            |rig| fs::write(rig.pak(), image(91)).unwrap(),
            Some(91),
        ),
        ("gone", |rig| fs::remove_file(rig.pak()).unwrap(), None),
    ];
    for written_before in [false, true] {
        for (name, change, left) in changes {
            let rig = Rig::new();
            rig.play(&[1]);
            let file = rig.open();
            if written_before {
                file.write_image_at(&image(2), millis(0)).unwrap();
            }
            change(&rig);
            for at in [16, 5_000] {
                assert!(
                    file.write_image_at(&image(3), millis(at)).is_err(),
                    "{name}"
                );
                assert!(file.read_image().is_err(), "{name}");
                let on_disk = rig.pak().exists().then(|| rig.on_disk());
                assert_eq!(on_disk, left, "{name}");
            }
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    const QUIT_DIR: &str = "PAK_QUIT_TEST_DIR";
    const QUIT_HOW: &str = "PAK_QUIT_TEST_HOW";

    /// Not a test of its own: a process that quits with an unsaved pak, for
    /// [`a_log_that_blocks_does_not_cost_the_recovery_copy`].
    #[test]
    #[ignore = "started by a_log_that_blocks_does_not_cost_the_recovery_copy"]
    fn quits_with_an_unsaved_pak() {
        let Some(dir) = std::env::var_os(QUIT_DIR).map(PathBuf::from) else {
            return;
        };
        let how = std::env::var(QUIT_HOW).unwrap();
        let (file, _) = ControllerPakFile::open(&dir.join("saves"), SHA).unwrap();
        fs::write(file.path(), b"another program's").unwrap();
        if how == "second copy" {
            fn64_abi::attach_controller_pak(0, unsaved_pak(9));
            file.flush_or_rescue().unwrap_err();
            for copy in fs::read_dir(dir.join("recovered")).unwrap() {
                fs::write(copy.unwrap().path(), b"another program's").unwrap();
            }
        }
        fn64_abi::attach_controller_pak(0, unsaved_pak(2));
        if how == "session end" {
            let error = file.flush_or_rescue().unwrap_err();
            eprintln!("{error}");
        } else {
            FlushWatch::default().before_quit(
                &file,
                &SaveStateBoard::default(),
                &Read::default(),
            );
        }
        fs::write(dir.join("done"), b"").unwrap();
    }

    fn set_nonblocking(pipe: &std::io::PipeWriter, on: bool) {
        use std::os::fd::AsRawFd as _;
        let flags = if on { libc::O_NONBLOCK } else { 0 };
        // SAFETY: the descriptor is open for as long as `pipe` is borrowed, and
        // F_SETFL takes an integer.
        let set = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags) };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    /// Nobody reads the log and it is full, so the first line of it blocks.
    #[test]
    fn a_log_that_blocks_does_not_cost_the_recovery_copy() {
        use std::io::{Read as _, Write as _};
        for (how, blocked) in [
            ("quit", false),
            ("quit", true),
            ("second copy", false),
            ("session end", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let [recovered, temporary] =
                ["recovered", "temporary"].map(|name| dir.path().join(name));
            for folder in [&dir.path().join("saves"), &temporary] {
                fs::create_dir(folder).unwrap();
            }
            if blocked {
                fs::write(&recovered, b"in the way").unwrap();
            }
            let (mut log, mut end) = std::io::pipe().unwrap();
            set_nonblocking(&end, true);
            // The single bytes leave no room for even the shortest line.
            for size in [4096, 1] {
                while end.write(&vec![b'.'; size]).is_ok() {}
            }
            set_nonblocking(&end, false);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--ignored", "--nocapture"])
                .arg("controller_pak::tests::unix::quits_with_an_unsaved_pak")
                .env(QUIT_DIR, dir.path())
                .env(QUIT_HOW, how)
                .env("TMPDIR", &temporary)
                .stdout(std::process::Stdio::null())
                .stderr(end)
                .spawn()
                .unwrap();

            let case = format!("{how}, first folder blocked: {blocked}");
            let copied = || {
                let below = fs::read_dir(&temporary).unwrap();
                let folders = below.map(|entry| entry.unwrap().path());
                folders
                    .chain([recovered.clone()])
                    .filter_map(|folder| fs::read_dir(folder).ok())
                    .flatten()
                    .map(|copy| copy.unwrap().path())
                    // Not one that is still being written.
                    .filter(|copy| copy.extension() == Some(OsStr::new("mpk")))
                    .filter_map(|copy| fs::read(copy).ok())
                    .any(|bytes| bytes == unsaved_pak(2).raw_image())
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !copied() {
                assert!(std::time::Instant::now() < deadline, "no copy: {case}");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            // It cannot get past the log until somebody reads that.
            assert!(!dir.path().join("done").exists(), "{case}");
            assert!(child.try_wait().unwrap().is_none(), "{case}");
            let mut text = String::new();
            log.read_to_string(&mut text).unwrap();
            assert!(child.wait().unwrap().success(), "{case}");
            assert!(text.contains(".p1.mpk"), "{case}: {text}");
            assert!(dir.path().join("done").exists(), "{case}");
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_file_with_the_same_bytes_put_in_its_place_is_another_file() {
        let rig = Rig::new();
        rig.play(&[1]);
        let file = rig.open();
        let first = rig.0.path().join("first");
        fs::rename(rig.pak(), &first).unwrap();
        fs::write(rig.pak(), image(1)).unwrap();
        assert!(file.write_image_at(&image(2), millis(0)).is_err());
        assert_eq!(rig.on_disk(), 1);
        // The player puts the file back.
        fs::rename(&first, rig.pak()).unwrap();
        file.write_image_at(&image(2), millis(16)).unwrap();
        assert_eq!(rig.on_disk(), 2);
    }

    /// The first session's lock is in the folder that was moved aside, so it
    /// says nothing about the one that took its place.
    #[test]
    fn a_session_whose_folder_was_replaced_never_writes_to_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let saves = dir.path().join("saves");
        fs::create_dir(&saves).unwrap();
        let (first, _) = ControllerPakFile::open(&saves, SHA).unwrap();
        first.write_image_at(&image(10), millis(0)).unwrap();
        fs::rename(&saves, dir.path().join("aside")).unwrap();
        assert!(first.write_image_at(&image(11), millis(8)).is_err());
        assert!(!saves.exists(), "a missing folder is not made again");

        let error = ControllerPakFile::open(&saves, SHA).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!saves.exists(), "nor by opening the pak");

        fs::create_dir(&saves).unwrap();
        let (second, _) = ControllerPakFile::open(&saves, SHA).unwrap();
        second.write_image_at(&image(92), millis(0)).unwrap();
        for at in [16, 9_000] {
            assert!(first.write_image_at(&image(11), millis(at)).is_err());
        }
        assert_eq!(value(second.path()), 92);
        second.write_image_at(&image(93), millis(16)).unwrap();
    }

    #[test]
    fn a_read_only_pak_is_refused_and_other_permissions_stay() {
        let rig = Rig::new();
        rig.play(&[1]);
        set_mode(&rig.pak(), 0o600);
        let file = rig.open();
        file.write_image_at(&image(2), millis(0)).unwrap();
        assert_eq!(mode(&rig.pak()), 0o600);

        set_mode(&rig.pak(), 0o444);
        let error = file.write_image_at(&image(3), millis(16)).unwrap_err();
        assert!(error.to_string().contains("read-only"), "{error}");
        drop(file);
        let error = open_released(rig.0.path(), SHA).err().unwrap();
        assert!(error.to_string().contains("read-only"), "{error}");
        assert_eq!((rig.on_disk(), mode(&rig.pak())), (2, 0o444));
    }

    /// A rename over one of two names would split them.
    #[test]
    fn a_hard_linked_pak_is_refused() {
        let rig = Rig::new();
        rig.play(&[1]);
        let other = rig.0.path().join("synced.mpk");
        let file = rig.open();
        fs::hard_link(rig.pak(), &other).unwrap();
        let error = file.write_image_at(&image(2), millis(0)).unwrap_err();
        assert!(error.to_string().contains("hard link"), "{error}");
        drop(file);
        let error = open_released(rig.0.path(), SHA).err().unwrap();
        assert!(error.to_string().contains("hard link"), "{error}");
        assert_eq!((rig.on_disk(), value(&other)), (1, 1));
        fs::remove_file(&other).unwrap();
        rig.play(&[2]);
        assert_eq!(rig.on_disk(), 2);
    }

    #[test]
    fn a_link_is_never_followed() {
        let rig = Rig::new();
        let other = rig.0.path().join("other.mpk");
        fs::write(&other, image(7)).unwrap();
        for target in [other.clone(), rig.0.path().join("unplugged/pak.mpk")] {
            symlink(target, rig.pak()).unwrap();
            let error = open_released(rig.0.path(), SHA).err().unwrap();
            assert!(error.to_string().contains("a link"), "{error}");
            assert!(rig.pak().is_symlink());
            fs::remove_file(rig.pak()).unwrap();
        }
        assert_eq!(value(&other), 7);

        // The copies: their folder, then one of them.
        rig.play(&[1]);
        let aside = rig.0.path().join("aside");
        fs::rename(rig.copies(), &aside).unwrap();
        symlink(&aside, rig.copies()).unwrap();
        let file = rig.open();
        assert!(file.write_image_at(&image(2), millis(0)).is_err());
        fs::remove_file(rig.copies()).unwrap();
        fs::rename(&aside, rig.copies()).unwrap();
        let before = rig.copies().join(BEFORE_LAST_SAVE);
        fs::remove_file(&before).unwrap();
        symlink(&other, &before).unwrap();
        assert!(file.write_image_at(&image(2), millis(16)).is_err());
        assert_eq!((rig.on_disk(), value(&other)), (1, 7));
    }

    /// Changes keep coming while the disk refuses them, so the save is not over
    /// and the pak from before it stays the copy, wherever the disk fails.
    #[test]
    fn a_failing_disk_does_not_end_a_save() {
        for (stored, failed) in [(1, 1), (1, 3), (3, 1), (3, 200)] {
            let rig = Rig::new();
            rig.play(&[1]);
            let file = rig.open();
            file.write_image_at(&image(2), millis(0)).unwrap();
            let mut at = 5_000;
            for step in 0..stored {
                file.write_image_at(&image(20 + step), millis(at)).unwrap();
                at += 1_000;
            }
            set_mode(&rig.pak(), 0o444);
            for _ in 0..failed {
                assert!(file.write_image_at(&image(30), millis(at)).is_err());
                at += 1_000;
            }
            set_mode(&rig.pak(), 0o644);
            file.write_image_at(&image(31), millis(at)).unwrap();
            assert_eq!(rig.on_disk(), 31);
            assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(2), "{stored}, {failed}");
            // Quiet at last: what the save left is the next copy.
            file.write_image_at(&image(40), millis(at + 2_000)).unwrap();
            assert_eq!(rig.copy(BEFORE_LAST_SAVE), Some(31));
        }
    }
}

const STEP: &str = "FN64_TEST_NEW_PROFILE_STEP";
const ROOT: &str = "FN64_TEST_NEW_PROFILE_ROOT";
const NOTE: fn64_runtime::PfsKey = fn64_runtime::PfsKey {
    company_code: 0x1234,
    game_code: 0x5a5a_5a5a,
    game_name: [7; 16],
    ext_name: [0; 4],
};
const PICKED_IN_THE_APP: bool = true;
const STARTED_BY_HAND: bool = false;

/// One process of `a_new_profile_keeps_a_note_for_the_next_session`, through
/// the functions the app and a game start with.
fn new_profile_step(step: &str, root: &Path) {
    let note_bytes: Vec<u8> = (0..512u32).map(|at| (at * 7 + 3) as u8).collect();
    let knobs = |players_game| crate::cli::Knobs {
        profile_dir: Some(root.into()),
        players_game,
        ..Default::default()
    };
    let start = |players_game| {
        let knobs = knobs(players_game);
        let paths = knobs.profile_paths();
        let saves = paths.saves_dir_at_game_start(&knobs, false);
        at_game_start(true, false, saves, SHA, false).unwrap()
    };
    let save = |players_game| {
        let StartingPak { file, pak, warning } = start(players_game);
        assert_eq!(warning, None);
        let (file, mut pak) = (file.unwrap(), pak.unwrap());
        assert!(pak.find(NOTE).is_err());
        let note = pak.allocate(NOTE, note_bytes.len()).unwrap();
        pak.write(note, 0, &note_bytes).unwrap();
        fn64_abi::attach_controller_pak(0, pak);
        file.flush_port_one().unwrap();
    };
    let load = |players_game| {
        let StartingPak { file, pak, warning } = start(players_game);
        assert!(file.is_some() && warning.is_none());
        let pak = pak.unwrap();
        let note = pak.find(NOTE).unwrap();
        let mut read = vec![0; pak.state(note).unwrap().file_size as usize];
        pak.read(note, 0, &mut read).unwrap();
        assert_eq!(read, note_bytes);
    };
    match step {
        "picked, without the folder" => {
            let StartingPak { file, pak, warning } = start(PICKED_IN_THE_APP);
            assert!(file.is_none() && pak.is_none());
            assert_eq!(
                warning,
                Some("Playing without a Controller Pak: fn64 can't find your saves folder.")
            );
            let saves = root.join("saves");
            assert!(at_game_start(true, false, &saves, SHA, true).is_err());
            let by_hand = knobs(STARTED_BY_HAND);
            by_hand
                .profile_paths()
                .saves_dir_at_game_start(&by_hand, true);
        }
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        "home window" => {
            let paths = crate::rom_drop::open_profile(&knobs(STARTED_BY_HAND));
            assert_eq!(paths.saves_dir(), root.join("saves"));
        }
        "picked, save" => save(PICKED_IN_THE_APP),
        "picked, load" => load(PICKED_IN_THE_APP),
        "by hand, save" => save(STARTED_BY_HAND),
        "by hand, load" => load(STARTED_BY_HAND),
        other => panic!("unknown step {other}"),
    }
}

#[test]
fn a_new_profile_keeps_a_note_for_the_next_session() {
    if let (Ok(step), Some(root)) = (std::env::var(STEP), std::env::var_os(ROOT)) {
        new_profile_step(&step, Path::new(&root));
        println!("finished step: {step}");
        return;
    }
    let _forks = crate::hold_test_forks();
    let outside = tempfile::tempdir().unwrap();
    let session = |step: &str, root: &Path| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "controller_pak::tests::a_new_profile_keeps_a_note_for_the_next_session",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(STEP, step)
            .env(ROOT, root)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && said.contains(&format!("finished step: {step}")),
            "{step}: {said}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let saves_then_loads = |start: &str, root: &Path| {
        session(&format!("{start}, save"), root);
        let pak = root.join("saves").join(format!("{SHA}.p1.mpk"));
        let saved = fs::read(&pak).unwrap();
        session(&format!("{start}, load"), root);
        assert_eq!(fs::read(&pak).unwrap(), saved, "loading changed the pak");
    };

    let app = outside.path().join("never made").join("app");
    session("picked, without the folder", &app);
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    {
        session("home window", &app);
        saves_then_loads("picked", &app);
    }
    saves_then_loads("by hand", &outside.path().join("nor this").join("by hand"));
}

#[test]
fn a_capture_gets_a_blank_pak_and_a_pak_turned_off_is_none() {
    let rig = Rig::new();
    fs::write(rig.pak(), image(9)).unwrap();
    let start =
        |enabled, capture| at_game_start(enabled, capture, rig.0.path(), SHA, false).unwrap();
    let capture = start(true, true);
    assert!(capture.file.is_none() && capture.warning.is_none());
    assert_eq!(
        capture.pak.unwrap().raw_image(),
        fn64_runtime::ControllerPak::new().raw_image()
    );
    for capture in [false, true] {
        let off = start(false, capture);
        assert!(off.file.is_none() && off.pak.is_none() && off.warning.is_none());
    }
    assert_eq!(fs::read(rig.pak()).unwrap(), image(9));
}
