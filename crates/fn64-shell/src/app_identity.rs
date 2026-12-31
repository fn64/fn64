//! Window and Dock icons for the linked game and the content-free shell.

use std::{io, path::Path};
use winit::window::Icon;

use crate::game_identity::GameIdentity;

pub const ICON_SIZE: u32 = 256;
const ICON_RGBA: &[u8] = include_bytes!("../assets/fn64-app-icon.rgba");

pub fn linked_identity(rom: &[u8]) -> Result<GameIdentity, &'static str> {
    GameIdentity::from_rom_with_title(rom, option_env!("FN64_APP_TITLE"))
}

pub fn linked_identity_from_manifest(
    manifest: &fn64_boot_harness::TitleManifest,
) -> Result<GameIdentity, &'static str> {
    GameIdentity::from_manifest_title_and_sha(manifest.title, manifest.normalized_rom_sha256)
}

fn write_exported_identity(game: &GameIdentity, output: &Path) -> io::Result<()> {
    let metadata = serde_json::json!({
        "display_title": game.display_title(),
        "bundle_name": game.bundle_name(),
        "id": game.id(),
    });
    std::fs::create_dir_all(output)?;
    fn64_render_reference::png_dump::write_png(
        &output.join("icon.png"),
        1024,
        1024,
        &game.icon_rgba(1024),
    )?;
    std::fs::write(output.join("identity.json"), format!("{metadata:#}\n"))
}

pub fn export(rom_path: &Path, output: &Path) -> io::Result<()> {
    let normalized = fn64_rom_intake::ingest_rom_file(rom_path)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let game = linked_identity(&normalized.bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_exported_identity(&game, output)
}

/// Export app identity (`identity.json` + 1024×1024 `icon.png`) directly from
/// the compiled-in [`fn64_boot_harness::TitleManifest`] with ZERO ROM bytes
/// on disk or in the build.
pub fn export_from_manifest(
    manifest: &fn64_boot_harness::TitleManifest,
    output: &Path,
) -> io::Result<()> {
    let game = linked_identity_from_manifest(manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_exported_identity(&game, output)
}

/// Construct the content-free shell's titlebar/taskbar icon.
pub fn window_icon() -> Icon {
    window_icon_from_rgba(ICON_RGBA)
}

pub fn window_icon_from_rgba(rgba: &[u8]) -> Icon {
    Icon::from_rgba(rgba.to_vec(), ICON_SIZE, ICON_SIZE)
        .expect("fn64-shell: icon dimensions must match its RGBA byte count")
}

pub fn install_platform_application_icon() {
    install_platform_icon_from_rgba(ICON_RGBA)
}

/// Install the process-wide Dock icon on macOS.
///
/// winit deliberately ignores `Window::set_window_icon` on macOS because
/// macOS has application icons rather than per-window icons. The native call
/// is therefore a required second half of the cross-platform mechanism.
#[cfg(target_os = "macos")]
pub fn install_platform_icon_from_rgba(rgba: &[u8]) {
    use std::ffi::c_uchar;
    use std::slice;

    use objc2::ClassType;
    use objc2_app_kit::{
        NSApplication, NSBitmapFormat, NSBitmapImageRep, NSDeviceRGBColorSpace, NSImage,
    };
    use objc2_foundation::{MainThreadMarker, NSSize};

    let mtm = MainThreadMarker::new()
        .expect("fn64-shell: application icon installation must run on the main thread");
    assert_eq!(rgba.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
    let bitmap = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut::<*mut c_uchar>(),
            ICON_SIZE as isize,
            ICON_SIZE as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied,
            ICON_SIZE as isize * 4,
            32,
        )
        .expect("fn64-shell: AppKit refused the embedded app-icon bitmap")
    };
    let destination = unsafe { slice::from_raw_parts_mut(bitmap.bitmapData(), rgba.len()) };
    destination.copy_from_slice(rgba);

    let image = unsafe {
        NSImage::initWithSize(
            NSImage::alloc(),
            NSSize::new(ICON_SIZE.into(), ICON_SIZE.into()),
        )
    };
    unsafe {
        image.addRepresentation(&bitmap);
        NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image));
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install_platform_icon_from_rgba(_rgba: &[u8]) {}

#[cfg(test)]
#[path = "../windows_icon_res.rs"]
mod windows_icon_res;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exporter_uses_the_linked_games_title_and_icon() {
        let tmp = tempfile::tempdir().unwrap();
        let rom = tmp.path().join("unrelated-filename.z64");
        let mut bytes = vec![0; 4096];
        bytes[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        bytes[0x20..0x34].fill(b' ');
        bytes[0x20..0x28].copy_from_slice(b"TEST ROM");
        std::fs::write(&rom, &bytes).unwrap();
        let output = tmp.path().join("art");
        export(&rom, &output).unwrap();
        let game = linked_identity(&bytes).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(output.join("identity.json")).unwrap()).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({
                "display_title": game.display_title(), "bundle_name": game.bundle_name(), "id": game.id(),
            })
        );
        let png = std::fs::read(output.join("icon.png")).unwrap();
        assert!(
            png == fn64_render_reference::png_dump::encode_rgba8(1024, 1024, &game.icon_rgba(1024))
        );
        let _ = window_icon_from_rgba(&game.icon_rgba(ICON_SIZE));
    }

    #[test]
    fn classic_port_stamp_uses_only_the_bezel_and_pins_as_ink() {
        let ink_at = |x: usize, y: usize| {
            let off = (y * 256 + x) * 4;
            crate::game_identity::port_stamp_ink([
                ICON_RGBA[off],
                ICON_RGBA[off + 1],
                ICON_RGBA[off + 2],
                ICON_RGBA[off + 3],
            ])
        };
        let count = ICON_RGBA.len() / 4;
        let ink = ICON_RGBA
            .chunks_exact(4)
            .filter(|px| crate::game_identity::port_stamp_ink([px[0], px[1], px[2], px[3]]) > 0)
            .count();
        assert_eq!((ink * 1000 + count / 2) / count, 345);
        assert_eq!(&ICON_RGBA[..4], &[0, 0, 0, 0]);
        // Transparent corners, low-alpha squircle edge pixels, machined rim, and
        // top/bottom obsidian gradient must all yield exact 0 stamp ink.
        for (x, y) in [
            (0, 0),
            (255, 0),
            (0, 255),
            (255, 255),
            (45, 9),
            (128, 8),
            (7, 128),
            (128, 247),
            (128, 16),
            (128, 236),
        ] {
            assert_eq!(ink_at(x, y), 0, "expected zero stamp ink at ({x}, {y})");
        }
        // Centerline y=128 hits bezel and all three pins with full ink, while gaps
        // and outer rim/background stay strictly at zero ink.
        for x in [36, 79, 128, 177, 219] {
            assert_eq!(ink_at(x, 128), 255, "expected full stamp ink at ({x}, 128)");
        }
        for x in [0, 8, 16, 54, 103, 152, 201, 239, 247, 255] {
            assert_eq!(ink_at(x, 128), 0, "expected zero stamp ink at ({x}, 128)");
        }
        assert_eq!(ink_at(128, 32), 255);
        assert_eq!(ink_at(128, 220), 255);
        // Antialiased mark boundary preserves smooth intermediate ink.
        let edge_ink = ink_at(24, 128);
        assert!(
            (1..255).contains(&edge_ink),
            "expected antialiased stamp ink at (24, 128), got {edge_ink}"
        );
    }

    #[test]
    fn embedded_icon_is_complete_rgba_and_constructible() {
        assert_eq!(ICON_RGBA.len(), ICON_SIZE as usize * ICON_SIZE as usize * 4);
        let _ = window_icon();
    }

    #[test]
    fn windows_ico_top_frame_matches_runtime_icon_size() {
        let frames = windows_icon_res::parse_ico(include_bytes!("../assets/fn64-app-icon.ico"))
            .expect("canonical .ico must parse");
        let largest = frames.last().expect("canonical .ico must be non-empty");
        assert_eq!(u32::from(largest.pixel_width()), ICON_SIZE);
        assert_eq!(u32::from(largest.pixel_height()), ICON_SIZE);
        assert!(largest.is_png());
    }

    #[test]
    fn exporter_from_manifest_requires_no_rom_file() {
        const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        static INPUTS: [fn64_boot_harness::AcceptedRomInput; 1] =
            [fn64_boot_harness::AcceptedRomInput {
                normalized_sha256: SHA,
                transform: fn64_boot_harness::RomTransform::Identity,
            }];
        let manifest = fn64_boot_harness::TitleManifest {
            title: "ROM-less Export Test",
            normalized_rom_sha256: SHA,
            boot_context_sha256: None,
            video_profile_id: None,
            save_chip: fn64_boot_harness::CartridgeSaveChip::SramBanked,
            cart_handle_vram: None,
            resident_sections: None,
            tv_standard: fn64_boot_harness::TvType::Ntsc,
            port_count: 4,
            accepted_inputs: &INPUTS,
        };
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("manifest-art");
        export_from_manifest(&manifest, &output).unwrap();
        let metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(output.join("identity.json")).unwrap()).unwrap();
        assert_eq!(metadata["display_title"], "ROM-less Export Test");
        assert_eq!(metadata["id"], SHA);
        assert!(output.join("icon.png").is_file());
    }
}
