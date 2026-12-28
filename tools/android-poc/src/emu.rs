//! Dedicated `fn64-emu` worker thread and lock-free UI/emulation boundary.
//!
//! All `fn64-abi` owners are thread-local, so ROM discovery, boot, 60 Hz VI
//! stepping, and teardown stay on one dedicated 8 MiB-stack worker thread.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fn64_audio::{AudioBackend as _, AudioConfig};
use fn64_session::headless::{boot_rom, BootOptions, SaveTypeChoice};

use crate::audio::AndroidAudioBackend;
use crate::synthetic_rom::build_synthetic_rom;

/// Latest-value P1 controller state (`buttons: u16 | stick_x: i8 | stick_y: i8`).
#[derive(Clone, Default)]
pub struct PadLatch(Arc<AtomicU32>);

impl PadLatch {
    pub fn store(&self, buttons: u16, stick_x: i8, stick_y: i8) {
        let packed = u32::from(buttons)
            | (u32::from(stick_x as u8) << 16)
            | (u32::from(stick_y as u8) << 24);
        self.0.store(packed, Ordering::Release);
    }

    pub fn load(&self) -> (u16, i8, i8) {
        let packed = self.0.load(Ordering::Acquire);
        (
            packed as u16,
            (packed >> 16) as u8 as i8,
            (packed >> 24) as u8 as i8,
        )
    }
}

/// One RGBA8888 guest VI field ready for Vulkan texture upload.
pub struct FrameBuffer {
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub rgba8: Vec<u8>,
}

/// Latest-wins mailbox from `fn64-emu` to the Android UI/wgpu presentation loop.
#[derive(Clone, Default)]
pub struct FrameMailbox {
    inner: Arc<Mutex<Option<FrameBuffer>>>,
    vi_fields: Arc<AtomicU64>,
}

impl FrameMailbox {
    pub fn publish(&self, width: u32, height: u32, rgba8: Vec<u8>) {
        let generation = self.vi_fields.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(FrameBuffer {
                width,
                height,
                generation,
                rgba8,
            });
        }
    }

    pub fn take_latest(&self) -> Option<FrameBuffer> {
        self.inner.lock().ok().and_then(|mut slot| slot.take())
    }

    pub fn vi_field_count(&self) -> u64 {
        self.vi_fields.load(Ordering::Acquire)
    }
}

pub struct EmuSession {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EmuSession {
    pub fn start(
        rom_search_dirs: Vec<PathBuf>,
        mailbox: FrameMailbox,
        pad: PadLatch,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("fn64-emu".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || run_emu_thread(rom_search_dirs, mailbox, pad, stop_thread))
            .map_err(|e| format!("spawn fn64-emu thread: {e}"))?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for EmuSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn find_user_rom(search_dirs: &[PathBuf]) -> Option<PathBuf> {
    const CANDIDATES: &[&str] = &["boot.z64", "boot.n64", "boot.v64"];
    for dir in search_dirs {
        for name in CANDIDATES {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn run_emu_thread(
    rom_search_dirs: Vec<PathBuf>,
    mailbox: FrameMailbox,
    pad: PadLatch,
    stop: Arc<AtomicBool>,
) {
    let (rom_bytes, source_label) = match find_user_rom(&rom_search_dirs) {
        Some(path) => match std::fs::read(&path) {
            Ok(bytes) => {
                log::info!(
                    "engine: loading user ROM from {} ({} bytes)",
                    path.display(),
                    bytes.len()
                );
                (bytes, format!("user-rom:{}", path.display()))
            }
            Err(err) => {
                log::warn!(
                    "engine: failed to read {} ({err}); falling back to clean-room synthetic ROM",
                    path.display()
                );
                (build_synthetic_rom(), "synthetic-clean-room".to_owned())
            }
        },
        None => {
            log::info!(
                "engine: no user boot.z64 found in {:?}; booting clean-room synthetic N64 ROM",
                rom_search_dirs
            );
            (build_synthetic_rom(), "synthetic-clean-room".to_owned())
        }
    };

    let mut audio = AndroidAudioBackend::new();
    if let Err(err) = audio.create(&AudioConfig::new(32_000, 2)) {
        log::warn!("audio: create returned error ({err})");
    }

    let info = boot_rom(
        rom_bytes,
        BootOptions {
            save_type: SaveTypeChoice::Inferred,
            audio: Some(Box::new(audio)),
            log_tag: "fn64-android",
            wait_pc_telemetry: false,
            host_kernel: false,
            save_storage: None,
            diag_entry_count: None,
            diag_ipl3_stage2: false,
            caches: fn64_runtime::CacheModel::Coherent,
        },
        None,
    );

    log::info!(
        "engine: booted source={} cart_id={} sha256={} tv={:?} save={}",
        source_label,
        info.cart_id,
        &info.rom_sha256_hex[..12],
        info.tv_type,
        info.save_type
    );

    let field_period = Duration::from_nanos(16_666_667); // 60 Hz NTSC pacing
    let mut next_deadline = Instant::now();
    let mut last_logged_vi = 0u64;

    while !stop.load(Ordering::Acquire) {
        let (buttons, sx, sy) = pad.load();
        fn64_abi::set_controller_state(0, buttons, sx, sy);

        let interval = fn64_abi::vi_field_interval().unwrap_or(1_562_500);
        let target = fn64_abi::sim_time().saturating_add(interval);
        let _ = fn64_abi::advance_virtual_time(target);

        for _ in 0..512 {
            if stop.load(Ordering::Acquire) || !fn64_abi::run_one_step() {
                break;
            }
        }

        if let Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) =
            fn64_abi::take_presented_post_vi_field()
        {
            let w = field.width();
            let h = field.height();
            if w > 0 && h > 0 {
                mailbox.publish(w, h, field.rgba8().to_vec());
            }
        }

        let swaps = fn64_abi::vi_swap_count();
        if swaps >= last_logged_vi + 60 {
            last_logged_vi = swaps;
            log::info!(
                "engine: vi_swaps={} published_fields={}",
                swaps,
                mailbox.vi_field_count()
            );
        }

        next_deadline += field_period;
        let now = Instant::now();
        if next_deadline > now {
            std::thread::sleep(next_deadline - now);
        } else if now.duration_since(next_deadline) > Duration::from_millis(200) {
            next_deadline = now;
        }
    }

    let _ = fn64_abi::teardown_and_reset_session();
    log::info!("engine: fn64-emu thread stopped cleanly");
}
