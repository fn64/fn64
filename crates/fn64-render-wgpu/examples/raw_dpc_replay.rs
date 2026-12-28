//! Offline timing replay for one production raw-DPC XBUS receipt.
//!
//! The command stream and RDRAM image are runtime inputs and must remain
//! outside git. The replay drives the same public plan -> execute -> guest
//! commit -> publish lifecycle as the ABI production route. Deferred reads in every
//! packet use the supplied RDRAM image. Renderer/TMEM state and the writeback
//! image persist across the prefix, benchmark packets, and repeated iterations.
//!
//! Usage:
//! `cargo run --release -p fn64-render-wgpu --features host-gpu-tests \
//!     --example raw_dpc_replay -- stream.bin rdram-image.bin`
//!
//! `FN64_RAW_DPC_REPLAY_TASK_BATCH=1` executes each complete FullSync-delimited
//! task in the selected window through the production task-batch API. It
//! preserves every member's journal, guest-write, and publication boundary
//! and cannot be combined with `FN64_RAW_DPC_REPLAY_COMBINE_WINDOW=1`.
//! `FN64_RAW_DPC_REPLAY_POSTIMAGE=<path>` writes the final guest RDRAM image
//! for an offline cross-backend comparison; game bytes remain outside git.
//! `FN64_RAW_DPC_TASK_COMPUTE=1` selects compute for eligible task batches.
//! `FN64_RAW_DPC_REPLAY_WRITES=<new private file>` records all ordered writes
//! including the prefix: after the ASCII schema line each record is submission
//! sequence (u64 LE), physical address and payload length (both u32 LE), then
//! logical payload bytes. Run once with warmup=0 and repeat=1 per fresh process;
//! timings are suppressed with this option. Compare transcripts and postimages
//! with `cmp`. The postimage covers guest RDRAM; VI scanout is outside this replay.
//! `FN64_RAW_DPC_REPLAY_VISUAL=<new private file>` records each benchmark task
//! member's post-publication target observation (task-batch only, same one-pass
//! settings). After the schema line each tab-separated row contains sequence
//! and either `refused` plus reason, or `exact` plus address, width, height,
//! format, SHA-256 of device color bytes, SHA-256 of physical coverage bytes,
//! and eight pixel counts in coverage order 1 through 8.
//!
//! Append `--geometry <1|2|4> <new.ppm>` to render the selected packet's
//! triangles on a transparent-cleared RGBA8 attachment and export the RGB
//! channels. The window is one packet, after any prefix needed to establish
//! RDP and TMEM state. Set `FN64_RAW_DPC_REPLAY_WIDTH` and `HEIGHT` (same
//! prefix) to its guest target dimensions. The output is pre-VI and contains
//! only the selected packet's geometry. Guest memory stays at native resolution.
//! `--geometry-span <1|2|4> <new.ppm>` preserves the published prefix's
//! pre-VI color image and renders the window in one ordered GPU submission.
//! It supports raw triangles and integral, forward, one-cycle point-sampled
//! texture rectangles on one target with full scissor and no guest-depth
//! operations, fills, or target feedback.

//! `--present-field <2|4|8> <vi.txt> <native-postvi.rgba> <new.ppm>
//! [direct|native-mean]` runs the captured FullSync-delimited tasks through
//! the player backend, then presents an active field using its exact VI
//! retrace cycle and register state. The optional last word selects the
//! compose mode (default `direct`); `native-mean` refuses 8x. A trailing
//! `--sprite-filter <off|smooth|edge-smooth|smart-2d>` selects the presentation-only
//! filter for point-sampled texture rectangles (default `off`); guest RDRAM
//! and the write transcript do not depend on it.
//! The text file contains the decimal retrace cycle followed by all 14
//! decimal VI register words in hardware order (whitespace-separated).
//! The native RGBA readback must match the supplied live field byte for byte,
//! unless `<native-postvi.rgba>` is `-` to skip that check for fresh captures.
//! `FN64_RAW_DPC_REPLAY_PRESENT_REPEAT=<n>` then re-presents the same retrace
//! n more times and prints per-repeat worker wait and host readback times.
//! Unless `FN64_RAW_DPC_REPLAY_PRESENT_REUSE=1`, every repeat rasterizes again
//! instead of reusing the cached geometry image.

use std::{
    collections::HashMap,
    io::{BufWriter, Write},
    path::Path,
    time::{Duration, Instant},
};

use fn64_render::RawDpcBackend;
use fn64_render::{
    count_raw_rdp_full_sync_sites, ir_effect_content_digest, OwnedRawDpcCapture,
    OwnedRawDpcSubmission, RawDpcAbiSession, RenderBackend, RenderConfig,
};
use fn64_render_ir::{
    CapturedGuestRead, CapturedGuestReadPayload, DeferredGuestReadCapture, DpInterruptState,
    FullSyncBoundary, PhysicalMemoryLayout, PhysicalRange, ResourceRegion, TemporalBoundary,
};
use fn64_render_wgpu::{WgpuBackend, WgpuKnobs};
use fn64_runtime::{
    rom::{InMemoryRom, PiDma},
    Cycles, DeviceFabric, DpcSubmissionSource, FixedPiTiming, RdramAddr, RdramView, RdramViewMut,
    TvType,
};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Default)]
struct Timings {
    task_cpu_members: usize,
    task_compute_members: usize,
    plan: Duration,
    reads: Duration,
    finalize: Duration,
    execute: Duration,
    compute_probe: Duration,
    compute_probe_submissions: u32,
    compute_probe_batches: u32,
    compute_probe_draws: u32,
    compute_probe_pixels: u32,
    compute_replace: Duration,
    compute_replace_admission: Duration,
    compute_replace_effects: Duration,
    compute_replace_submissions: u32,
    compute_replace_batches: u32,
    compute_replace_draws: u32,
    compute_replace_pixels: u32,
    commit: Duration,
    copyback: Duration,
    publish: Duration,
    total: Duration,
}

impl Timings {
    fn add(&mut self, other: Self) {
        self.task_cpu_members += other.task_cpu_members;
        self.task_compute_members += other.task_compute_members;
        self.plan += other.plan;
        self.reads += other.reads;
        self.finalize += other.finalize;
        self.execute += other.execute;
        self.compute_probe += other.compute_probe;
        self.compute_probe_submissions += other.compute_probe_submissions;
        self.compute_probe_batches += other.compute_probe_batches;
        self.compute_probe_draws += other.compute_probe_draws;
        self.compute_probe_pixels += other.compute_probe_pixels;
        self.compute_replace += other.compute_replace;
        self.compute_replace_admission += other.compute_replace_admission;
        self.compute_replace_effects += other.compute_replace_effects;
        self.compute_replace_submissions += other.compute_replace_submissions;
        self.compute_replace_batches += other.compute_replace_batches;
        self.compute_replace_draws += other.compute_replace_draws;
        self.compute_replace_pixels += other.compute_replace_pixels;
        self.commit += other.commit;
        self.copyback += other.copyback;
        self.publish += other.publish;
        self.total += other.total;
    }
}

struct FieldReplay {
    scale: fn64_render_wgpu::PresentationGeometryScale,
    mode: fn64_render_wgpu::PresentationComposeMode,
    sprite_filter: fn64_render_wgpu::PresentationSpriteFilter,
    presentation: fn64_render::ViPresentation,
    native_path: String,
    output_path: String,
}

impl FieldReplay {
    fn parse(args: &mut impl Iterator<Item = String>) -> Self {
        use fn64_render_wgpu::PresentationComposeMode::{Direct, NativeMean};
        use fn64_render_wgpu::PresentationGeometryScale::{X2, X4, X8};
        let scale = match args.next().as_deref() {
            Some("2") => X2,
            Some("4") => X4,
            Some("8") => X8,
            _ => panic!("--present-field requires scale 2, 4 or 8"),
        };
        let text = std::fs::read_to_string(args.next().expect("missing VI capture file"))
            .expect("read VI capture file");
        let mut values = text.split_whitespace();
        let noise_seed = values
            .next()
            .expect("missing retrace cycle")
            .parse()
            .expect("decimal retrace cycle");
        let words = std::array::from_fn(|_| {
            values
                .next()
                .expect("missing VI register")
                .parse()
                .expect("decimal VI register")
        });
        assert!(
            values.next().is_none(),
            "VI receipt has extra register words"
        );
        let native_path = args.next().expect("missing captured native RGBA field");
        let output_path = args.next().expect("missing enhanced field output PPM");
        use fn64_render_wgpu::PresentationSpriteFilter as Sprite;
        let mut mode = Direct;
        let mut sprite_filter = Sprite::Off;
        while let Some(word) = args.next() {
            match word.as_str() {
                "direct" => mode = Direct,
                "native-mean" => mode = NativeMean,
                "--sprite-filter" => {
                    sprite_filter = match args.next().as_deref() {
                        Some("off") => Sprite::Off,
                        Some("smooth") => Sprite::Smooth,
                        Some("edge-smooth") | Some("sharp") => Sprite::EdgeSmooth,
                        Some("smart-2d") | Some("smart2d") => Sprite::Smart2d,
                        Some("original") => Sprite::Off,
                        other => panic!(
                            "--sprite-filter must be off, smooth, edge-smooth, or smart-2d, not {other:?}"
                        ),
                    }
                }
                other => panic!("unexpected field replay argument {other}"),
            }
        }
        Self {
            scale,
            mode,
            sprite_filter,
            presentation: fn64_render::ViPresentation {
                noise_seed,
                scanout: fn64_render::ViScanoutState::Registers(
                    fn64_render::ViScanoutRegisters::from_words(words),
                ),
                ..Default::default()
            },
            native_path,
            output_path,
        }
    }

    fn present(&self, backend: &mut WgpuBackend, postimage: &[u8]) {
        let vi_started = Instant::now();
        backend
            .present(fn64_render::PresentRequest::live(
                self.presentation,
                fn64_runtime::PhysicalRdramRead::from_storage(postimage),
            ))
            .expect("present captured register field");
        println!("post_vi_present_us={}", vi_started.elapsed().as_micros());
        let fn64_render::PresentedPostViFieldAvailability::Ready(field) =
            backend.take_presented_post_vi_field()
        else {
            panic!("post-VI delivery unavailable")
        };
        let native_sha = Sha256::digest(field.rgba8());
        let native_check = if self.native_path == "-" {
            "skipped"
        } else {
            let expected =
                std::fs::read(&self.native_path).expect("read captured native RGBA field");
            assert!(
                field.rgba8() == expected,
                "native post-VI field differs from captured RGBA (expected SHA-256 {:x})",
                Sha256::digest(&expected)
            );
            "verified"
        };
        println!(
            "post_vi_native={}x{} rgba8_sha256={native_sha:x} native_check={native_check}",
            field.width(),
            field.height()
        );
        let wait_started = Instant::now();
        let field = backend
            .presentation_geometry_control()
            .wait_for_field(&field, std::time::Duration::from_secs(30))
            .expect("wait for captured native field");
        println!(
            "post_vi_diagnostic_wait_us={}",
            wait_started.elapsed().as_micros()
        );
        let output = field
            .presentation_geometry()
            .expect("live geometry field refused");
        assert_eq!(output.scale(), self.scale.factor());
        println!(
            "post_vi_geometry={}x{} scale={} origin={:#x} rgba8_sha256={:x}",
            output.width(),
            output.height(),
            output.scale(),
            output.origin(),
            Sha256::digest(output.rgba8())
        );
        write_rgba_ppm(
            &self.output_path,
            output.width(),
            output.height(),
            output.rgba8(),
        );
        let expected_image = Sha256::digest(output.rgba8());
        self.repeat_presentation(backend, postimage, expected_image);
    }

    fn repeat_presentation(
        &self,
        backend: &mut WgpuBackend,
        postimage: &[u8],
        expected_image: impl AsRef<[u8]>,
    ) {
        let repeat = std::env::var("FN64_RAW_DPC_REPLAY_PRESENT_REPEAT")
            .ok()
            .map_or(0, |value| {
                value
                    .parse::<usize>()
                    .expect("FN64_RAW_DPC_REPLAY_PRESENT_REPEAT must be a count")
            });
        if repeat == 0 {
            return;
        }
        let reuse = env_binary_flag("FN64_RAW_DPC_REPLAY_PRESENT_REUSE");
        if !reuse {
            backend.presentation_geometry_control().disable_raster_reuse();
        }
        println!("post_vi_repeat={repeat} raster_reuse={}", u8::from(reuse));
        let mut waits = Vec::with_capacity(repeat);
        let mut readbacks = Vec::with_capacity(repeat);
        for _ in 0..repeat {
            backend
                .present(fn64_render::PresentRequest::live(
                    self.presentation,
                    fn64_runtime::PhysicalRdramRead::from_storage(postimage),
                ))
                .expect("present repeated register field");
            let fn64_render::PresentedPostViFieldAvailability::Ready(field) =
                backend.take_presented_post_vi_field()
            else {
                panic!("post-VI delivery unavailable")
            };
            let started = Instant::now();
            let field = backend
                .presentation_geometry_control()
                .wait_for_field(&field, std::time::Duration::from_secs(30))
                .expect("wait for repeated native field");
            waits.push(started.elapsed());
            let output = field
                .presentation_geometry()
                .expect("repeated geometry field refused");
            let started = Instant::now();
            let bytes = output.rgba8();
            readbacks.push(started.elapsed());
            let digest = Sha256::digest(bytes);
            assert_eq!(
                digest.as_slice(),
                expected_image.as_ref(),
                "repeated presentation changed the enhanced image"
            );
        }
        let summary = |name: &str, samples: &mut Vec<Duration>| {
            samples.sort_unstable();
            let total: Duration = samples.iter().sum();
            let us = |d: Duration| d.as_secs_f64() * 1e6;
            println!(
                "post_vi_repeat_{name}_us mean={:.0} p50={:.0} min={:.0} max={:.0}",
                us(total) / samples.len() as f64,
                us(samples[samples.len() / 2]),
                us(samples[0]),
                us(samples[samples.len() - 1]),
            );
        };
        summary("wait", &mut waits);
        summary("readback", &mut readbacks);
    }
}

fn write_rgba_ppm(path: &str, width: u32, height: u32, rgba: &[u8]) {
    let mut file =
        BufWriter::new(std::fs::File::create_new(path).expect("create new geometry output"));
    writeln!(file, "P6\n{width} {height}\n255").unwrap();
    for pixel in rgba.chunks_exact(4) {
        file.write_all(&pixel[..3]).unwrap();
    }
    file.flush().expect("finish geometry output");
}

fn main() {
    let mut args = std::env::args().skip(1);
    let stream_path = args
        .next()
        .expect("usage: raw_dpc_replay <stream.bin|stream-dir> <rdram-image.bin>");
    let rdram_path = args
        .next()
        .expect("usage: raw_dpc_replay <stream.bin> <rdram-image.bin>");
    let mode = args.next();
    let field = (mode.as_deref() == Some("--present-field")).then(|| FieldReplay::parse(&mut args));
    let geometry = mode.filter(|_| field.is_none()).map(|flag| {
        assert!(
            matches!(flag.as_str(), "--geometry" | "--geometry-span"),
            "expected --geometry or --geometry-span <1|2|4> <new.ppm>"
        );
        let scale = args
            .next()
            .expect("missing geometry scale")
            .parse::<u32>()
            .expect("geometry scale must be 1, 2, or 4");
        assert!(
            matches!(scale, 1 | 2 | 4),
            "geometry scale must be 1, 2, or 4"
        );
        let path = args.next().expect("missing geometry output path");
        assert!(
            args.next().is_none(),
            "unexpected arguments after geometry output path"
        );
        (scale, path, flag == "--geometry-span")
    });

    let mut streams = load_streams(Path::new(&stream_path));
    let terminal_index = env_u32(
        "FN64_RAW_DPC_REPLAY_PACKET",
        u32::try_from(streams.len() - 1).expect("stream count exceeds u32"),
    ) as usize;
    assert!(
        terminal_index < streams.len(),
        "FN64_RAW_DPC_REPLAY_PACKET {terminal_index} is outside {} captured packets",
        streams.len()
    );
    streams.truncate(terminal_index + 1);
    let default_window = if field.is_some() {
        streams.len() as u32
    } else {
        1
    };
    let window = env_u32("FN64_RAW_DPC_REPLAY_WINDOW", default_window) as usize;
    assert!(window > 0, "FN64_RAW_DPC_REPLAY_WINDOW must be nonzero");
    assert!(
        window <= streams.len(),
        "FN64_RAW_DPC_REPLAY_WINDOW {window} exceeds {} available packets",
        streams.len()
    );
    let benchmark_start = streams.len() - window;
    let selected_window_packets = window;
    let combine_window =
        std::env::var_os("FN64_RAW_DPC_REPLAY_COMBINE_WINDOW").is_some_and(|value| value == "1");
    let task_batch_window = field.is_some() || env_binary_flag("FN64_RAW_DPC_REPLAY_TASK_BATCH");
    assert!(
        !combine_window || !task_batch_window,
        "a replay window cannot be both concatenated and task-batched"
    );
    if combine_window {
        // This is a diagnostic control, not a candidate transport contract:
        // concatenation asks whether execution can tolerate a larger lifetime.
        // Production grouping must retain each submission's journal and
        // architectural publication boundary.
        let combined = ReplayStream::from_bytes(
            streams[benchmark_start..]
                .iter()
                .flat_map(|stream| stream.bytes.iter().copied())
                .collect(),
            ReplaySource::Rdram,
        );
        streams.truncate(benchmark_start);
        streams.push(combined);
    }
    let (prefix, benchmark) = streams.split_at(benchmark_start);
    let task_batch_ranges = task_batch_window.then(|| {
        let full_sync_count = |stream: &ReplayStream| {
            count_raw_rdp_full_sync_sites(&stream.words)
                .expect("scan captured task member for FullSync")
                .complete()
                .expect("a captured task member must end on a complete RDP command")
        };
        assert!(
            benchmark_start == 0 || full_sync_count(&prefix[prefix.len() - 1]) == 1,
            "task-batch replay must start immediately after a captured FullSync boundary"
        );
        let mut ranges = Vec::new();
        let mut first = 0usize;
        for (index, stream) in benchmark.iter().enumerate() {
            let full_syncs = full_sync_count(stream);
            assert!(
                full_syncs <= 1,
                "one captured raw-DPC member cannot carry multiple FullSync sites"
            );
            if full_syncs == 1 {
                ranges.push(first..index + 1);
                first = index + 1;
            }
        }
        assert_eq!(
            first,
            benchmark.len(),
            "task-batch replay must end at a captured FullSync boundary"
        );
        assert!(
            !ranges.is_empty(),
            "task-batch replay needs one complete task"
        );
        ranges
    });
    let terminal = benchmark.last().expect("nonempty benchmark window");
    let pristine =
        std::fs::read(&rdram_path).unwrap_or_else(|error| panic!("reading {rdram_path}: {error}"));
    let layout_bytes = u32::try_from(pristine.len()).expect("RDRAM image exceeds u32");
    let start = env_u32("FN64_RAW_DPC_REPLAY_START", 0);
    let end = start
        .checked_add(u32::try_from(terminal.bytes.len()).expect("stream exceeds u32"))
        .expect("XBUS stream end overflows u32");
    if terminal.source == ReplaySource::Xbus {
        assert!(
            end <= 0x1000,
            "XBUS stream [{start:#x}, {end:#x}) exceeds DMEM"
        );
    }
    let width = env_u32("FN64_RAW_DPC_REPLAY_WIDTH", 320);
    let height = env_u32("FN64_RAW_DPC_REPLAY_HEIGHT", 240);
    let warmup = env_u32(
        "FN64_RAW_DPC_REPLAY_WARMUP",
        if geometry.is_some() || field.is_some() {
            0
        } else {
            10
        },
    );
    let repeat = env_u32(
        "FN64_RAW_DPC_REPLAY_REPEAT",
        if geometry.is_some() || field.is_some() {
            1
        } else {
            100
        },
    );
    if let Some((_, _, span)) = &geometry {
        assert!(
            (*span || window == 1) && !task_batch_window && !combine_window && warmup == 0 && repeat == 1,
            "geometry requires a single pass over individual packets; use --geometry-span for a window"
        );
    }
    let detail = std::env::var_os("FN64_RAW_DPC_REPLAY_DETAIL").is_some();
    let compute_probe_requested =
        std::env::var_os("FN64_COMPUTE_RASTER_PROBE").is_some_and(|value| value == "1");
    let compute_chain_probe_requested =
        std::env::var_os("FN64_COMPUTE_RASTER_CHAIN_PROBE").is_some_and(|value| value == "1");
    let compute_checkpoint_probe_requested =
        std::env::var_os("FN64_COMPUTE_RASTER_CHECKPOINT_PROBE").is_some_and(|value| value == "1");
    let checkpoint_first = env_u32("FN64_COMPUTE_RASTER_CHECKPOINT_FIRST", 0) as usize;
    let checkpoint_limit = env_u32(
        "FN64_COMPUTE_RASTER_CHECKPOINT_LIMIT",
        u32::try_from(benchmark.len()).expect("benchmark window exceeds u32"),
    ) as usize;
    assert!(
        !compute_checkpoint_probe_requested
            || checkpoint_first < checkpoint_limit && checkpoint_limit <= benchmark.len(),
        "compute checkpoint range [{checkpoint_first}, {checkpoint_limit}) is outside the \
         {}-packet benchmark window",
        benchmark.len()
    );
    let compute_replace_requested =
        std::env::var_os("FN64_COMPUTE_RASTER_REPLACE").is_some_and(|value| value == "1");
    let compute_replace_ab =
        std::env::var_os("FN64_COMPUTE_RASTER_REPLACE_AB").is_some_and(|value| value == "1");
    let compute_first = std::env::var_os("FN64_COMPUTE_RASTER_REPLACE_AB_COMPUTE_FIRST")
        .is_some_and(|value| value == "1");
    assert!(repeat > 0, "FN64_RAW_DPC_REPLAY_REPEAT must be nonzero");
    assert!(
        !compute_replace_ab || (!compute_replace_requested && repeat % 2 == 0),
        "replacement A/B requires an even repeat and must not be combined with fixed replacement"
    );

    let mut transcript = std::env::var_os("FN64_RAW_DPC_REPLAY_WRITES").map(|path| {
        assert!(
            warmup == 0 && repeat == 1,
            "write tracing requires WARMUP=0 and REPEAT=1"
        );
        let file = std::fs::File::create_new(&path)
            .unwrap_or_else(|err| panic!("creating private guest write trace {path:?}: {err}"));
        let mut writer = BufWriter::new(file);
        writer
            .write_all(b"fn64.raw-dpc-guest-writes.v1\n")
            .expect("write trace schema");
        writer
    });
    let mut visual = std::env::var_os("FN64_RAW_DPC_REPLAY_VISUAL").map(|path| {
        assert!(
            task_batch_window && warmup == 0 && repeat == 1,
            "visual tracing requires TASK_BATCH=1, WARMUP=0 and REPEAT=1"
        );
        let file = std::fs::File::create_new(&path)
            .unwrap_or_else(|err| panic!("creating private visual trace {path:?}: {err}"));
        let mut writer = BufWriter::new(file);
        writeln!(writer, "fn64.raw-dpc-replay-visual.v1").expect("write visual trace schema");
        writer
    });
    let task_compute = env_binary_flag("FN64_RAW_DPC_TASK_COMPUTE");
    assert!(
        !task_compute || task_batch_window,
        "task compute requires a task-batch replay window"
    );
    let knobs = WgpuKnobs {
        raw_dpc_task_compute: task_compute,
        raw_dpc_task_cpu_color_batch: std::env::var_os("FN64_RAW_DPC_TASK_CPU_COLOR_BATCH")
            .is_none()
            || env_binary_flag("FN64_RAW_DPC_TASK_CPU_COLOR_BATCH"),
        ..Default::default()
    };
    let (mut backend, mut session) =
        WgpuBackend::try_new_with_knobs(&knobs).expect("construct wgpu backend");
    backend
        .create(&RenderConfig {
            width,
            height,
            tv_type: TvType::default(),
        })
        .expect("create wgpu backend");
    backend.set_compute_raster_probe_enabled(false);
    backend.set_compute_raster_replace_enabled(false);

    if let Some(field) = &field {
        assert!(
            warmup == 0 && repeat == 1 && benchmark_start == 0,
            "field replay needs one pass over complete submitted tasks"
        );
        backend
            .enable_presented_post_vi_field_delivery()
            .expect("enable player field delivery");
        let control = backend.presentation_geometry_control();
        // Captured native fields are raw.
        control.set_vi_edge_blanking(false);
        control.set_compose_mode(field.mode);
        control.set_sprite_filter(field.sprite_filter);
        control.set_scale(Some(field.scale));
        println!("post_vi_compose_mode={:?}", field.mode);
        println!("post_vi_sprite_filter={:?}", field.sprite_filter);
    }

    let mut postimage = pristine.clone();
    for (index, stream) in prefix.iter().enumerate() {
        let prefix_end = u32::try_from(stream.bytes.len()).expect("prefix stream exceeds u32");
        replay_once(
            &mut backend,
            &mut session,
            &stream.words,
            &stream.bytes,
            stream.source,
            &pristine,
            &mut postimage,
            layout_bytes,
            0,
            prefix_end,
            u64::try_from(index).expect("prefix index exceeds u64") + 1,
            &mut transcript,
        );
    }
    if !prefix.is_empty() {
        println!(
            "primed durable renderer state with {} packet(s)",
            prefix.len()
        );
    }
    backend.set_compute_raster_probe_enabled(compute_probe_requested);
    backend.set_compute_raster_chain_probe_enabled(compute_chain_probe_requested);
    backend.set_compute_raster_replace_enabled(compute_replace_requested);
    if let Some((scale, _, span)) = &geometry {
        if *span {
            backend.enable_batched_geometry_span(*scale, RdramView::from_storage(&postimage))
        } else {
            backend.enable_geometry_replay(*scale)
        }
        .expect("configure diagnostic geometry target");
    }

    let mut samples = Vec::with_capacity(repeat as usize);
    let mut cpu_samples = Vec::with_capacity((repeat / 2) as usize);
    let mut replacement_samples = Vec::with_capacity((repeat / 2) as usize);
    let mut packet_samples = vec![Vec::with_capacity(repeat as usize); benchmark.len()];
    let mut expected_digest = None;
    let mut expected_committed_bytes = None;
    for iteration in 0..warmup + repeat {
        let replacement_iteration = if compute_replace_ab {
            (iteration % 2 == 0) == compute_first
        } else {
            compute_replace_requested
        };
        backend.set_compute_raster_replace_enabled(replacement_iteration);
        let mut timings = Timings::default();
        let mut digest = 0xcbf2_9ce4_8422_2325_u64;
        let mut committed_bytes = Vec::new();
        let mut checkpoint_receipt = None;
        if task_batch_window {
            assert!(
                !compute_checkpoint_probe_requested,
                "task-batch replay cannot use the per-packet checkpoint probe"
            );
            let sequence = u64::try_from(prefix.len()).expect("prefix length exceeds u64")
                + u64::from(iteration)
                    * u64::try_from(benchmark.len()).expect("window exceeds u64")
                + 1;
            for range in task_batch_ranges
                .as_ref()
                .expect("task-batch mode constructs exact task ranges")
            {
                let group_sequence =
                    sequence + u64::try_from(range.start).expect("task group start exceeds u64");
                let (batch_timings, batch_digest, batch_bytes) = replay_task_batch_once(
                    &mut backend,
                    &mut session,
                    &benchmark[range.clone()],
                    &pristine,
                    &mut postimage,
                    layout_bytes,
                    start,
                    group_sequence,
                    &mut transcript,
                    &mut visual,
                );
                timings.add(batch_timings);
                committed_bytes.extend_from_slice(&batch_bytes);
                for byte in batch_digest.to_le_bytes() {
                    digest ^= u64::from(byte);
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        } else {
            for (window_index, stream) in benchmark.iter().enumerate() {
                if compute_checkpoint_probe_requested && window_index == checkpoint_first {
                    backend.begin_compute_raster_checkpoint_probe();
                }
                let packet_start = if window_index + 1 == benchmark.len() {
                    start
                } else {
                    0
                };
                let packet_end = packet_start
                    + u32::try_from(stream.bytes.len()).expect("benchmark stream exceeds u32");
                let sequence = u64::try_from(prefix.len()).expect("prefix length exceeds u64")
                    + u64::from(iteration)
                        * u64::try_from(benchmark.len()).expect("window exceeds u64")
                    + u64::try_from(window_index).expect("window index exceeds u64")
                    + 1;
                let (packet_timings, packet_digest, packet_bytes) = replay_once(
                    &mut backend,
                    &mut session,
                    &stream.words,
                    &stream.bytes,
                    stream.source,
                    &pristine,
                    &mut postimage,
                    layout_bytes,
                    packet_start,
                    packet_end,
                    sequence,
                    &mut transcript,
                );
                timings.add(packet_timings);
                committed_bytes.extend_from_slice(&packet_bytes);
                if iteration >= warmup {
                    packet_samples[window_index].push(packet_timings);
                }
                for byte in packet_digest.to_le_bytes() {
                    digest ^= u64::from(byte);
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
                if compute_checkpoint_probe_requested && window_index + 1 == checkpoint_limit {
                    checkpoint_receipt = Some(
                        backend
                            .finish_compute_raster_checkpoint_probe()
                            .expect("finish task-window compute checkpoint probe"),
                    );
                }
            }
        }
        if let Some(receipt) = checkpoint_receipt {
            timings.compute_probe += receipt.elapsed();
            timings.compute_probe_submissions += receipt.submission_count();
            timings.compute_probe_batches += receipt.batch_count();
            timings.compute_probe_draws += receipt.draw_count();
            timings.compute_probe_pixels += receipt.target_pixels();
        }
        match expected_digest {
            None => expected_digest = Some(digest),
            Some(expected) => assert_eq!(
                digest, expected,
                "committed guest bytes changed across identical replay iterations"
            ),
        }
        match &expected_committed_bytes {
            None => expected_committed_bytes = Some(committed_bytes),
            Some(expected) => assert_eq!(
                committed_bytes, *expected,
                "committed guest bytes changed across identical replay iterations"
            ),
        }
        if iteration >= warmup {
            samples.push(timings);
            if compute_replace_ab {
                if replacement_iteration {
                    replacement_samples.push(timings);
                } else {
                    cpu_samples.push(timings);
                }
            }
        }
    }

    println!(
        "selected_window_packets={} replay_packets={} combined_window={} \
         task_batch_window={} task_batches={} terminal_stream_bytes={} warmup={} repeat={} \
         committed_fnv1a={:016x} postimage_sha256={:x}",
        selected_window_packets,
        benchmark.len(),
        combine_window,
        task_batch_window,
        task_batch_ranges.as_ref().map_or(0, Vec::len),
        terminal.bytes.len(),
        warmup,
        repeat,
        expected_digest.expect("at least one replay"),
        Sha256::digest(&postimage),
    );
    if let Some(path) = std::env::var_os("FN64_RAW_DPC_REPLAY_POSTIMAGE") {
        std::fs::write(&path, &postimage)
            .unwrap_or_else(|error| panic!("writing replay postimage {path:?}: {error}"));
        println!("wrote final replay postimage to {path:?}");
    }
    println!(
        "task_cpu_members={} task_compute_members={} across_repeats={}",
        samples.iter().map(|s| s.task_cpu_members).sum::<usize>(),
        samples
            .iter()
            .map(|s| s.task_compute_members)
            .sum::<usize>(),
        repeat
    );
    let with_diagnostics =
        transcript.is_some() || visual.is_some() || geometry.is_some() || field.is_some();
    if let Some((scale, path, span)) = geometry {
        if span {
            backend
                .finish_batched_geometry_span()
                .expect("render ordered geometry field");
            println!("geometry_submissions=1 geometry_span_packets={selected_window_packets} geometry_span_draws={} seed=published-prefix-rdram", backend.geometry_span_draws());
        }
        let output = backend
            .last_triangle_draw()
            .expect("selected packet has no diagnostic triangle draw");
        let image = backend
            .rdp_state()
            .color_image()
            .expect("selected packet lacks a guest color image");
        assert_eq!(
            image.width(),
            width,
            "replay WIDTH must match the selected guest color target"
        );
        write_rgba_ppm(
            &path,
            output.extent.width,
            output.extent.height,
            &output.color_rgba8,
        );
        println!("packet_geometry_scale={scale} source={width}x{height} attachment={}x{} pre_vi=true rgba8_sha256={:x}",
            output.extent.width, output.extent.height, Sha256::digest(&output.color_rgba8));
    }
    if let Some(field) = field {
        field.present(&mut backend, &postimage);
    }
    if let Some(mut writer) = visual {
        writer.flush().expect("finish replay visual trace");
    }
    if let Some(mut writer) = transcript {
        writer.flush().expect("finish guest write trace");
    }
    if with_diagnostics {
        println!("compute_replace_submissions={} draws={} target_pixels={} across_repeats={} diagnostic_replay=true",
            samples.iter().map(|s| s.compute_replace_submissions).sum::<u32>(),
            samples.iter().map(|s| s.compute_replace_draws).sum::<u32>(),
            samples.iter().map(|s| s.compute_replace_pixels).sum::<u32>(), repeat);
        return;
    }
    report("plan", &samples, |sample| sample.plan);
    report("guest_reads", &samples, |sample| sample.reads);
    report("finalize", &samples, |sample| sample.finalize);
    report("execute", &samples, |sample| sample.execute);
    report("compute_probe", &samples, |sample| sample.compute_probe);
    report("compute_replace", &samples, |sample| sample.compute_replace);
    report("replace_admit", &samples, |sample| {
        sample.compute_replace_admission
    });
    report("replace_effects", &samples, |sample| {
        sample.compute_replace_effects
    });
    report("commit", &samples, |sample| sample.commit);
    report("copyback", &samples, |sample| sample.copyback);
    report("publish", &samples, |sample| sample.publish);
    report("total", &samples, |sample| sample.total);
    if compute_replace_ab {
        report("ab_cpu_execute", &cpu_samples, |sample| sample.execute);
        report("ab_cpu_total", &cpu_samples, |sample| sample.total);
        report("ab_gpu_execute", &replacement_samples, |sample| {
            sample.execute
        });
        report("ab_gpu_work", &replacement_samples, |sample| {
            sample.compute_replace
        });
        report("ab_gpu_total", &replacement_samples, |sample| sample.total);
    }
    let probe_batches: u32 = samples
        .iter()
        .map(|sample| sample.compute_probe_batches)
        .sum();
    let probe_submissions: u32 = samples
        .iter()
        .map(|sample| sample.compute_probe_submissions)
        .sum();
    let probe_draws: u32 = samples
        .iter()
        .map(|sample| sample.compute_probe_draws)
        .sum();
    let probe_pixels: u32 = samples
        .iter()
        .map(|sample| sample.compute_probe_pixels)
        .sum();
    println!(
        "compute_probe_submissions={} batches={} draws={} target_pixels={} across_repeats={}",
        probe_submissions, probe_batches, probe_draws, probe_pixels, repeat
    );
    let replace_batches: u32 = samples
        .iter()
        .map(|sample| sample.compute_replace_batches)
        .sum();
    let replace_submissions: u32 = samples
        .iter()
        .map(|sample| sample.compute_replace_submissions)
        .sum();
    let replace_draws: u32 = samples
        .iter()
        .map(|sample| sample.compute_replace_draws)
        .sum();
    let replace_pixels: u32 = samples
        .iter()
        .map(|sample| sample.compute_replace_pixels)
        .sum();
    println!(
        "compute_replace_submissions={} batches={} draws={} target_pixels={} across_repeats={}",
        replace_submissions, replace_batches, replace_draws, replace_pixels, repeat
    );
    if detail {
        for (window_index, packet) in packet_samples.iter().enumerate() {
            let packet_index = prefix.len() + window_index;
            report(
                &format!("packet_{packet_index}_execute"),
                packet,
                |sample| sample.execute,
            );
            report(&format!("packet_{packet_index}_total"), packet, |sample| {
                sample.total
            });
            report(
                &format!("packet_{packet_index}_compute_probe"),
                packet,
                |sample| sample.compute_probe,
            );
            report(
                &format!("packet_{packet_index}_compute_replace"),
                packet,
                |sample| sample.compute_replace,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn replay_once(
    backend: &mut WgpuBackend,
    session: &mut RawDpcAbiSession,
    words: &[u32],
    stream: &[u8],
    source: ReplaySource,
    pristine: &[u8],
    postimage: &mut [u8],
    layout_bytes: u32,
    start: u32,
    end: u32,
    sequence: u64,
    transcript: &mut Option<BufWriter<std::fs::File>>,
) -> (Timings, u64, Vec<u8>) {
    let total_started = Instant::now();
    let capture = capture(words, stream, source, layout_bytes, start, end, sequence);

    let started = Instant::now();
    let planned = backend
        .plan_raw_dpc(session.plan_request(capture))
        .expect("plan captured packet");
    let plan = started.elapsed();

    let started = Instant::now();
    let reads = planned
        .guest_read_plan()
        .reads()
        .iter()
        .map(|read| {
            let mut bytes = vec![0; read.range().len() as usize];
            RdramView::from_storage(pristine).copy_logical_bytes(
                RdramAddr::from_offset(read.range().start().get()),
                &mut bytes,
            );
            CapturedGuestRead::try_new(*read, bytes).expect("capture declared guest read")
        })
        .collect();
    let deferred = DeferredGuestReadCapture::new(reads);
    let reads = started.elapsed();

    let started = Instant::now();
    let bound = session
        .finalize_and_submit(planned, deferred)
        .expect("finalize captured packet");
    let finalize = started.elapsed();
    let submission = bound.submission();

    let started = Instant::now();
    let prepared = backend
        .execute_raw_dpc(bound)
        .expect("execute captured packet");
    let execute = started.elapsed();
    let compute_probe = backend.take_compute_raster_probe_receipt();
    let compute_replace = backend.take_compute_raster_replace_receipt();

    let staged = backend.staged_guest_render_target_writes(submission);
    let payloads = backend.committed_guest_render_target_bytes(submission);
    assert_eq!(staged.len(), payloads.len(), "one payload per staged write");
    for (write, payload) in staged.iter().zip(&payloads) {
        assert_eq!(payload.len() as u32, write.byte_count());
        assert_eq!(ir_effect_content_digest(payload), write.content());
    }

    let started = Instant::now();
    let committed = session
        .commit_guest_render_target_writes(prepared, staged.clone())
        .expect("commit captured packet guest writes");
    let commit = started.elapsed();

    let started = Instant::now();
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut committed_bytes = Vec::new();
    for (write, payload) in staged.iter().zip(&payloads) {
        let ResourceRegion::Rdram { range, .. } = write.access().region() else {
            panic!("guest render-target write does not name RDRAM");
        };
        if let Some(writer) = transcript {
            trace_write(writer, sequence, range.start().get(), payload);
        }
        RdramViewMut::from_storage(postimage)
            .write_logical_bytes(RdramAddr::from_offset(range.start().get()), payload);
        for &byte in payload.iter() {
            committed_bytes.push(byte);
            digest ^= u64::from(byte);
            digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    let copyback = started.elapsed();

    let started = Instant::now();
    let mut fabric = DeviceFabric::new(
        PiDma::new(InMemoryRom::new(Vec::new())),
        FixedPiTiming(Cycles::new(0)),
    );
    fabric
        .request_dpc_submission(source.fabric_source(), start, end)
        .expect("request replay DPC submission")
        .expect("fresh replay fabric is not frozen");
    let token = fabric
        .pending_dpc_submission()
        .expect("replay fabric has one pending submission")
        .token;
    let ready = fabric
        .prepare_dpc_commit(token)
        .expect("prepare replay commit");
    let capsule = session
        .seal_publication(committed, ready)
        .expect("seal replay publication");
    backend.publish_raw_dpc(capsule);
    let publish = started.elapsed();

    (
        Timings {
            task_cpu_members: 0,
            task_compute_members: 0,
            plan,
            reads,
            finalize,
            execute,
            compute_probe: compute_probe
                .map(|receipt| receipt.elapsed())
                .unwrap_or_default(),
            compute_probe_submissions: compute_probe
                .map(|receipt| receipt.submission_count())
                .unwrap_or_default(),
            compute_probe_batches: compute_probe
                .map(|receipt| receipt.batch_count())
                .unwrap_or_default(),
            compute_probe_draws: compute_probe
                .map(|receipt| receipt.draw_count())
                .unwrap_or_default(),
            compute_probe_pixels: compute_probe
                .map(|receipt| receipt.target_pixels())
                .unwrap_or_default(),
            compute_replace: compute_replace
                .map(|receipt| receipt.elapsed())
                .unwrap_or_default(),
            compute_replace_admission: compute_replace
                .map(|receipt| receipt.admission_elapsed())
                .unwrap_or_default(),
            compute_replace_effects: compute_replace
                .map(|receipt| receipt.effects_elapsed())
                .unwrap_or_default(),
            compute_replace_submissions: compute_replace
                .map(|receipt| receipt.submission_count())
                .unwrap_or_default(),
            compute_replace_batches: compute_replace
                .map(|receipt| receipt.batch_count())
                .unwrap_or_default(),
            compute_replace_draws: compute_replace
                .map(|receipt| receipt.draw_count())
                .unwrap_or_default(),
            compute_replace_pixels: compute_replace
                .map(|receipt| receipt.target_pixels())
                .unwrap_or_default(),
            commit,
            copyback,
            publish,
            total: total_started.elapsed(),
        },
        digest,
        committed_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn replay_task_batch_once(
    backend: &mut WgpuBackend,
    session: &mut RawDpcAbiSession,
    streams: &[ReplayStream],
    pristine: &[u8],
    postimage: &mut [u8],
    layout_bytes: u32,
    terminal_start: u32,
    first_sequence: u64,
    transcript: &mut Option<BufWriter<std::fs::File>>,
    visual: &mut Option<BufWriter<std::fs::File>>,
) -> (Timings, u64, Vec<u8>) {
    let total_started = Instant::now();
    let captures = streams
        .iter()
        .enumerate()
        .map(|(index, stream)| {
            let start = if index + 1 == streams.len() {
                terminal_start
            } else {
                0
            };
            let end = start
                .checked_add(
                    u32::try_from(stream.bytes.len()).expect("task-batch stream exceeds u32"),
                )
                .expect("task-batch stream end overflows u32");
            let sequence = first_sequence
                .checked_add(u64::try_from(index).expect("task-batch index exceeds u64"))
                .expect("task-batch sequence overflows u64");
            (
                capture(
                    &stream.words,
                    &stream.bytes,
                    stream.source,
                    layout_bytes,
                    start,
                    end,
                    sequence,
                ),
                stream.source,
                start,
                end,
            )
        })
        .collect::<Vec<_>>();

    let started = Instant::now();
    let planned = backend
        .plan_raw_dpc_task_batch(
            captures
                .iter()
                .map(|(capture, _, _, _)| session.plan_request(capture.clone()))
                .collect(),
        )
        .expect("plan captured task batch");
    let plan = started.elapsed();

    let started = Instant::now();
    let mut payloads = HashMap::<PhysicalRange, CapturedGuestReadPayload>::new();
    let pristine_view = RdramView::from_storage(pristine);
    let deferred = planned
        .iter()
        .map(|member| {
            DeferredGuestReadCapture::new(
                member
                    .guest_read_plan()
                    .reads()
                    .iter()
                    .map(|read| {
                        let payload = payloads.entry(read.range()).or_insert_with(|| {
                            let mut bytes = vec![0; read.range().len() as usize];
                            pristine_view.copy_logical_bytes(
                                RdramAddr::from_offset(read.range().start().get()),
                                &mut bytes,
                            );
                            CapturedGuestReadPayload::try_new(*read, bytes)
                                .expect("capture task-batch declared guest-read payload")
                        });
                        CapturedGuestRead::try_from_payload(*read, payload)
                            .expect("bind task-batch declared guest read")
                    })
                    .collect(),
            )
        })
        .collect::<Vec<_>>();
    let reads = started.elapsed();

    let started = Instant::now();
    let mut bounds = Vec::with_capacity(planned.len());
    let mut submissions = Vec::with_capacity(planned.len());
    for (member, reads) in planned.into_iter().zip(deferred) {
        let bound = session
            .finalize_and_submit(member, reads)
            .expect("finalize captured task-batch member");
        submissions.push(bound.submission());
        bounds.push(bound);
    }
    let finalize = started.elapsed();

    let started = Instant::now();
    let prepared = backend
        .execute_raw_dpc_task_batch(bounds)
        .expect("execute captured task batch");
    let execute = started.elapsed();
    assert_eq!(prepared.len(), submissions.len());
    let execution_mechanism = backend
        .take_raw_dpc_task_batch_execution_mechanism()
        .expect("successful task-batch replay must report its execution mechanism");
    assert_eq!(
        execution_mechanism.member_count(),
        prepared.len(),
        "task-batch execution receipt must cover every replayed member"
    );
    let compute_probe = backend.take_compute_raster_probe_receipt();
    let compute_replace = backend.take_compute_raster_replace_receipt();

    let mut commit = Duration::ZERO;
    let mut copyback = Duration::ZERO;
    let mut publish = Duration::ZERO;
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut committed_bytes = Vec::new();
    for (index, member) in prepared.into_iter().enumerate() {
        let submission = submissions[index];
        let staged = backend.staged_guest_render_target_writes(submission);
        let payloads = backend.committed_guest_render_target_bytes(submission);
        assert_eq!(staged.len(), payloads.len(), "one payload per staged write");
        for (write, payload) in staged.iter().zip(&payloads) {
            assert_eq!(payload.len() as u32, write.byte_count());
            assert_eq!(ir_effect_content_digest(payload), write.content());
        }

        let started = Instant::now();
        let committed = session
            .commit_guest_render_target_writes(member, staged.clone())
            .expect("commit captured task-batch guest writes");
        commit += started.elapsed();

        let started = Instant::now();
        for (write, payload) in staged.iter().zip(&payloads) {
            let ResourceRegion::Rdram { range, .. } = write.access().region() else {
                panic!("guest render-target write does not name RDRAM");
            };
            if let Some(writer) = transcript {
                let sequence =
                    first_sequence + u64::try_from(index).expect("task-batch member exceeds u64");
                trace_write(writer, sequence, range.start().get(), payload);
            }
            RdramViewMut::from_storage(postimage)
                .write_logical_bytes(RdramAddr::from_offset(range.start().get()), payload);
            for &byte in payload.iter() {
                committed_bytes.push(byte);
                digest ^= u64::from(byte);
                digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        copyback += started.elapsed();

        let started = Instant::now();
        let (_, source, start, end) = &captures[index];
        let mut fabric = DeviceFabric::new(
            PiDma::new(InMemoryRom::new(Vec::new())),
            FixedPiTiming(Cycles::new(0)),
        );
        fabric
            .request_dpc_submission(source.fabric_source(), *start, *end)
            .expect("request replay task-batch DPC submission")
            .expect("fresh replay task-batch fabric is not frozen");
        let token = fabric
            .pending_dpc_submission()
            .expect("replay task-batch fabric has one pending submission")
            .token;
        let ready = fabric
            .prepare_dpc_commit(token)
            .expect("prepare replay task-batch commit");
        let capsule = session
            .seal_publication(committed, ready)
            .expect("seal replay task-batch publication");
        backend.publish_raw_dpc(capsule);
        if let Some(writer) = visual {
            let sequence =
                first_sequence + u64::try_from(index).expect("task-batch member exceeds u64");
            let observation = backend.take_raw_dpc_visual_target_snapshot(submission);
            match observation {
                Err(reason) => writeln!(writer, "{sequence}\trefused\t{reason:?}"),
                Ok(target) => {
                    assert_eq!(target.submission(), submission);
                    let mut counts = [0_u64; 8];
                    for code in target.coverage() {
                        counts[usize::from(*code) - 1] += 1;
                    }
                    write!(
                        writer,
                        "{sequence}\texact\t{:#010x}\t{}\t{}\t{:?}\t{:x}\t{:x}",
                        target.target_address(),
                        target.target_width(),
                        target.target_height(),
                        target.target_format(),
                        Sha256::digest(target.target_device_bytes()),
                        Sha256::digest(target.coverage())
                    )
                    .expect("write visual target identity");
                    for count in counts {
                        write!(writer, "\t{count}").expect("write visual coverage count");
                    }
                    writeln!(writer)
                }
            }
            .expect("write visual target observation");
        }
        publish += started.elapsed();
    }

    (
        Timings {
            task_cpu_members: execution_mechanism.cpu_members,
            task_compute_members: execution_mechanism.compute_members,
            plan,
            reads,
            finalize,
            execute,
            compute_probe: compute_probe
                .map(|receipt| receipt.elapsed())
                .unwrap_or_default(),
            compute_probe_submissions: compute_probe
                .map(|receipt| receipt.submission_count())
                .unwrap_or_default(),
            compute_probe_batches: compute_probe
                .map(|receipt| receipt.batch_count())
                .unwrap_or_default(),
            compute_probe_draws: compute_probe
                .map(|receipt| receipt.draw_count())
                .unwrap_or_default(),
            compute_probe_pixels: compute_probe
                .map(|receipt| receipt.target_pixels())
                .unwrap_or_default(),
            compute_replace: compute_replace
                .map(|receipt| receipt.elapsed())
                .unwrap_or_default(),
            compute_replace_admission: compute_replace
                .map(|receipt| receipt.admission_elapsed())
                .unwrap_or_default(),
            compute_replace_effects: compute_replace
                .map(|receipt| receipt.effects_elapsed())
                .unwrap_or_default(),
            compute_replace_submissions: compute_replace
                .map(|receipt| receipt.submission_count())
                .unwrap_or_default(),
            compute_replace_batches: compute_replace
                .map(|receipt| receipt.batch_count())
                .unwrap_or_default(),
            compute_replace_draws: compute_replace
                .map(|receipt| receipt.draw_count())
                .unwrap_or_default(),
            compute_replace_pixels: compute_replace
                .map(|receipt| receipt.target_pixels())
                .unwrap_or_default(),
            commit,
            copyback,
            publish,
            total: total_started.elapsed(),
        },
        digest,
        committed_bytes,
    )
}

fn trace_write(writer: &mut impl Write, sequence: u64, address: u32, payload: &[u8]) {
    let size = u32::try_from(payload.len()).expect("RDRAM write exceeds u32");
    writer
        .write_all(&sequence.to_le_bytes())
        .and_then(|_| writer.write_all(&address.to_le_bytes()))
        .and_then(|_| writer.write_all(&size.to_le_bytes()))
        .and_then(|_| writer.write_all(payload))
        .expect("write guest render-target trace");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplaySource {
    Xbus,
    Rdram,
}

impl ReplaySource {
    const fn fabric_source(self) -> DpcSubmissionSource {
        match self {
            Self::Xbus => DpcSubmissionSource::Dmem,
            Self::Rdram => DpcSubmissionSource::Rdram,
        }
    }
}

struct ReplayStream {
    bytes: Vec<u8>,
    words: Vec<u32>,
    source: ReplaySource,
}

impl ReplayStream {
    fn from_bytes(bytes: Vec<u8>, source: ReplaySource) -> Self {
        assert!(
            !bytes.is_empty() && bytes.len().is_multiple_of(8),
            "replay stream length {:#x} must be nonzero and 8-byte aligned",
            bytes.len()
        );
        let words = bytes
            .chunks_exact(4)
            .map(|word| u32::from_be_bytes(word.try_into().expect("four-byte word")))
            .collect();
        Self {
            bytes,
            words,
            source,
        }
    }
}

fn load_streams(path: &Path) -> Vec<ReplayStream> {
    let paths = if path.is_dir() {
        let mut paths: Vec<_> = std::fs::read_dir(path)
            .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
            .map(|entry| entry.expect("read stream-directory entry").path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("raw-dpc-") && name.ends_with("-xbus.bin"))
            })
            .collect();
        paths.sort();
        paths
    } else {
        vec![path.to_path_buf()]
    };
    assert!(
        !paths.is_empty(),
        "no raw-dpc XBUS streams found at {}",
        path.display()
    );
    paths
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
            assert!(
                !bytes.is_empty() && bytes.len().is_multiple_of(8),
                "stream {} length {:#x} must be nonzero and 8-byte aligned",
                path.display(),
                bytes.len()
            );
            ReplayStream::from_bytes(bytes, ReplaySource::Xbus)
        })
        .collect()
}

fn capture(
    words: &[u32],
    stream: &[u8],
    source: ReplaySource,
    layout_bytes: u32,
    start: u32,
    end: u32,
    sequence: u64,
) -> OwnedRawDpcCapture {
    let submission = match source {
        ReplaySource::Xbus => OwnedRawDpcSubmission::from_xbus_payload(start, end, stream.to_vec()),
        ReplaySource::Rdram => OwnedRawDpcSubmission::from_rdram_words(start, end, words.to_vec()),
    }
    .expect("construct replay submission");
    let layout = PhysicalMemoryLayout::try_new(layout_bytes).expect("construct RDRAM layout");
    let sites = count_raw_rdp_full_sync_sites(words)
        .expect("scan replay FullSync sites")
        .complete()
        .expect("captured stream ends at a command boundary");
    let cmd_end = TemporalBoundary::new(1, DpInterruptState::Clear);
    if sites == 0 {
        return OwnedRawDpcCapture::new(submission, layout, sequence, cmd_end);
    }
    let boundaries = (0..sites as u64)
        .map(|ordinal| {
            FullSyncBoundary::new(
                2 + ordinal * 2,
                3 + ordinal * 2,
                DpInterruptState::Clear,
                DpInterruptState::Clear,
            )
        })
        .collect();
    OwnedRawDpcCapture::with_full_sync_boundaries(submission, layout, sequence, cmd_end, boundaries)
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name).map_or(default, |raw| {
        let raw = raw.trim();
        if let Some(hex) = raw.strip_prefix("0x") {
            u32::from_str_radix(hex, 16)
                .unwrap_or_else(|_| panic!("{name} must be a u32, got {raw:?}"))
        } else {
            raw.parse()
                .unwrap_or_else(|_| panic!("{name} must be a u32, got {raw:?}"))
        }
    })
}

fn env_binary_flag(name: &str) -> bool {
    match std::env::var(name) {
        Ok(value) if value == "0" => false,
        Ok(value) if value == "1" => true,
        Ok(value) => panic!("{name} must be exactly 0 or 1, got {value:?}"),
        Err(std::env::VarError::NotPresent) => false,
        Err(error) => panic!("{name} is not valid Unicode: {error}"),
    }
}

fn report(name: &str, samples: &[Timings], select: impl Fn(&Timings) -> Duration) {
    let mut values: Vec<f64> = samples
        .iter()
        .map(|sample| select(sample).as_secs_f64() * 1_000.0)
        .collect();
    values.sort_by(f64::total_cmp);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let percentile = |fraction: f64| values[((values.len() - 1) as f64 * fraction) as usize];
    println!(
        "{name:>11} mean_ms={mean:.3} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} max_ms={:.3}",
        percentile(0.50),
        percentile(0.95),
        percentile(0.99),
        values[values.len() - 1]
    );
}
