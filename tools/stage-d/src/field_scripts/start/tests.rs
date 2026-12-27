use super::*;
use crate::field_scripts::tests::{named, Files};
use serde_json::{json, Value};
use std::io::ErrorKind;

const ROM: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn start(doc: &Value) -> Result<Object<Start>, serde_json::Error> {
    serde_json::from_str(&doc.to_string())
}

fn load(doc: &Value) -> Result<Loaded, Rejection> {
    named(start(doc).expect("well formed").0.load(ROM))
}

fn with_save(device: &str, path: &std::path::Path, sha256: &str) -> Value {
    json!({"save_type": device, "save": {"path": path, "sha256": sha256}, "accessory": "none"})
}

fn with_pak(path: &std::path::Path, sha256: &str) -> Value {
    json!({"save_type": "neutral", "save": "blank", "accessory": {"path": path, "sha256": sha256}})
}

fn refused(doc: &Value) -> Problem {
    match load(doc).err().expect("accepted") {
        Rejection::Start(Source::Save(rom) | Source::Pak(rom), problem) if rom == ROM[..12] => problem,
        other => panic!("{other:?}"),
    }
}

fn image_in(loaded: &Loaded) -> &[u8] {
    let Some(Plugged::Pak(pak)) = &loaded.accessory else { panic!("no Controller Pak") };
    pak.raw_image()
}

fn contents(mut storage: InMemorySaveStorage) -> Vec<u8> {
    let mut bytes = vec![0; storage.len()];
    storage.read_into(0, &mut bytes);
    bytes
}

/// A pak a game has written to: the last page is data, so the ID block stays valid.
fn used_pak() -> Vec<u8> {
    let mut image = ControllerPak::new().raw_image().to_vec();
    *image.last_mut().unwrap() ^= 0x5a;
    image
}

#[test]
fn both_readers_accept_and_record_the_same_forms() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("../../../start-cases.json")).unwrap();
    assert!(cases.len() > 25);
    for case in cases {
        let got = start(&case["start"]).ok().and_then(|Object(start)| named(start.check(ROM)).ok());
        assert_eq!(serde_json::to_value(got).unwrap(), case["record"], "{case}");
    }
}

#[test]
fn a_blank_start_is_what_a_run_has_without_one() {
    let blank = load(&json!({"save_type": "neutral", "save": "blank", "accessory": "none"})).unwrap();
    assert!(blank.save_type == SaveTypeChoice::Inferred && blank.accessory.is_none());
    assert_eq!(contents(blank.storage(SaveType::FlashRam)), vec![0xff; 128 * 1024]);
    let save_free = load(&json!({"save_type": "none", "save": "blank", "accessory": "rumble"})).unwrap();
    assert_eq!(save_free.save_type, SaveTypeChoice::None);
    assert!(matches!(save_free.accessory, Some(Plugged::Rumble)) && save_free.record.accessory == Held::Rumble);
    let rumble = load(&json!({"save_type": "neutral", "save": "blank", "accessory": "rumble"})).unwrap();
    assert!(matches!(rumble.accessory, Some(Plugged::Rumble)) && rumble.record.accessory == Held::Rumble);
    let pak = load(&json!({"save_type": "eeprom4k", "save": "blank", "accessory": "blank"})).unwrap();
    assert_eq!(pak.save_type, SaveTypeChoice::Device(SaveType::Eeprom4k));
    assert_eq!(image_in(&pak), ControllerPak::new().raw_image());
}

#[test]
fn the_guest_gets_the_bytes_that_were_digested_and_never_writes_the_file() {
    let files = Files::new("start-loaded");
    for (device, ty) in [
        ("sram", SaveType::SramBanked), ("eeprom4k", SaveType::Eeprom4k),
        ("eeprom16k", SaveType::Eeprom16k), ("flash", SaveType::FlashRam),
    ] {
        let bytes: Vec<u8> = (0..ty.byte_len()).map(|i| (i % 251) as u8).collect();
        let path = files.write("a.sav", &bytes);
        let loaded = load(&with_save(device, &path, &sha256_hex(&bytes))).unwrap();
        // Nothing reads it again.
        std::fs::write(&path, b"changed").unwrap();
        assert_eq!(loaded.save_type, SaveTypeChoice::Device(ty));
        assert_eq!(loaded.record.save, Held::Sha256(sha256_hex(&bytes)));
        let mut storage = loaded.storage(ty);
        storage.write_from(0, &[0xee; 8]);
        assert_eq!(contents(loaded.storage(ty)), bytes, "{device}");
        assert_eq!(std::fs::read(&path).unwrap(), b"changed");
    }
    let image = used_pak();
    let path = files.write("a.mpk", &image);
    let loaded = load(&with_pak(&path, &sha256_hex(&image))).unwrap();
    assert_eq!(image_in(&loaded), image);
    assert_eq!(loaded.record.accessory, Held::Sha256(sha256_hex(&image)));
}

#[test]
#[should_panic(expected = "the boot opened a FlashRam")]
fn a_save_never_goes_into_another_device() {
    let loaded = load(&json!({"save_type": "sram", "save": "blank", "accessory": "none"})).unwrap();
    loaded.storage(SaveType::FlashRam);
}

#[test]
#[should_panic(expected = "the boot opened a SramBanked for a save-free start")]
fn a_save_free_start_refuses_an_opened_device() {
    let loaded = load(&json!({"save_type": "none", "save": "blank", "accessory": "none"})).unwrap();
    loaded.storage(SaveType::SramBanked);
}

#[test]
fn a_file_of_another_size_is_refused_not_padded_or_cut() {
    let files = Files::new("start-size");
    for found in [0, 511, 513, 2048, 32 * 1024] {
        let path = files.write("a.sav", &vec![1; found]);
        let got = refused(&with_save("eeprom4k", &path, &sha256_hex(&vec![1; found])));
        assert_eq!(got, Problem::Size { found, needed: 512 });
    }
    // The app makes paks of one bank, and so does "blank".
    for found in [32 * 1024 - 1, 64 * 1024] {
        let path = files.write("a.mpk", &vec![1; found]);
        let got = refused(&with_pak(&path, &sha256_hex(&vec![1; found])));
        assert_eq!(got, Problem::Size { found, needed: 32 * 1024 });
    }
}

#[test]
fn a_changed_file_a_blank_file_and_a_bad_pak_are_refused() {
    let files = Files::new("start-contents");
    let path = files.write("a.sav", &[1; 512]);
    let found = sha256_hex(&[1; 512]);
    assert_eq!(refused(&with_save("eeprom4k", &path, &"a".repeat(64))), Problem::Digest { found });
    let path = files.write("a.sav", &[0xff; 512]);
    assert_eq!(refused(&with_save("eeprom4k", &path, &sha256_hex(&[0xff; 512]))), Problem::Blank);

    let image = used_pak();
    let path = files.write("a.mpk", &image);
    let found = sha256_hex(&image);
    assert_eq!(refused(&with_pak(&path, &"a".repeat(64))), Problem::Digest { found });
    let blank = ControllerPak::new().raw_image().to_vec();
    let path = files.write("a.mpk", &blank);
    assert_eq!(refused(&with_pak(&path, &sha256_hex(&blank))), Problem::Blank);
    // The first bank of a two-bank pak declares two.
    let two = ControllerPak::with_bank_count(fn64_runtime::pfs::ControllerPakBankCount::new(2).unwrap());
    let first = &two.raw_image()[..32 * 1024];
    let path = files.write("a.mpk", first);
    assert_eq!(refused(&with_pak(&path, &sha256_hex(first))), Problem::Banks);
}

#[test]
fn a_missing_or_linked_file_is_refused_without_its_path() {
    let files = Files::new("start-files");
    let real = files.write("real.sav", &[1; 512]);
    let link = files.0.join("link.sav");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let digest = sha256_hex(&[1; 512]);
    let source = || Source::Save(ROM[..12].to_string());
    let got = |path| load(&with_save("eeprom4k", path, &digest)).err().unwrap();
    assert_eq!(got(&link), Rejection::NotAFile(source()));
    assert_eq!(got(&files.0.join("none.sav")), Rejection::Unreadable(source(), ErrorKind::NotFound));
}
