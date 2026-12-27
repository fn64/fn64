//! `--save-manifest`: declared cartridge save hardware, looked up by the normalized header's
//! exact `(code, region, revision)`.
//!
//! The manifest is private data written by `save_manifest.py`. A header it does not list keeps
//! the neutral profile. There is no lookup by code alone, because regions and revisions of one
//! code can carry different save chips.

use fn64_discover_core::banks::{discover_boot_bank, BootBankDiscovery, BOOT_BANK};
use fn64_discover_core::facts::{Fact, FactDb};
use fn64_discover_core::host_bindings::{
    discover_flash_host_bindings, discover_programmed_io_host_bindings, infer_cartridge_save_chip,
};
use fn64_discover_core::rom::NormalizedRom;
use fn64_runtime::{InMemorySaveStorage, SaveStorage as _, SaveType};
use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::path::Path;

pub const SCHEMA: &str = "fn64.stage-d.save-manifest.v1";

/// `(bytes[0x3b..0x3e], bytes[0x3e], bytes[0x3f])` of the normalized image.
pub type HeaderTuple = ([u8; 3], u8, u8);

#[derive(Debug, PartialEq, Eq)]
pub enum Rejection {
    Unreadable(String),
    Malformed(String),
    UnknownSchema(String),
    SourceDigest,
    Code { row: usize },
    ConflictingSaves { row: usize },
    DuplicateTuple { row: usize },
    UnsupportedCapacity { row: usize },
    Rom(String),
    ShortHeader { len: usize },
    SaveDirNotFresh,
    /// The cartridge is declared to have no save chip, which `SaveType` cannot express.
    ExplicitNone,
    /// A real part whose capacity no `SaveType` backing store has.
    UnmodeledCapacity { bytes: usize },
}

impl Rejection {
    /// 6: this cartridge's declared hardware cannot be modeled, a fact about the ROM that
    /// `stage_d.py` records. 7: the inputs are wrong.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::ExplicitNone | Self::UnmodeledCapacity { .. } => 6,
            _ => 7,
        }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(e) => write!(f, "unreadable: {e}"),
            Self::Malformed(e) => write!(f, "malformed: {e}"),
            Self::UnknownSchema(s) => write!(f, "unknown schema {s:?}, expected {SCHEMA:?}"),
            Self::SourceDigest => write!(f, "source_digest is not a lowercase SHA-256"),
            Self::Code { row } => write!(f, "row {row}: code is not 3 printable ASCII bytes"),
            Self::ConflictingSaves { row } => write!(f, "row {row}: must declare exactly one save"),
            Self::DuplicateTuple { row } => write!(f, "row {row}: (code, region, revision) already declared"),
            Self::UnsupportedCapacity { row } => write!(f, "row {row}: no such capacity for this device"),
            Self::Rom(e) => write!(f, "ROM: {e}"),
            Self::ShortHeader { len } => write!(f, "ROM: {len} bytes is shorter than its 0x40-byte header"),
            Self::SaveDirNotFresh => write!(f, "--save-dir must be new or empty with --save-manifest"),
            Self::ExplicitNone => write!(f, "declared to have no save device, which the save bus cannot express"),
            Self::UnmodeledCapacity { bytes } => write!(f, "no backing store of {bytes} bytes for the declared device"),
        }
    }
}

#[derive(Deserialize)]
struct SchemaProbe {
    schema: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(rename = "schema")]
    _schema: String,
    source_digest: String,
    rows: Vec<Object<Row>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    code: String,
    region: u8,
    revision: u8,
    saves: Vec<Object<SaveEntry>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveEntry {
    device: Device,
    bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
enum Device {
    None,
    Eeprom,
    Sram,
    Flash,
}

impl TryFrom<String> for Device {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        match name.as_str() {
            "none" => Ok(Self::None),
            "eeprom" => Ok(Self::Eeprom),
            "sram" => Ok(Self::Sram),
            "flash" => Ok(Self::Flash),
            _ => Err(format!("unknown device {name:?}")),
        }
    }
}

/// `T` from a JSON object only. A derived struct also reads a bare array of its fields, which
/// `save_manifest.py` refuses.
pub(crate) struct Object<T>(pub(crate) T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapOnly<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for MapOnly<T> {
            type Value = T;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map))
            }
        }
        deserializer.deserialize_map(MapOnly(PhantomData)).map(Self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Declaration {
    None,
    Save { ty: SaveType, bytes: usize },
}

impl Declaration {
    fn parse(entry: &SaveEntry) -> Option<Self> {
        let ty = match (entry.device, entry.bytes) {
            (Device::None, 0) => return Some(Self::None),
            (Device::Eeprom, 512) => SaveType::Eeprom4k,
            (Device::Eeprom, 2048) => SaveType::Eeprom16k,
            // 96 KiB is the banked part: a real declaration that `resolve` cannot admit yet.
            (Device::Sram, 0x8000 | 0x18000) => SaveType::SramBanked,
            (Device::Flash, 0x20000) => SaveType::FlashRam,
            _ => return None,
        };
        Some(Self::Save { ty, bytes: entry.bytes })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    Unresolved,
    Declared(SaveType),
}

#[derive(Debug)]
pub struct SaveManifest {
    source_digest: String,
    manifest_digest: String,
    rows: BTreeMap<HeaderTuple, Declaration>,
}

impl SaveManifest {
    pub fn parse(bytes: &[u8]) -> Result<Self, Rejection> {
        let malformed = |e: serde_json::Error| Rejection::Malformed(e.to_string());
        // The version decides which fields are known, so it is read first.
        let probe: SchemaProbe = serde_json::from_slice(bytes).map_err(malformed)?;
        if probe.schema != SCHEMA {
            return Err(Rejection::UnknownSchema(probe.schema));
        }
        let doc: Document = serde_json::from_slice(bytes).map_err(malformed)?;
        if doc.source_digest.len() != 64 || !doc.source_digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Rejection::SourceDigest);
        }
        let mut rows = BTreeMap::new();
        for (row, Object(entry)) in doc.rows.iter().enumerate() {
            let code: [u8; 3] = entry.code.as_bytes().try_into().map_err(|_| Rejection::Code { row })?;
            if !code.iter().all(u8::is_ascii_graphic) {
                return Err(Rejection::Code { row });
            }
            let [Object(save)] = entry.saves.as_slice() else { return Err(Rejection::ConflictingSaves { row }) };
            let declared = Declaration::parse(save).ok_or(Rejection::UnsupportedCapacity { row })?;
            if rows.insert((code, entry.region, entry.revision), declared).is_some() {
                return Err(Rejection::DuplicateTuple { row });
            }
        }
        Ok(Self { source_digest: doc.source_digest, manifest_digest: sha256_hex(bytes), rows })
    }

    pub fn resolve(&self, header: HeaderTuple) -> Result<Resolution, Rejection> {
        match self.rows.get(&header) {
            None => Ok(Resolution::Unresolved),
            Some(Declaration::None) => Err(Rejection::ExplicitNone),
            Some(&Declaration::Save { ty, bytes }) => {
                if InMemorySaveStorage::for_device(ty).len() != bytes {
                    return Err(Rejection::UnmodeledCapacity { bytes });
                }
                Ok(Resolution::Declared(ty))
            }
        }
    }
}

pub fn header_tuple(normalized: &[u8]) -> Result<HeaderTuple, Rejection> {
    let header = normalized.get(..0x40).ok_or(Rejection::ShortHeader { len: normalized.len() })?;
    Ok(([header[0x3b], header[0x3c], header[0x3d]], header[0x3e], header[0x3f]))
}

/// How the run's cartridge save was chosen: `run.json`'s `save_binding`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SaveBinding {
    source_digest: String,
    manifest_digest: String,
    /// SHA-256 of the normalized ROM.
    input_digest: String,
    matched_tuple: Option<HeaderTuple>,
    /// What the boot picks without a manifest; None when boot-bank discovery fails, and so will the boot.
    neutral_profile: Option<String>,
    resolution_state: &'static str,
    effective_profile: Option<String>,
}

impl SaveBinding {
    fn new(
        manifest: &SaveManifest,
        header: HeaderTuple,
        resolution: Resolution,
        input_digest: String,
        neutral: Option<Option<SaveType>>,
    ) -> Self {
        let name = |ty: Option<SaveType>| match ty {
            Some(ty) => format!("{ty:?}"),
            None => "None".to_owned(),
        };
        let (matched_tuple, resolution_state, effective) = match resolution {
            Resolution::Unresolved => (None, "unresolved", neutral),
            Resolution::Declared(ty) => (Some(header), "declared", Some(Some(ty))),
        };
        Self {
            source_digest: manifest.source_digest.clone(),
            manifest_digest: manifest.manifest_digest.clone(),
            input_digest,
            matched_tuple,
            neutral_profile: neutral.map(name),
            resolution_state,
            effective_profile: effective.map(name),
        }
    }

    /// The boot reads the ROM and derives its neutral profile again, so what it did must agree.
    pub fn assert_booted(&self, rom_sha256: &str, save_type: &str) {
        assert_eq!(self.input_digest, rom_sha256, "the ROM changed after its save hardware was resolved");
        assert_eq!(self.effective_profile.as_deref(), Some(save_type), "the boot bound another save device");
    }
}

/// Resolve `rom` against `manifest`. Reads files only. The returned `Option<SaveType>` is the
/// boot's override; `None` leaves its neutral choice alone.
pub fn bind(
    manifest: &Path,
    rom: &Path,
    save_dir: Option<&Path>,
) -> Result<(SaveBinding, Option<SaveType>), Rejection> {
    let read = |path: &Path| std::fs::read(path).map_err(|e| Rejection::Unreadable(format!("{}: {e}", path.display())));
    let manifest = SaveManifest::parse(&read(manifest)?)?;
    let raw = read(rom)?;
    if raw.len() < 0x40 {
        return Err(Rejection::ShortHeader { len: raw.len() });
    }
    let rom = fn64_discover_core::rom::normalize(&raw).map_err(|e| Rejection::Rom(format!("{e:?}")))?;
    let header = header_tuple(&rom.bytes)?;
    let resolution = manifest.resolve(header)?;
    if let Some(dir) = save_dir {
        require_fresh(dir)?;
    }
    let binding = SaveBinding::new(&manifest, header, resolution, sha256_hex(&rom.bytes), neutral_save_type(&rom));
    let save_type = match resolution {
        Resolution::Unresolved => None,
        Resolution::Declared(ty) => Some(ty),
    };
    Ok((binding, save_type))
}

/// A save written under another device binding would otherwise be reloaded as this one's.
fn require_fresh(dir: &Path) -> Result<(), Rejection> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none().then_some(()).ok_or(Rejection::SaveDirNotFresh),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Rejection::Unreadable(format!("{}: {e}", dir.display()))),
    }
}

/// The save device `tools/corpus-reel/src/boot.rs` picks without an override.
/// Outer `None` means boot-bank discovery failed; inner `None` means no
/// cartridge save chip was inferred.
/// `SaveBinding::assert_booted` checks the two against each other on unresolved runs.
fn neutral_save_type(rom: &NormalizedRom) -> Option<Option<SaveType>> {
    let mut db = FactDb::new();
    if let BootBankDiscovery::Open { .. } = discover_boot_bank(rom, &mut db) {
        return None;
    }
    let (start, end, va) = db.proven_rom_mappings().iter().find_map(|fact| match fact {
        Fact::RomMapping { bank, rom_start, rom_end, va_start, .. } if bank == BOOT_BANK => {
            Some((*rom_start as usize, *rom_end as usize, *va_start))
        }
        _ => None,
    })?;
    let words: Vec<u32> =
        rom.bytes.get(start..end)?.as_chunks::<4>().0.iter().map(|w| u32::from_be_bytes(*w)).collect();
    let pio = discover_programmed_io_host_bindings(&words, va);
    let flash = discover_flash_host_bindings(&words, va, &pio);
    let inferred = infer_cartridge_save_chip(&words, va, &flash);
    Some(fn64_abi::BootDeviceProfile::for_cartridge_save(inferred.chip.save_type()).save_type())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const CODE: [u8; 3] = *b"ZQ1";

    fn row(region: u8, revision: u8, device: &str, bytes: usize) -> Value {
        json!({"code": "ZQ1", "region": region, "revision": revision, "saves": [{"device": device, "bytes": bytes}]})
    }

    fn doc(rows: Vec<Value>) -> Value {
        json!({"schema": SCHEMA, "source_digest": "ab".repeat(32), "rows": rows})
    }

    fn parse(doc: &Value) -> Result<SaveManifest, Rejection> {
        SaveManifest::parse(doc.to_string().as_bytes())
    }

    fn rejected(doc: &Value) -> Rejection {
        parse(doc).expect_err("manifest accepted")
    }

    fn with(mut doc: Value, pointer: &str, key: &str, value: Value) -> Value {
        doc.pointer_mut(pointer).unwrap()[key] = value;
        doc
    }

    #[test]
    fn each_tuple_resolves_to_its_own_device() {
        let m = parse(&doc(vec![
            row(b'J', 1, "sram", 0x8000),
            row(b'J', 2, "eeprom", 2048),
            row(b'E', 1, "eeprom", 512),
            row(b'P', 1, "flash", 0x20000),
        ]))
        .unwrap();
        for (region, revision, ty) in [
            (b'J', 1, SaveType::SramBanked),
            (b'J', 2, SaveType::Eeprom16k),
            (b'E', 1, SaveType::Eeprom4k),
            (b'P', 1, SaveType::FlashRam),
        ] {
            assert_eq!(m.resolve((CODE, region, revision)), Ok(Resolution::Declared(ty)));
        }
        // The listed code with an unlisted region or revision never falls back to a sibling row.
        for header in [(CODE, b'E', 0), (CODE, b'E', 2), (CODE, b'D', 1), (*b"ZQ2", b'E', 1)] {
            assert_eq!(m.resolve(header), Ok(Resolution::Unresolved));
        }
    }

    #[test]
    fn revision_is_unsigned() {
        let m = parse(&doc(vec![row(b'E', 255, "eeprom", 512)])).unwrap();
        assert_eq!(m.resolve((CODE, b'E', 255)), Ok(Resolution::Declared(SaveType::Eeprom4k)));
    }

    #[test]
    fn explicit_none_and_unmodeled_capacity_are_refused_only_for_their_rom() {
        let m = parse(&doc(vec![
            row(b'E', 0, "none", 0),
            row(b'J', 0, "sram", 0x18000),
            row(b'P', 0, "sram", 0x8000),
        ]))
        .unwrap();
        assert_eq!(m.resolve((CODE, b'E', 0)), Err(Rejection::ExplicitNone));
        assert_eq!(m.resolve((CODE, b'J', 0)), Err(Rejection::UnmodeledCapacity { bytes: 0x18000 }));
        assert_eq!(m.resolve((CODE, b'P', 0)), Ok(Resolution::Declared(SaveType::SramBanked)));
        assert_eq!(Rejection::ExplicitNone.exit_code(), 6);
        assert_eq!(Rejection::SourceDigest.exit_code(), 7);
    }

    #[test]
    fn unknown_versions_and_fields_are_refused() {
        let good = doc(vec![row(b'E', 0, "eeprom", 512)]);
        parse(&good).unwrap();
        // A newer version is named as such even when it also brings new fields.
        let newer = with(with(good.clone(), "", "schema", json!("v2")), "", "extra", json!(1));
        assert_eq!(rejected(&newer), Rejection::UnknownSchema("v2".into()));
        for pointer in ["", "/rows/0", "/rows/0/saves/0"] {
            let Rejection::Malformed(why) = rejected(&with(good.clone(), pointer, "extra", json!(1))) else {
                panic!("wrong rejection at {pointer:?}");
            };
            assert!(why.contains("unknown field `extra`"), "{why}");
        }
        assert_eq!(rejected(&with(good, "", "source_digest", json!("AB".repeat(32)))), Rejection::SourceDigest);
    }

    #[test]
    fn malformed_values_are_refused() {
        let good = doc(vec![row(b'E', 0, "eeprom", 512)]);
        for (key, value) in [
            ("region", json!(256)),
            ("region", json!(-1)),
            ("region", json!("E")),
            ("revision", json!(256)),
            ("revision", json!(1.5)),
            ("revision", Value::Null),
            ("code", json!(7)),
        ] {
            let got = rejected(&with(good.clone(), "/rows/0", key, value.clone()));
            assert!(matches!(got, Rejection::Malformed(_)), "{key}={value}: {got:?}");
        }
        for code in ["", "ZQ", "ZQ1E", "Z Q", "Z\u{e9}", "Z\u{0}Q"] {
            assert_eq!(rejected(&with(good.clone(), "/rows/0", "code", json!(code))), Rejection::Code { row: 0 });
        }
        let repeated = good.to_string().replacen("\"region\":69", "\"region\":69,\"region\":74", 1);
        assert!(matches!(SaveManifest::parse(repeated.as_bytes()), Err(Rejection::Malformed(_))));
        assert!(matches!(SaveManifest::parse(b"{"), Err(Rejection::Malformed(_))));
        for (key, value) in [
            ("region", "-0"),
            ("saves", r#"[["eeprom",512]]"#),
            ("saves", r#"[{"device":{"eeprom":null},"bytes":512}]"#),
        ] {
            let text = with(good.clone(), "/rows/0", key, json!("@")).to_string().replace("\"@\"", value);
            assert!(matches!(SaveManifest::parse(text.as_bytes()), Err(Rejection::Malformed(_))), "{text}");
        }
        let array_row = with(good, "", "rows", json!([["ZQ1", 69, 0, [{"device": "eeprom", "bytes": 512}]]]));
        assert!(matches!(rejected(&array_row), Rejection::Malformed(_)));
    }

    /// `test_save_manifest.py` holds the same cases, so neither side admits what the other refuses.
    #[test]
    fn only_utf8_without_a_bom_is_read() {
        let text = doc(vec![row(b'E', 0, "eeprom", 512)]).to_string();
        SaveManifest::parse(text.as_bytes()).unwrap();
        let utf16 = |unit: fn(u16) -> [u8; 2]| text.encode_utf16().flat_map(unit).collect::<Vec<u8>>();
        let utf32: Vec<u8> = text.chars().flat_map(|c| (c as u32).to_le_bytes()).collect();
        for bytes in [
            utf16(u16::to_le_bytes),
            utf16(u16::to_be_bytes),
            [&[0xFF, 0xFE][..], &utf16(u16::to_le_bytes)].concat(),
            utf32,
            [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
            text.replace("ZQ1", "Z@1").bytes().map(|b| if b == b'@' { 0xE9 } else { b }).collect(),
        ] {
            assert!(matches!(SaveManifest::parse(&bytes), Err(Rejection::Malformed(_))), "{:?}", &bytes[..8]);
        }
    }

    #[test]
    fn duplicate_and_conflicting_rows_are_refused() {
        for second in [row(b'E', 0, "eeprom", 512), row(b'E', 0, "sram", 0x8000)] {
            let twice = doc(vec![row(b'E', 0, "eeprom", 512), second]);
            assert_eq!(rejected(&twice), Rejection::DuplicateTuple { row: 1 });
        }
        let (eeprom, sram) = (json!({"device": "eeprom", "bytes": 512}), json!({"device": "sram", "bytes": 0x8000}));
        for saves in [json!([]), json!([eeprom, sram])] {
            let conflict = with(doc(vec![row(b'E', 0, "none", 0)]), "/rows/0", "saves", saves);
            assert_eq!(rejected(&conflict), Rejection::ConflictingSaves { row: 0 });
        }
    }

    #[test]
    fn capacities_no_such_part_has_are_refused() {
        for (device, bytes) in
            [("eeprom", 0), ("eeprom", 1024), ("sram", 512), ("sram", 0x20000), ("flash", 0x8000), ("none", 512)]
        {
            let bad = doc(vec![row(b'J', 0, "eeprom", 512), row(b'E', 0, device, bytes)]);
            assert_eq!(rejected(&bad), Rejection::UnsupportedCapacity { row: 1 }, "{device} {bytes}");
        }
        assert!(matches!(rejected(&doc(vec![row(b'E', 0, "controllerpak", 0x8000)])), Rejection::Malformed(_)));
    }

    #[test]
    fn header_tuple_needs_the_whole_header() {
        let mut rom = vec![0u8; 0x40];
        rom[0x3b..].copy_from_slice(b"ZQ1J\x02");
        assert_eq!(header_tuple(&rom), Ok((CODE, b'J', 2)));
        assert_eq!(header_tuple(&rom[..0x3f]), Err(Rejection::ShortHeader { len: 0x3f }));
    }

    struct Files(std::path::PathBuf);

    impl Files {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("fn64-stage-d-manifest-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> std::path::PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A synthetic image. It carries no real IPL3, so it has no boot bank and no neutral profile.
    fn image(region: u8, revision: u8) -> Vec<u8> {
        let mut rom = vec![0u8; 0x1000];
        rom[..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        rom[8..12].copy_from_slice(&0x8000_0400u32.to_be_bytes());
        rom[0x3b..0x40].copy_from_slice(&[CODE[0], CODE[1], CODE[2], region, revision]);
        rom
    }

    #[test]
    fn binding_records_provenance_and_ignores_byte_order() {
        let files = Files::new("binding");
        let text = doc(vec![row(b'J', 2, "eeprom", 2048)]).to_string();
        let manifest = files.write("m.json", text.as_bytes());
        let big = image(b'J', 2);
        let swapped: Vec<u8> = big.as_chunks::<2>().0.iter().flat_map(|p| [p[1], p[0]]).collect();
        let (binding, save_type) = bind(&manifest, &files.write("a.z64", &big), None).unwrap();
        assert_eq!(save_type, Some(SaveType::Eeprom16k));
        assert_eq!(bind(&manifest, &files.write("a.v64", &swapped), None).unwrap().0, binding);
        assert_eq!(
            serde_json::to_value(&binding).unwrap(),
            json!({
                "source_digest": "ab".repeat(32),
                "manifest_digest": sha256_hex(text.as_bytes()),
                "input_digest": sha256_hex(&big),
                "matched_tuple": [CODE, b'J', 2],
                "neutral_profile": null,
                "resolution_state": "declared",
                "effective_profile": "Eeprom16k",
            })
        );
        binding.assert_booted(&sha256_hex(&big), "Eeprom16k");
    }

    #[test]
    fn unlisted_header_keeps_the_neutral_profile() {
        let files = Files::new("unresolved");
        let manifest = files.write("m.json", doc(vec![row(b'J', 2, "eeprom", 2048)]).to_string().as_bytes());
        let (binding, save_type) = bind(&manifest, &files.write("a.z64", &image(b'J', 1)), None).unwrap();
        assert_eq!(save_type, None, "the boot keeps its own choice");
        assert_eq!((binding.resolution_state, binding.matched_tuple), ("unresolved", None));
    }

    #[test]
    fn effective_profile_is_the_declared_one_or_else_the_neutral_one() {
        let manifest = parse(&doc(vec![])).unwrap();
        let header = (CODE, b'E', 0);
        for neutral in [None, Some(SaveType::SramBanked), Some(SaveType::FlashRam)] {
            let bound = |resolution| SaveBinding::new(&manifest, header, resolution, "rom".into(), Some(neutral));
            let name = match neutral {
                Some(ty) => format!("{ty:?}"),
                None => "None".to_owned(),
            };

            let unresolved = bound(Resolution::Unresolved);
            assert_eq!(unresolved.neutral_profile.as_deref(), Some(&*name));
            unresolved.assert_booted("rom", &name);

            let declared = bound(Resolution::Declared(SaveType::Eeprom4k));
            assert_eq!(declared.neutral_profile.as_deref(), Some(&*name));
            assert_eq!(declared.matched_tuple, Some(header));
            declared.assert_booted("rom", "Eeprom4k");
            assert!(std::panic::catch_unwind(|| declared.assert_booted("rom", &name)).is_err());
            assert!(std::panic::catch_unwind(|| declared.assert_booted("other", "Eeprom4k")).is_err());
        }
    }

    #[test]
    fn short_roms_and_used_save_directories_are_refused_without_writing() {
        let files = Files::new("refused");
        let manifest = files.write("m.json", doc(vec![row(b'E', 0, "eeprom", 512)]).to_string().as_bytes());
        let short = files.write("short.z64", &image(b'E', 0)[..0x3c]);
        assert_eq!(bind(&manifest, &short, None).unwrap_err(), Rejection::ShortHeader { len: 0x3c });

        let rom = files.write("a.z64", &image(b'E', 0));
        let saves = files.0.join("saves");
        bind(&manifest, &rom, Some(&saves)).unwrap();
        assert!(!saves.exists());
        std::fs::create_dir(&saves).unwrap();
        bind(&manifest, &rom, Some(&saves)).unwrap();
        std::fs::write(saves.join("old.sav"), [0]).unwrap();
        assert_eq!(bind(&manifest, &rom, Some(&saves)).unwrap_err(), Rejection::SaveDirNotFresh);
    }
}
