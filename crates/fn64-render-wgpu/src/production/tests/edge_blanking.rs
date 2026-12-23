//! Which deliveries a display's guard bands reach, and which stay raw.

use super::*;
use fn64_render::{
    PresentRequest, PresentedPostViFieldAvailability, ViPresentation, ViScanoutRegisters,
    ViScanoutState,
};

const FRAME: u32 = 0x1000;

/// A 320x240 NTSC display of a 320-pixel RGBA16 image, doubled across.
fn ntsc_display() -> ViPresentation {
    let mut words = [0; ViScanoutRegisters::WORD_COUNT];
    words[0] = 0x0302;
    words[1] = FRAME;
    words[2] = 320;
    words[6] = 525;
    words[9] = 108 << 16 | 748;
    words[10] = 37 << 16 | 511;
    words[12] = 512;
    words[13] = 1024;
    ViPresentation {
        scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
        ..Default::default()
    }
}

/// Black but for the last source column, where games leave a stray strip.
fn strip_at_column_319() -> Vec<u8> {
    let mut storage = vec![0; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
    let mut memory = fn64_runtime::RdramViewMut::from_storage(&mut storage);
    for y in 0..240 {
        let pixel = fn64_runtime::RdramAddr::from_offset(FRAME + (y * 320 + 319) * 2);
        memory.write_logical_bytes(pixel, &[0xff, 0xff]);
    }
    storage
}

fn lit_columns(backend: &mut WgpuBackend) -> Vec<usize> {
    backend.enable_presented_post_vi_field_delivery().unwrap();
    let storage = strip_at_column_319();
    backend
        .present(PresentRequest::live(
            ntsc_display(),
            fn64_runtime::PhysicalRdramRead::from_storage(&storage),
        ))
        .unwrap();
    let PresentedPostViFieldAvailability::Ready(field) = backend.take_presented_post_vi_field()
    else {
        panic!("the post-VI field is always delivered");
    };
    let width = field.width() as usize;
    assert_eq!(width, 640);
    let mut lit: Vec<_> = field
        .rgba8()
        .chunks_exact(4)
        .enumerate()
        .filter(|(_, pixel)| pixel[..3] != [0, 0, 0])
        .map(|(index, _)| index % width)
        .collect();
    lit.sort_unstable();
    lit.dedup();
    lit
}

#[test]
fn a_harness_backend_keeps_the_raw_last_column_and_a_display_backend_blanks_it() {
    let (mut raw, _session) = WgpuBackend::try_new().unwrap();
    assert!(lit_columns(&mut raw).contains(&639));

    let (mut display, _session) =
        WgpuBackend::try_new_with_knobs(&crate::WgpuKnobs::default()).unwrap();
    assert_eq!(lit_columns(&mut display), [0usize; 0]);

    // The switch is live and the scanout cache holds the raw field.
    let control = display.presentation_geometry_control();
    control.set_vi_edge_blanking(false);
    assert!(lit_columns(&mut display).contains(&639));
    control.set_vi_edge_blanking(true);
    assert_eq!(lit_columns(&mut display), [0usize; 0]);
}
