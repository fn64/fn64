//! Place the selected post-VI picture only at the window boundary.
use crate::video_config::CameraAspect;
use fn64_render::{PresentedPostViField, ViScaleAxis, ViScanoutRegisters};

#[derive(Default)]
pub(crate) struct FieldHistory(Option<(PresentedPostViField, u32, CameraAspect)>);

pub(crate) struct WindowField {
    pub field: PresentedPostViField,
    pub width: u32,
    layout: Layout,
}

enum Layout {
    Direct,
    Align {
        first: u32,
        inset: u32,
    },
    Weave {
        previous: PresentedPostViField,
        second: bool,
    },
}

fn interlaced(field: &PresentedPostViField) -> Option<ViScanoutRegisters> {
    let vi = field.presentation();
    let regs = vi.scanout.registers()?;
    (regs.resample().field.interlaced()
        && !vi.source_blanked()
        && regs.filters().pixel_type != fn64_render::ViPixelType::Blank
        && !vi.repeat_line
        && vi.fade.is_none()
        && field.height() > 1)
        .then_some(regs)
}

impl FieldHistory {
    pub fn prepare(
        &mut self,
        field: PresentedPostViField,
        width: u32,
        camera: CameraAspect,
        interval: u64,
    ) -> WindowField {
        let (scale, staged_width) = match field.presentation_geometry() {
            Ok(image) => {
                let scale = image.scale();
                // Widened widescreen 3D geometry already carries the exact
                // expanded width without stale overscan columns; preserve it
                // instead of truncating to the 4:3 width.
                let w = if image.width() > field.width().saturating_mul(scale) {
                    image.width()
                } else {
                    width * scale
                };
                (scale, w)
            }
            Err(_) => (1, width),
        };
        let layout = self
            .pair(&field, width, camera, interval, scale)
            .unwrap_or(Layout::Direct);
        WindowField {
            field,
            width: staged_width,
            layout,
        }
    }

    // Pair before latest-wins delivery. The window can miss the other parity.
    fn pair(
        &mut self,
        field: &PresentedPostViField,
        width: u32,
        camera: CameraAspect,
        interval: u64,
        scale: u32,
    ) -> Option<Layout> {
        let previous = self.0.take();
        let regs = interlaced(field)?;
        self.0 = Some((field.share_native_field(), width, camera));
        let (prior, old_width, old_camera) = previous?;
        let old = interlaced(&prior)?;
        let elapsed = field
            .presentation()
            .noise_seed
            .checked_sub(prior.presentation().noise_seed)?;
        let window = regs.active_window()?;
        let before = old.active_window()?;
        let start = window.vertical_register() >> 16;
        let last = before.vertical_register() >> 16;
        if !(1..=interval).contains(&elapsed)
            || old_width != width
            || old_camera != camera
            || old.width() != regs.width()
            || old.status() != regs.status()
            || before.horizontal_register() != window.horizontal_register()
            || prior.height() != field.height()
            || old.resample().field == regs.resample().field
            || old.resample().x != regs.resample().x
            || old.resample().y != regs.resample().y
            || start.abs_diff(last) != 2
        {
            return None;
        }
        // The two half-lines of V_START accompany a one-source-row origin
        // change. A double Y step puts that row halfway between samples.
        let second = start > last;
        let inset = match regs.resample().y.step_u2_10() {
            ViScaleAxis::ONE => scale,
            step if step == 2 * ViScaleAxis::ONE => {
                if scale == 1 {
                    return Some(Layout::Weave {
                        previous: prior,
                        second,
                    });
                }
                scale / 2
            }
            _ => return None,
        };
        Some(Layout::Align {
            first: if second { 0 } else { inset },
            inset,
        })
    }
}

impl WindowField {
    pub fn height(&self) -> u32 {
        match self.layout {
            Layout::Weave { .. } => 2 * self.field.height(),
            _ => self
                .field
                .presentation_geometry()
                .map_or(self.field.height(), |image| image.height()),
        }
    }

    // (source row, destination row, count). Clamp the exposed top edge to
    // the first shared sample on both parities, retaining the original height.
    fn bands(&self, mut copy: impl FnMut(u32, u32, u32)) {
        if let Layout::Align { first, inset } = self.layout {
            for y in 0..inset {
                copy(first, y, 1);
            }
            copy(first, inset, self.height() - inset);
        } else {
            copy(0, 0, self.height());
        }
    }

    pub fn copy_host(&self, dst: &mut [u8]) {
        #[cfg(feature = "field-costs")]
        let _cost = fn64_runtime::field_costs::picture(fn64_runtime::field_costs::Picture::Stage);
        let (src, stride) = match self.field.presentation_geometry() {
            Ok(image) => (image.rgba8(), image.width() as usize * 4),
            Err(_) => (self.field.rgba8(), self.field.width() as usize * 4),
        };
        let row = self.width as usize * 4;
        assert_eq!(dst.len(), self.height() as usize * row);
        if let Layout::Weave { previous, second } = &self.layout {
            let mut sources = [src, previous.rgba8()];
            if *second {
                sources.swap(0, 1);
            }
            for (i, line) in dst.chunks_exact_mut(row).enumerate() {
                let start = i / 2 * stride;
                line.copy_from_slice(&sources[i % 2][start..start + row]);
            }
        } else {
            self.bands(|from, to, count| {
                for i in 0..count {
                    let start = (from + i) as usize * stride;
                    let offset = (to + i) as usize * row;
                    dst[offset..offset + row].copy_from_slice(&src[start..start + row]);
                }
            });
        }
    }

    pub(super) fn textures(
        &self,
        device: &wgpu::Device,
        device_token: fn64_render_wgpu::GpuDeviceToken,
    ) -> Option<[&wgpu::Texture; 2]> {
        fn texture<'a>(
            field: &'a PresentedPostViField,
            device: &wgpu::Device,
            device_token: fn64_render_wgpu::GpuDeviceToken,
        ) -> Option<&'a wgpu::Texture> {
            let resident = match field.presentation_geometry() {
                Ok(image) => image.resident_image()?,
                Err(_) => field.resident_image()?,
            };
            let composed = resident
                .as_any()
                .downcast_ref::<fn64_render_wgpu::GpuComposedImage>()
                .filter(|image| image.device_token() == device_token && image.device() == device);
            #[cfg(feature = "field-costs")]
            if composed.is_none() {
                fn64_runtime::field_costs::host_fallback();
            }
            composed.map(|image| image.texture())
        }
        let current = texture(&self.field, device, device_token)?;
        let mut pair = [current, current];
        if let Layout::Weave { previous, .. } = &self.layout {
            pair[1] = texture(previous, device, device_token)?;
        }
        Some(pair)
    }

    pub(super) fn encode(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        device: &wgpu::Device,
        mut sources: [&wgpu::Texture; 2],
        dest: &wgpu::Texture,
        scratch: &mut Option<wgpu::Buffer>,
    ) {
        let extent = |height| wgpu::Extent3d {
            width: self.width,
            height,
            depth_or_array_layers: 1,
        };
        if let Layout::Weave { second, .. } = self.layout {
            if second {
                sources.swap(0, 1);
            }
            // Double the pitch to interleave two transfers instead of issuing a copy per line.
            let pitch = (self.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let size = u64::from(pitch) * u64::from(self.height());
            if scratch.as_ref().is_none_or(|b| b.size() < size) {
                *scratch = Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("fn64 interlaced field pair"),
                    size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                }));
            }
            let buffer = scratch.as_ref().unwrap();
            let rows = |offset, stride| wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            };
            for (i, source) in sources.iter().enumerate() {
                encoder.copy_texture_to_buffer(
                    source.as_image_copy(),
                    rows(i as u64 * u64::from(pitch), 2 * pitch),
                    extent(self.field.height()),
                );
            }
            encoder.copy_buffer_to_texture(
                rows(0, pitch),
                dest.as_image_copy(),
                extent(self.height()),
            );
        } else {
            self.bands(|from, to, count| {
                let mut src = sources[0].as_image_copy();
                let mut dst = dest.as_image_copy();
                src.origin.y = from;
                dst.origin.y = to;
                encoder.copy_texture_to_texture(src, dst, extent(count));
            });
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use fn64_render::{PresentationGeometry, ViPresentation, ViScanoutRegisters, ViScanoutState};

    pub(crate) fn sample(tick: u64, start: u32, step: u32, scale: u32) -> PresentedPostViField {
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 2 | (1 << 6);
        words[2] = 3;
        words[4] = (tick / 10) as u32 & 1;
        words[9] = 3;
        words[10] = (start << 16) | (start + 8);
        words[13] = step << 10;
        let vi = ViPresentation {
            noise_seed: tick,
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            ..Default::default()
        };
        // The later field starts one source line further into a striped picture.
        let pixels = |density: u32| {
            (0..4 * density)
                .flat_map(|y| {
                    vec![
                        (step * y + u32::from(start == 37) * density) as u8;
                        (3 * density * 4) as usize
                    ]
                })
                .collect()
        };
        let mut field = PresentedPostViField::rgba8888(vi, 3, 4, pixels(1)).unwrap();
        if scale > 1 {
            field.set_presentation_geometry(Ok(PresentationGeometry::rgba8888(
                0,
                scale,
                3 * scale,
                4 * scale,
                pixels(scale),
            )
            .unwrap()));
        }
        field
    }

    fn rows(picture: WindowField) -> Vec<u8> {
        let mut bytes = vec![255; (picture.width * picture.height() * 4) as usize];
        picture.copy_host(&mut bytes);
        bytes
            .chunks_exact(picture.width as usize * 4)
            .map(|row| row[0])
            .collect()
    }

    #[test]
    fn still_lines_keep_their_rows_at_each_density() {
        for (step, scale) in [(1, 1), (1, 2), (1, 4), (2, 2), (2, 4)] {
            let mut history = FieldHistory::default();
            let mut next = |tick, start| {
                rows(history.prepare(
                    sample(tick, start, step, scale),
                    2,
                    CameraAspect::Original,
                    10,
                ))
            };
            next(10, 35);
            let even = next(20, 37);
            assert_eq!(even, next(30, 35), "step {step} scale {scale}");
            assert_eq!(even.last(), Some(&((4 * scale - 1) as u8 * step as u8)));
        }
    }

    #[test]
    fn native_double_step_weaves_in_start_order() {
        let mut history = FieldHistory::default();
        for (tick, start) in [(10, 37), (20, 35), (30, 37)] {
            let picture = history.prepare(sample(tick, start, 2, 1), 2, CameraAspect::Original, 10);
            if tick != 10 {
                assert_eq!(rows(picture), (0..8).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn discontinuities_do_not_weave_an_old_picture() {
        use CameraAspect::{Original, Widescreen};
        for (tick, start, step, width, camera) in [
            (30, 37, 2, 2, Original), // late, same parity
            (40, 37, 2, 2, Original), // missing pair
            (20, 35, 2, 2, Original), // no V_START displacement
            (20, 39, 2, 2, Original), // unrelated window move
            (20, 37, 1, 2, Original), // changed step
            (20, 37, 2, 1, Original), // changed overscan
            (20, 37, 2, 2, Widescreen),
        ] {
            let mut history = FieldHistory::default();
            history.prepare(sample(10, 35, 2, 1), 2, Original, 10);
            let picture = history.prepare(sample(tick, start, step, 1), width, camera, 10);
            assert!(matches!(picture.layout, Layout::Direct));
        }
    }

    #[test]
    fn progressive_or_blank_scanout_breaks_the_pair() {
        for blanked in [false, true] {
            let mut history = FieldHistory::default();
            history.prepare(sample(10, 35, 2, 1), 2, Default::default(), 10);
            let mut vi = sample(20, 37, 2, 1).presentation();
            if blanked {
                vi.blanked = true;
            } else {
                let mut words = vi.scanout.registers().unwrap().words();
                words[0] &= !(1 << 6);
                vi.scanout = ViScanoutState::Registers(ViScanoutRegisters::from_words(words));
            }
            let field = PresentedPostViField::rgba8888(vi, 3, 4, vec![0; 48]).unwrap();
            assert_eq!(
                rows(history.prepare(field, 2, Default::default(), 10)),
                vec![0; 4]
            );
            let next = history.prepare(sample(30, 35, 2, 1), 2, Default::default(), 10);
            assert!(matches!(next.layout, Layout::Direct));
        }
    }

    #[test]
    fn a_new_native_field_can_weave_the_original_of_an_enhanced_picture() {
        let mut history = FieldHistory::default();
        history.prepare(sample(10, 35, 2, 4), 2, CameraAspect::Original, 10);
        let next = history.prepare(sample(20, 37, 2, 1), 2, CameraAspect::Original, 10);
        assert_eq!(rows(next), (0..8).collect::<Vec<_>>());
    }

    #[test]
    #[ignore = "requires a host graphics adapter"]
    fn device_staging_matches_host_bytes_including_overscan() {
        use crate::present::{pollster_block_on, read_texture_rgba8, Presenter};
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster_block_on(adapter.request_device(&Default::default())).unwrap();
        let mut scratch = None;
        for step in [1, 2] {
            for scale in [1, 2, 4] {
                let mut history = FieldHistory::default();
                let mut prior = None;
                for (tick, start) in [(10, 35), (20, 37), (30, 35)] {
                    let field = sample(tick, start, step, scale);
                    let source = Presenter::make_texture(&device, 3 * scale, 4 * scale);
                    let bytes = match field.presentation_geometry() {
                        Ok(image) => image.rgba8(),
                        Err(_) => field.rgba8(),
                    };
                    queue.write_texture(
                        source.as_image_copy(),
                        bytes,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(12 * scale),
                            rows_per_image: None,
                        },
                        source.size(),
                    );
                    let picture = history.prepare(field, 2, CameraAspect::Original, 10);
                    let dest = Presenter::make_texture(&device, picture.width, picture.height());
                    let mut expected = vec![0; (picture.width * picture.height() * 4) as usize];
                    picture.copy_host(&mut expected);
                    let mut encoder = device.create_command_encoder(&Default::default());
                    picture.encode(
                        &mut encoder,
                        &device,
                        [&source, prior.as_ref().unwrap_or(&source)],
                        &dest,
                        &mut scratch,
                    );
                    queue.submit([encoder.finish()]);
                    assert_eq!(
                        read_texture_rgba8(&device, &queue, &dest, picture.width, picture.height())
                            .unwrap(),
                        expected
                    );
                    prior = Some(source);
                }
            }
        }
    }

    #[test]
    fn widened_presentation_geometry_preserves_full_widescreen_width() {
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0000_0202;
        words[1] = 0x1000;
        words[2] = 320;
        words[9] = 320;
        words[10] = 240 * 2;
        words[12] = 1024;
        words[13] = 1024;
        let vi = ViPresentation {
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            ..Default::default()
        };
        let mut field =
            PresentedPostViField::rgba8888(vi, 320, 240, vec![0; 320 * 240 * 4]).unwrap();
        let wide_w = 426 * 2;
        let wide_h = 240 * 2;
        field.set_presentation_geometry(Ok(PresentationGeometry::rgba8888(
            0x1000,
            2,
            wide_w,
            wide_h,
            vec![255; (wide_w * wide_h * 4) as usize],
        )
        .unwrap()));
        let mut history = FieldHistory::default();
        // Overscan-cropped width is 319, but widened geometry keeps full 852 px width.
        let prepared = history.prepare(field, 319, CameraAspect::Widescreen, 10);
        assert_eq!(prepared.width, wide_w);
        assert_eq!(prepared.height(), wide_h);
    }
}
