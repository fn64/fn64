//! Record the published files separately from the native build. Signing can
//! change the executable inside a bundle, so both digests matter.
use super::*;
use std::io;

pub(super) struct Record {
    pub path: PathBuf,
    receipt: PathBuf,
    inputs: Value,
}

impl Record {
    pub fn new(
        out: &Path,
        target: Target,
        image: &NormalizedRomImage,
        executable: &str,
        romless: bool,
        config: Option<&str>,
    ) -> Result<Self> {
        let game = crate::app_identity::linked_identity(&image.bytes)?;
        let suffix = match target {
            Target::Macos => ".app",
            Target::Linux => "-linux",
            Target::Windows => "-windows",
        };
        let name = format!("{}{suffix}", game.bundle_name());
        let inputs = json!({
            "bundle": name,
            "rom_sha256": image.sha256,
            "executable_sha256": executable,
            "romless": romless,
            "config_sha256": config.map(|text| format!("{:x}", Sha256::digest(text.as_bytes()))),
        });
        Ok(Self {
            path: out.join(&name),
            receipt: out.join(format!(".{name}.json")),
            inputs,
        })
    }

    fn contents(&self) -> Result<Value> {
        let digest =
            tree_digest(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        Ok(json!({"inputs":self.inputs, "bundle_sha256":format!("{digest:x}")}))
    }

    pub fn matches(&self) -> Result<bool> {
        if !self.path.try_exists().map_err(|e| e.to_string())? {
            return Ok(false);
        }
        let existing = fs::read(&self.receipt)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        if existing.as_ref() != Some(&self.contents()?) {
            return Err(format!(
                "Existing bundle does not match this build. Move {} aside to package again.",
                self.path.display()
            ));
        }
        Ok(true)
    }

    pub fn save(&self) -> Result<()> {
        write_file(&self.receipt, self.contents()?.to_string().as_bytes())
    }
}

fn tree_digest(path: &Path) -> io::Result<sha2::digest::Output<Sha256>> {
    let kind = path.symlink_metadata()?.file_type();
    let mut hash = Sha256::new();
    if kind.is_file() {
        hash.update(b"file");
        io::copy(&mut fs::File::open(path)?, &mut hash)?;
    } else if kind.is_dir() {
        hash.update(b"dir");
        let mut entries = fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            hash.update(Sha256::digest(entry.file_name().as_encoded_bytes()));
            hash.update(tree_digest(&entry.path())?);
        }
    } else {
        return Err(io::Error::other(
            "Unexpected link or special file in bundle",
        ));
    }
    Ok(hash.finalize())
}
