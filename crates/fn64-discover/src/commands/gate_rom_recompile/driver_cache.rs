//! Exact reuse of the final field link. The gate never reads this cache.
use super::{create_private_dir, sha256_hex, update_len_prefixed, TempDirGuard};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

const SCHEMA: &str = "fn64.aot-driver.v1";
const KEEP: usize = 32;

fn driver_filename() -> String {
    format!("driver{}", std::env::consts::EXE_SUFFIX)
}

fn runner_filename() -> String {
    format!("generated_runner{}", std::env::consts::EXE_SUFFIX)
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub(super) struct Inputs {
    revision: String,
    rom: String,
    source: String,
    profile: String,
    flags: Vec<String>,
    link: String,
    toolchain: String,
    pgo: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema: String,
    inputs: Inputs,
    key: String,
    executable_sha256: String,
}

fn file_digest(path: &Path) -> io::Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut File::open(path)?, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}

fn hash_file(h: &mut Sha256, path: &Path) -> io::Result<()> {
    update_len_prefixed(h, path.as_os_str().as_encoded_bytes());
    update_len_prefixed(h, file_digest(path)?.as_bytes());
    Ok(())
}

fn hash_libraries(h: &mut Sha256, dir: &Path) -> io::Result<()> {
    let mut paths = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    for path in paths {
        if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("rlib" | "rmeta" | "so" | "a" | "dylib" | "o" | "tbd" | "lib" | "dll" | "obj")
        ) {
            hash_file(h, &path)?;
        }
    }
    Ok(())
}

fn link_digest(args: &[OsString], shards: &[PathBuf]) -> io::Result<String> {
    let mut h = Sha256::new();
    for pair in args.chunks(2) {
        let [flag, value] = pair else {
            return Err(io::Error::other("missing driver link argument"));
        };
        update_len_prefixed(&mut h, flag.as_encoded_bytes());
        update_len_prefixed(&mut h, value.as_encoded_bytes());
        if flag == "--extern" {
            let (_, path) = super::parse_extern_spec(value).map_err(io::Error::other)?;
            hash_file(&mut h, &path)?;
        } else if flag == "-L" {
            let path = value
                .to_str()
                .ok_or_else(|| io::Error::other("non-UTF8 link path"))?;
            let dir = path
                .strip_prefix("dependency=")
                .or_else(|| path.strip_prefix("native="))
                .or_else(|| path.strip_prefix("all="))
                .ok_or_else(|| io::Error::other(format!("unsupported cached link input {path}")))?;
            hash_libraries(&mut h, Path::new(dir))?;
        } else {
            return Err(io::Error::other("unsupported cached driver argument"));
        }
    }
    for shard in shards {
        // The command aliases each archive by ordinal, independently of its directory.
        update_len_prefixed(&mut h, file_digest(shard)?.as_bytes());
    }
    Ok(format!("{:x}", h.finalize()))
}

fn query(program: &str, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = Command::new(program).args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cannot identify {program} {args:?}"
        )));
    }
    Ok(output.stdout)
}

fn toolchain_digest() -> io::Result<String> {
    let mut h = Sha256::new();
    for name in [
        "PATH",
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "SDKROOT",
        "DEVELOPER_DIR",
        "MACOSX_DEPLOYMENT_TARGET",
        "LIBRARY_PATH",
        "COMPILER_PATH",
        "GCC_EXEC_PREFIX",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "LDFLAGS",
        "CC",
        "LD",
        #[cfg(windows)]
        "LIB",
        #[cfg(windows)]
        "LIBPATH",
        #[cfg(windows)]
        "LINK",
        #[cfg(windows)]
        "_LINK_",
        #[cfg(windows)]
        "VCToolsInstallDir",
        #[cfg(windows)]
        "VCINSTALLDIR",
        #[cfg(windows)]
        "WindowsSdkDir",
        #[cfg(windows)]
        "WindowsSDKVersion",
        #[cfg(windows)]
        "VSCMD_VER",
    ] {
        if let Some(value) = std::env::var_os(name) {
            update_len_prefixed(&mut h, name.as_bytes());
            update_len_prefixed(&mut h, value.as_encoded_bytes());
        }
    }
    // generated_rustc has no --target override and uses the host's default linker.
    update_len_prefixed(&mut h, &query("rustc", &["-vV"])?);
    update_len_prefixed(&mut h, &query("rustc", &["--print", "cfg"])?);
    #[cfg(not(windows))]
    update_len_prefixed(&mut h, &query("cc", &["--version"])?);
    let libdir = String::from_utf8(query("rustc", &["--print", "target-libdir"])?)
        .map_err(io::Error::other)?;
    hash_libraries(&mut h, Path::new(libdir.trim()))?;
    #[cfg(target_os = "macos")]
    {
        for tool in ["cc", "ld"] {
            let path =
                String::from_utf8(query("xcrun", &["--find", tool])?).map_err(io::Error::other)?;
            hash_file(&mut h, Path::new(path.trim()))?;
        }
        update_len_prefixed(&mut h, &query("xcrun", &["--show-sdk-path"])?);
        update_len_prefixed(&mut h, &query("xcrun", &["--show-sdk-build-version"])?);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    update_len_prefixed(&mut h, &query("ld", &["--version"])?);
    #[cfg(windows)]
    {
        // `rustc` locates MSVC `link.exe` via VS installation discovery even
        // when `vcvars64.bat` is not active; hash `link.exe` when on PATH.
        let linker = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join("link.exe"))
            .find(|p| p.is_file());
        match linker {
            Some(path) => hash_file(&mut h, &path)?,
            None => update_len_prefixed(&mut h, b"msvc-auto"),
        }
    }
    Ok(format!("{:x}", h.finalize()))
}

impl Inputs {
    pub(super) fn new(
        revision: &str,
        rom: &[u8],
        source: &str,
        profile: super::BuildProfile,
        args: &[OsString],
        shards: &[PathBuf],
    ) -> io::Result<Self> {
        let flags = profile.flags();
        Ok(Self {
            revision: revision.to_owned(),
            rom: sha256_hex(rom),
            source: sha256_hex(source.as_bytes()),
            profile: profile.name(),
            flags: flags
                .shard
                .into_iter()
                .chain(flags.driver)
                .map(str::to_owned)
                .collect(),
            link: link_digest(args, shards)?,
            toolchain: toolchain_digest()?,
            pgo: "off".into(),
        })
    }

    pub(super) fn key(&self) -> String {
        let mut bytes = serde_json::to_vec(&(SCHEMA, self)).expect("serializable driver inputs");
        bytes.extend_from_slice(fn64_runtime::TimingRevision::PLAY.cache_suffix());
        sha256_hex(&bytes)
    }
}

fn lock(path: PathBuf) -> io::Result<File> {
    let file = File::options().create(true).append(true).open(path)?;
    file.lock()?;
    Ok(file)
}

fn private_root(parent: &Path) -> io::Result<PathBuf> {
    let root = parent.join(SCHEMA);
    create_private_dir(&root, true)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = root.symlink_metadata()?;
        if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::other(
                "driver cache must be private and owned by this user",
            ));
        }
    }
    Ok(root)
}

fn prune(root: &Path, keep: usize) -> io::Result<()> {
    let mut entries = Vec::new();
    for item in fs::read_dir(root)? {
        let item = item?;
        let name = item.file_name();
        let bytes = name.as_encoded_bytes();
        if bytes.len() == 64
            && bytes.iter().all(u8::is_ascii_hexdigit)
            && item.file_type()?.is_dir()
        {
            entries.push((item.metadata()?.modified()?, item.path()));
        }
    }
    entries.sort();
    let remove = entries.len().saturating_sub(keep);
    for (_, path) in entries.into_iter().take(remove) {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

pub(super) struct Entry {
    root: PathBuf,
    key: String,
    inputs: Inputs,
    _lock: File,
}

impl Entry {
    pub(super) fn acquire(parent: &Path, inputs: Inputs) -> io::Result<Self> {
        let root = private_root(parent)?;
        let key = inputs.key();
        // Two misses for the same key must recheck under the same lock before
        // either starts LTO. Stripe by prefix to bound persistent lock files.
        let guard = lock(root.join(format!("{}.lock", &key[..2])))?;
        Ok(Self {
            root,
            key,
            inputs,
            _lock: guard,
        })
    }

    pub(super) fn restore(&self, destination: &Path) -> io::Result<bool> {
        // Eviction of another key must not remove this entry mid-copy.
        let _guard = lock(self.root.join("catalog.lock"))?;
        let dir = self.root.join(&self.key);
        if !dir.try_exists()? {
            return Ok(false);
        }
        let receipt = fs::read(dir.join("receipt.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Receipt>(&b).ok());
        if let Some(r) =
            receipt.filter(|r| r.schema == SCHEMA && r.key == self.key && r.inputs == self.inputs)
        {
            let driver = dir.join(driver_filename());
            if driver.is_file() {
                fs::copy(driver, destination)?;
                if file_digest(destination)? == r.executable_sha256 {
                    return Ok(true);
                }
                fs::remove_file(destination)?;
            }
        }
        fs::remove_dir_all(dir)?;
        Ok(false)
    }

    pub(super) fn publish(self, driver: &Path) -> io::Result<()> {
        let stage = TempDirGuard::create(&self.root, ".stage").map_err(io::Error::other)?;
        let executable = stage.path().join(driver_filename());
        fs::copy(driver, &executable)?;
        let receipt = Receipt {
            schema: SCHEMA.to_owned(),
            inputs: self.inputs,
            key: self.key.clone(),
            executable_sha256: file_digest(&executable)?,
        };
        fs::write(
            stage.path().join("receipt.json"),
            serde_json::to_vec(&receipt)?,
        )?;
        let _guard = lock(self.root.join("catalog.lock"))?;
        prune(&self.root, KEEP - 1)?;
        let target = self.root.join(&self.key);
        if target.exists() {
            fs::remove_dir_all(&target)?;
        }
        fs::rename(stage.path(), target)
    }
}

pub(super) fn check_revision(
    revision: &str,
    dirty: &str,
    stamp: Option<&str>,
) -> Result<(), String> {
    if dirty != "false"
        || stamp != Some(revision)
        || revision.len() != 40
        || !revision.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(
            "driver reuse requires a clean stamped non-PGO build from build-aot-gate.sh".into(),
        );
    }
    Ok(())
}

pub(super) type ReusedDriver = (PathBuf, f64, serde_json::Value);

pub(super) fn reuse(
    parent: &Path,
    checkout: &Path,
    temp: &Path,
    cache_only: bool,
    inputs: impl Fn() -> io::Result<Inputs>,
    build: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<Option<ReusedDriver>, String> {
    use std::time::Instant;
    let started = Instant::now();
    let context = |e| format!("field driver cache: {e}");
    let parent_canon = parent.canonicalize().map_err(context)?;
    let checkout_canon = checkout
        .canonicalize()
        .unwrap_or_else(|_| checkout.to_path_buf());
    if parent_canon.starts_with(&checkout_canon) {
        return Err("driver reuse requires a temporary directory outside the checkout".into());
    }
    let entry = Entry::acquire(parent, inputs().map_err(context)?).map_err(context)?;
    let key = entry.key.clone();
    let mut binary = temp.join(runner_filename());
    let hit = entry.restore(&binary).map_err(context)?;
    let mut driver_secs = 0.0;
    if !hit {
        if cache_only {
            return Ok(None);
        }
        let link_start = Instant::now();
        binary = build()?;
        driver_secs = link_start.elapsed().as_secs_f64();
        if entry.inputs != inputs().map_err(context)? {
            return Err("field driver link inputs changed during build".into());
        }
        entry.publish(&binary).map_err(context)?;
    }
    let digest = file_digest(&binary).map_err(context)?;
    let secs = started.elapsed().as_secs_f64() - driver_secs;
    Ok(Some((
        binary,
        driver_secs,
        serde_json::json!({
            "key":key,"hit":hit,"executable_sha256":digest,"cache_secs":secs,
        }),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Inputs {
        Inputs {
            revision: "a".repeat(40),
            rom: "rom".into(),
            source: "source".into(),
            profile: "gate".into(),
            flags: vec!["-Copt-level=1".into()],
            link: "link".into(),
            toolchain: "compiler".into(),
            pgo: "off".into(),
        }
    }

    #[test]
    fn cache_requires_exact_clean_stamps() {
        let rev = "a".repeat(40);
        check_revision(&rev, "false", Some(&rev)).unwrap();
        for stamp in [None, Some(""), Some("other")] {
            assert!(check_revision(&rev, "false", stamp).is_err());
        }
        for dirty in ["true", "unknown"] {
            assert!(check_revision(&rev, dirty, Some(&rev)).is_err());
        }
        assert!(check_revision("unstamped", "false", Some("unstamped")).is_err());
    }

    #[test]
    fn every_driver_input_affects_identity() {
        let expected = fixture().key();
        for field in [
            "revision",
            "rom",
            "source",
            "profile",
            "flags",
            "link",
            "toolchain",
            "pgo",
        ] {
            let mut value = serde_json::to_value(fixture()).unwrap();
            if field == "flags" {
                value[field][0] = "different".into();
            } else {
                value[field] = "different".into();
            }
            let changed: Inputs = serde_json::from_value(value).unwrap();
            assert_ne!(expected, changed.key(), "{field}");
        }
    }

    #[test]
    fn dependencies_native_libraries_and_shard_order_are_bound() {
        let tmp = TempDirGuard::create(&std::env::temp_dir(), "link-inputs").unwrap();
        let root = tmp.path();
        let rt = root.join("runtime.rlib");
        let dep = root.join("dep.rlib");
        let native = root.join("libhost.a");
        let msvc_lib = root.join("host.lib");
        let shards = [root.join("first"), root.join("second")];
        let args = [
            "--extern".into(),
            format!("runtime={}", rt.display()).into(),
            "-L".into(),
            format!("dependency={}", root.display()).into(),
        ];
        let files = [&rt, &dep, &native, &msvc_lib, &shards[0], &shards[1]];
        for (i, file) in files.iter().enumerate() {
            fs::write(file, [i as u8]).unwrap();
        }
        let key = link_digest(&args, &shards).unwrap();
        for (i, file) in files.iter().enumerate() {
            fs::write(file, b"changed").unwrap();
            assert_ne!(key, link_digest(&args, &shards).unwrap());
            fs::write(file, [i as u8]).unwrap();
        }
        assert_ne!(
            key,
            link_digest(&args, &[shards[1].clone(), shards[0].clone()]).unwrap()
        );
        fs::remove_file(rt).unwrap();
        assert!(link_digest(&args, &shards).is_err());
    }

    #[test]
    fn a_hit_is_an_independent_verified_copy_and_corruption_is_a_miss() {
        let tmp = TempDirGuard::create(&std::env::temp_dir(), "field-exact").unwrap();
        let path = tmp.path().join("probe");
        fs::write(&path, b"original").unwrap();
        let acquire = || Entry::acquire(tmp.path(), fixture()).unwrap();
        let dir = private_root(tmp.path()).unwrap().join(fixture().key());
        let driver_name = driver_filename();
        for file in [driver_name.as_str(), "receipt.json"] {
            acquire().publish(&path).unwrap();
            fs::write(&path, b"user changed the output").unwrap();
            assert!(acquire().restore(&path).unwrap());
            assert_eq!(fs::read(&path).unwrap(), b"original");
            fs::write(dir.join(file), b"broken").unwrap();
            assert!(!acquire().restore(&path).unwrap());
            assert!(!dir.exists());
            fs::write(&path, b"original").unwrap();
        }
        acquire().publish(&path).unwrap();
        let receipt_path = dir.join("receipt.json");
        let mut r: Receipt = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        r.inputs.rom = "other".into();
        fs::write(receipt_path, serde_json::to_vec(&r).unwrap()).unwrap();
        assert!(!acquire().restore(&path).unwrap());
    }

    #[test]
    fn lookup_never_links_on_a_miss_or_corrupt_hit() {
        let tmp = TempDirGuard::create(&std::env::temp_dir(), "field-lookup").unwrap();
        let root = tmp.path();
        let lookup = || {
            reuse(
                root,
                &root.join("checkout"),
                root,
                true,
                || Ok(fixture()),
                || panic!("lookup invoked the linker"),
            )
            .unwrap()
        };
        assert!(lookup().is_none());
        let binary = root.join("seed");
        fs::write(&binary, b"driver").unwrap();
        Entry::acquire(root, fixture())
            .unwrap()
            .publish(&binary)
            .unwrap();
        let (copy, seconds, report) = lookup().unwrap();
        assert_eq!(seconds, 0.0);
        assert_eq!(report["hit"], true);
        fs::remove_file(copy).unwrap();
        fs::write(
            root.join(SCHEMA)
                .join(fixture().key())
                .join(driver_filename()),
            b"bad",
        )
        .unwrap();
        assert!(lookup().is_none());
        assert!(!root.join(runner_filename()).exists());
    }

    #[test]
    fn same_key_waiter_observes_publication_and_retention_is_bounded() {
        let tmp = TempDirGuard::create(&std::env::temp_dir(), "field-publish").unwrap();
        let path = tmp.path().join("probe");
        fs::write(&path, b"original").unwrap();
        let entry = Entry::acquire(tmp.path(), fixture()).unwrap();
        let root = entry.root.clone();
        let lock_path = root.join(format!("{}.lock", &entry.key[..2]));
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let parent = tmp.path();
            scope.spawn(move || {
                let f = File::options().append(true).open(lock_path).unwrap();
                assert!(matches!(
                    f.try_lock(),
                    Err(std::fs::TryLockError::WouldBlock)
                ));
                tx.send(()).unwrap();
                let next = Entry::acquire(parent, fixture()).unwrap();
                assert!(next.restore(&parent.join("restored")).unwrap());
            });
            rx.recv().unwrap();
            entry.publish(&path).unwrap();
        });
        for n in 0..KEEP + 1 {
            let mut inputs = fixture();
            inputs.rom = n.to_string();
            Entry::acquire(tmp.path(), inputs)
                .unwrap()
                .publish(&path)
                .unwrap();
        }
        assert_eq!(
            fs::read_dir(root)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().path().is_dir())
                .count(),
            KEEP
        );
    }
}
