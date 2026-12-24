//! A script's `start`: what the cartridge save and the Controller Pak hold at power-on.
//!
//! Files are the app's own `.sav` and `.mpk` contents, with no format around them. Each is read
//! once, checked and played from memory, so a run never writes to one and every run of a game
//! starts from the same bytes. `field_scripts.py` makes the same checks before anything is captured;
//! `start-cases.json` holds both to one table of accepted and refused forms.

use super::{is_digest, read_bounded, Rejection, Source};
use crate::save_manifest::{sha256_hex, Object};
use fn64_runtime::{ControllerPak, InMemorySaveStorage, SaveStorage, SaveType};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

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
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSaveType => f.write_str("a file needs a save_type other than neutral"),
            Self::Size { found, needed } => write!(f, "{found} bytes, but the device has {needed}"),
            Self::Digest { found } => write!(f, "its SHA-256 is {found}, not the table's"),
            Self::Blank => f.write_str("the file is a blank device; the table must say \"blank\""),
            Self::Banks => f.write_str("its ID block declares another size"),
        }
    }
}

/// Every key is required, so a table cannot leave out what a run started with.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    save_type: Device,
    save: Save,
    controller_pak: Pak,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", rename_all = "lowercase")]
enum Device {
    /// The boot's own choice, as without `--save-type`.
    Neutral,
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
            "sram" => Self::Sram,
            "eeprom4k" => Self::Eeprom4k,
            "eeprom16k" => Self::Eeprom16k,
            "flash" => Self::Flash,
            _ => return Err("unknown save_type"),
        })
    }
}

impl Device {
    /// `None` leaves the choice to the boot.
    fn save_type(self) -> Option<SaveType> {
        match self {
            Self::Neutral => None,
            Self::Sram => Some(SaveType::SramBanked),
            Self::Eeprom4k => Some(SaveType::Eeprom4k),
            Self::Eeprom16k => Some(SaveType::Eeprom16k),
            Self::Flash => Some(SaveType::FlashRam),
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
enum Pak {
    None,
    Blank,
    File(File),
}

impl TryFrom<WordOrFile> for Pak {
    type Error = &'static str;

    fn try_from(value: WordOrFile) -> Result<Self, Self::Error> {
        match value {
            WordOrFile::File(Object(file)) => Ok(Self::File(file)),
            WordOrFile::Word(word) => match word.as_str() {
                "none" => Ok(Self::None),
                "blank" => Ok(Self::Blank),
                _ => Err("unknown controller_pak"),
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

/// What the run record says each device held. It never leaves one out, so "no pak" is written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Held {
    None,
    Blank,
    Sha256(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Record {
    save_type: Device,
    save: Held,
    controller_pak: Held,
}

impl Record {
    /// Does the run start with anything a game wrote earlier? Such a pass is counted apart.
    pub fn starts_from_save(&self) -> bool {
        [&self.save, &self.controller_pak].into_iter().any(|held| matches!(held, Held::Sha256(_)))
    }
}

/// The checked contents, in memory.
pub struct Loaded {
    pub record: Record,
    /// `None` leaves the choice to the boot.
    pub save_type: Option<SaveType>,
    save: Option<Vec<u8>>,
    pub controller_pak: Option<ControllerPak>,
}

impl Loaded {
    /// The cartridge save for the device the boot opens.
    pub fn storage(&self, device: SaveType) -> InMemorySaveStorage {
        assert!(self.save_type.is_none_or(|named| named == device), "the boot opened a {device:?}");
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
            (Save::File(_), Device::Neutral) => return Err(Rejection::Start(save, Problem::NoSaveType)),
            (Save::File(file), _) => file.check(save)?,
        };
        let controller_pak = match &self.controller_pak {
            Pak::None => Held::None,
            Pak::Blank => Held::Blank,
            Pak::File(file) => file.check(pak)?,
        };
        Ok(Record { save_type: self.save_type, save, controller_pak })
    }

    pub fn load(&self, rom: &str) -> Result<Loaded, Rejection> {
        let record = self.check(rom)?;
        let save_type = self.save_type.save_type();
        let save = match (&self.save, save_type) {
            (Save::File(file), Some(device)) => {
                let source = Source::save(rom);
                let bytes = file.read(&source, device.byte_len())?;
                if bytes.iter().all(|&b| b == 0xff) {
                    return Err(Rejection::Start(source, Problem::Blank));
                }
                Some(bytes)
            }
            _ => None,
        };
        let controller_pak = match &self.controller_pak {
            Pak::None => None,
            Pak::Blank => Some(ControllerPak::new()),
            Pak::File(file) => {
                let source = Source::pak(rom);
                let bytes = file.read(&source, SaveType::ControllerPak.byte_len())?;
                if bytes[..] == *ControllerPak::new().raw_image() {
                    return Err(Rejection::Start(source, Problem::Blank));
                }
                let pak = ControllerPak::from_raw_image(bytes.into_boxed_slice());
                Some(pak.map_err(|_| Rejection::Start(source, Problem::Banks))?)
            }
        };
        Ok(Loaded { record, save_type, save, controller_pak })
    }
}

#[cfg(test)]
mod tests;
