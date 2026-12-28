//! Standalone clean-IP Android ARM64 POC host for `fn64`.
//!
//! Combines:
//! - `winit` (`android-native-activity`) window & touch/gamepad event loop
//! - `wgpu` (`Backends::VULKAN`) fullscreen 4:3 N64 swapchain presenter
//! - `fn64-session` + `fn64-render-wgpu` + `fn64-abi` + `fn64-cpu-runtime`
//! - `fn64-audio` (`CpalBackend` AAudio with silent fallback on muted emulators)

pub mod audio;
pub mod emu;
pub mod presenter;
pub mod synthetic_rom;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use winit::application::ApplicationHandler;
use winit::event::{ElementState, Touch, TouchPhase, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::emu::{EmuSession, FrameMailbox, PadLatch};
use crate::presenter::VulkanPresenter;

// Standard N64 controller button bitmask (matches libultra OSContPad.button).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_A: u16 = 0x8000;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_B: u16 = 0x4000;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_Z: u16 = 0x2000;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_START: u16 = 0x1000;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_DUP: u16 = 0x0800;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_DDOWN: u16 = 0x0400;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_DLEFT: u16 = 0x0200;
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
const BTN_DRIGHT: u16 = 0x0100;

/// Minimal touch + gamepad input aggregator mapped onto N64 P1 controller state.
#[derive(Default)]
pub struct InputState {
    key_buttons: u16,
    touches: HashMap<u64, (f64, f64)>,
    surface_w: f64,
    surface_h: f64,
}

impl InputState {
    pub fn set_surface_size(&mut self, w: u32, h: u32) {
        self.surface_w = w.max(1) as f64;
        self.surface_h = h.max(1) as f64;
    }

    pub fn on_key(&mut self, key: KeyCode, pressed: bool) {
        let bit = match key {
            KeyCode::Enter | KeyCode::Space => BTN_START,
            KeyCode::KeyZ | KeyCode::KeyJ => BTN_A,
            KeyCode::KeyX | KeyCode::KeyK => BTN_B,
            KeyCode::KeyC | KeyCode::ShiftLeft => BTN_Z,
            KeyCode::ArrowUp => BTN_DUP,
            KeyCode::ArrowDown => BTN_DDOWN,
            KeyCode::ArrowLeft => BTN_DLEFT,
            KeyCode::ArrowRight => BTN_DRIGHT,
            _ => 0,
        };
        if pressed {
            self.key_buttons |= bit;
        } else {
            self.key_buttons &= !bit;
        }
    }

    pub fn on_touch(&mut self, touch: Touch) {
        match touch.phase {
            TouchPhase::Started | TouchPhase::Moved => {
                self.touches
                    .insert(touch.id, (touch.location.x, touch.location.y));
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.touches.remove(&touch.id);
            }
        }
    }

    pub fn encode(&self) -> (u16, i8, i8) {
        let mut buttons = self.key_buttons;
        let mut sx: i8 = 0;
        let mut sy: i8 = 0;
        let w = self.surface_w.max(1.0);
        let h = self.surface_h.max(1.0);

        for &(x, y) in self.touches.values() {
            let nx = x / w;
            let ny = y / h;
            if nx < 0.45 {
                // Left half: virtual N64 analog stick centered at (0.22, 0.55)
                let dx = ((nx - 0.22) / 0.18).clamp(-1.0, 1.0);
                let dy = ((0.55 - ny) / 0.30).clamp(-1.0, 1.0);
                sx = (dx * 80.0).round() as i8;
                sy = (dy * 80.0).round() as i8;
            } else if ny < 0.28 {
                buttons |= BTN_START;
            } else if nx < 0.72 {
                buttons |= BTN_B;
            } else {
                buttons |= BTN_A;
            }
        }
        (buttons, sx, sy)
    }
}

pub struct PocApp {
    rom_search_dirs: Vec<PathBuf>,
    mailbox: FrameMailbox,
    pad: PadLatch,
    emu: Option<EmuSession>,
    window: Option<Arc<Window>>,
    presenter: Option<VulkanPresenter>,
    input: InputState,
}

impl PocApp {
    pub fn new(rom_search_dirs: Vec<PathBuf>) -> Self {
        Self {
            rom_search_dirs,
            mailbox: FrameMailbox::default(),
            pad: PadLatch::default(),
            emu: None,
            window: None,
            presenter: None,
            input: InputState::default(),
        }
    }

    fn ensure_emu_started(&mut self) {
        if self.emu.is_some() {
            return;
        }
        match EmuSession::start(
            self.rom_search_dirs.clone(),
            self.mailbox.clone(),
            self.pad.clone(),
        ) {
            Ok(session) => {
                self.emu = Some(session);
            }
            Err(err) => {
                log::error!("engine: failed to start fn64-emu: {err}");
            }
        }
    }
}

impl ApplicationHandler for PocApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        log::info!("lifecycle: resumed");
        self.ensure_emu_started();

        let window = match event_loop.create_window(
            Window::default_attributes().with_title("fn64 Android POC"),
        ) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                log::error!("lifecycle: create_window failed: {err}");
                event_loop.exit();
                return;
            }
        };
        let sz = window.inner_size();
        self.input.set_surface_size(sz.width, sz.height);

        match VulkanPresenter::new(Arc::clone(&window)) {
            Ok(presenter) => {
                window.request_redraw();
                self.presenter = Some(presenter);
                self.window = Some(window);
            }
            Err(err) => {
                log::error!("renderer: VulkanPresenter::new failed: {err}");
                event_loop.exit();
            }
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        log::info!("lifecycle: suspended (releasing Vulkan surface)");
        self.presenter = None;
        self.window = None;
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                log::info!("lifecycle: close requested");
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                self.input.set_surface_size(new_size.width, new_size.height);
                if let Some(presenter) = self.presenter.as_mut() {
                    presenter.resize(new_size.width, new_size.height);
                }
            }
            WindowEvent::Touch(touch) => {
                self.input.on_touch(touch);
                let (b, sx, sy) = self.input.encode();
                self.pad.store(b, sx, sy);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.input
                        .on_key(code, event.state == ElementState::Pressed);
                    let (b, sx, sy) = self.input.encode();
                    self.pad.store(b, sx, sy);
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(presenter) = self.presenter.as_mut() {
                    if let Some(frame) = self.mailbox.take_latest() {
                        presenter.upload_frame(frame.width, frame.height, &frame.rgba8);
                    }
                    if let Err(err) = presenter.present() {
                        log::error!("renderer: present failed: {err}");
                    }
                }
                if let Some(window) = self.window.as_ref() {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }
}

#[cfg(target_os = "android")]
mod android_entry {
    use std::ffi::CString;
    use std::path::PathBuf;

    use android_activity::AndroidApp;
    use winit::event_loop::EventLoop;
    use winit::platform::android::EventLoopBuilderExtAndroid;

    use crate::PocApp;

    const LOG_TAG: &[u8] = b"fn64-android\0";

    #[link(name = "log")]
    extern "C" {
        fn __android_log_write(
            prio: libc::c_int,
            tag: *const libc::c_char,
            text: *const libc::c_char,
        ) -> libc::c_int;
    }

    struct LogcatLogger;

    impl log::Log for LogcatLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::Level::Info
        }

        fn log(&self, record: &log::Record<'_>) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let prio = match record.level() {
                log::Level::Error => 6,
                log::Level::Warn => 5,
                log::Level::Info => 4,
                log::Level::Debug => 3,
                log::Level::Trace => 2,
            };
            let msg = format!("{}", record.args());
            if let Ok(c_msg) = CString::new(msg.replace('\0', " ")) {
                unsafe {
                    __android_log_write(
                        prio,
                        LOG_TAG.as_ptr().cast::<libc::c_char>(),
                        c_msg.as_ptr(),
                    );
                }
            }
        }

        fn flush(&self) {}
    }

    static LOGGER: LogcatLogger = LogcatLogger;

    fn install_logcat_and_panic_hook() {
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(log::LevelFilter::Info);
        std::panic::set_hook(Box::new(|info| {
            log::error!("PANIC: {info}");
        }));
    }

    #[no_mangle]
    fn android_main(app: AndroidApp) {
        install_logcat_and_panic_hook();
        log::info!("boot: fn64-android-poc android_main starting (aarch64-linux-android)");

        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Some(ext) = app.external_data_path() {
            search_dirs.push(ext);
        }
        if let Some(internal) = app.internal_data_path() {
            search_dirs.push(internal);
        }
        search_dirs.push(PathBuf::from("/sdcard/Android/data/app.fn64.poc/files"));
        log::info!("boot: ROM search dirs = {:?}", search_dirs);

        let event_loop = EventLoop::builder()
            .with_android_app(app)
            .build()
            .expect("build Android winit EventLoop");
        let mut poc = PocApp::new(search_dirs);
        if let Err(err) = event_loop.run_app(&mut poc) {
            log::error!("lifecycle: event_loop exited with error: {err}");
        }
        log::info!("lifecycle: android_main exiting cleanly");
    }
}
