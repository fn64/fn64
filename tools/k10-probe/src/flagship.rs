//! Native play-window measurements. The post-VI pixels remain 1× even with
//! presentation geometry enabled (docs/DESIGN.md, current presentation model).
use super::{GeneratedProbe, FN64_DIRTY, FN64_SHA};
use fn64_boot_harness::{
    field_replay::{pump_to_vi, FieldScript},
    GuestDrain,
};
use fn64_render::PresentationGeometryUnavailable;
use fn64_render_wgpu::{
    texture_pack::{encode_rgba8_png, RomSha256, TexturePackConfig},
    PresentationGeometryScale, PresentationMsaa, PresentationSpriteFilter,
    PresentationWidescreenMode,
};
use fn64_session::headless::{boot_with_presentation, BootOptions, SaveTypeChoice};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::PathBuf, sync::atomic::Ordering, time::Duration};

fn instructions() -> u64 {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::uninit();
    // Darwin sys/resource.h: the flavor specifies the size of the output buffer.
    unsafe {
        assert_eq!(
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr().cast()
            ),
            0,
            "proc_pid_rusage"
        );
        info.assume_init().ri_instructions
    }
}

const WIDTH: usize = 320;
const HEIGHT: usize = 240;
const PINS: usize = 5;

fn capture(sheet: &mut [u8], slot: usize, field: &fn64_render::PresentedPostViField) -> String {
    let rgba = field.rgba8();
    let w = field.width() as usize;
    let h = field.height() as usize;
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let src = ((y * h / HEIGHT) * w + x * w / WIDTH) * 4;
            let dst = ((y * PINS + slot) * WIDTH + x) * 4;
            sheet[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    picture_hash(field.width(), field.height(), rgba)
}

fn picture_hash(width: u32, height: u32, rgba: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(width.to_be_bytes());
    hash.update(height.to_be_bytes());
    hash.update(rgba);
    format!("{:x}", hash.finalize())
}

pub(super) fn run(probe: GeneratedProbe) {
    let mut args = std::env::args_os().skip(2);
    let rom = fs::read(args.next().expect("ROM")).expect("read ROM");
    let script = FieldScript::parse(&fs::read(args.next().expect("script")).expect("read script"))
        .expect("field script");
    let pins: [u64; PINS] =
        serde_json::from_str(&args.next().expect("pins").into_string().unwrap())
            .expect("five fields");
    let out = PathBuf::from(args.next().expect("report path"));
    let pack = args.next().map(PathBuf::from);
    assert!(args.next().is_none());
    assert!(pins[0] > 0 && pins.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(script.fields(), pins[PINS - 1]);
    let options = BootOptions {
        save_type: SaveTypeChoice::Inferred,
        audio: None,
        log_tag: "flagship",
        wait_pc_telemetry: false,
        host_kernel: false,
        save_storage: None,
        diag_entry_count: None,
        diag_ipl3_stage2: false,
        caches: fn64_runtime::CacheModel::Coherent,
    };
    let prepared = options.prepare(&rom);
    drop(rom);
    let (boot, control) =
        boot_with_presentation(prepared, options, Some(probe.program), Default::default());
    control.set_scale(Some(PresentationGeometryScale::X4));
    control.set_msaa(PresentationMsaa::X4);
    control.set_sprite_filter(PresentationSpriteFilter::EdgeSmooth);
    control.set_widescreen_mode(PresentationWidescreenMode::Wide16x9);
    if let Some(dir) = pack {
        let sha = RomSha256::try_new(&boot.rom_sha256_hex).unwrap();
        let mut config = TexturePackConfig::for_rom(&dir, &sha);
        config.override_dir = dir;
        assert!(
            control
                .configure_texture_pack(config)
                .expect("load texture pack")
                > 0
        );
    }
    let counters = || {
        (
            instructions(),
            probe.charged.load(Ordering::Relaxed),
            fn64_abi::recompiled::canonical_block_charged_instructions_v1()
                .expect("canonical program")
                - fn64_abi::recompiled::batched_idle_instructions(),
        )
    };
    let mut replay = script.install();
    let mut drain = GuestDrain::default();
    let mut sheet = vec![0; WIDTH * HEIGHT * PINS * 4];
    let mut pictures = Vec::new();
    let mut hd_pictures = Vec::new();
    let mut hd_ranges: Vec<(u64, u64)> = Vec::new();
    let mut hd = 0;
    let mut wide = 0;
    let mut switches = 0;
    let mut previous = None;
    let mut refusals = BTreeMap::<_, u64>::new();
    let mut start = None;
    for n in 1..=pins[PINS - 1] {
        if n == pins[0] {
            start = Some(counters());
        }
        pump_to_vi(&mut drain, Some(&mut replay), |steps| steps > 2_000_000).expect("stalled VI");
        let mut latest = None;
        while let Some(delivery) = fn64_abi::take_presented_post_vi_field() {
            if let fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. } = delivery {
                latest = Some(field);
            }
        }
        let Some(field) = latest else {
            assert!(!pins.contains(&n), "missing picture at field {n}");
            continue;
        };
        let ready;
        let geometry = match field.presentation_geometry() {
            Err(PresentationGeometryUnavailable::Pending) => {
                ready = control.wait_for_field(&field, Duration::from_secs(5));
                match &ready {
                    Ok(done) => done.presentation_geometry(),
                    Err(reason) => Err(*reason),
                }
            }
            result => result,
        };
        if n < pins[0] {
            continue;
        }
        let enhanced = match geometry {
            Ok(g) => {
                assert_eq!(g.scale(), 4);
                hd += 1;
                match hd_ranges.last_mut() {
                    Some((_, end)) if *end + 1 == n => *end = n,
                    _ => hd_ranges.push((n, n)),
                }
                if PresentationWidescreenMode::infer_from_geometry_width(
                    field.width(),
                    g.scale(),
                    g.width(),
                )
                .is_widened()
                {
                    wide += 1;
                }
                true
            }
            Err(reason) => {
                *refusals.entry(reason.label()).or_default() += 1;
                false
            }
        };
        if previous
            .replace(enhanced)
            .is_some_and(|last| last != enhanced)
        {
            switches += 1;
        }
        if let Ok(slot) = pins.binary_search(&n) {
            pictures.push(capture(&mut sheet, slot, &field));
            hd_pictures.push(
                geometry
                    .ok()
                    .map(|g| picture_hash(g.width(), g.height(), g.rgba8())),
            );
        }
    }
    assert!(fn64_abi::session_crash().is_none(), "guest crashed");
    let (end, generated, active) = counters();
    let (begin, initial_native, initial_active) = start.unwrap();
    let play_native = generated - initial_native;
    let non_idle = active - initial_active;
    assert!(end > begin && non_idle > 0);
    let report = serde_json::json!({
        "engine_sha": FN64_SHA, "dirty": FN64_DIRTY, "rom_sha256": boot.rom_sha256_hex,
        "script_sha256": replay.input_sha256(), "pins": pins, "pictures": pictures,
        "hd_picture_hashes": hd_pictures, "hd_ranges": hd_ranges,
        "instructions_per_field": (end - begin) as f64 / (pins[PINS-1] - pins[0] + 1) as f64,
        "native_instructions": generated, "non_idle_native_share": generated as f64 / active as f64,
        "play_native_instructions": play_native, "play_native_share": play_native as f64 / non_idle as f64,
        "hd_fields": hd, "ws_fields": wide, "hd_sd_switches": switches, "refusal_reasons": refusals,
        "pack_overrides": control.texture_pack_loaded_override_count(),
    });
    let png =
        encode_rgba8_png((PINS * WIDTH) as u32, HEIGHT as u32, &sheet).expect("contact sheet");
    fs::write(out.with_extension("png"), png).expect("write contact sheet");
    fs::write(out, serde_json::to_vec_pretty(&report).unwrap()).expect("write report");
    let _ = fn64_abi::prepare_process_exit();
}
