//! A script's `start`: what the cartridge save holds and what is in controller port 1 at power-on.
//!
//! Files are the app's own `.sav` and `.mpk` contents, with no format around them. Each is read
//! once, checked and played from memory, so a run never writes to one and every run of a game
//! starts from the same bytes. `field_scripts.py` makes the same checks before anything is captured;
//! `start-cases.json` holds both to one table of accepted and refused forms.

use super::{is_digest, read_bounded, Rejection, Source};
use crate::power_on::Held;
use crate::save_manifest::{sha256_hex, Object};
use fn64_runtime::{ControllerPak, InMemorySaveStorage, SaveStorage, SaveType};
use fn64_session::headless::SaveTypeChoice;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Why a file cannot be what the device holds.
#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    /// The boot would choose the device, so nothing says what size the file must have.
    NoSaveType,
    Size { found: usize, needed: usize },
    Digest { found: String },
    /// `"blank"` says so. One state with two names could be counted as either.
    Blank,
    /// Its ID block declares another number of banks.
    Banks,
    /// The run writes to it.
    Output,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSaveType => f.write_str("a file needs a save_type other than neutral or none"),
            Self::Size { found, needed } => write!(f, "{found} bytes, but the device has {needed}"),
            Self::Digest { found } => write!(f, "its SHA-256 is {found}, not the table's"),
            Self::Blank => f.write_str("the file is a blank device; the table must say \"blank\""),
            Self::Banks => f.write_str("its ID block declares another size"),
            Self::Output => f.write_str("the file is in the run's output directory, or is the same file as one there"),
        }
    }
}

/// Every key is required, so a table cannot leave out what a run started with.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    save_type: Device,
    save: Save,
    accessory: Accessory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", rename_all = "lowercase")]
enum Device {
    /// The boot's own choice, as without `--save-type`.
    Neutral,
    /// Explicitly no cartridge save chip.
    None,
    Sram,
    Eeprom4k,
    Eeprom16k,
    Flash,
}

impl TryFrom<String> for Device {
    type Error = &'static str;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        Ok(match name.as_str() {
            "neutral" => Self::Neutral,
            "none" => Self::None,
            "sram" => Self::Sram,
            "eeprom4k" => Self::Eeprom4k,
            "eeprom16k" => Self::Eeprom16k,
            "flash" => Self::Flash,
            _ => return Err("unknown save_type"),
        })
    }
}

impl Device {
    /// `Inferred` leaves the choice to the boot; `None` explicitly installs no save chip.
    fn save_type(self) -> SaveTypeChoice {
        match self {
            Self::Neutral => SaveTypeChoice::Inferred,
            Self::None => SaveTypeChoice::None,
            Self::Sram => SaveTypeChoice::Device(SaveType::SramBanked),
            Self::Eeprom4k => SaveTypeChoice::Device(SaveType::Eeprom4k),
            Self::Eeprom16k => SaveTypeChoice::Device(SaveType::Eeprom16k),
            Self::Flash => SaveTypeChoice::Device(SaveType::FlashRam),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: PathBuf,
    sha256: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WordOrFile {
    Word(String),
    File(Object<File>),
}

#[derive(Deserialize)]
#[serde(try_from = "WordOrFile")]
enum Save {
    Blank,
    File(File),
}

impl TryFrom<WordOrFile> for Save {
    type Error = &'static str;

    fn try_from(value: WordOrFile) -> Result<Self, Self::Error> {
        match value {
            WordOrFile::File(Object(file)) => Ok(Self::File(file)),
            WordOrFile::Word(word) if word == "blank" => Ok(Self::Blank),
            WordOrFile::Word(_) => Err("unknown save"),
        }
    }
}

#[derive(Deserialize)]
#[serde(try_from = "WordOrFile")]
enum Accessory {
    None,
    Rumble,
    /// This and a file are a Controller Pak.
    Blank,
    File(File),
}

impl TryFrom<WordOrFile> for Accessory {
    type Error = &'static str;

    fn try_from(value: WordOrFile) -> Result<Self, Self::Error> {
        match value {
            WordOrFile::File(Object(file)) => Ok(Self::File(file)),
            WordOrFile::Word(word) => match word.as_str() {
                "none" => Ok(Self::None),
                "rumble" => Ok(Self::Rumble),
                "blank" => Ok(Self::Blank),
                _ => Err("unknown accessory"),
            },
        }
    }
}

impl File {
    fn check(&self, source: Source) -> Result<Held, Rejection> {
        if !self.path.is_absolute() || self.path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(Rejection::ScriptPath(source));
        }
        if !is_digest(&self.sha256) {
            return Err(Rejection::ScriptDigestForm(source));
        }
        Ok(Held::Sha256(self.sha256.clone()))
    }

    /// The digest is of the bytes returned, which are the ones the guest gets.
    fn read(&self, source: &Source, needed: usize) -> Result<Vec<u8>, Rejection> {
        let bytes = read_bounded(&self.path, source)?;
        let refuse = |problem| Err(Rejection::Start(source.clone(), problem));
        if bytes.len() != needed {
            return refuse(Problem::Size { found: bytes.len(), needed });
        }
        let found = sha256_hex(&bytes);
        if found != self.sha256 {
            return refuse(Problem::Digest { found });
        }
        Ok(bytes)
    }
}

/// `dir` is canonical. A file that is not there cannot be lost; loading it reports that.
fn is_in(file: &Path, dir: &Path) -> std::io::Result<bool> {
    let file = match file.canonicalize() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        found => found?,
    };
    if file.starts_with(dir) {
        return Ok(true);
    }
    for entry in dir.read_dir()? {
        // A link that leads nowhere is no name of the file.
        if entry?.path().canonicalize().is_ok_and(|there| same_file(&there, &file)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let id = |path: &Path| path.metadata().map(|found| (found.dev(), found.ino())).ok();
        id(a).is_some() && id(a) == id(b)
    }
    // Hard links are not found here.
    #[cfg(not(unix))]
    {
        a == b
    }
}

/// The `start` of a run record's `field_script`: the table's, with digests for files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Record {
    save_type: Device,
    pub save: Held,
    pub accessory: Held,
}

/// The checked contents, in memory.
pub struct Loaded {
    pub record: Record,
    /// `Inferred` leaves the choice to the boot; `None` forces no cartridge save chip.
    pub save_type: SaveTypeChoice,
    save: Option<Vec<u8>>,
    pub accessory: Option<Plugged>,
}

/// What goes into port 1, by the same calls as in the app.
pub enum Plugged {
    Rumble,
    Pak(ControllerPak),
}

impl Plugged {
    pub fn plug_in(self) {
        match self {
            Self::Rumble => {
                fn64_boot_harness::sync_pif_ports(0, 0b0001, 1, fn64_abi::set_controller_port_state);
            }
            Self::Pak(pak) => fn64_abi::attach_controller_pak(0, pak),
        }
    }
}

impl Loaded {
    /// The cartridge save for the device the boot opens.
    pub fn storage(&self, device: SaveType) -> InMemorySaveStorage {
        match self.save_type {
            SaveTypeChoice::Inferred => {}
            SaveTypeChoice::None => panic!("the boot opened a {device:?} for a save-free start"),
            SaveTypeChoice::Device(named) => {
                assert_eq!(named, device, "the boot opened a {device:?}");
            }
        }
        let mut storage = InMemorySaveStorage::for_device(device);
        if let Some(bytes) = &self.save {
            storage.write_from(0, bytes);
        }
        storage
    }
}

impl Start {
    /// Everything that needs no file. `rom` is the script's key.
    pub fn check(&self, rom: &str) -> Result<Record, Rejection> {
        let (save, pak) = (Source::save(rom), Source::pak(rom));
        let save = match (&self.save, self.save_type) {
            (Save::Blank, _) => Held::Blank,
            (Save::File(_), Device::Neutral | Device::None) => {
                return Err(Rejection::Start(save, Problem::NoSaveType));
            }
            (Save::File(file), _) => file.check(save)?,
        };
        let accessory = match &self.accessory {
            Accessory::None => Held::None,
            Accessory::Rumble => Held::Rumble,
            Accessory::Blank => Held::Blank,
            Accessory::File(file) => file.check(pak)?,
        };
        Ok(Record { save_type: self.save_type, save, accessory })
    }

    /// Refuse a file the run could write over: one in `out_dir`, or one that a name there leads to.
    pub fn check_apart_from(&self, out_dir: &Path, rom: &str) -> Result<(), Rejection> {
        let save = if let Save::File(file) = &self.save { Some((file, Source::save(rom))) } else { None };
        let pak = if let Accessory::File(file) = &self.accessory { Some((file, Source::pak(rom))) } else { None };
        let files: Vec<_> = save.into_iter().chain(pak).collect();
        if files.is_empty() {
            return Ok(());
        }
        let dir = match out_dir.canonicalize() {
            Ok(dir) => dir,
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(Rejection::Unreadable(Source::Output, e.kind())),
            // Making the missing directories can turn a path with `..` into one that is there already.
            Err(_) if out_dir.components().any(|part| part == Component::ParentDir) => {
                return Err(Rejection::OutputPath)
            }
            Err(_) => return Ok(()),
        };
        for (file, source) in files {
            if is_in(&file.path, &dir).map_err(|e| Rejection::Unreadable(source.clone(), e.kind()))? {
                return Err(Rejection::Start(source, Problem::Output));
            }
        }
        Ok(())
    }

    pub fn load(&self, rom: &str) -> Result<Loaded, Rejection> {
        let record = self.check(rom)?;
        let save_type = self.save_type.save_type();
        let save = match (&self.save, save_type) {
            (Save::File(file), SaveTypeChoice::Device(device)) => {
                let source = Source::save(rom);
                let bytes = file.read(&source, device.byte_len())?;
                if bytes.iter().all(|&b| b == 0xff) {
                    return Err(Rejection::Start(source, Problem::Blank));
                }
                Some(bytes)
            }
            _ => None,
        };
        let accessory = match &self.accessory {
            Accessory::None => None,
            Accessory::Rumble => Some(Plugged::Rumble),
            Accessory::Blank => Some(Plugged::Pak(ControllerPak::new())),
            Accessory::File(file) => {
                let source = Source::pak(rom);
                let bytes = file.read(&source, SaveType::ControllerPak.byte_len())?;
                if bytes[..] == *ControllerPak::new().raw_image() {
                    return Err(Rejection::Start(source, Problem::Blank));
                }
                let pak = ControllerPak::from_raw_image(bytes.into_boxed_slice());
                Some(Plugged::Pak(pak.map_err(|_| Rejection::Start(source, Problem::Banks))?))
            }
        };
        Ok(Loaded { record, save_type, save, accessory })
    }
}

#[cfg(test)]
mod tests;
