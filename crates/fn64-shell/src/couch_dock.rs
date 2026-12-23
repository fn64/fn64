//! The in-game Couch Drawer: `fn64-ui`'s [`CouchUi`] plus the host state it
//! renders. [`Presenter`](crate::present::Presenter) owns one so every path
//! that presents the game boxes the frame and paints the drawer alike.

use std::time::{Duration, Instant, SystemTime};

use fn64_ui::couch::{
    compute_game_viewport_rect, ChatLine, CouchCommand, CouchPort, CouchUi, EngineMode, GameAspect,
    GameSnapshot, InternalResolution, NativeStatus, PortOccupant, RoomInfo, SaveStates,
    StateSlot, Toast, ViewFilter, ViewportRect, VisualsState,
};
use fn64_ui::PreparedOverlayPaint;

use crate::save_states::{age, Notice, SaveStateBoard};
use crate::video_config::{CrtMode, DisplayFilter, FrameShape, RenderResolution, VideoConfig};

const CHAT_HISTORY: usize = 100;
const TOAST_TIME: Duration = Duration::from_secs(2);
/// Failures say why, so they stay long enough to read.
const FAILED_TOAST_TIME: Duration = Duration::from_secs(5);
const FPS_WINDOW: Duration = Duration::from_secs(1);
/// Stands in for an online room so the chat composer is usable; no drawer
/// view prints the code.
const LOCAL_ROOM: &str = "local";

/// Host facts the drawer shows that the dock does not own.
pub struct DockHost<'a> {
    pub video: &'a VideoConfig,
    pub port_mask: u8,
    pub save_chip: Option<&'a str>,
    pub engine: EngineMode,
    pub native: NativeStatus<'a>,
    pub save_states: &'a SaveStateBoard,
    pub state_slot: StateSlot,
}

struct Line {
    author: &'static str,
    text: String,
}

pub struct CouchDock {
    ui: CouchUi,
    prepared: Option<PreparedOverlayPaint>,
    suspended: bool,
    chat: Vec<Line>,
    muted: bool,
    deafened: bool,
    frames: u32,
    frames_since: Instant,
    fps: Option<f32>,
    toast: Option<(Notice, Instant)>,
}

impl CouchDock {
    pub fn new() -> Self {
        let mut dock = Self {
            ui: CouchUi::new(),
            prepared: None,
            suspended: false,
            chat: Vec::new(),
            muted: false,
            deafened: false,
            frames: 0,
            frames_since: Instant::now(),
            fps: None,
            toast: None,
        };
        dock.note("Chat is local to this screen: online rooms are not available yet.");
        dock
    }

    /// Route a window event. `true` means the game and shell must not see it.
    pub fn on_window_event(&mut self, event: &winit::event::WindowEvent, scale: f32) -> bool {
        !self.suspended && self.ui.on_window_event(event, scale)
    }

    /// Hide the drawer and give the game the whole window (settings overlay).
    pub fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
    }

    pub fn visible(&self) -> bool {
        !self.suspended && self.ui.drawer_open()
    }

    /// The box the game is fitted into beside the drawer; `None` leaves the
    /// whole window to the ordinary presentation policy.
    pub fn game_area(&self, surface: (u32, u32), shape: FrameShape) -> Option<ViewportRect> {
        self.visible()
            .then(|| compute_game_viewport_rect(surface, true, shape == FrameShape::Original))
    }

    pub fn chat(&mut self, text: String) {
        self.push("You", text);
    }

    /// Report something the drawer cannot do, where the player will see it.
    pub fn note(&mut self, text: &str) {
        println!("[fn64-shell] couch: {text}");
        self.push("fn64", text.to_owned());
    }

    fn push(&mut self, author: &'static str, text: String) {
        if self.chat.len() == CHAT_HISTORY {
            self.chat.remove(0);
        }
        self.chat.push(Line { author, text });
    }

    /// Count one freshly presented guest frame.
    pub fn count_frame(&mut self) {
        self.frames += 1;
        let elapsed = self.frames_since.elapsed();
        if elapsed >= FPS_WINDOW {
            self.fps = Some(self.frames as f32 / elapsed.as_secs_f32());
            self.frames = 0;
            self.frames_since = Instant::now();
        }
    }

    /// Run one drawer frame and prepare its paint for the next presentation.
    /// The `bool` asks for another redraw.
    pub fn run(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        size: (u32, u32),
        scale: f32,
        host: &DockHost<'_>,
    ) -> (Vec<CouchCommand>, bool) {
        if self.suspended {
            self.prepared = None;
            return (Vec::new(), false);
        }
        let chat: Vec<ChatLine<'_>> = self
            .chat
            .iter()
            .map(|line| ChatLine {
                author: line.author,
                text: &line.text,
            })
            .collect();
        let names = ["You", "Player 2", "Player 3", "Player 4"];
        let ports = std::array::from_fn(|port| {
            if host.port_mask & (1 << port) == 0 {
                CouchPort::default()
            } else {
                CouchPort {
                    occupant: PortOccupant::Local,
                    name: names[port],
                    ready: true,
                    ..CouchPort::default()
                }
            }
        });
        while let Some(notice) = host.save_states.take_notice() {
            self.toast = Some((notice, Instant::now()));
        }
        self.toast = self.toast.take().filter(|(notice, since)| {
            let time = if notice.failed { FAILED_TOAST_TIME } else { TOAST_TIME };
            since.elapsed() < time
        });
        let now = SystemTime::now();
        let ages = host.save_states.saved_at().map(|at| at.map(|at| age(at, now)));
        let snapshot = GameSnapshot {
            save_states: host.save_states.available().then(|| SaveStates {
                active: host.state_slot,
                saved: ages.each_ref().map(Option::as_deref),
            }),
            toast: self.toast.as_ref().map(|(notice, _)| Toast {
                text: &notice.text,
                failed: notice.failed,
            }),
            ports,
            room: Some(RoomInfo { code: LOCAL_ROOM }),
            chat: &chat,
            muted: self.muted,
            deafened: self.deafened,
            save_chip: host.save_chip,
            fps: self.fps,
            engine: host.engine,
            native: host.native,
            visuals: visuals(host.video),
            frame_rate: Some(crate::overlay::frame_rate_to_ui(
                host.video.effective_frame_rate(),
            )),
            ..GameSnapshot::default()
        };
        let frame = self.ui.run_game(size, scale, &snapshot);
        for command in &frame.commands {
            match command {
                CouchCommand::SetMuted(muted) => self.muted = *muted,
                CouchCommand::SetDeafened(deafened) => self.deafened = *deafened,
                _ => {}
            }
        }
        self.prepared =
            Some(
                self.ui
                    .prepare_gpu_frame(device, queue, format, frame.full_output, size),
            );
        (
            frame.commands,
            frame.needs_immediate_repaint || self.toast.is_some(),
        )
    }

    pub(crate) fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
    ) {
        if let (false, Some(prepared)) = (self.suspended, &self.prepared) {
            self.ui
                .encode_gpu_frame(device, queue, encoder, target, prepared);
        }
    }

    /// Retire the prepared frame after submission, or after a skipped one.
    pub(crate) fn finish(&mut self) {
        if let Some(prepared) = self.prepared.take() {
            self.ui.finish_gpu_frame(prepared);
        }
    }
}

fn visuals(video: &VideoConfig) -> VisualsState {
    VisualsState {
        resolution: match video.game_resolution() {
            RenderResolution::Native => InternalResolution::Original,
            RenderResolution::Double => InternalResolution::Double,
            RenderResolution::Quadruple => InternalResolution::Quadruple,
        },
        aspect: if video.frame_shape() == FrameShape::Original {
            GameAspect::FourThree
        } else {
            GameAspect::SixteenNine
        },
        filter: if video.effective_crt() != CrtMode::Off {
            ViewFilter::CrtScanlines
        } else if video.display_filter == DisplayFilter::Smooth {
            ViewFilter::N64Blur
        } else {
            ViewFilter::Clean
        },
        // The presenter only configures FIFO surfaces.
        vsync: true,
    }
}

/// Apply a drawer filter choice to the video settings.
pub fn apply_filter(video: &mut VideoConfig, filter: ViewFilter) {
    let (display, crt) = match filter {
        ViewFilter::Clean => (DisplayFilter::Sharp, CrtMode::Off),
        ViewFilter::CrtScanlines => (DisplayFilter::Sharp, CrtMode::Scanlines),
        ViewFilter::N64Blur => (DisplayFilter::Smooth, CrtMode::Off),
    };
    video.display_filter = display;
    video.set_crt(crt);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_drawer_boxes_the_game_left_of_it_and_suspension_releases_it() {
        let mut dock = CouchDock::new();
        let area = dock
            .game_area((1920, 1080), FrameShape::Original)
            .expect("the drawer starts open");
        assert_eq!(
            (area.x, area.y, area.width, area.height),
            (0, 0, 1440, 1080)
        );
        dock.set_suspended(true);
        assert_eq!(dock.game_area((1920, 1080), FrameShape::Original), None);
    }

    #[test]
    fn every_drawer_filter_reads_back_as_chosen() {
        let mut video = VideoConfig::default();
        for filter in [
            ViewFilter::CrtScanlines,
            ViewFilter::N64Blur,
            ViewFilter::Clean,
        ] {
            apply_filter(&mut video, filter);
            assert_eq!(visuals(&video).filter, filter);
        }
    }
}
