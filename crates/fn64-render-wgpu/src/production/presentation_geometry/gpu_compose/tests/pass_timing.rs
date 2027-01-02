//! Live device timing of the 4x raster, compose and post-process passes.

use super::super::super::{host_draw, replay::Rect, trace};
use super::*;
use crate::device::pass_timing::{
    optional_features, GpuPass, GpuPassClock, GpuSection, PassTimer, SampleFault, SectionTiming,
    TimingFault,
};
use crate::targets::{GeometrySpanSeed, HostReplay, PresentationStatusCheck, TriangleTargetExtent};
use crate::vi_scanout::pass::ReadbackPolicy;
use crate::{
    PostOutputEncoding, PostProcessChain, PostProcessConfig, PresentationAntiAliasing,
    PresentationCrtMode, PresentationFidelity, PresentationMsaa, PresentationViewport,
    RemasterLightingMode, TrianglePipelineRenderer,
};
use std::sync::mpsc;

const SCALE: u32 = 4;
const GUEST: TriangleTargetExtent = TriangleTargetExtent {
    width: 320,
    height: 240,
};
const HOST: TriangleTargetExtent = TriangleTargetExtent {
    width: GUEST.width * SCALE,
    height: GUEST.height * SCALE,
};

type Report = Result<SectionTiming, GpuSection>;

struct Rig {
    renderer: Box<TrianglePipelineRenderer>,
    composer: GpuComposer,
    chain: PostProcessChain,
    output: wgpu::Texture,
    native: PresentedPostViField,
    key: ColorTargetKey,
    info: wgpu::AdapterInfo,
    timeout: Duration,
}

/// `armed` stands in for an armed trace when the device is requested.
fn rig(armed: bool) -> Rig {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: crate::HeadlessBackend::AnyNative.wgpu_backends(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: optional_features(adapter.features(), armed),
        ..Default::default()
    }))
    .unwrap();
    let info = adapter.get_info();
    let timeout = crate::device::adapter_selection::poll_timeout_for_device_type(info.device_type);
    let renderer = TrianglePipelineRenderer::from_shared_device_with_token(
        device.clone(),
        queue.clone(),
        info.clone(),
        GpuDeviceToken::mint(),
    )
    .unwrap();
    let guest = (GUEST.width, GUEST.height);
    let (native, key) = field(&Scene {
        name: "pass timing",
        native: guest,
        target: guest,
        origin_row: 0,
        x_scale: 1024,
        y_scale: 1024,
        native_rgba8: (0..guest.0 * guest.1)
            .flat_map(|i| [i as u8, (i >> 4) as u8, (i >> 8) as u8, 255])
            .collect(),
        geometry: Box::new(|_| Vec::new()),
    });
    let output = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: HOST.width,
            height: HOST.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let composer = GpuComposer::new(&device, &queue, timeout);
    let source = geometry_texture(&device, &queue, GUEST.width, GUEST.height, native.rgba8());
    let chain = PostProcessChain::new(&device, &queue, &source, output.format());
    Rig {
        renderer,
        composer,
        chain,
        output,
        native,
        key,
        info,
        timeout,
    }
}

/// A rig with its clock, unless the adapter is a software rasterizer: host threads'
/// pass times are not device time, and these checks are not validated against them.
fn timed_rig() -> Option<(Rig, GpuPassClock, mpsc::Receiver<Report>)> {
    let rig = rig(true);
    if rig.info.device_type == wgpu::DeviceType::Cpu {
        eprintln!("skipped: {} is not a GPU", rig.info.name);
        return None;
    }
    let (clock, reports) = rig.clock();
    let clock = clock.expect("this host's GPU has timestamp queries");
    Some((rig, clock, reports))
}

/// Wait for the submitted work, then for the resolves its completion submits.
fn drain(device: &wgpu::Device, timeout: Duration) {
    for _ in 0..2 {
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(timeout),
            })
            .unwrap();
    }
}

/// Overlapping opaque rectangles, so every pixel is shaded several times.
fn replay() -> HostReplay {
    let mut replay = HostReplay::default();
    host_draw::append_solid_rect(
        &mut replay,
        GUEST,
        SCALE,
        Rect::whole(GUEST),
        [20, 40, 60, 255],
        None,
    );
    for i in 0..48u32 {
        host_draw::append_solid_rect(
            &mut replay,
            GUEST,
            SCALE,
            Rect {
                x0: i * 3,
                y0: i * 2,
                x1: GUEST.width - i,
                y1: GUEST.height - i * 2,
            },
            [(i * 5) as u8, 255 - (i * 4) as u8, (i * 37) as u8, 255],
            None,
        );
    }
    replay
}

impl Rig {
    fn clock(&self) -> (Option<GpuPassClock>, mpsc::Receiver<Report>) {
        let (sender, reports) = mpsc::channel();
        let sink = Arc::new(move |report| {
            let _ = sender.send(report);
        });
        let clock = GpuPassClock::new(self.renderer.device(), self.renderer.queue(), sink);
        (clock, reports)
    }

    fn time_with(&mut self, clock: Option<GpuPassClock>) {
        self.renderer.set_pass_clock(clock.clone());
        self.composer.set_pass_clock(clock.clone());
        self.chain.set_pass_clock(clock);
    }

    /// One field through every 4x path. Returns the composed and the filtered picture.
    fn present(&mut self) -> [Vec<u8>; 2] {
        let replay = replay();
        let tables = detail::tables(
            &self.native,
            self.key,
            SCALE,
            PresentationComposeMode::Direct,
        )
        .unwrap();
        // Clear, four-sample host replay, and compose in the same command buffer.
        let prepared = self.composer.prepare(self.native.rgba8(), &tables, SCALE);
        self.renderer.begin_geometry_span(
            self.key,
            HOST,
            GeometrySpanSeed::Uniform([0, 0, 0, 255]),
        );
        let mut fence = None;
        self.renderer
            .draw_host_replay_resident(
                &replay,
                PresentationMsaa::X4,
                None,
                PresentationFidelity::default(),
                |encoder, color| {
                    fence = Some(self.composer.encode(encoder, color, &prepared));
                },
            )
            .unwrap();
        fence.unwrap().retire().unwrap();
        let composed = prepared.output.read_rgba8().unwrap();
        let resident = self.renderer.suspend_replay();
        // Compose alone, over the resident raster.
        self.composer
            .submit(resident.color(), &prepared)
            .retire()
            .unwrap();
        // Seeded triangle runs with the status reduction.
        self.renderer.reset_geometry_span();
        self.renderer.begin_geometry_span(
            self.key,
            HOST,
            GeometrySpanSeed::Uniform([0, 0, 0, 255]),
        );
        let raster = self
            .renderer
            .draw_presentation_resident_with_policy(
                &replay.fixtures,
                PresentationMsaa::X4,
                None,
                PresentationFidelity::default(),
                ReadbackPolicy::SyncDiagnostic,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(raster.status, PresentationStatusCheck::Checked(None));
        self.renderer.reset_geometry_span();
        // The presenter's command buffer: every optional filter, then the HDR composite.
        let mut encoder = self
            .renderer
            .device()
            .create_command_encoder(&Default::default());
        let viewport = PresentationViewport {
            x: 0,
            y: 0,
            width: HOST.width,
            height: HOST.height,
        };
        self.chain.encode(
            &mut encoder,
            &self.output.create_view(&Default::default()),
            viewport,
            PostProcessConfig {
                vi_deblur: true,
                deband: true,
                anti_aliasing: PresentationAntiAliasing::Fxaa,
                remaster_lighting: RemasterLightingMode::Subtle,
                crt: PresentationCrtMode::StudioMonitor,
                ..Default::default()
            },
            PostOutputEncoding::SdrSrgb,
        );
        self.renderer.queue().submit([encoder.finish()]);
        let filtered = GpuComposedImage::from_parts(
            self.output.clone(),
            self.renderer.device().clone(),
            GpuDeviceToken::mint(),
            self.renderer.queue().clone(),
            self.timeout,
        )
        .read_rgba8()
        .unwrap();
        // A plain window picture, composited with the HDR overlay.
        let mut encoder = self
            .renderer
            .device()
            .create_command_encoder(&Default::default());
        self.chain.encode_hdr_scene(
            &mut encoder,
            (HOST.width, HOST.height),
            viewport,
            PostProcessConfig::default(),
        );
        self.chain.composite_hdr_overlay(
            &mut encoder,
            &self.output.create_view(&Default::default()),
            PostOutputEncoding::SdrSrgb,
        );
        self.renderer.queue().submit([encoder.finish()]);
        drain(self.renderer.device(), self.timeout);
        [composed, filtered]
    }
}

/// Every pass `present` encodes, by section, in encoding order.
fn expected() -> Vec<(GpuSection, Vec<GpuPass>)> {
    use GpuPass::*;
    vec![
        (GpuSection::Raster, vec![HostReplay, Compose]),
        (GpuSection::Compose, vec![Compose]),
        (
            GpuSection::Raster,
            vec![SeedClear, TriangleRun, StatusReduce],
        ),
        (
            GpuSection::PostProcess,
            vec![
                ViDeblur,
                Deband,
                Fxaa,
                PresentToIntermediate,
                BloomExtract,
                BloomBlurH,
                BloomBlurV,
                Remaster,
                Crt,
            ],
        ),
        (GpuSection::PostProcess, vec![Present]),
        (GpuSection::HdrComposite, vec![HdrOverlay]),
    ]
}

fn print_table(fields: &[Vec<SectionTiming>]) {
    let median = |mut values: Vec<u64>| {
        values.sort_unstable();
        values[values.len() / 2] as f64 / 1_000.0
    };
    println!("section/pass: median µs over {} fields", fields.len());
    for (index, (section, passes)) in expected().iter().enumerate() {
        let column = |value: &dyn Fn(&SectionTiming) -> u64| {
            median(fields.iter().map(|field| value(&field[index])).collect())
        };
        println!(
            "{section:?}: span {:.1} busy {:.1} sum {:.1} host {:.1}",
            column(&|s| s.span_ns.unwrap()),
            column(&|s| s.busy_ns),
            column(&|s| s.passes.iter().map(|p| p.sample.unwrap().1).sum()),
            column(&|s| s.host_ns),
        );
        for (pass, kind) in passes.iter().enumerate() {
            println!(
                "  {kind:?}: {:.1}",
                column(&|s| s.passes[pass].sample.unwrap().1)
            );
        }
    }
}

#[test]
fn required_host_every_4x_pass_reports_time_within_its_command_buffer() {
    let Some((mut rig, clock, reports)) = timed_rig() else {
        return;
    };
    rig.time_with(Some(clock.clone()));
    let mut fields = Vec::new();
    for round in 0..24 {
        rig.present();
        let sections: Vec<SectionTiming> = reports
            .try_iter()
            .map(|report| report.expect("the query pool has room"))
            .collect();
        let encoded: Vec<_> = sections
            .iter()
            .map(|s| {
                (
                    s.section,
                    s.passes.iter().map(|p| p.pass).collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(encoded, expected(), "round {round}");
        for section in &sections {
            assert_eq!(section.check(), Ok(()), "round {round}: {section:?}");
            let span = section.span_ns.unwrap();
            assert!(
                section.busy_ns > 0 && section.busy_ns <= span,
                "{section:?}"
            );
            for timing in &section.passes {
                let (start, duration) = timing.sample.unwrap();
                assert!(duration > 0 && start + duration <= span + 1, "{section:?}");
            }
        }
        fields.push(sections);
    }
    print_table(&fields);
    assert!(rig.renderer.poisoned().is_none());
    // Completed sections return their query sets, so the pool stops at one field's worth.
    assert!(clock.allocated_sections() <= expected().len());
}

/// The live check must be able to fail: once on a pass whose samples the device never
/// writes, once on durations longer than the command buffer was observed to take.
#[test]
fn required_host_live_sections_fail_on_an_unwritten_pass_and_an_impossible_duration() {
    let Some((mut rig, clock, reports)) = timed_rig() else {
        return;
    };
    // Vulkan would wait forever for the unwritten queries.
    if rig.info.backend == wgpu::Backend::Metal {
        let device = rig.renderer.device();
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut timer = PassTimer::begin(Some(&clock), GpuSection::PostProcess);
        let _never_opened = timer.pass(GpuPass::Crt);
        timer.finish(&mut encoder);
        rig.renderer.queue().submit([encoder.finish()]);
        drain(device, rig.timeout);
        assert_eq!(
            reports.try_recv().unwrap().unwrap().check(),
            Err(TimingFault::Pass {
                pass: GpuPass::Crt,
                fault: SampleFault::Missing
            })
        );
    }
    rig.time_with(Some(clock.with_period_scaled(100_000.0)));
    rig.present();
    let sections: Vec<_> = reports.try_iter().map(Result::unwrap).collect();
    assert_eq!(sections.len(), expected().len());
    for section in sections {
        assert!(
            matches!(section.check(), Err(TimingFault::ExceedsHost { .. })),
            "{section:?}"
        );
    }
}

#[test]
fn required_host_timing_leaves_every_pixel_unchanged() {
    let Some((mut rig, clock, reports)) = timed_rig() else {
        return;
    };
    let untimed = rig.present();
    rig.time_with(Some(clock));
    let timed = rig.present();
    assert_eq!(reports.try_iter().count(), expected().len());
    rig.time_with(None);
    let untimed_again = rig.present();
    assert_eq!(reports.try_iter().count(), 0);
    assert!(untimed[0]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p != &untimed[0][..4]));
    assert!(untimed == timed && untimed == untimed_again);
}

#[test]
fn required_host_a_device_without_timestamps_presents_untimed() {
    let mut rig = rig(false);
    let (clock, _reports) = rig.clock();
    assert!(clock.is_none());
    rig.time_with(clock);
    let without_feature = rig.present();
    assert!(rig.renderer.poisoned().is_none());
    assert!(without_feature == super::pass_timing::rig(true).present());
}

#[test]
fn required_host_a_stalled_queue_cannot_grow_the_query_pool() {
    let Some((_rig, clock, reports)) = timed_rig() else {
        return;
    };
    let held: Vec<PassTimer> = (0..12)
        .map(|_| PassTimer::begin(Some(&clock), GpuSection::Compose))
        .collect();
    assert_eq!(clock.allocated_sections(), 8);
    assert_eq!(
        reports.try_iter().collect::<Vec<_>>(),
        vec![Err(GpuSection::Compose); 4]
    );
    // Abandoned sections give their query sets back.
    drop(held);
    let _next = PassTimer::begin(Some(&clock), GpuSection::Compose);
    assert_eq!(clock.allocated_sections(), 8);
    assert_eq!(reports.try_iter().count(), 0);
}

fn output_image(output: &worker::WorkerOutput) -> &GpuComposedImage {
    let worker::WorkerOutput::Ordinary(field) = output else {
        panic!("expected ordinary output")
    };
    let image = field.presentation_geometry().unwrap().resident_image();
    image.unwrap().as_any().downcast_ref().unwrap()
}

/// Run by the next test in a process whose trace is armed: the worker opens its own
/// device, as it does without a presenter.
#[test]
fn traced_field_child() {
    if !trace::armed() {
        return;
    }
    let control = PresentationGeometryControl::default();
    control.set_scale(Some(PresentationGeometryScale::X4));
    let (native, key) = field(&scenes()[0]);
    let mut render = super::super::super::worker_renderer(Arc::clone(&control.0));
    let job = ordinary_job(&control, &native, key, 1);
    let (output, submission) = render(worker::WorkerTask::Ordinary(job));
    submission.unwrap().retire().unwrap();
    let field = output_image(&output);
    drain(field.device(), Duration::from_secs(30));
    let (features, _) = PresentationGeometryControl::shared_device_requirements();
    println!(
        "\nSHARED {}",
        features.contains(wgpu::Features::TIMESTAMP_QUERY)
    );
    trace::flush();
}

#[test]
fn required_host_an_armed_trace_records_each_pass_and_its_section() {
    if trace::armed() || timed_rig().is_none() {
        return;
    }
    let path = std::env::temp_dir().join(format!("fn64-pass-timing-{}.tsv", std::process::id()));
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            concat!(
                "production::presentation_geometry::gpu_compose::tests::pass_timing::",
                "traced_field_child"
            ),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(trace::PATH_KNOB, &path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(stdout.contains("\nSHARED true\n"), "{stdout}");
    let written = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let rows: Vec<Vec<&str>> = written
        .lines()
        .map(|row| row.split('\t').collect())
        .collect();
    assert!(rows.iter().all(|row| row.len() == 11), "{written}");
    let of = |kind: &str| -> Vec<&Vec<&str>> { rows.iter().filter(|r| r[2] == kind).collect() };
    let number = |text: &str| text.parse::<u64>().unwrap();
    let passes = of("GpuPass");
    let sections = of("GpuSection");
    assert_eq!((passes.len(), sections.len()), (2, 1), "{written}");
    assert!(passes.iter().all(|row| row[9] == "0"), "{written}{stderr}");
    assert_eq!(
        passes.iter().map(|row| number(row[6])).collect::<Vec<_>>(),
        [GpuPass::HostReplay as u64, GpuPass::Compose as u64]
    );
    let span = number(sections[0][6]);
    for pass in passes {
        assert_eq!((pass[3], pass[4]), (sections[0][3], sections[0][4]));
        assert!(number(pass[8]) > 0 && number(pass[8]) <= span, "{written}");
    }
    assert!(span <= number(sections[0][10]), "{written}");
    assert!(of("GpuTimingUnavailable").is_empty());
}

#[test]
fn an_unarmed_trace_builds_no_clock() {
    if trace::armed() {
        return;
    }
    let rig = rig(true);
    assert!(!rig.renderer.has_pass_clock());
    assert!(rig.composer.pass_clock.is_none());
    assert!(GpuPassClock::from_trace(rig.renderer.device(), rig.renderer.queue()).is_none());
    let (features, _) = PresentationGeometryControl::shared_device_requirements();
    assert!(!features.contains(wgpu::Features::TIMESTAMP_QUERY));
}
