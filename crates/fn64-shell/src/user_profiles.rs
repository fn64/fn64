//! Player identity storage beside the original saves directory.
//!
//! Pass the original launch paths to `load`, then use `active_paths` for the
//! selected player's files. The registry never moves into a child profile.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fn64_net::room::MemberName;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
use fn64_render_wgpu::texture_pack::{decode_png_strict, encode_rgba8_png, DecodedTexture};
#[cfg(test)]
use fn64_ui::couch::profile_picker::BuiltInAvatar;
pub use fn64_ui::couch::profile_picker::{Accent, ProfileAvatar, UserProfile, DEFAULT_PROFILE_ID};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::profile_paths::ProfilePaths;

const REGISTRY: &str = "profiles.json";
const ROOM_NAME: &str = "player-name.txt";
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
const AVATAR: &str = "avatar.png";
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
const EDGE: u32 = 256;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    active_id: String,
    profiles: Vec<UserProfile>,
}

pub struct UserProfileStore {
    primary: ProfilePaths,
    root: PathBuf,
    registry: Registry,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

fn timestamp() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

fn display_name(input: &str) -> Option<String> {
    let printable: String = input.chars().filter(|c| !c.is_control()).collect();
    MemberName::new(&printable).map(Into::into)
}

// Only generated slugs can name a directory. In particular, no platform
// separators, drive prefixes, device basenames or case aliases of "default".
fn check_id(id: &str) -> io::Result<()> {
    if id == DEFAULT_PROFILE_ID
        || id.strip_prefix("player-").is_some_and(|suffix| {
            suffix.len() == 16
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        Ok(())
    } else {
        Err(invalid("Invalid profile ID"))
    }
}

fn check_entry(path: &Path, directory: bool) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid("Profile links are not supported"));
        }
    }
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(invalid("Unexpected file type or link in profile storage"));
    }
    Ok(true)
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    if !check_entry(path, false)? {
        return Err(io::Error::new(ErrorKind::NotFound, "File not found"));
    }
    let file = File::open(path)?;
    if file.metadata()?.len() > limit {
        return Err(invalid("File exceeds the size limit"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("File exceeds the size limit"));
    }
    Ok(bytes)
}

fn stage(path: &Path, bytes: &[u8]) -> io::Result<NamedTempFile> {
    check_entry(path, false)?;
    let mut temp = NamedTempFile::new_in(path.parent().expect("profile file has a parent"))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    Ok(temp)
}

fn lock_registry(root: &Path) -> io::Result<File> {
    let path = root.join("profiles.lock");
    check_entry(&path, false)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

impl Registry {
    fn initial(root: &Path) -> io::Result<Self> {
        let legacy = root.join(ROOM_NAME);
        let name = if check_entry(&legacy, false)? {
            let bytes = read_bounded(&legacy, MAX_REGISTRY_BYTES)?;
            display_name(std::str::from_utf8(&bytes).map_err(|_| invalid("Invalid room name"))?)
        } else {
            None
        };
        Ok(Self {
            active_id: DEFAULT_PROFILE_ID.into(),
            profiles: vec![UserProfile {
                id: DEFAULT_PROFILE_ID.into(),
                name: name.unwrap_or_else(|| "Player 1".into()),
                avatar: ProfileAvatar::default(),
                accent: Accent::Gold,
                created_at_epoch_s: timestamp()?,
            }],
        })
    }

    fn read(root: &Path) -> io::Result<Self> {
        let bytes = read_bounded(&root.join(REGISTRY), MAX_REGISTRY_BYTES)?;
        let registry: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let mut ids = HashSet::new();
        for profile in &registry.profiles {
            check_id(&profile.id)?;
            if !ids.insert(profile.id.as_str())
                || display_name(&profile.name).as_ref() != Some(&profile.name)
            {
                return Err(invalid("Invalid or duplicate profile"));
            }
        }
        if !ids.contains(DEFAULT_PROFILE_ID) || !ids.contains(registry.active_id.as_str()) {
            return Err(invalid("Missing primary or active profile"));
        }
        Ok(registry)
    }

    fn stage(&self, root: &Path) -> io::Result<NamedTempFile> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_REGISTRY_BYTES {
            return Err(invalid("Profile registry is full"));
        }
        stage(&root.join(REGISTRY), &bytes)
    }

    fn index(&self, id: &str) -> io::Result<usize> {
        check_id(id)?;
        self.profiles
            .iter()
            .position(|p| p.id == id)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "Unknown profile"))
    }
}

impl UserProfileStore {
    pub fn load(paths: &ProfilePaths) -> io::Result<Self> {
        let root = paths
            .saves_dir()
            .parent()
            .expect("saves have a data root")
            .to_owned();
        fs::create_dir_all(&root)?;
        let _lock = lock_registry(&root)?;
        let path = root.join(REGISTRY);
        let registry = if check_entry(&path, false)? {
            Registry::read(&root)?
        } else {
            let registry = Registry::initial(&root)?;
            registry.stage(&root)?.persist_noclobber(path)?;
            registry
        };
        let store = Self {
            primary: paths.clone(),
            root,
            registry,
        };
        store.active_paths()?;
        Ok(store)
    }

    fn profile_root(&self, id: &str) -> io::Result<PathBuf> {
        self.registry.index(id)?;
        if id == DEFAULT_PROFILE_ID {
            return Ok(self.root.clone());
        }
        let parent = self.root.join("profiles");
        let child = parent.join(id);
        if !check_entry(&parent, true)? || !check_entry(&child, true)? {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                "Profile directory is missing",
            ));
        }
        Ok(child)
    }

    pub fn profile_paths(&self, id: &str) -> io::Result<ProfilePaths> {
        if id == DEFAULT_PROFILE_ID {
            return Ok(self.primary.clone());
        }
        let profile_dir = self.profile_root(id)?;
        Ok(self.primary.player(&profile_dir))
    }

    pub fn active_paths(&self) -> io::Result<ProfilePaths> {
        self.profile_paths(&self.registry.active_id)
    }
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
impl UserProfileStore {
    pub fn profiles(&self) -> &[UserProfile] {
        &self.registry.profiles
    }

    pub fn active_profile(&self) -> &UserProfile {
        self.profiles()
            .iter()
            .find(|p| p.id == self.registry.active_id)
            .expect("registry always contains the active profile")
    }

    pub fn room_name(&self) -> MemberName {
        MemberName::new(&self.active_profile().name).expect("validated profile name")
    }

    // A second window can switch profiles between this window loading the
    // registry and deleting a player. Check the snapshot under the writer lock.
    fn lock_current(&self) -> io::Result<File> {
        let lock = lock_registry(&self.root)?;
        if Registry::read(&self.root)? != self.registry {
            return Err(io::Error::other(
                "Profiles changed in another window. Reload profiles.",
            ));
        }
        Ok(lock)
    }

    #[cfg(test)]
    pub fn save(&self) -> io::Result<()> {
        let _lock = self.lock_current()?;
        self.registry
            .stage(&self.root)?
            .persist(self.root.join(REGISTRY))?;
        Ok(())
    }

    fn commit(&mut self, next: Registry, file: Option<(&Path, &[u8])>) -> io::Result<()> {
        let registry = next.stage(&self.root)?;
        let previous = if let Some((path, bytes)) = file {
            let prior = if check_entry(path, false)? {
                Some(stage(path, &read_bounded(path, MAX_IMAGE_BYTES)?)?)
            } else {
                None
            };
            stage(path, bytes)?.persist(path)?;
            Some((path, prior))
        } else {
            None
        };
        // Publish the registry last so a reader never observes CustomImage
        // before the first complete PNG. Undo the side file on a failed rename.
        if let Err(error) = registry.persist(self.root.join(REGISTRY)) {
            match previous {
                Some((path, Some(prior))) => {
                    prior.persist(path)?;
                }
                Some((path, None)) => fs::remove_file(path)?,
                None => {}
            }
            return Err(error.error);
        }
        self.registry = next;
        Ok(())
    }

    pub fn switch_profile(&mut self, id: &str) -> io::Result<()> {
        let _lock = self.lock_current()?;
        self.profile_root(id)?;
        let mut next = self.registry.clone();
        next.active_id = id.to_owned();
        self.commit(next, None)
    }

    #[cfg(test)]
    pub fn create_profile(&mut self, name: &str, avatar: ProfileAvatar) -> io::Result<String> {
        self.create_player(name, avatar, Accent::Gold, None)
    }

    pub fn create_player(
        &mut self,
        name: &str,
        avatar: ProfileAvatar,
        accent: Accent,
        photo: Option<&[u8]>,
    ) -> io::Result<String> {
        let name = display_name(name).ok_or_else(|| invalid("Enter a display name"))?;
        if avatar == ProfileAvatar::CustomImage && photo.is_none() {
            return Err(invalid("Create the profile before choosing an image"));
        }
        let _lock = self.lock_current()?;
        let parent = self.root.join("profiles");
        if !check_entry(&parent, true)? {
            fs::create_dir(&parent)?;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let id = format!("player-{:016x}", now.as_nanos());
        check_id(&id)?;
        let dir = parent.join(&id);
        if self.profiles().iter().any(|p| p.id == id) {
            return Err(io::Error::new(
                ErrorKind::AlreadyExists,
                "Profile ID already in use",
            ));
        }
        let mut next = self.registry.clone();
        next.profiles.push(UserProfile {
            id: id.clone(),
            name: name.clone(),
            avatar,
            accent,
            created_at_epoch_s: now.as_secs(),
        });
        fs::create_dir(&dir)?;
        let result = (|| {
            if let Some(photo) = photo.filter(|_| avatar == ProfileAvatar::CustomImage) {
                stage(&dir.join(AVATAR), photo)?.persist(dir.join(AVATAR))?;
            }
            self.commit(next, Some((&dir.join(ROOM_NAME), name.as_bytes())))
        })();
        if let Err(e) = result {
            fs::remove_dir_all(dir)?;
            return Err(e);
        }
        Ok(id)
    }

    pub fn update_profile(
        &mut self,
        id: &str,
        name: &str,
        avatar: ProfileAvatar,
    ) -> io::Result<()> {
        let accent = self.profiles()[self.registry.index(id)?].accent;
        self.update_player(id, name, avatar, accent, None)
    }

    pub fn update_player(
        &mut self,
        id: &str,
        name: &str,
        avatar: ProfileAvatar,
        accent: Accent,
        photo: Option<&[u8]>,
    ) -> io::Result<()> {
        let name = display_name(name).ok_or_else(|| invalid("Enter a display name"))?;
        let _lock = self.lock_current()?;
        let dir = self.profile_root(id)?;
        let mut next = self.registry.clone();
        let profile = &mut next.profiles[self.registry.index(id)?];
        let custom = profile.avatar == ProfileAvatar::CustomImage;
        if !custom && avatar == ProfileAvatar::CustomImage && photo.is_none() {
            return Err(invalid("Choose an image before using a custom avatar"));
        }
        let rename = profile.name != name;
        profile.name = name.clone();
        profile.avatar = avatar;
        profile.accent = accent;
        let room_file = dir.join(ROOM_NAME);
        let image = dir.join(AVATAR);
        let remove_image =
            custom && avatar != ProfileAvatar::CustomImage && check_entry(&image, false)?;
        if let Some(photo) = photo.filter(|_| avatar == ProfileAvatar::CustomImage) {
            self.commit(next, Some((&image, photo)))?;
            if rename {
                stage(&room_file, name.as_bytes())?.persist(&room_file)?;
            }
        } else {
            self.commit(
                next,
                rename.then_some((room_file.as_path(), name.as_bytes())),
            )?;
        }
        if remove_image {
            fs::remove_file(image)?;
        }
        Ok(())
    }

    pub fn delete_profile(&mut self, id: &str) -> io::Result<()> {
        let _lock = self.lock_current()?;
        if id == DEFAULT_PROFILE_ID || id == self.registry.active_id {
            return Err(invalid("Cannot delete the primary or active profile"));
        }
        let dir = self.profile_root(id)?;
        let mut next = self.registry.clone();
        next.profiles.retain(|p| p.id != id);
        self.commit(next, None)?;
        fs::remove_dir_all(dir)
    }

    pub fn prepare_photo(
        paths: &ProfilePaths,
        source: &Path,
    ) -> io::Result<(Vec<u8>, egui::ColorImage)> {
        let rgba = square_avatar(&decode_source(
            source,
            paths.saves_dir().parent().expect("profile root"),
        )?);
        Ok((
            encode_rgba8_png(EDGE, EDGE, &rgba).map_err(io::Error::other)?,
            egui::ColorImage::from_rgba_unmultiplied([EDGE as usize; 2], &rgba),
        ))
    }

    #[cfg(test)]
    pub fn import_custom_avatar(&mut self, id: &str, source: &Path) -> io::Result<()> {
        let index = self.registry.index(id)?;
        let image = decode_source(source, &self.root)?;
        let png = encode_rgba8_png(EDGE, EDGE, &square_avatar(&image)).map_err(io::Error::other)?;
        let _lock = self.lock_current()?;
        let path = self.profile_root(id)?.join(AVATAR);
        let mut next = self.registry.clone();
        next.profiles[index].avatar = ProfileAvatar::CustomImage;
        self.commit(next, Some((&path, &png)))
    }

    pub fn custom_avatar(&self, id: &str) -> io::Result<Option<egui::ColorImage>> {
        if self.profiles()[self.registry.index(id)?].avatar != ProfileAvatar::CustomImage {
            return Ok(None);
        }
        let bytes = read_bounded(&self.profile_root(id)?.join(AVATAR), MAX_IMAGE_BYTES)?;
        let image = decode_png_strict(&bytes).map_err(io::Error::other)?;
        if (image.width(), image.height()) != (EDGE, EDGE) {
            return Err(invalid("Invalid avatar dimensions"));
        }
        Ok(Some(egui::ColorImage::from_rgba_unmultiplied(
            [EDGE as usize; 2],
            image.rgba8(),
        )))
    }

    #[cfg(test)]
    pub fn clear_custom_avatar(
        &mut self,
        id: &str,
        icon: BuiltInAvatar,
        accent: Accent,
    ) -> io::Result<()> {
        let name = self.profiles()[self.registry.index(id)?].name.clone();
        self.update_player(id, &name, ProfileAvatar::BuiltIn { icon }, accent, None)
    }
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
fn decode_source(source: &Path, root: &Path) -> io::Result<DecodedTexture> {
    let bytes = read_bounded(source, MAX_IMAGE_BYTES)?;
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return decode_png_strict(&bytes).map_err(io::Error::other);
    }
    #[cfg(target_os = "macos")]
    {
        use fn64_render_wgpu::texture_pack::MAX_OVERRIDE_FILE_BYTES;
        use std::process::Command;
        let extension = source
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(extension.as_str(), "jpg" | "jpeg" | "webp" | "heic") {
            return Err(invalid("Choose a PNG, JPEG, WebP or HEIC image"));
        }
        // Convert the exact bytes checked above, in a private directory inside
        // this profile. The selected path might change during conversion.
        let work = tempfile::tempdir_in(root)?;
        let input = work.path().join("source").with_extension(extension);
        let output = work.path().join("converted.png");
        fs::write(&input, bytes)?;
        let result = Command::new("/usr/bin/sips")
            .args(["-Z", "512", "-s", "format", "png"])
            .arg(input)
            .arg("--out")
            .arg(&output)
            .output()?;
        if !result.status.success() || !output.is_file() {
            return Err(invalid("Unable to convert the selected image. Try a PNG."));
        }
        let png = read_bounded(&output, MAX_OVERRIDE_FILE_BYTES)?;
        decode_png_strict(&png).map_err(io::Error::other)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = root;
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "Unsupported avatar format. Choose a PNG image.",
        ))
    }
}

#[cfg(any(test, all(fn64_runtime_rom, not(fn64_game_linked))))]
fn square_avatar(image: &DecodedTexture) -> Vec<u8> {
    let (width, height) = (image.width(), image.height());
    let side = width.min(height);
    let (left, top) = ((width - side) / 2, (height - side) / 2);
    let sample = |i: u32| {
        let pos =
            ((i as f32 + 0.5) * side as f32 / EDGE as f32 - 0.5).clamp(0.0, (side - 1) as f32);
        let low = pos as u32;
        (low, (low + 1).min(side - 1), pos.fract())
    };
    let mut output = Vec::with_capacity((EDGE * EDGE * 4) as usize);
    for y in 0..EDGE {
        let (y0, y1, fy) = sample(y);
        for x in 0..EDGE {
            let (x0, x1, fx) = sample(x);
            // Interpolate premultiplied colors so hidden RGB never bleeds into edges.
            let mut rgb = [0.0; 3];
            let mut alpha = 0.0;
            for (sx, sy, weight) in [
                (x0, y0, (1.0 - fx) * (1.0 - fy)),
                (x1, y0, fx * (1.0 - fy)),
                (x0, y1, (1.0 - fx) * fy),
                (x1, y1, fx * fy),
            ] {
                let i = (((top + sy) * width + left + sx) * 4) as usize;
                let pixel = &image.rgba8()[i..i + 4];
                let a = pixel[3] as f32 * weight;
                alpha += a;
                for c in 0..3 {
                    rgb[c] += pixel[c] as f32 * a;
                }
            }
            output.extend(rgb.map(|c| {
                if alpha > 0.0 {
                    (c / alpha).round() as u8
                } else {
                    0
                }
            }));
            output.push(alpha.round() as u8);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn named_profiles_share_the_primary_engine_and_isolate_player_data() {
        let (_dir, primary, mut store) = setup();
        let a = store
            .create_profile("North", ProfileAvatar::default())
            .unwrap();
        let b = store
            .create_profile("South", ProfileAvatar::default())
            .unwrap();
        store.switch_profile(&a).unwrap();
        let first = store.active_paths().unwrap();
        store.switch_profile(&b).unwrap();
        let second = store.active_paths().unwrap();
        assert_eq!(second.household(), primary);
        assert_eq!(first.aot_engine_dir(), primary.aot_engine_dir());
        assert_eq!(second.aot_engine_dir(), first.aot_engine_dir());
        assert_ne!(first.saves_dir(), second.saves_dir());
        assert_eq!(first.roms_dir(), second.roms_dir());
        assert_eq!(primary.roms_dir(), second.roms_dir());
        assert_eq!(primary.aot_cache_dir(), second.aot_cache_dir());
        assert_ne!(first.states_dir(), second.states_dir());
    }

    #[test]
    fn legacy_players_default_to_gold_and_keep_their_own_accent() {
        let (dir, paths, store) = setup();
        let path = dir.path().join(REGISTRY);
        let mut data = serde_json::to_value(&store.registry).unwrap();
        let player = &mut data["profiles"][0];
        player.as_object_mut().unwrap().remove("accent");
        player["avatar"]["built_in"]["accent_rgb"] = serde_json::json!([1, 2, 3]);
        fs::write(path, serde_json::to_vec(&data).unwrap()).unwrap();
        let mut store = UserProfileStore::load(&paths).unwrap();
        assert_eq!(store.active_profile().accent, Accent::Gold);
        let id = store
            .create_player("Dot", ProfileAvatar::default(), Accent::Violet, None)
            .unwrap();
        store.switch_profile(&id).unwrap();
        let store = UserProfileStore::load(&paths).unwrap();
        assert_eq!(store.active_profile().accent, Accent::Violet);
        assert_eq!(store.room_name().as_str(), "Dot");
        assert_eq!(store.profiles()[0].accent, Accent::Gold);
    }

    fn setup() -> (TempDir, ProfilePaths, UserProfileStore) {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let store = UserProfileStore::load(&paths).unwrap();
        (dir, paths, store)
    }

    fn png(path: &Path, w: u32, h: u32, rgb: impl Fn(u32, u32) -> [u8; 4]) {
        let mut pixels = Vec::new();
        for y in 0..h {
            for x in 0..w {
                pixels.extend(rgb(x, y));
            }
        }
        fs::write(path, encode_rgba8_png(w, h, &pixels).unwrap()).unwrap();
    }

    #[test]
    fn default_keeps_split_platform_paths_existing_saves_settings_and_room_name() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve_with_platform_dirs(
            None,
            Some(dir.path().join("config")),
            Some(dir.path().join("data")),
        );
        let root = dir.path().join("data/fn64");
        paths.create_saves_dir().unwrap();
        fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        let config = paths.fn64_toml_path().unwrap();
        let save = paths.saves_dir().join("existing.save");
        fs::write(&save, b"progress").unwrap();
        fs::write(&config, b"settings").unwrap();
        fs::write(root.join(ROOM_NAME), " River \n").unwrap();
        let mut store = UserProfileStore::load(&paths).unwrap();
        assert_eq!(store.active_profile().id, DEFAULT_PROFILE_ID);
        assert_eq!(store.room_name().as_str(), "River");
        let id = store
            .create_profile("New", ProfileAvatar::default())
            .unwrap();
        store.switch_profile(&id).unwrap();
        store.switch_profile(DEFAULT_PROFILE_ID).unwrap();
        assert_eq!(store.active_paths().unwrap(), paths);
        assert_eq!(fs::read(&save).unwrap(), b"progress");
        assert_eq!(fs::read(&config).unwrap(), b"settings");
        assert_eq!(
            fs::read_to_string(root.join(ROOM_NAME)).unwrap(),
            " River \n"
        );
        assert!(root.join(REGISTRY).is_file());
        assert!(!root.join("profiles/default").exists());
    }

    #[test]
    fn isolated_crud_round_trip_and_protected_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("only");
        let host = dir.path().join("host");
        let paths = ProfilePaths::resolve_with_platform_dirs(
            Some(&root),
            Some(host.clone()),
            Some(host.clone()),
        );
        let mut store = UserProfileStore::load(&paths).unwrap();
        assert_eq!(store.active_paths().unwrap(), paths);
        let id = store
            .create_profile("Two", ProfileAvatar::default())
            .unwrap();
        let child = root.join("profiles").join(&id);
        assert_eq!(store.profile_paths(&id).unwrap(), paths.player(&child));
        store.switch_profile(&id).unwrap();
        let created = store.active_profile().created_at_epoch_s;
        let avatar = ProfileAvatar::BuiltIn {
            icon: BuiltInAvatar::Mask,
        };
        store.update_profile(&id, "Sky", avatar).unwrap();
        store.save().unwrap();
        let mut reload = UserProfileStore::load(&paths).unwrap();
        assert_eq!(
            reload.active_profile(),
            &UserProfile {
                id: id.clone(),
                name: "Sky".into(),
                avatar,
                accent: Accent::Gold,
                created_at_epoch_s: created
            }
        );
        assert_eq!(fs::read_to_string(child.join(ROOM_NAME)).unwrap(), "Sky");
        assert!(reload.delete_profile("default").is_err());
        assert!(reload.delete_profile(&id).is_err());
        reload.active_paths().unwrap().create_saves_dir().unwrap();
        fs::write(child.join("saves/test"), "progress").unwrap();
        reload.switch_profile("default").unwrap();
        reload.delete_profile(&id).unwrap();
        assert!(!child.exists());
        assert_eq!(UserProfileStore::load(&paths).unwrap().profiles().len(), 1);
        assert!(!host.exists());
    }

    #[test]
    fn registry_replaces_the_file_and_preserves_state_on_failed_side_write() {
        let (dir, paths, mut store) = setup();
        let registry = dir.path().join(REGISTRY);
        let prior = dir.path().join("previous.json");
        fs::hard_link(&registry, &prior).unwrap();
        let original = fs::read(&prior).unwrap();
        store
            .update_profile("default", "First", ProfileAvatar::default())
            .unwrap();
        assert_eq!(fs::read(&prior).unwrap(), original);
        let updated = fs::read(&registry).unwrap();
        assert_ne!(original, updated);
        let room = dir.path().join(ROOM_NAME);
        fs::remove_file(&room).unwrap();
        fs::create_dir(&room).unwrap();
        assert!(store
            .update_profile("default", "Second", ProfileAvatar::default())
            .is_err());
        assert_eq!(store.active_profile().name, "First");
        assert_eq!(fs::read(&registry).unwrap(), updated);
        assert_eq!(
            UserProfileStore::load(&paths).unwrap().profiles(),
            store.profiles()
        );
    }

    #[test]
    fn names_match_room_constraints_and_count_unicode_characters() {
        let (_dir, _paths, mut store) = setup();
        let avatar = ProfileAvatar::default();
        assert!(store.create_profile(" \t\0\n ", avatar).is_err());
        assert!(store.update_profile("default", "\u{202e}", avatar).is_err());
        store
            .update_profile("default", "  Jo\0r\nn\u{200E} \t", avatar)
            .unwrap();
        assert_eq!(store.room_name().as_str(), "Jorn");
        store
            .update_profile("default", &"鳥".repeat(30), avatar)
            .unwrap();
        assert_eq!(store.active_profile().name, "鳥".repeat(24));
        assert_eq!(store.room_name().as_str(), store.active_profile().name);
        assert!(store
            .create_profile("New", ProfileAvatar::CustomImage)
            .is_err());
        assert!(store
            .update_profile("default", "New", ProfileAvatar::CustomImage)
            .is_err());
    }

    #[test]
    fn invalid_ids_and_malformed_registry_never_reach_disk_operations() {
        let (dir, paths, mut store) = setup();
        let registry = dir.path().join(REGISTRY);
        let original = fs::read(&registry).unwrap();
        for id in [
            "",
            "..",
            "../saves",
            "/outside",
            "player-../bad",
            "a\\b",
            "C:\\a",
            "DEFAULT",
            ".",
            "player-0000000000000000/..",
        ] {
            assert!(store.delete_profile(id).is_err());
            assert!(store.switch_profile(id).is_err());
            assert!(store.profile_paths(id).is_err());
            assert!(store
                .clear_custom_avatar(id, BuiltInAvatar::Bolt, Accent::Cyan)
                .is_err());
        }
        assert_eq!(fs::read(&registry).unwrap(), original);
        let mut bad = store.registry.clone();
        bad.profiles.push(store.active_profile().clone());
        for id in ["default", "../saves"] {
            bad.profiles[1].id = id.into();
            let malformed = serde_json::to_vec(&bad).unwrap();
            fs::write(&registry, &malformed).unwrap();
            assert!(UserProfileStore::load(&paths).is_err());
            assert_eq!(fs::read(&registry).unwrap(), malformed);
        }
        fs::write(&registry, b"{").unwrap();
        assert!(UserProfileStore::load(&paths).is_err());
        assert_eq!(fs::read(&registry).unwrap(), b"{");
    }

    #[cfg(unix)]
    #[test]
    fn directory_links_cannot_redirect_profile_creation_switch_or_deletion() {
        use std::os::unix::fs::symlink;
        let (dir, _paths, mut store) = setup();
        let other = tempfile::tempdir().unwrap();
        let marker = other.path().join("keep");
        fs::write(&marker, "intact").unwrap();
        let profiles = dir.path().join("profiles");
        symlink(other.path(), &profiles).unwrap();
        assert!(store
            .create_profile("Away", ProfileAvatar::default())
            .is_err());
        fs::remove_file(&profiles).unwrap();
        let id = store
            .create_profile("Local", ProfileAvatar::default())
            .unwrap();
        fs::rename(profiles.join(&id), other.path().join(&id)).unwrap();
        symlink(other.path(), profiles.join(&id)).unwrap();
        assert!(store.switch_profile(&id).is_err());
        assert!(store.delete_profile(&id).is_err());
        fs::remove_file(profiles.join(&id)).unwrap();
        fs::remove_dir(&profiles).unwrap();
        symlink(other.path(), &profiles).unwrap();
        assert!(store.delete_profile(&id).is_err());
        assert!(other.path().join(id).exists());
        assert_eq!(fs::read_to_string(marker).unwrap(), "intact");
    }

    #[test]
    fn stale_window_cannot_delete_newly_active_profile() {
        let (_dir, paths, mut first) = setup();
        let id = first
            .create_profile("New", ProfileAvatar::default())
            .unwrap();
        let mut second = UserProfileStore::load(&paths).unwrap();
        first.switch_profile(&id).unwrap();
        assert!(second.delete_profile(&id).is_err());
        assert!(second.save().is_err());
        assert_eq!(
            UserProfileStore::load(&paths).unwrap().active_profile().id,
            id
        );
    }

    #[test]
    fn custom_avatar_center_crops_both_axes_and_replaces_png_atomically() {
        let (dir, paths, mut store) = setup();
        let id = store
            .create_profile("Sky", ProfileAvatar::default())
            .unwrap();
        let source = dir.path().join("source.png");
        let target = dir.path().join("profiles").join(&id).join(AVATAR);
        png(&source, 768, 512, |x, _| {
            if !(128..640).contains(&x) {
                [0, 255, 0, 255]
            } else if x % 2 == 0 {
                [100, 0, 0, 255]
            } else {
                [200, 0, 0, 255]
            }
        });
        store.import_custom_avatar(&id, &source).unwrap();
        assert!(!dir.path().join(AVATAR).exists());
        let first = fs::read(&target).unwrap();
        let (prepared, preview) = UserProfileStore::prepare_photo(&paths, &source).unwrap();
        assert_eq!(prepared, first);
        assert_eq!(preview.size, [256, 256]);
        let image = decode_png_strict(&first).unwrap();
        assert_eq!((image.width(), image.height()), (256, 256));
        assert!(image.rgba8().chunks_exact(4).all(|p| p == [150, 0, 0, 255]));
        let prior = dir.path().join("old.png");
        fs::hard_link(&target, &prior).unwrap();
        png(&source, 2, 4, |_, y| {
            if y == 0 || y == 3 {
                [1, 0, 0, 0]
            } else {
                [5, 20, 40, 128]
            }
        });
        store.import_custom_avatar(&id, &source).unwrap();
        assert_eq!(fs::read(&prior).unwrap(), first);
        let replacement = decode_png_strict(&fs::read(&target).unwrap()).unwrap();
        assert!(replacement
            .rgba8()
            .chunks_exact(4)
            .all(|p| p == [5, 20, 40, 128]));
        let mut reload = UserProfileStore::load(&paths).unwrap();
        assert_eq!(reload.custom_avatar(&id).unwrap().unwrap().size, [256, 256]);
        assert_eq!(reload.profiles()[1].avatar, ProfileAvatar::CustomImage);
        reload
            .clear_custom_avatar(&id, BuiltInAvatar::Ramen, Accent::Cyan)
            .unwrap();
        assert!(!target.exists());
        assert_eq!(
            UserProfileStore::load(&paths).unwrap().profiles()[1].avatar,
            ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::Ramen
            }
        );
    }

    #[test]
    fn failed_import_preserves_avatar_and_registry() {
        let (dir, _paths, mut store) = setup();
        let source = dir.path().join("test.png");
        png(&source, 1, 1, |_, _| [20, 80, 120, 255]);
        store.import_custom_avatar("default", &source).unwrap();
        let old_png = fs::read(dir.path().join(AVATAR)).unwrap();
        let old_registry = fs::read(dir.path().join(REGISTRY)).unwrap();
        let mut bad = fs::read(&source).unwrap();
        bad.push(0);
        fs::write(&source, bad).unwrap();
        assert!(store.import_custom_avatar("default", &source).is_err());
        File::create(&source)
            .unwrap()
            .set_len(MAX_IMAGE_BYTES + 1)
            .unwrap();
        assert!(store.import_custom_avatar("default", &source).is_err());
        fs::write(&source, b"invalid").unwrap();
        assert!(store.import_custom_avatar("default", &source).is_err());
        assert_eq!(fs::read(dir.path().join(AVATAR)).unwrap(), old_png);
        assert_eq!(fs::read(dir.path().join(REGISTRY)).unwrap(), old_registry);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_conversion_imports_jpeg_inside_isolated_root() {
        let (dir, _paths, mut store) = setup();
        let original = dir.path().join("test.png");
        let source = dir.path().join("test image.JPG");
        png(&original, 96, 4, |_, _| [120, 10, 30, 255]);
        let result = std::process::Command::new("/usr/bin/sips")
            .args(["-Z", "4608", "-s", "format", "jpeg"])
            .arg(original)
            .arg("--out")
            .arg(&source)
            .output()
            .unwrap();
        assert!(result.status.success());
        store.import_custom_avatar("default", &source).unwrap();
        assert_eq!(
            store.custom_avatar("default").unwrap().unwrap().size,
            [256, 256]
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_png_is_explicitly_unsupported() {
        let (dir, _paths, mut store) = setup();
        let source = dir.path().join("test.jpg");
        fs::write(&source, [0xff, 0xd8, 0xff]).unwrap();
        assert_eq!(
            store
                .import_custom_avatar("default", &source)
                .unwrap_err()
                .kind(),
            ErrorKind::Unsupported
        );
    }
}
