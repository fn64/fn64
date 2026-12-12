//! Build-side identity for an unpatched whole-ROM emit. This checks drift
//! between local build steps, not the authenticity of a third-party crate.

use fn64_recomp::RecompConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Whole-ROM emitter buckets, balanced by generated body size.
pub const PART_COUNT: usize = 64;
pub const RECEIPT: &str = "fn64-cold-shell-v1.toml";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColdShellImage {
    pub rom_sha256: String,
    pub entrypoint: u32,
    pub required_targets: Vec<u32>,
    pub sections: Vec<(u32, u32, u32)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    image: ColdShellImage,
    digest: String,
}

fn start(image: &ColdShellImage) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update(b"fn64.cold-shell.v1\0");
    hash.update(Sha256::digest(toml::to_string(image).unwrap()));
    hash
}

fn paths() -> impl Iterator<Item = PathBuf> {
    std::iter::once(PathBuf::from("Cargo.toml"))
        .chain((0..PART_COUNT).map(|i| PathBuf::from(format!("src/part_{i:03}.rs"))))
        .chain(std::iter::once(PathBuf::from("src/lib.rs")))
}

pub fn receipt(
    cfg: &RecompConfig,
    rom: &[u8],
    files: &[(PathBuf, String)],
    required_targets: Vec<u32>,
) -> String {
    let image = ColdShellImage {
        rom_sha256: format!("{:x}", Sha256::digest(rom)),
        entrypoint: cfg.entrypoint,
        required_targets,
        sections: cfg
            .sections
            .iter()
            .map(|s| (s.rom, s.vram, s.size))
            .collect(),
    };
    assert!(paths().eq(files.iter().map(|(path, _)| path.clone())));
    let mut hash = start(&image);
    for (_, contents) in files {
        hash.update(Sha256::digest(contents));
    }
    toml::to_string(&Receipt {
        image,
        digest: format!("{:x}", hash.finalize()),
    })
    .unwrap()
}

pub fn verify(dir: &Path, rom_sha256: &str) -> Result<ColdShellImage, String> {
    let text = std::fs::read_to_string(dir.join(RECEIPT))
        .map_err(|e| format!("missing cold image evidence (emit with --cold-shell): {e}"))?;
    let Receipt { image, digest } =
        toml::from_str(&text).map_err(|e| format!("invalid cold image evidence: {e}"))?;
    if image.rom_sha256 != rom_sha256 {
        return Err("wrong-image evidence: emitted crate and ROM differ".into());
    }
    let mut hash = start(&image);
    for path in paths() {
        let bytes = std::fs::read(dir.join(&path))
            .map_err(|e| format!("missing generated file {}: {e}", path.display()))?;
        hash.update(Sha256::digest(bytes));
    }
    if format!("{:x}", hash.finalize()) != digest || dir.join("build.rs").exists() {
        return Err("hand-edited patches or stale generated crate".into());
    }
    Ok(image)
}
