use super::{json, Path, PathBuf, ProfilePaths, Subcommand, Value, ValueEnum};
use crate::cartridge_file::verified_copy;
use crate::cli::{process_env, Cli, ConfigLocation, Knobs};
use crate::save_file::{resolved_chip, SavePaths};
use crate::save_lock::SaveLock;
use crate::user_profiles::UserProfileStore;
use fn64_boot_harness::pinned_dir::{Access, PinnedDir};
use fn64_runtime::SaveType;
use fn64_session::save_convert::{Profile, Slot, SRM_BYTES};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};

#[derive(Debug, Subcommand)]
pub(crate) enum Action {
    /// Show the resolved cartridge device, image paths and recovery count.
    Show { rom: PathBuf },
    /// Convert one foreign image and back up any previous save.
    Import(Transfer),
    /// Write one image, merging the selected slot in an existing container.
    Export(Transfer),
}

#[derive(Debug, clap::Args)]
pub(crate) struct Transfer {
    rom: PathBuf,
    file: PathBuf,
    #[arg(long, value_enum, default_value = "auto")]
    format: Format,
    #[arg(long, value_enum)]
    chip: Option<Chip>,
    /// Select a Controller Pak instead of the cartridge.
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=4))]
    port: Option<u8>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Format {
    Auto,
    Fn64,
    RetroarchSrm,
    Project64,
    Mupen64plus,
    Ares,
    Everdrive,
    Summercart64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Chip {
    Eeprom4k,
    Eeprom16k,
    Sram,
    Flashram,
    Pak,
}

impl Chip {
    fn device(self) -> SaveType {
        match self {
            Self::Eeprom4k => SaveType::Eeprom4k,
            Self::Eeprom16k => SaveType::Eeprom16k,
            Self::Sram => SaveType::SramBanked,
            Self::Flashram => SaveType::FlashRam,
            Self::Pak => SaveType::ControllerPak,
        }
    }
}

fn profile(format: Format, ext: &str, import: bool) -> io::Result<Profile> {
    Ok(match format {
        Format::Auto => match ext {
            "srm" => Profile::RetroArchMupen64PlusNextSrm,
            "mpk" => Profile::Project64,
            "sra" | "fla" => {
                return Err(io::Error::other("ambiguous byte order, specify --format"))
            }
            "sav" | "eep" | "eeprom" | "ram" | "flash" | "pak" => Profile::Fn64Raw,
            _ if !import => Profile::Fn64Raw,
            _ => return Err(io::Error::other("unknown save extension, specify --format")),
        },
        Format::Fn64 => Profile::Fn64Raw,
        Format::RetroarchSrm => Profile::RetroArchMupen64PlusNextSrm,
        Format::Project64 => Profile::Project64,
        Format::Mupen64plus => Profile::Mupen64Plus,
        Format::Ares => Profile::Ares,
        Format::Everdrive => Profile::EverDrive,
        Format::Summercart64 => Profile::SummerCart64,
    })
}

fn chip_name(chip: Option<SaveType>) -> &'static str {
    match chip {
        Some(SaveType::Eeprom4k) => "eeprom4k",
        Some(SaveType::Eeprom16k) => "eeprom16k",
        Some(SaveType::SramBanked) => "sram",
        Some(SaveType::FlashRam) => "flashram",
        Some(SaveType::ControllerPak) => "pak",
        None => "none",
    }
}

fn show(
    paths: &ProfilePaths,
    sha: &str,
    saves: &SavePaths,
    chip: Option<SaveType>,
) -> io::Result<Value> {
    let paks = [1, 2, 3, 4].map(|port| saves.pak(port));
    let mut count = crate::controller_pak::list_backups(paths.saves_dir(), sha)?.len();
    count += crate::cartridge_file::history_count(&saves.cartridge)?;
    if paths.saves_dir().try_exists()? {
        for entry in fs::read_dir(paths.saves_dir())? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".bak")) else {
                continue;
            };
            if let Some((stem, suffix)) = name.rsplit_once('.') {
                if std::iter::once(&saves.cartridge)
                    .chain(&paks)
                    .any(|path| path.file_name() == Some(OsStr::new(stem)))
                    && (suffix == "pre-load"
                        || suffix
                            .strip_prefix("import-")
                            .is_some_and(|number| number.parse::<u128>().is_ok()))
                    && entry.file_type()?.is_file()
                {
                    count += 1;
                }
            }
        }
    }
    Ok(
        json!({"sha256":sha,"save_chip":chip_name(chip),"cartridge_path":saves.cartridge,
        "controller_pak_paths":paks,"backup_count":count}),
    )
}

fn import_save(path: &Path, raw: &[u8]) -> io::Result<Option<PathBuf>> {
    let dir = PinnedDir::open(path.parent().unwrap())?;
    let name = path.file_name().unwrap();
    dir.require_spelling(name)?;
    let previous = dir.read(name, Access::Replace)?;
    let mut backup = None;
    if let Some((old, _)) = &previous {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut copy = name.to_os_string();
        copy.push(format!(".import-{now}.bak"));
        verified_copy(&dir, &copy, old)?;
        backup = Some(dir.path().join(copy));
    }
    let stage = dir.stage(
        name,
        raw,
        previous.as_ref().map(|(_, meta)| meta.permissions()),
    )?;
    if stage.read()? != raw {
        return Err(io::Error::other("import failed read-back verification"));
    }
    stage.publish(name, previous.as_ref().map(|(bytes, _)| bytes.as_slice()))?;
    dir.sync()?;
    Ok(backup)
}

// Only the fixed prefix participates in conversion. Stream arbitrary trailing
// data straight to the temporary file without interpreting or limiting it.
fn read_prefix(file: &mut File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(SRM_BYTES as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn export_save(path: &Path, format: Profile, slot: Slot, raw: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut existing = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Ok(meta) if meta.is_file() => Some(File::open(path)?),
        Ok(_) => return Err(io::Error::other("output is not a regular file")),
        Err(error) => return Err(error),
    };
    let prefix = existing.as_mut().map(read_prefix).transpose()?;
    let bytes = format
        .export(slot, raw, prefix.as_deref())
        .map_err(io::Error::other)?;
    let mut stage = tempfile::NamedTempFile::new_in(parent)?;
    stage.write_all(&bytes)?;
    if let Some(mut old) = existing {
        io::copy(&mut old, &mut stage)?;
        stage
            .as_file()
            .set_permissions(old.metadata()?.permissions())?;
        stage.as_file().sync_all()?;
        stage.persist(path)?;
    } else {
        stage.as_file().sync_all()?;
        stage.persist_noclobber(path)?;
    }
    crate::save_file::sync_dir(parent);
    Ok(())
}

pub(super) fn run(primary: &ProfilePaths, action: Action) -> io::Result<Value> {
    let rom = match &action {
        Action::Show { rom } => rom,
        Action::Import(args) | Action::Export(args) => &args.rom,
    };
    let image = fn64_rom_intake::ingest_rom_file(rom).map_err(io::Error::other)?;
    let sha = &image.sha256;
    let paths = UserProfileStore::load(primary)?.active_paths()?;
    let config = if paths.is_isolated() {
        ConfigLocation(paths.fn64_toml_path().into_iter().collect())
    } else {
        Knobs::resolve(Cli::default(), None, process_env).config_location()
    };
    let saves = SavePaths::new(paths.saves_dir(), sha);
    let resolve = || resolved_chip(&config, sha, || Ok(image.bytes)).map(|chip| chip.save_type());
    let import = matches!(action, Action::Import(_));
    let args = match action {
        Action::Show { .. } => return show(&paths, sha, &saves, resolve()?),
        Action::Import(args) | Action::Export(args) => args,
    };
    let ext = args
        .file
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let format = profile(args.format, &ext, import)?;
    let chip = match args.chip {
        Some(chip) => chip.device(),
        None if args.port.is_some() || matches!(ext.as_str(), "mpk" | "pak") => {
            SaveType::ControllerPak
        }
        None => resolve()?
            .ok_or_else(|| io::Error::other("no cartridge chip resolved, specify --chip"))?,
    };
    let compatible = match ext.as_str() {
        "srm" => format == Profile::RetroArchMupen64PlusNextSrm,
        "eep" | "eeprom" => matches!(chip, SaveType::Eeprom4k | SaveType::Eeprom16k),
        "ram" | "sra" => chip == SaveType::SramBanked,
        "flash" | "fla" => chip == SaveType::FlashRam,
        "mpk" | "pak" => chip == SaveType::ControllerPak,
        _ => true,
    };
    if !compatible {
        return Err(io::Error::other(
            "save extension conflicts with selected chip or format",
        ));
    }
    let slot = Slot::new(chip, args.port).map_err(io::Error::other)?;
    let local = if chip == SaveType::ControllerPak {
        saves.pak(args.port.unwrap_or(1))
    } else {
        saves.cartridge
    };
    if chip == SaveType::ControllerPak && local.is_symlink() {
        return Err(io::Error::other("a Controller Pak must not be a link"));
    }
    let lock = SaveLock::acquire(&local).map_err(io::Error::other)?;
    let path = lock.save();
    if args.file.try_exists()? {
        let foreign = args.file.canonicalize()?;
        let rom = args.rom.canonicalize()?;
        if foreign == path || foreign == rom || path == rom {
            return Err(io::Error::other(
                "choose a file distinct from the ROM and mounted save",
            ));
        }
    }
    let (output, backup, warnings) = if import {
        let bytes = read_prefix(&mut File::open(&args.file)?)?;
        let raw = format.import(slot, &bytes).map_err(io::Error::other)?;
        let warnings = format.import_warnings(slot, &bytes);
        if chip == SaveType::ControllerPak {
            fn64_runtime::ControllerPak::from_raw_image(raw.clone().into_boxed_slice())
                .map_err(|_| io::Error::other("invalid Controller Pak geometry"))?;
        }
        (path, import_save(path, &raw)?, warnings)
    } else {
        let raw = crate::save_file::mounted_image(File::open(path), chip)?
            .ok_or_else(|| io::Error::other(format!("no save at {}", path.display())))?;
        export_save(&args.file, format, slot, &raw)?;
        (args.file.as_path(), None, Vec::new())
    };
    let mut report = json!({"path":output,"backup":backup,"save_chip":chip_name(Some(chip))});
    if !warnings.is_empty() {
        for warning in &warnings {
            eprintln!("fn64: warning: {warning}");
        }
        report["warnings"] = json!(warnings);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn command(
        paths: &ProfilePaths,
        action: &str,
        rom: &Path,
        args: &[&str],
    ) -> super::super::Result<Value> {
        let cli = crate::cli::Cli::try_parse_from(
            ["fn64", "saves", action, rom.to_str().unwrap()]
                .into_iter()
                .chain(args.iter().copied())
                .chain(["--json"]),
        )
        .map_err(|error| error.to_string())?;
        super::super::execute(cli.command.unwrap(), paths, cli.json)
    }

    #[test]
    fn cli_save_import_backup_and_srm_merge() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(root.path()));
        let rom = root.path().join("fixture.z64");
        let mut image = vec![0; 4096];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        fs::write(&rom, image).unwrap();
        let sha = fn64_rom_intake::ingest_rom_file(&rom).unwrap().sha256;
        paths.create_saves_dir().unwrap();
        fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        fs::write(
            paths.fn64_toml_path().unwrap(),
            format!("[game.\"{sha}\".settings]\nsave-type = \"sram\"\n"),
        )
        .unwrap();
        let run = |action, args: &[&str]| command(&paths, action, &rom, args);
        let saves = SavePaths::new(paths.saves_dir(), &sha);
        let show = run("show", &[]).unwrap();
        assert_eq!(show["cartridge_path"], json!(saves.cartridge));
        assert_eq!(show["controller_pak_paths"][3], json!(saves.pak(4)));
        assert_eq!(show["save_chip"], "sram");
        fs::write(&saves.cartridge, [5; 32768]).unwrap();
        let source = root.path().join("foreign.sra");
        let foreign = [1, 2, 3, 4].repeat(8192);
        fs::write(&source, &foreign).unwrap();
        let file = source.to_str().unwrap();
        assert!(run("import", &[file]).is_err());
        let report = run("import", &[file, "--format", "mupen64plus"]).unwrap();
        assert_eq!(
            fs::read(report["backup"].as_str().unwrap()).unwrap(),
            [5; 32768]
        );
        assert_eq!(run("show", &[]).unwrap()["backup_count"], 1);
        assert_eq!(fs::read(file).unwrap(), foreign);
        assert_eq!(
            fs::read(&saves.cartridge).unwrap(),
            [4, 3, 2, 1].repeat(8192)
        );
        let out = root.path().join("foreign.srm");
        let mut expected = vec![13; SRM_BYTES + 512];
        fs::write(&out, &expected).unwrap();
        run(
            "export",
            &[out.to_str().unwrap(), "--format", "retroarch-srm"],
        )
        .unwrap();
        expected[0x20800..0x28800].copy_from_slice(&foreign);
        assert_eq!(fs::read(&out).unwrap(), expected);
        assert!(run("export", &[saves.cartridge.to_str().unwrap()]).is_err());
        assert!(run("import", &[saves.cartridge.to_str().unwrap()]).is_err());
        assert_eq!(
            fs::read(&saves.cartridge).unwrap(),
            [4, 3, 2, 1].repeat(8192)
        );
    }

    #[test]
    fn cli_save_requires_resolved_chip_and_explicit_short_eeprom() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(root.path()));
        let rom = root.path().join("fixture.z64");
        let mut bytes = vec![0; 4096];
        bytes[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        fs::write(&rom, bytes).unwrap();
        let sha = fn64_rom_intake::ingest_rom_file(&rom).unwrap().sha256;
        fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        fs::write(
            paths.fn64_toml_path().unwrap(),
            format!("[game.\"{sha}\".settings]\nsave-type = \"none\"\n"),
        )
        .unwrap();
        let run = |args: &[&str]| command(&paths, "import", &rom, args);
        let source = root.path().join("dump.sav");
        let file = source.to_str().unwrap();
        let bytes: Vec<u8> = (1..=4).flat_map(|port| vec![port; 32768]).collect();
        fs::write(file, &bytes).unwrap();
        assert!(run(&[file]).is_err());
        assert!(run(&[file, "--port", "5"]).is_err());
        let result = run(&[
            file,
            "--format",
            "project64",
            "--chip",
            "pak",
            "--port",
            "3",
        ])
        .unwrap();
        assert_eq!(
            fs::read(result["path"].as_str().unwrap()).unwrap(),
            [3; 32768]
        );
        assert_eq!(fs::read(file).unwrap(), bytes);
        fs::write(file, [7; 32]).unwrap();
        assert!(run(&[file, "--chip", "eeprom4k"]).is_err());
        let result = run(&[file, "--chip", "eeprom4k", "--format", "project64"]).unwrap();
        let raw = fs::read(result["path"].as_str().unwrap()).unwrap();
        assert_eq!(raw[32..], [0xff; 480]);
        assert_eq!(fs::read(file).unwrap(), [7; 32]);
    }

    #[test]
    fn cli_save_import_warns_on_mispacked_srm_and_stays_quiet_when_populated() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(root.path()));
        let rom = root.path().join("fixture.z64");
        let mut image = vec![0; 4096];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        fs::write(&rom, image).unwrap();
        let sha = fn64_rom_intake::ingest_rom_file(&rom).unwrap().sha256;
        paths.create_saves_dir().unwrap();
        fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        fs::write(
            paths.fn64_toml_path().unwrap(),
            format!("[game.\"{sha}\".settings]\nsave-type = \"sram\"\n"),
        )
        .unwrap();
        let saves = SavePaths::new(paths.saves_dir(), &sha);

        // Mispacked .srm: SRAM slot all-0x00 while data sits at EEPROM 0x00000.
        let mispacked_path = root.path().join("mispacked.srm");
        let mut mispacked = vec![0x00; SRM_BYTES];
        mispacked[0x00000..0x00010].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef].repeat(4));
        fs::write(&mispacked_path, &mispacked).unwrap();
        let report = command(
            &paths,
            "import",
            &rom,
            &[mispacked_path.to_str().unwrap()],
        )
        .unwrap();
        let warnings = report["warnings"]
            .as_array()
            .expect("mispacked .srm should surface warnings array");
        assert_eq!(warnings.len(), 1);
        let msg = warnings[0].as_str().unwrap();
        assert!(msg.contains("SRAM (0x20800..0x28800)"), "{msg}");
        assert!(msg.contains("EEPROM (0x00000..0x00800)"), "{msg}");
        // Import still succeeds and writes byte-exact SRAM slot bytes.
        assert_eq!(fs::read(&saves.cartridge).unwrap(), vec![0x00; 32768]);

        // Normal populated .srm: SRAM slot has real data -> zero warnings, key omitted.
        let normal_path = root.path().join("normal.srm");
        let mut normal = vec![0xff; SRM_BYTES];
        let payload = [1u8, 2, 3, 4].repeat(8192);
        normal[0x20800..0x28800].copy_from_slice(&payload);
        fs::write(&normal_path, &normal).unwrap();
        let report = command(&paths, "import", &rom, &[normal_path.to_str().unwrap()]).unwrap();
        assert!(report.get("warnings").is_none());
        assert_eq!(
            fs::read(&saves.cartridge).unwrap(),
            [4u8, 3, 2, 1].repeat(8192)
        );
    }
}
