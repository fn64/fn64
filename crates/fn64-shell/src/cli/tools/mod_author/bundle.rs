//! Romless v1 profiles. Both directions validate the exact private snapshot
//! that will be published. Applying patches still requires the player's ROM.
mod archive;
mod source;
#[cfg(test)]
mod tests;

use self::archive::LIMITS;
use super::{ProfilePaths, Value};
use crate::mod_profile::manifest::{
    is_windows_device_name, load_manifest_with_dir, read_confined_rel_file_once_from,
    MAX_MANIFEST_BYTES,
};
use crate::mod_profile::{
    encode_hex_32, outer_data_root, resolve::validate_bundle_assets, ProfileId, RelPath,
    MOD_PROFILE_SCHEMA_V1,
};
use fn64_rom_intake::{detect_patch_format, PatchStackLimits, MAX_PATCH_BYTES};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use tempfile::{NamedTempFile, TempDir};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MANIFEST: &str = "mod.toml";
const CHECKSUMS: &str = "bundle-sha256.txt";
const MAX_CHECKSUM_BYTES: usize = 2 << 20;

fn member_limit(name: &str) -> usize {
    match name {
        MANIFEST => MAX_MANIFEST_BYTES,
        CHECKSUMS => MAX_CHECKSUM_BYTES,
        _ => LIMITS.max_member_bytes,
    }
}

fn check_payload(name: &str, data: &[u8]) -> Result<()> {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "z64" | "v64" | "n64" | "rom" | "ndd")
        || matches!(
            data,
            [0x80, 0x37, 0x12, 0x40, ..]
                | [0x37, 0x80, 0x40, 0x12, ..]
                | [0x40, 0x12, 0x37, 0x80, ..]
        )
    {
        return Err(format!("ROM payload forbidden: {name}").into());
    }
    Ok(())
}

struct Stage {
    dir: TempDir,
    digests: BTreeMap<String, [u8; 32]>,
    spelling: BTreeMap<String, String>,
    remaining: usize,
}

impl Stage {
    fn new(parent: &Path) -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(".fn64-mod-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir_in(parent)?;
        Ok(Self {
            dir,
            digests: BTreeMap::new(),
            spelling: BTreeMap::new(),
            remaining: LIMITS.max_total_expanded_bytes,
        })
    }

    fn limit(&self, name: &str) -> Result<usize> {
        if self.digests.len() >= LIMITS.max_records {
            return Err("too many files in bundle".into());
        }
        Ok(self.remaining.min(member_limit(name)))
    }

    fn add(&mut self, name: &str, data: &[u8]) -> Result<()> {
        let rel = RelPath::parse(name)?;
        if data.len() > self.limit(name)? {
            return Err(format!("bundle size limit exceeded at {name}").into());
        }
        check_payload(name, data)?;
        let mut prefix = String::new();
        for component in rel.components() {
            if is_windows_device_name(component.split('.').next().unwrap_or("").trim_end()) {
                return Err(format!("reserved device name in {name}").into());
            }
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            if self
                .spelling
                .insert(prefix.to_ascii_lowercase(), prefix.clone())
                .is_some_and(|s| s != prefix)
            {
                return Err(format!("case collision in {name}").into());
            }
        }
        let path = self.dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        File::create_new(&path)?.write_all(data)?;
        self.remaining -= data.len();
        self.digests
            .insert(name.to_owned(), Sha256::digest(data).into());
        Ok(())
    }

    fn checksums(&self) -> Vec<u8> {
        let mut text = String::new();
        for (name, digest) in &self.digests {
            if name != CHECKSUMS {
                text.push_str(&encode_hex_32(digest));
                text.push_str("  ");
                text.push_str(name);
                text.push('\n');
            }
        }
        text.into_bytes()
    }

    fn validate(&self) -> Result<ProfileId> {
        let (profile, root) = load_manifest_with_dir(&self.dir.path().join(MANIFEST))?;
        if profile.schema != MOD_PROFILE_SCHEMA_V1 {
            return Err("bundles require a v1 profile".into());
        }
        let mut expected = BTreeSet::from([MANIFEST, CHECKSUMS]);
        let mut images = BTreeSet::from([profile.source_sha256]);
        let mut patches = BTreeSet::new();
        let mut current = profile.source_sha256;
        let mut remaining = PatchStackLimits::default().max_total_patch_bytes;
        let mut texture_dir = None;
        for package in &profile.packages {
            for patch in &package.patches {
                let name = patch.path.as_str();
                let bytes = read_confined_rel_file_once_from(
                    &root,
                    &patch.path,
                    MAX_PATCH_BYTES.min(remaining as usize),
                )?;
                remaining -= bytes.len() as u64;
                if self.digests.get(name) != Some(&patch.sha256)
                    || detect_patch_format(&bytes)? != patch.format
                    || !patches.insert(patch.sha256)
                    || current != patch.input_sha256
                    || !images.insert(patch.output_sha256)
                {
                    return Err(format!("invalid patch digest, format or chain at {name}").into());
                }
                current = patch.output_sha256;
                expected.insert(name);
            }
            for rules in &package.memory_rules {
                expected.insert(rules.path.as_str());
            }
            if let Some(pack) = &package.texture_pack {
                texture_dir = Some(pack.path.as_str());
            }
        }
        if current != profile.output_sha256 {
            return Err("final patch output digest mismatch".into());
        }
        validate_bundle_assets(&profile, &root)?;
        for name in self.digests.keys() {
            if expected.contains(name.as_str()) || name == "README.md" {
                continue;
            }
            if let Some((parent, file)) = name.rsplit_once('/') {
                if Some(parent) == texture_dir || (parent == "docs" && source::is_doc(file)) {
                    continue;
                }
            }
            return Err(format!("unreferenced bundle entry: {name}").into());
        }
        Ok(profile.id)
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn check_ancestors(path: &Path) -> Result<()> {
    let mut current = std::path::PathBuf::new();
    for part in path.components() {
        current.push(part);
        // Darwin exposes the system temporary directories through these links.
        #[cfg(target_os = "macos")]
        if current == Path::new("/var") || current == Path::new("/tmp") {
            continue;
        }
        match current.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                return Err(format!("symlink forbidden: {}", current.display()).into());
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn build(input: &Path, out: Option<&Path>, force: bool) -> Result<Value> {
    check_ancestors(input)?;
    let mut stage = Stage::new(&std::env::temp_dir())?;
    let root = source::collect(input, &mut stage)?;
    stage.add(CHECKSUMS, &stage.checksums())?;
    stage.validate()?;
    let output = match out {
        Some(path) => path.to_owned(),
        None => {
            let mut name = root
                .file_name()
                .ok_or("missing mod directory name")?
                .to_owned();
            name.push(".fn64mod");
            root.with_file_name(name)
        }
    };
    check_ancestors(&output)?;
    if let Ok(meta) = output.symlink_metadata() {
        if !force || !meta.is_file() {
            return Err(format!(
                "{} exists (use --force to replace a regular file)",
                output.display()
            )
            .into());
        }
        let existing = output.canonicalize()?;
        if let Ok(relative) = existing.strip_prefix(&root) {
            if relative == Path::new("profile.toml")
                || stage
                    .digests
                    .keys()
                    .any(|name| Path::new(name).starts_with(relative))
            {
                return Err("refusing to overwrite a profile input".into());
            }
        }
    }
    let mut temp = NamedTempFile::new_in(parent(&output))?;
    archive::write(
        &mut temp,
        stage
            .digests
            .keys()
            .map(|name| Ok((name.as_str(), fs::read(stage.dir.path().join(name))?))),
    )?;
    temp.as_file().sync_all()?;
    // Apply the installer's ZIP and nested-archive policy before publishing.
    let verified = archive::open(temp.path())?;
    for (index, member) in verified.members().iter().enumerate() {
        let data = verified.read_member_bytes(index, member_limit(&member.name))?;
        if stage.digests.get(&member.name) != Some(&Sha256::digest(data).into()) {
            return Err("bundle payload changed during write".into());
        }
    }
    if force {
        temp.persist(&output)?;
    } else {
        temp.persist_noclobber(&output)?;
    }
    Ok(
        json!({"output": output.to_string_lossy(), "entry_count": stage.digests.len(),
        "bytes": verified.container_len(), "sha256": encode_hex_32(&verified.archive_sha256())}),
    )
}

fn slug(id: &ProfileId) -> String {
    let name = id.as_str().trim_end_matches('.');
    if matches!(name, "v1" | "approvals") || RelPath::parse(name).is_err() {
        format!("mod-{name}")
    } else {
        name.to_owned()
    }
}

pub(super) fn install(
    input: &Path,
    dest: Option<&Path>,
    force: bool,
    paths: &ProfilePaths,
) -> Result<Value> {
    check_ancestors(input)?;
    let archive = archive::open(input)?;
    let base = dest
        .map(|path| parent(path).to_owned())
        .unwrap_or_else(|| outer_data_root(paths).join("mods"));
    check_ancestors(&base)?;
    fs::create_dir_all(&base)?;
    if !base.symlink_metadata()?.is_dir() {
        return Err("unsafe destination parent".into());
    }
    let mut stage = Stage::new(&base)?;
    for (index, entry) in archive.members().iter().enumerate() {
        let data = archive.read_member_bytes(index, stage.limit(&entry.name)?)?;
        stage.add(&entry.name, &data)?;
    }
    drop(archive);
    // Compare canonical bytes to reject malformed lines, duplicates and omissions.
    let checksums = stage.checksums();
    if stage.digests.get(CHECKSUMS) != Some(&Sha256::digest(&checksums).into()) {
        return Err("missing or mismatched bundle-sha256.txt".into());
    }
    let id = stage.validate()?;
    let target = dest
        .map(Path::to_owned)
        .unwrap_or_else(|| base.join(slug(&id)));
    check_ancestors(&target)?;
    publish(stage.dir, &target, input, force)?;
    let profile = target.join(MANIFEST);
    let quoted = profile.to_string_lossy().replace('\'', "'\\''");
    Ok(
        json!({"installed": target.to_string_lossy(), "profile": profile.to_string_lossy(),
        "command": format!("fn64 --mod-profile '{quoted}' --rom base.z64")}),
    )
}

fn publish(stage: TempDir, target: &Path, input: &Path, force: bool) -> Result<()> {
    if target.file_name().is_none() {
        return Err("expected a named install directory".into());
    }
    match target.symlink_metadata() {
        Ok(meta) if !meta.is_dir() => return Err("unsafe install destination".into()),
        Ok(_) if fs::read_dir(target)?.next().transpose()?.is_some() => {
            if !force {
                return Err(format!(
                    "{} is not empty (use --force to replace it)",
                    target.display()
                )
                .into());
            }
            let existing = target.canonicalize()?;
            if input.canonicalize()?.starts_with(&existing)
                || std::env::current_dir()?.starts_with(&existing)
            {
                return Err(
                    "refusing to replace a directory containing the bundle or working directory"
                        .into(),
                );
            }
            return exchange(stage.path(), target);
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    // A directory rename cannot clobber a concurrently populated directory.
    fs::rename(stage.path(), target)?;
    let _ = stage.keep();
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(stage: &Path, target: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let a = CString::new(stage.as_os_str().as_bytes())?;
    let b = CString::new(target.as_os_str().as_bytes())?;
    // Both paths remain live for the call. TempDir now owns the old tree.
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) };
    #[cfg(target_os = "linux")]
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(_: &Path, _: &Path) -> Result<()> {
    Err("atomic directory exchange is unavailable on this platform".into())
}
