//! Window and Dock icons for the linked game and the content-free shell.

use std::{io, path::Path};
use winit::window::Icon;

use crate::game_identity::GameIdentity;

pub const ICON_SIZE: u32 = 256;
const ICON_RGBA: &[u8] = include_bytes!("../assets/fn64-app-icon.rgba");

pub fn linked_identity(rom: &[u8]) -> Result<GameIdentity, &'static str> {
    GameIdentity::from_rom_with_title(rom, option_env!("FN64_APP_TITLE"))
}

pub fn export(rom_path: &Path, output: &Path) -> io::Result<()> {
    let bytes = std::fs::read(rom_path)?;
    let game =
        linked_identity(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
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
    fn embedded_icon_is_complete_rgba_and_constructible() {
        assert_eq!(ICON_RGBA.len(), ICON_SIZE as usize * ICON_SIZE as usize * 4);
        let _ = window_icon();
    }
}
