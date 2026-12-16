//! Color-target registry capacity eviction against the reference renderer.
//!
//! The hardware has no target registry: any RDRAM address can be a color
//! image. A stream that fills more distinct, non-overlapping color images
//! than the registry holds must render exactly as `fn64-render-reference`
//! does, and an evicted image drawn to again must seed from guest RDRAM.

use super::*;

const W: u32 = 16;
const H: u32 = 8;
const IMAGE_BYTES: usize = (W * H * 2) as usize;
/// One more image than `COLOR_TARGET_REGISTRY_CAPACITY` (6) holds.
const IMAGES: u32 = 7;

fn image_address(index: u32) -> u32 {
    TARGET_ADDRESS + index * 0x400
}

fn fill_packet(image: u32, rgba16: u16, lower_right: (u32, u32)) -> Vec<u32> {
    let (lrx, lry) = lower_right;
    vec![
        0x2du32 << 24,
        ((W * 4) << 12) | (H * 4),
        0x2f30_0000,
        0,
        (u32::from(SET_COLOR_IMAGE) << 24) | (2 << 19) | (W - 1),
        image_address(image),
        0x37u32 << 24,
        (u32::from(rgba16) << 16) | u32::from(rgba16),
        (0x36u32 << 24) | ((lrx * 4) << 12) | (lry * 4),
        0,
    ]
}

fn full_fill(image: u32, rgba16: u16) -> Vec<u32> {
    fill_packet(image, rgba16, (W - 1, H - 1))
}

struct Lanes {
    ref_backend: fn64_render_reference::ReferenceBackend,
    ref_rdram: Vec<u8>,
    wgpu_backend: WgpuBackend,
    session: RawDpcAbiSession,
    wgpu_rdram: Vec<u8>,
}

impl Lanes {
    fn new() -> Self {
        let mut ref_backend = fn64_render_reference::ReferenceBackend::new();
        ref_backend
            .create(&fn64_render::RenderConfig {
                width: W,
                height: H,
                tv_type: fn64_runtime::TvType::default(),
            })
            .unwrap();
        let (mut wgpu_backend, session) = WgpuBackend::try_new().unwrap();
        wgpu_backend.disable_gpu_triangle_draw_for_test();
        configure_extent(&mut wgpu_backend, W, H);
        Self {
            ref_backend,
            ref_rdram: vec![0; LAYOUT_BYTES as usize],
            wgpu_backend,
            session,
            wgpu_rdram: vec![0; LAYOUT_BYTES as usize],
        }
    }

    /// Runs one packet through both lanes. The wgpu lane's refusal is
    /// returned as its message; the reference lane must accept.
    fn run(&mut self, words: &[u32]) -> Result<(), String> {
        let end = COMMAND_START + (words.len() * 4) as u32;
        for (i, &word) in words.iter().enumerate() {
            let offset = COMMAND_START as usize + i * 4;
            self.ref_rdram[offset..offset + 4].copy_from_slice(&word.to_ne_bytes());
        }
        self.ref_backend
            .process_rdp_commands(&mut self.ref_rdram, COMMAND_START, end, TARGET_ADDRESS, true)
            .unwrap();

        let request = self.session.plan_request(capture(words.to_vec()));
        let planned = self
            .wgpu_backend
            .plan_raw_dpc(request)
            .map_err(|e| e.to_string())?;
        let reads = DeferredGuestReadCapture::new(
            planned
                .guest_read_plan()
                .reads()
                .iter()
                .map(|read| {
                    let start = read.range().start().get() as usize;
                    let len = read.range().len() as usize;
                    CapturedGuestRead::try_new(*read, self.wgpu_rdram[start..start + len].to_vec())
                        .unwrap()
                })
                .collect(),
        );
        let bound = self
            .session
            .finalize_and_submit(planned, reads)
            .map_err(|e| e.to_string())?;
        let submission = bound.submission();
        let prepared = self
            .wgpu_backend
            .execute_raw_dpc(bound)
            .map_err(|e| e.to_string())?;
        let staged = self.wgpu_backend.staged_guest_render_target_writes(submission);
        let ranges: Vec<_> = staged
            .iter()
            .map(|write| match write.access().region() {
                fn64_render_ir::ResourceRegion::Rdram { range, .. } => range,
                other => panic!("expected an RDRAM write, got {other:?}"),
            })
            .collect();
        let committed = self
            .session
            .commit_guest_render_target_writes(prepared, staged)
            .map_err(|e| e.to_string())?;
        let payloads = self
            .wgpu_backend
            .committed_guest_render_target_bytes(submission);
        for (range, bytes) in ranges.iter().zip(payloads.iter()) {
            let start = range.start().get() as usize;
            self.wgpu_rdram[start..start + range.len() as usize].copy_from_slice(bytes);
        }
        let mut fabric = admitted_fabric();
        let token = fabric.pending_dpc_submission().unwrap().token;
        let ready = fabric.prepare_dpc_commit(token).unwrap();
        let capsule = self
            .session
            .seal_publication(committed, ready)
            .map_err(|e| e.to_string())?;
        self.wgpu_backend.publish_raw_dpc(capsule);
        Ok(())
    }

    fn assert_images_match(&self, step: &str) {
        for image in 0..IMAGES {
            let base = image_address(image) as usize;
            let reference: Vec<u8> = (0..IMAGE_BYTES)
                .map(|i| self.ref_rdram[(base + i) ^ 3])
                .collect();
            assert_eq!(
                &self.wgpu_rdram[base..base + IMAGE_BYTES],
                &reference[..],
                "[{step}] image {image} diverged from ReferenceBackend"
            );
        }
    }

    fn resident(&self, image: u32) -> Option<crate::TargetGeneration> {
        self.wgpu_backend
            .color_targets()?
            .residents()
            .iter()
            .find(|resident| resident.key().address().get() == image_address(image))
            .map(|resident| resident.generation())
    }
}

#[test]
fn more_color_images_than_registry_slots_evict_and_match_the_reference() {
    let mut lanes = Lanes::new();
    let colours: [u16; IMAGES as usize] = [0xF801, 0x07C1, 0x003F, 0xFFC1, 0x8421, 0x4211, 0xC631];
    for (image, &colour) in (0..IMAGES).zip(&colours) {
        lanes
            .run(&full_fill(image, colour))
            .unwrap_or_else(|e| panic!("image {image}: wgpu lane refused: {e}"));
        lanes.assert_images_match(&format!("fill image {image}"));
    }
    let evicted_generation = 1;
    assert_eq!(
        lanes.resident(0),
        None,
        "image 0 is the least recently installed and was evicted for image {}",
        IMAGES - 1
    );

    // A partial fill of the evicted image needs its other pixels from guest
    // RDRAM, where the earlier fill committed them.
    lanes
        .run(&fill_packet(0, 0x7BDF, (7, 3)))
        .unwrap_or_else(|e| panic!("returning image 0: wgpu lane refused: {e}"));
    lanes.assert_images_match("partial fill of evicted image 0");
    let returned = lanes.resident(0).expect("image 0 is resident again");
    assert!(
        returned.get() > evicted_generation,
        "a returning key continues past every generation it had: {returned:?}"
    );
    assert_eq!(lanes.resident(1), None, "image 1 is now the eviction victim");

    lanes
        .run(&fill_packet(1, 0x0421, (3, 7)))
        .unwrap_or_else(|e| panic!("returning image 1: wgpu lane refused: {e}"));
    lanes.assert_images_match("partial fill of evicted image 1");
}

#[test]
fn one_packet_needing_more_color_images_than_registry_slots_matches_the_reference() {
    let mut lanes = Lanes::new();
    let words: Vec<u32> = (0..IMAGES).flat_map(|image| full_fill(image, 0xF801)).collect();
    lanes
        .run(&words)
        .unwrap_or_else(|e| panic!("one packet filling {IMAGES} images: wgpu lane refused: {e}"));
    lanes.assert_images_match("one packet past registry capacity");
    for image in 0..IMAGES {
        assert!(lanes.resident(image).is_some(), "image {image} is resident");
    }
}
