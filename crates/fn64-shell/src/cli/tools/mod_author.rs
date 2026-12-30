use super::{PathBuf, ProfilePaths, Result, Subcommand, Value};

#[cfg(fn64_runtime_rom)]
mod bundle;

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum Action {
    /// Copy an ordered patch stack and write a verified profile.toml.
    Init {
        base_rom: PathBuf,
        /// Repeat in application order. Format is detected from the bytes.
        #[arg(long, required = true, value_name = "FILE")]
        patch: Vec<PathBuf>,
        /// New or empty output directory.
        #[arg(long)]
        out: PathBuf,
        /// Label converted to a lowercase profile identifier.
        #[arg(long, default_value = "local-mod")]
        name: String,
    },
    /// Package a profile and its referenced assets without a ROM.
    Build {
        dir: PathBuf,
        /// Defaults to <directory-name>.fn64mod beside the source directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace an existing bundle after validation.
        #[arg(long)]
        force: bool,
    },
    /// Verify and install a romless .fn64mod bundle without approving it.
    Install {
        bundle: PathBuf,
        /// Install here instead of the profile's mods directory.
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Replace the entire destination after verification.
        #[arg(long)]
        force: bool,
    },
    /// Check the full profile against a local base ROM without approving it.
    Validate {
        profile: PathBuf,
        #[arg(long)]
        rom: PathBuf,
    },
}

#[cfg(not(fn64_runtime_rom))]
pub(super) fn run(_: Action, _: &ProfilePaths) -> Result<Value> {
    Err("Mod authoring requires a desktop build with runtime-rom.".into())
}

#[cfg(fn64_runtime_rom)]
pub(super) use desktop::run;

#[cfg(fn64_runtime_rom)]
mod desktop {
    use super::*;
    use crate::cli::DEFAULT_RENDER_BACKEND;
    use crate::mod_profile::{resolve_mod_profile, ProfileId, MOD_PROFILE_SCHEMA_V1};
    use fn64_rom_intake::{
        apply_soft_patch_to_image, ingest_rom_file, read_patch_file, PatchStackLimits,
    };
    use serde_json::json;
    use std::{fs, path::Path};

    pub(in crate::cli::tools) fn run(action: Action, paths: &ProfilePaths) -> Result<Value> {
        match action {
            Action::Init {
                base_rom,
                patch,
                out,
                name,
            } => init(&base_rom, &patch, &out, &name, paths),
            Action::Build { dir, out, force } => {
                bundle::build(&dir, out.as_deref(), force).map_err(|e| e.to_string())
            }
            Action::Install {
                bundle,
                dest,
                force,
            } => bundle::install(&bundle, dest.as_deref(), force, paths).map_err(|e| e.to_string()),
            Action::Validate { profile, rom } => validate(&profile, &rom, paths),
        }
    }

    fn validate(profile: &Path, rom: &Path, paths: &ProfilePaths) -> Result<Value> {
        let resolved = resolve_mod_profile(rom, profile, paths, DEFAULT_RENDER_BACKEND, None)
            .map_err(|error| error.to_string())?;
        let preview = resolved.preview;
        Ok(json!({
            "valid": true,
            "profile": profile.to_string_lossy(),
            "id": preview.profile_id,
            "source_sha256": preview.source_sha256.to_hex(),
            "derived_sha256": preview.derived_sha256.to_hex(),
            "receipt_sha256": preview.receipt_sha256.to_hex(),
            "patch_steps": resolved.patch_steps.len(),
            "memory_rules": resolved.rule_sequence_map.len(),
            "permissions": preview.permissions.iter().map(|p| p.token()).collect::<Vec<_>>(),
        }))
    }

    fn profile_id(label: &str) -> Result<ProfileId> {
        let mut id = label
            .trim()
            .to_ascii_lowercase()
            .replace(char::is_whitespace, "-");
        if id.starts_with(|c: char| c.is_ascii_digit()) {
            id.insert_str(0, "mod-");
        }
        ProfileId::parse(&id).map_err(|_| {
            "Use a name starting with an ASCII letter and up to 64 letters, digits, spaces, dots, hyphens or underscores.".into()
        })
    }

    fn init(
        rom: &Path,
        patches: &[PathBuf],
        out: &Path,
        name: &str,
        paths: &ProfilePaths,
    ) -> Result<Value> {
        let id = profile_id(name)?;
        let limits = PatchStackLimits::default();
        if patches.len() > limits.max_steps {
            return Err(format!("Too many patches (limit {})", limits.max_steps));
        }
        let mut image = ingest_rom_file(rom).map_err(|e| e.to_string())?;
        let source_sha256 = image.sha256.clone();
        let output_error = |e: std::io::Error| format!("{}: {e}", out.display());
        fs::create_dir_all(out).map_err(output_error)?;
        if fs::read_dir(out).map_err(output_error)?.next().is_some() {
            return Err(format!(
                "{} must be empty to create a profile",
                out.display()
            ));
        }
        let stage = tempfile::tempdir_in(out).map_err(output_error)?;
        let mut files = Vec::new();
        let mut steps = Vec::new();
        let mut patch_bytes = 0u64;
        let mut output_bytes = 0u64;
        for (index, path) in patches.iter().enumerate() {
            let step_error = |e| format!("patch step {index} ({}): {e}", path.display());
            let bytes = read_patch_file(path).map_err(step_error)?;
            patch_bytes += bytes.len() as u64;
            if patch_bytes > limits.max_total_patch_bytes {
                return Err(format!(
                    "patch step {index}: cumulative patch byte limit exceeded"
                ));
            }
            let patched = apply_soft_patch_to_image(&image, &bytes).map_err(step_error)?;
            image = patched.image;
            output_bytes += image.bytes.len() as u64;
            if output_bytes > limits.max_total_output_bytes {
                return Err(format!(
                    "patch step {index}: cumulative output byte limit exceeded"
                ));
            }
            let receipt = patched.provenance;
            let format = receipt.patch_format.token();
            let file = format!("step-{index:02}.{format}");
            fs::write(stage.path().join(&file), &bytes).map_err(output_error)?;
            steps.push(json!({
                "path": file, "format": format, "sha256": receipt.patch_sha256,
                "input_sha256": receipt.source_sha256, "output_sha256": receipt.derived_sha256,
            }));
            files.push(file);
        }
        let manifest = toml::to_string_pretty(&json!({
            "schema": MOD_PROFILE_SCHEMA_V1, "id": id.as_str(),
            "source_sha256": source_sha256, "output_sha256": image.sha256,
            "packages": [{
                "id": "patch-stack", "version": "1.0.0", "dependencies": [],
                "permissions": ["image.patch"], "settings": [], "memory_rules": [], "patches": steps,
            }],
        })).map_err(|e| e.to_string())?;
        drop(image);
        let profile = "profile.toml";
        let staged = stage.path().join(profile);
        fs::write(&staged, manifest).map_err(output_error)?;
        let mut result = validate(&staged, rom, paths)?;
        // Publish the manifest last, without overwriting a concurrent creator.
        files.push(profile.into());
        for file in files {
            tempfile::TempPath::try_from_path(stage.path().join(&file))
                .map_err(output_error)?
                .persist_noclobber(out.join(&file))
                .map_err(|e| output_error(e.error))?;
        }
        result["profile"] = json!(out.join(profile).to_string_lossy());
        Ok(result)
    }
}
