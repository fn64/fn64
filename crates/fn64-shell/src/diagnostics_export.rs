//! Diagnostic schema v1. Only project fixed tokens and scalars on the owner
//! thread. Raw logs, display strings and the destination never enter Snapshot.
use crate::gamepad::{Gamepads, HostHapticSupport, PortHardwareReport};
use crate::netplay::ExecutionLane;
use crate::video_config::{CrtMode, DisplayFilter, VideoConfig};
use fn64_ui::couch::ControllerFamily;
use fn64_ui::model::DiagnosticStatus;
use serde::Serialize;
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

mod archive;
#[cfg(test)]
mod tests;

const HISTORY: usize = 256;
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Event {
    Startup,
    AdapterSelected,
    EngineSelected,
    PadConnected,
    PadDisconnected,
    #[cfg(any(test, not(fn64_game_linked)))]
    RomRejected,
    TextureApplied,
    TextureFailed,
    RendererFailed,
}

#[derive(Serialize)]
struct Record {
    seconds_ago: u64,
    severity: &'static str,
    subsystem: &'static str,
    code: Event,
    count: u16,
}

#[derive(Default)]
struct History(VecDeque<(Instant, Event)>);

impl History {
    fn push(&mut self, now: Instant, code: Event) {
        if self.0.len() == HISTORY {
            self.0.pop_front();
        }
        self.0.push_back((now, code));
    }

    fn snapshot(&self, now: Instant) -> Vec<Record> {
        self.0
            .iter()
            .filter_map(|&(at, code)| {
                let age = now.saturating_duration_since(at);
                if age > WINDOW {
                    return None;
                }
                let (severity, subsystem) = match code {
                    Event::Startup => ("info", "shell"),
                    Event::AdapterSelected => ("info", "renderer"),
                    Event::EngineSelected => ("info", "engine"),
                    Event::PadConnected | Event::PadDisconnected => ("info", "controller"),
                    #[cfg(any(test, not(fn64_game_linked)))]
                    Event::RomRejected => ("warning", "intake"),
                    Event::TextureApplied => ("info", "textures"),
                    Event::TextureFailed => ("warning", "textures"),
                    Event::RendererFailed => ("error", "renderer"),
                };
                Some(Record {
                    seconds_ago: age.as_secs(),
                    severity,
                    subsystem,
                    code,
                    count: 1,
                })
            })
            .collect()
    }
}

static EVENTS: Mutex<History> = Mutex::new(History(VecDeque::new()));

pub(crate) fn record(code: Event) {
    let mut events = EVENTS.lock().expect("diagnostic event history");
    events.push(Instant::now(), code);
}

#[derive(Serialize)]
struct Build {
    schema_version: u8,
    version: [u64; 3],
    features: Vec<crate::cli::BuildFeature>,
    os: &'static str,
    arch: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_revision: Option<&'static str>,
}

impl Build {
    fn current() -> Self {
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        let revision = crate::aot_manager::engine_revision();
        #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
        let revision = None;
        Self::from_revision(revision)
    }

    fn from_revision(revision: Option<&str>) -> Self {
        Self {
            schema_version: 1,
            version: [
                env!("CARGO_PKG_VERSION_MAJOR"),
                env!("CARGO_PKG_VERSION_MINOR"),
                env!("CARGO_PKG_VERSION_PATCH"),
            ]
            .map(|n| n.parse().expect("numeric package version")),
            features: crate::cli::build_features(),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            engine_revision: crate::cli::build_commit().filter(|sha| Some(*sha) == revision),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Adapter {
    backend: &'static str,
    device_type: &'static str,
    vendor: u32,
    device: u32,
}

impl From<&wgpu::AdapterInfo> for Adapter {
    fn from(info: &wgpu::AdapterInfo) -> Self {
        use wgpu::DeviceType;
        Self {
            backend: info.backend.to_str(),
            device_type: match info.device_type {
                DeviceType::IntegratedGpu => "integrated",
                DeviceType::DiscreteGpu => "discrete",
                DeviceType::VirtualGpu => "virtual",
                DeviceType::Cpu => "cpu",
                DeviceType::Other => "unavailable",
            },
            vendor: info.vendor,
            device: info.device,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Engine {
    Linked,
    Native,
    Dynamic,
}

impl From<ExecutionLane> for Engine {
    fn from(lane: ExecutionLane) -> Self {
        match lane {
            ExecutionLane::LinkedC | ExecutionLane::LinkedRust => Self::Linked,
            ExecutionLane::NativeResident | ExecutionLane::NativeOverlays => Self::Native,
            ExecutionLane::Dynamic => Self::Dynamic,
        }
    }
}

#[derive(Serialize)]
struct Runtime {
    adapter: Option<Adapter>,
    renderer: &'static str,
    engine: Engine,
    automatic_native: Option<bool>,
    crt: CrtMode,
    display_filter: DisplayFilter,
    scale: u32,
    hdr_active: Option<bool>,
    controller_family: &'static str,
}

impl Runtime {
    fn project(
        renderer: &str,
        engine: Engine,
        automatic_native: Option<bool>,
        video: &VideoConfig,
        output: Option<(Adapter, bool)>,
        family: ControllerFamily,
    ) -> Self {
        let (adapter, hdr_active) = output.unzip();
        Self {
            adapter,
            renderer: match renderer {
                "wgpu" => "wgpu",
                "rt64" => "rt64",
                "reference" => "reference",
                "reference-fallback" => "reference-fallback",
                _ => "unavailable",
            },
            engine,
            automatic_native,
            crt: video.effective_crt(),
            display_filter: video.display_filter,
            scale: video.effective_scale_factor(),
            hdr_active,
            controller_family: match family {
                ControllerFamily::Unknown => "unavailable",
                ControllerFamily::StandardAbxy => "standard_abxy",
                ControllerFamily::ShapeButtons => "shape_buttons",
                ControllerFamily::ClassicSixButton => "classic_six_button",
                ControllerFamily::InvertedAbxy => "inverted_abxy",
                ControllerFamily::Generic => "generic",
            },
        }
    }
}

#[derive(Serialize)]
struct Port {
    port: u8,
    gamepad_connected: bool,
    guest_connected: bool,
    guest_motor_active: bool,
    test_rumble_active: bool,
    host_haptic_support: HostHapticSupport,
}

impl From<PortHardwareReport> for Port {
    fn from(report: PortHardwareReport) -> Self {
        Self {
            port: report.port,
            gamepad_connected: report.gamepad_connected,
            guest_connected: report.guest_connected,
            guest_motor_active: report.guest_motor_active,
            test_rumble_active: report.test_rumble_active,
            host_haptic_support: report.host_haptic_support,
        }
    }
}

pub(crate) struct Snapshot {
    build: Build,
    runtime: Runtime,
    controllers: [Port; 4],
    events: Vec<Record>,
}

impl Snapshot {
    pub(crate) fn capture(
        renderer: &str,
        engine: Engine,
        automatic_native: Option<bool>,
        video: &VideoConfig,
        presenter: Option<&crate::present::Presenter>,
        pads: &Gamepads,
    ) -> Self {
        let runtime = Runtime::project(
            renderer,
            engine,
            automatic_native,
            video,
            presenter.map(|p| (p.diagnostic_adapter(), p.hdr_active())),
            pads.p1_family(),
        );
        let controllers = pads.port_hardware_reports(Instant::now()).map(Port::from);
        let events = EVENTS
            .lock()
            .expect("diagnostic event history")
            .snapshot(Instant::now());
        Self {
            build: Build::current(),
            runtime,
            controllers,
            events,
        }
    }

    fn zip(self) -> io::Result<Vec<u8>> {
        let mut lines = Vec::new();
        for record in self.events {
            serde_json::to_writer(&mut lines, &record)?;
            lines.push(b'\n');
        }
        archive::stored([
            serde_json::to_vec(&self.build)?,
            serde_json::to_vec(&self.runtime)?,
            serde_json::to_vec(&self.controllers)?,
            lines,
        ])
    }
}

#[derive(Default)]
pub(crate) enum Export {
    #[default]
    Hidden,
    Ready,
    Writing(mpsc::Receiver<io::Result<PathBuf>>),
    Saved(String),
    Failed,
}

impl Export {
    pub(crate) fn status(&self) -> DiagnosticStatus<'_> {
        match self {
            Self::Hidden => DiagnosticStatus::Hidden,
            Self::Ready => DiagnosticStatus::Ready,
            Self::Writing(_) => DiagnosticStatus::Writing,
            Self::Saved(path) => DiagnosticStatus::Saved(path),
            Self::Failed => DiagnosticStatus::Failed,
        }
    }

    pub(crate) fn start(
        &mut self,
        dir: PathBuf,
        capture: impl FnOnce() -> Snapshot,
        wake: impl FnOnce() + Send + 'static,
    ) {
        if matches!(self, Self::Hidden | Self::Writing(_)) {
            return;
        }
        let snapshot = capture();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("fn64-diagnostics".into())
            .spawn(move || {
                let result = snapshot
                    .zip()
                    .and_then(|bytes| archive::publish(&dir, &bytes));
                let _ = tx.send(result);
                wake();
            });
        *self = if worker.is_ok() {
            Self::Writing(rx)
        } else {
            Self::Failed
        };
    }

    pub(crate) fn poll(&mut self) {
        if let Self::Writing(rx) = self {
            *self = match rx.try_recv() {
                Ok(Ok(path)) => Self::Saved(format!("Saved to {}", path.display())),
                Err(mpsc::TryRecvError::Empty) => return,
                _ => Self::Failed,
            };
        }
    }
}
