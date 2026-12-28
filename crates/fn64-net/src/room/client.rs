//! The room supervisor: one thread that owns the relay connection and, during
//! a match, the runner process.

use super::invite::Invite;
use super::link::RoomLinkServer;
use super::message::{BootSave, Hex, MatchPlan, MemberId, MemberName, RomStatus, RoomMessage};
use super::runner::{RunnerEvent, RunnerPort, RunnerSpec};
use super::service::{Output, RoomCommand, RoomService, RunnerExit};
use super::view::{RoomStatus, RoomView};
use fn64_relay_local::{NetplayTransport, RelayEvent, RoomEntry, TransportError, WsRelayTransport};
use std::io;
use std::process::Child;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MATCH_WAKE: Duration = Duration::from_millis(1);
const LOBBY_WAKE: Duration = Duration::from_millis(10);
/// The relay cuts off members above 240 messages a second.
const FRAME_INTERVAL: Duration = Duration::from_millis(5);
const VIEW_INTERVAL: Duration = Duration::from_millis(30);
/// How long a runner may take to exit after its match ends.
const STOP_GRACE: Duration = Duration::from_secs(3);

pub enum RoomTarget {
    /// Host a new room. A `private` one opens only with its invite link.
    Create {
        private: bool,
    },
    Join(Invite),
}

pub struct RoomConfig {
    /// Used unless an invite names another relay.
    pub relay_url: String,
    pub target: RoomTarget,
    pub name: Option<MemberName>,
}

/// The app's side of running a match.
pub trait GameHost: Send {
    /// Host only: the save data everyone boots from.
    fn boot_saves(&mut self, rom_sha256: [u8; 32]) -> io::Result<Vec<BootSave>>;
    /// Start a runner with [`RunnerSpec::netplay_args`] and the spec's saves.
    fn launch(&mut self, spec: &RunnerSpec) -> io::Result<Child>;
    /// The runner has exited; its match folder can go.
    fn runner_exited(&mut self) {}
}

enum Request {
    Command(RoomCommand),
    RomStatus([u8; 32], RomStatus, Option<[u8; 32]>),
}

/// A room this app is in, or is trying to enter. Dropping it leaves the room
/// and stops any runner.
pub struct RoomClient {
    requests: Option<Sender<Request>>,
    view: Arc<Mutex<Arc<RoomView>>>,
    thread: Option<JoinHandle<()>>,
}

impl RoomClient {
    /// `changed` runs on the room's thread after each new view.
    pub fn open(
        config: RoomConfig,
        games: Box<dyn GameHost>,
        changed: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (requests, inbox) = channel();
        let view = Arc::new(Mutex::new(Arc::new(RoomView::default())));
        let latest = Arc::clone(&view);
        let publish = move |view: RoomView| {
            let mut latest = latest.lock().unwrap_or_else(PoisonError::into_inner);
            if **latest != view {
                *latest = Arc::new(view);
                drop(latest);
                changed();
            }
        };
        let thread = std::thread::Builder::new()
            .name("fn64-room".into())
            .spawn(move || run(config, games, &inbox, &publish))?;
        Ok(Self {
            requests: Some(requests),
            view,
            thread: Some(thread),
        })
    }

    pub fn view(&self) -> Arc<RoomView> {
        Arc::clone(&self.view.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn command(&self, command: RoomCommand) {
        self.request(Request::Command(command));
    }

    /// Report whether this app's library has the room's game (Dynamic lane).
    pub fn set_rom_status(&self, rom_sha256: [u8; 32], status: RomStatus) {
        self.set_rom_status_with_cold_aot(rom_sha256, status, None);
    }

    /// Report whether this app's library has the room's game and whether a
    /// host-independent cold Static AOT build is available for room negotiation.
    pub fn set_rom_status_with_cold_aot(
        &self,
        rom_sha256: [u8; 32],
        status: RomStatus,
        cold_aot: Option<[u8; 32]>,
    ) {
        self.request(Request::RomStatus(rom_sha256, status, cold_aot));
    }

    fn request(&self, request: Request) {
        // A closed room has nobody left to ask.
        if let Some(requests) = &self.requests {
            let _ = requests.send(request);
        }
    }
}

impl Drop for RoomClient {
    fn drop(&mut self) {
        self.requests = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    config: RoomConfig,
    games: Box<dyn GameHost>,
    inbox: &Receiver<Request>,
    publish: &dyn Fn(RoomView),
) {
    let (transport, invite) = match enter(&config) {
        Ok(entered) => entered,
        Err(error) => {
            return publish(RoomView {
                status: RoomStatus::Closed(refusal(&config.target, &error)),
                ..RoomView::default()
            });
        }
    };
    let service = RoomService::new(
        MemberId(transport.local_peer_id()),
        config.name,
        invite.code.clone(),
        invite.link(),
        Instant::now(),
    );
    let mut supervisor = Supervisor {
        transport,
        service,
        games,
        runner: None,
        next_frame: Instant::now(),
        view_due: Some(Instant::now()),
    };
    while !supervisor.service.is_closed() {
        supervisor.step(inbox, publish);
        std::thread::sleep(if supervisor.runner.is_some() {
            MATCH_WAKE
        } else {
            LOBBY_WAKE
        });
    }
    if let Some(runner) = &mut supervisor.runner {
        runner.finish(Instant::now());
    }
    let view = supervisor.service.view();
    drop(supervisor);
    publish(view);
}

fn enter(config: &RoomConfig) -> Result<(WsRelayTransport, Invite), TransportError> {
    match &config.target {
        RoomTarget::Create { private } => {
            let entry = RoomEntry::Create { private: *private };
            let transport = WsRelayTransport::connect(&config.relay_url, entry)?;
            let room = transport.credentials().ok_or(TransportError::NotAdmitted)?;
            let invite = Invite {
                code: room.code.clone(),
                join_key: room.join_key.clone(),
                relay_url: Some(config.relay_url.clone()),
            };
            Ok((transport, invite))
        }
        RoomTarget::Join(invite) => {
            let relay_url = invite.relay_url.as_ref().unwrap_or(&config.relay_url);
            let entry = RoomEntry::Join {
                code: &invite.code,
                join_key: invite.join_key.as_deref(),
            };
            let transport = WsRelayTransport::connect(relay_url, entry)?;
            let invite = Invite {
                relay_url: Some(relay_url.clone()),
                ..invite.clone()
            };
            Ok((transport, invite))
        }
    }
}

fn refusal(target: &RoomTarget, error: &TransportError) -> String {
    match error.refused_status() {
        Some(403) => match target {
            RoomTarget::Create { .. } => {
                "The relay rejected the room creation proof of work. Try again.".to_owned()
            }
            RoomTarget::Join(_) => "This room opens only with its invite link.".to_owned(),
        },
        Some(404) => "No room has that code. Check it with the host.".to_owned(),
        Some(409) => "The room is full.".to_owned(),
        Some(428) => "The relay requires proof of work to create a room.".to_owned(),
        Some(429) => match target {
            RoomTarget::Create { .. } => {
                "Too many rooms created recently. Try again in ten minutes.".to_owned()
            }
            RoomTarget::Join(_) => "Too many failed attempts. Try again in ten minutes.".to_owned(),
        },
        Some(503) => "The relay has no free rooms. Try again later.".to_owned(),
        _ => format!("Cannot reach the relay: {error}"),
    }
}

/// One runner process, from launch until it has exited.
struct Runner {
    port: RunnerPort,
    link: RoomLinkServer,
    child: Child,
    /// Set once its match is over; it is killed when this passes.
    stop_by: Option<Instant>,
}

impl Runner {
    fn stop(&mut self, now: Instant) {
        self.port.stop();
        self.stop_by.get_or_insert(now + STOP_GRACE);
    }

    /// Stop it and wait until it has exited.
    fn finish(&mut self, now: Instant) {
        self.stop(now);
        let deadline = self.stop_by.expect("just set");
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(LOBBY_WAKE);
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        // Both are no-ops for a runner that has already exited.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Supervisor {
    transport: WsRelayTransport,
    service: RoomService,
    games: Box<dyn GameHost>,
    runner: Option<Runner>,
    next_frame: Instant,
    /// When to publish a changed view.
    view_due: Option<Instant>,
}

impl Supervisor {
    fn step(&mut self, inbox: &Receiver<Request>, publish: &dyn Fn(RoomView)) {
        let now = Instant::now();
        self.receive_relay(now);
        self.receive_requests(inbox, now);
        self.pump_runner(now);
        self.service.tick(now);
        if now >= self.next_frame {
            self.service.flush_match_frame();
        }
        self.perform_outputs(now);
        if self.view_due.is_some_and(|due| now >= due) {
            self.view_due = None;
            let view = self.service.view();
            if let Some(runner) = &mut self.runner {
                runner.link.show(&view);
            }
            publish(view);
        }
    }

    fn mark_changed(&mut self, now: Instant) {
        self.view_due.get_or_insert(now + VIEW_INTERVAL);
    }

    fn receive_relay(&mut self, now: Instant) {
        loop {
            let event = match self.transport.try_event() {
                Ok(Some(event)) => event,
                Ok(None) => return,
                Err(_) => return self.service.close("Lost the connection to the relay."),
            };
            match event {
                RelayEvent::PeerJoined(id) => self.service.peer_joined(MemberId(id), now),
                RelayEvent::PeerLeft(id) => self.service.peer_left(MemberId(id), now),
                RelayEvent::Data { from, payload } => match RoomMessage::decode(&payload) {
                    Ok(message) => {
                        let is_frame = matches!(message, RoomMessage::Frame { .. });
                        self.service.receive(MemberId(from), message, now);
                        if is_frame {
                            continue;
                        }
                    }
                    Err(error) => eprintln!("[fn64-net] ignoring member {from}: {error}"),
                },
            }
            self.mark_changed(now);
        }
    }

    fn receive_requests(&mut self, inbox: &Receiver<Request>, now: Instant) {
        loop {
            match inbox.try_recv() {
                Ok(Request::Command(command)) => self.service.command(command, now),
                Ok(Request::RomStatus(rom_sha256, status, cold_aot)) => {
                    self.service
                        .set_rom_status_with_cold_aot(Hex(rom_sha256), status, cold_aot.map(Hex));
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    return self.service.close("You left the room.");
                }
            }
            self.mark_changed(now);
        }
    }

    fn pump_runner(&mut self, now: Instant) {
        let Some(runner) = &mut self.runner else {
            return;
        };
        let (commands, connected) = runner.link.poll();
        let mut changed = connected || !commands.is_empty();
        for command in commands {
            self.service.command(command, now);
        }
        if let Some(lockstep) = self.service.lockstep() {
            match runner.port.pump(lockstep, now) {
                None => {}
                Some(event) => {
                    changed = true;
                    match event {
                        RunnerEvent::Ready(config) => self.service.runner_ready(config, now),
                        RunnerEvent::Diverged { poll, odd } => self.service.diverged(poll, odd),
                        RunnerEvent::Ended(exit) => {
                            // Its last frame must precede the news.
                            self.service.flush_match_frame();
                            self.service.runner_exited(exit, now);
                            runner.stop(now);
                        }
                    }
                }
            }
        }
        let exited = match runner.child.try_wait() {
            Ok(None) => None,
            Ok(Some(status)) if status.success() => Some(RunnerExit::Closed),
            Ok(Some(_)) | Err(_) => Some(RunnerExit::Crashed),
        };
        if let Some(exit) = exited {
            if runner.stop_by.is_none() {
                self.service.flush_match_frame();
                self.service.runner_exited(exit, now);
            }
            self.runner = None;
            self.games.runner_exited();
            changed = true;
        } else if runner.stop_by.is_some_and(|deadline| now >= deadline) {
            let _ = runner.child.kill();
        }
        if changed {
            self.mark_changed(now);
        }
    }

    fn perform_outputs(&mut self, now: Instant) {
        // Performing one output can produce more.
        loop {
            let outputs = self.service.take_outputs();
            if outputs.is_empty() {
                return;
            }
            for output in outputs {
                self.perform(output, now);
            }
        }
    }

    fn perform(&mut self, output: Output, now: Instant) {
        match output {
            Output::Send { to, message } => {
                if matches!(message, RoomMessage::Frame { .. }) {
                    let copies = self.service.match_frame_copies() as u32;
                    self.next_frame = now + FRAME_INTERVAL * copies;
                }
                self.transmit(Some(to), &message);
            }
            Output::Announce(message) => self.transmit(None, &RoomMessage::Control(message)),
            Output::ReadSaves => self.propose(now),
            Output::LaunchRunner { plan, saves } => {
                if let Err(error) = self.launch(plan, saves) {
                    self.service
                        .note(format!("Your game did not start: {error}"));
                    self.service.runner_exited(RunnerExit::Crashed, now);
                }
                self.mark_changed(now);
            }
            Output::StartRunner => {
                let started = self.runner.as_mut().map(|runner| runner.port.start(now));
                if !matches!(started, Some(Ok(()))) {
                    self.service.runner_exited(RunnerExit::Crashed, now);
                }
            }
            Output::StopRunner => {
                if let Some(runner) = &mut self.runner {
                    runner.stop(now);
                }
            }
        }
    }

    fn transmit(&mut self, to: Option<MemberId>, message: &RoomMessage) {
        let sent = self.transport.send_to(to.map(|id| id.0), &message.encode());
        if sent.is_err() || self.transport.is_closed() {
            self.service.close("Lost the connection to the relay.");
        }
    }

    fn propose(&mut self, now: Instant) {
        let Some(game) = self.service.roster().game.clone() else {
            return;
        };
        let mut id = [0; 16];
        let prepared = getrandom::fill(&mut id)
            .map_err(|error| io::Error::other(error.to_string()))
            .and_then(|()| self.games.boot_saves(game.rom_sha256.0));
        match prepared {
            Ok(saves) => self.service.propose_match(Hex(id), saves, now),
            Err(error) => self
                .service
                .note(format!("Cannot read your save for this game: {error}")),
        }
        self.mark_changed(now);
    }

    fn launch(&mut self, plan: MatchPlan, saves: Vec<BootSave>) -> io::Result<()> {
        // The previous match's runner must be gone before its folder is reused.
        if self.runner.take().is_some() {
            self.games.runner_exited();
        }
        let port = RunnerPort::bind(&plan)?;
        let link = RoomLinkServer::bind(&plan.id)?;
        let spec = RunnerSpec {
            plan,
            me: self.service.me(),
            saves,
            peer: port.local_addr()?,
            room_link: link.local_addr()?,
        };
        let child = self.games.launch(&spec)?;
        self.runner = Some(Runner {
            port,
            link,
            child,
            stop_by: None,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_relay_local::{LocalRelayServer, RelayConfig};

    struct NoopHost;

    impl GameHost for NoopHost {
        fn boot_saves(&mut self, _rom_sha256: [u8; 32]) -> io::Result<Vec<BootSave>> {
            Ok(Vec::new())
        }

        fn launch(&mut self, _spec: &RunnerSpec) -> io::Result<Child> {
            Err(io::Error::other("unused in lobby test"))
        }
    }

    fn wait_status(client: &RoomClient, pred: impl Fn(&RoomStatus) -> bool) -> Arc<RoomView> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let view = client.view();
            if pred(&view.status) {
                return view;
            }
            assert!(Instant::now() < deadline, "timed out waiting for room status; last={:?}", view.status);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn room_client_auto_solves_create_pow_and_surfaces_create_rate_limit() {
        let relay = LocalRelayServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            RelayConfig {
                create_pow_bits: 16,
                max_creates_per_window: 1,
                ..RelayConfig::default()
            },
        )
        .unwrap();

        let host = RoomClient::open(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Create { private: true },
                name: None,
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let lobby = wait_status(&host, |s| matches!(s, RoomStatus::Open));
        assert_eq!(lobby.code.len(), 6);

        let second = RoomClient::open(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Create { private: false },
                name: None,
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let closed = wait_status(&second, |s| matches!(s, RoomStatus::Closed(_)));
        assert!(
            matches!(&closed.status, RoomStatus::Closed(msg) if msg.contains("Too many rooms created")),
            "unexpected status: {:?}",
            closed.status
        );
    }
}
