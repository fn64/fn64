//! C objects contain no Rust metadata. Their inputs are the emitted C, the
//! target compiler and its flags, independent of the final driver's rlibs.
use super::{
    create_private_dir, refuse_killed_compiler, sha256_hex, update_len_prefixed,
    validate_cached_artifact, CacheDisposition, ShardOutcome, TempDirGuard,
};
use fn64_cpu_runtime_codegen::turns::c::C_FLAGS;
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf, process::Command};

pub(super) struct Cache {
    dir: PathBuf,
    compiler: PathBuf,
    identity: Sha256,
}

fn clang() -> Result<PathBuf, String> {
    let exe = format!("clang{}", env::consts::EXE_SUFFIX);
    let path = env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(&exe))
        .find(|p| p.is_file())
        .ok_or("clang missing from PATH")?;
    // /usr/bin/clang is a shim shared by different Xcode installations.
    #[cfg(target_os = "macos")]
    if path == std::path::Path::new("/usr/bin/clang") {
        let out = Command::new("xcrun")
            .args(["--find", "clang"])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err("xcrun could not locate clang".into());
        }
        return Ok(String::from_utf8(out.stdout)
            .map_err(|e| e.to_string())?
            .trim()
            .into());
    }
    Ok(path)
}

impl Cache {
    pub(super) fn new(dir: PathBuf) -> Result<Self, String> {
        create_private_dir(&dir, true).map_err(|e| format!("creating object cache: {e}"))?;
        let compiler = clang()?;
        let mut identity = Sha256::new();
        identity.update(b"fn64-c-object-v1");
        for part in [env::consts::ARCH, env::consts::OS] {
            update_len_prefixed(&mut identity, part.as_bytes());
        }
        update_len_prefixed(&mut identity, compiler.as_os_str().as_encoded_bytes());
        let mut file = fs::File::open(&compiler).map_err(|e| format!("opening clang: {e}"))?;
        let mut hash = Sha256::new();
        std::io::copy(&mut file, &mut hash).map_err(|e| format!("hashing clang: {e}"))?;
        identity.update(hash.finalize());
        for name in [
            "SDKROOT",
            "MACOSX_DEPLOYMENT_TARGET",
            "DEVELOPER_DIR",
            "ARCHFLAGS",
            "CCC_OVERRIDE_OPTIONS",
            "CPATH",
            "C_INCLUDE_PATH",
            #[cfg(windows)]
            "INCLUDE",
        ] {
            update_len_prefixed(
                &mut identity,
                env::var_os(name).unwrap_or_default().as_encoded_bytes(),
            );
        }
        Ok(Self {
            dir,
            compiler,
            identity,
        })
    }

    fn key(&self, source: &str, flags: &[&str]) -> String {
        let mut hash = self.identity.clone();
        for flag in flags {
            update_len_prefixed(&mut hash, flag.as_bytes());
        }
        update_len_prefixed(&mut hash, source.as_bytes());
        format!("{:x}", hash.finalize())
    }

    pub(super) fn compile(&self, index: usize, source: &str) -> ShardOutcome {
        let key = self.key(source, C_FLAGS);
        let object = self.dir.join(format!("fn64_shard_{key}.o"));
        let digest = object.with_extension("o.sha256");
        if validate_cached_artifact(&object, &digest, &key) {
            return Ok((object, CacheDisposition::Hit));
        }
        let stage = TempDirGuard::create(&self.dir, ".staging")?;
        let input = stage.path().join("shard.c");
        let output = stage.path().join("shard.o");
        fs::write(&input, source).map_err(|e| format!("writing C shard: {e}"))?;
        let result = Command::new(&self.compiler)
            .args(C_FLAGS)
            .arg(input)
            .arg("-o")
            .arg(&output)
            .output()
            .map_err(|e| format!("invoking clang for shard {index}: {e}"))?;
        refuse_killed_compiler(result.status)?;
        if !result.status.success() {
            return Err(format!(
                "clang failed on shard {index}: {}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
        let bytes = fs::read(&output).map_err(|e| format!("reading C object: {e}"))?;
        if bytes.is_empty() {
            return Err(format!("empty object for shard {index}"));
        }
        let sidecar = stage.path().join("shard.o.sha256");
        fs::write(&sidecar, format!("{key} {}\n", sha256_hex(&bytes)))
            .and_then(|()| {
                #[cfg(windows)]
                {
                    let _ = fs::remove_file(&object);
                    let _ = fs::remove_file(&digest);
                }
                fs::rename(output, &object)
            })
            .and_then(|()| fs::rename(sidecar, &digest))
            .map_err(|e| format!("publishing C shard {index}: {e}"))?;
        if !validate_cached_artifact(&object, &digest, &key) {
            return Err(format!("invalid published C shard {index}"));
        }
        Ok((object, CacheDisposition::Miss))
    }
}

#[test]
fn c_object_hits_skip_compilation_and_reject_corruption() {
    let root = TempDirGuard::create(&env::temp_dir(), "fn64-c-object-test").unwrap();
    let mut cache = Cache::new(root.path().into()).unwrap();
    let source = "int example(void) { return 3; }";
    let key = cache.key(source, C_FLAGS);
    assert_ne!(key, cache.key(source, &["-O1"]));
    assert_ne!(key, cache.key("int x;", C_FLAGS));
    let (object, disposition) = cache.compile(0, source).unwrap();
    assert_eq!(disposition, CacheDisposition::Miss);
    let compiler = std::mem::take(&mut cache.compiler);
    assert_eq!(
        cache.compile(1, source).unwrap(),
        (object.clone(), CacheDisposition::Hit)
    );
    cache.compiler = compiler;
    fs::write(&object, b"bad").unwrap();
    assert_eq!(cache.compile(0, source).unwrap().1, CacheDisposition::Miss);
    fs::write(object.with_extension("o.sha256"), "bad").unwrap();
    assert_eq!(cache.compile(0, source).unwrap().1, CacheDisposition::Miss);
    cache.identity.update(b"different compiler");
    assert_ne!(key, cache.key(source, C_FLAGS));
}
