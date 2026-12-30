use super::{check_payload, parent, RelPath, Result, Stage, LIMITS, MANIFEST, MAX_MANIFEST_BYTES};
use crate::mod_profile::manifest::{
    open_confined_rel_dir_from, parse_manifest_bytes, read_confined_rel_file_once_from,
    read_file_bounded, PinnedDirHandle,
};
use fn64_rom_intake::{BoundedZipArchive, ZipInspectionLimits};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn is_doc(name: &str) -> bool {
    name.ends_with(".md") || name.ends_with(".txt")
}

struct Source {
    root: PathBuf,
    handle: PinnedDirHandle,
}

impl Source {
    fn metadata(&self, path: &RelPath) -> Result<fs::Metadata> {
        let mut full = self.root.clone();
        for component in path.components() {
            full.push(component);
            if full.symlink_metadata()?.is_symlink() {
                return Err(format!("symlink forbidden: {path}").into());
            }
        }
        Ok(full.symlink_metadata()?)
    }

    fn copy(&self, path: &RelPath, stage: &mut Stage) -> Result<()> {
        let name = path.as_str();
        if !self.metadata(path)?.is_file() {
            return Err(format!("expected regular file: {name}").into());
        }
        let data = read_confined_rel_file_once_from(&self.handle, path, stage.limit(name)?)?;
        stage.add(name, &data)
    }

    fn folder(&self, path: &RelPath, stage: &mut Stage, docs: bool) -> Result<()> {
        let dir = open_confined_rel_dir_from(&self.handle, path)?;
        for file in dir.list_entries_bounded(path.as_str(), LIMITS.max_records)? {
            if docs && !is_doc(&file) {
                return Err(format!("expected .md or .txt under docs: {file}").into());
            }
            let name = format!("{path}/{file}");
            self.metadata(&RelPath::parse(&name)?)?;
            let handle = dir
                .open_regular_file_component(&file, &name)?
                .ok_or("missing asset")?;
            let data = read_file_bounded(handle, &name, stage.limit(&name)?)?;
            stage.add(&name, &data)?;
        }
        Ok(())
    }

    fn textures(&self, path: &RelPath, stage: &mut Stage) -> Result<()> {
        if self.metadata(path)?.is_dir() {
            return self.folder(path, stage, false);
        }
        // Profiles resolve flat folders. Expand a source ZIP into that same
        // relative directory so no opaque nested archive can enter a bundle.
        let limits = ZipInspectionLimits {
            max_container_bytes: 260 << 20,
            max_total_expanded_bytes: 256 << 20,
            ..LIMITS
        };
        let data =
            read_confined_rel_file_once_from(&self.handle, path, limits.max_container_bytes)?;
        check_payload(path.as_str(), &data)?;
        let zip = BoundedZipArchive::from_bytes(data, limits)?;
        for (index, entry) in zip.members().iter().enumerate() {
            if entry.name.contains('/') {
                return Err("texture ZIP must contain only flat files".into());
            }
            let name = format!("{path}/{}", entry.name);
            let bytes = zip.read_member_bytes(index, stage.limit(&name)?)?;
            stage.add(&name, &bytes)?;
        }
        Ok(())
    }
}

pub(super) fn collect(input: &Path, stage: &mut Stage) -> Result<PathBuf> {
    let (root, manifest) = if input.symlink_metadata()?.is_dir() {
        let manifest = match input.join(MANIFEST).symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => "profile.toml",
            Err(e) => return Err(e.into()),
            Ok(_) => MANIFEST,
        };
        (input, manifest)
    } else {
        match input.file_name().and_then(|name| name.to_str()) {
            Some(name @ ("mod.toml" | "profile.toml")) => (parent(input), name),
            _ => return Err("expected a profile directory, mod.toml or profile.toml".into()),
        }
    };
    let source = Source {
        root: root.to_owned(),
        handle: PinnedDirHandle::open_root(root, "mod source")?,
    };
    let path = RelPath::parse(manifest)?;
    source.metadata(&path)?;
    let bytes = read_confined_rel_file_once_from(&source.handle, &path, MAX_MANIFEST_BYTES)?;
    let profile = parse_manifest_bytes(&bytes)?;
    stage.add(MANIFEST, &bytes)?;
    for package in profile.packages {
        for patch in package.patches {
            source.copy(&patch.path, stage)?;
        }
        for rules in package.memory_rules {
            source.copy(&rules.path, stage)?;
        }
        if let Some(pack) = package.texture_pack {
            source.textures(&pack.path, stage)?;
        }
    }
    if source
        .handle
        .open_regular_file_component("README.md", "README.md")?
        .is_some()
    {
        source.copy(&RelPath::parse("README.md")?, stage)?;
    }
    if source
        .handle
        .open_subdir_component("docs", "docs")?
        .is_some()
    {
        source.folder(&RelPath::parse("docs")?, stage, true)?;
    }
    Ok(root.canonicalize()?)
}
