//! The room supervisor: one thread that owns the relay connection and, during
//! a match, the runner process.

use super::crypto::{CryptoError, CryptoEvent, RoomCipher};
use super::invite::Invite;
use super::link::RoomLinkServer;
use super::lobby::{
    unlist_public_room, upsert_public_room, PublicListingMeta, LOBBY_HEARTBEAT_INTERVAL,
};
use super::message::{
    BootSave, ControlMessage, Hex, MatchPlan, MemberId, MemberName, RomStatus, RoomMessage,
    ROOM_PROTOCOL_VERSION,
};
use super::runner::{RunnerEvent, RunnerPort, RunnerSpec};
use super::service::{Output, RoomCommand, RoomService, RunnerExit, SendWindow};
use super::view::{MatchPhase, RoomStatus, RoomView};
use super::voice::{
    NoopVoiceHost, RelayRateBudget, VoiceCommand, VoiceHost, VoiceMode, VoiceView,
};
use crate::fingerprint::SIMULATION_PROTOCOL_VERSION;
use fn64_relay_local::{
    LobbyUpsertPayload, NetplayTransport, RelayEvent, RemovalReason, RoomEntry, TransportError,
    WsRelayTransport,
};
use std::collections::VecDeque;
use std::io;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MATCH_WAKE: Duration = Duration::from_millis(1);
const VOICE_WAKE: Duration = Duration::from_millis(5);
const LOBBY_WAKE: Duration = Duration::from_millis(10);
/// The relay cuts off members above 240 messages a second.
const FRAME_INTERVAL: Duration = Duration::from_millis(5);
/// Leave room for immediate key changes and match control even at maximum frame cadence.
const FRAME_BUDGET_PER_SEC: usize = 200;
const REPLIES_PER_SEC: usize = 24;
const ROSTERS_PER_SEC: usize = 12;
const VIEW_INTERVAL: Duration = Duration::from_millis(30);
/// How long a runner may take to exit after its match ends.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// Backoff before retrying a failed public-lobby upsert so transient relay errors
/// do not hammer the directory on every supervisor tick.
const LOBBY_RETRY_BACKOFF: Duration = Duration::from_secs(5);
/// Maximum outbound messages queued on a guest while awaiting the X25519 key grant.
const MAX_PENDING_OUTBOUND: usize = 64;
/// Maximum future-epoch frames buffered on a guest while a host KeyRekey is in flight.
const MAX_PENDING_FUTURE: usize = 64;

pub enum RoomTarget {
    /// Host a new room. A `private` one opens only with its invite link.
    /// Hosts default to unlisted (`public_listing: None`); when `private` is
    /// `false` and `public_listing` is `Some(...)`, the host automatically
    /// lists, heartbeats, updates, and unlists this room in the relay's
    /// hash-only `LOBBY` directory.
    Create {
        private: bool,
        public_listing: Option<PublicListingMeta>,
    },
    Join(Invite),
    /// Fetch the authoritative roster before asking for membership.
    Preview(Invite),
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
    PublicListing(Option<PublicListingMeta>),
}

/// A room this app is in, or is trying to enter. Dropping it leaves the room
/// and stops any runner.
pub struct RoomClient {
    requests: Option<Sender<Request>>,
    view: Arc<Mutex<Arc<RoomView>>>,
    thread: Option<JoinHandle<()>>,
}

/// Alias for [`RoomClient`] used by UI room-supervisor hooks.
pub type RoomSupervisor = RoomClient;

impl RoomClient {
    /// `changed` runs on the room's thread after each new view.
    pub fn open(
        config: RoomConfig,
        games: Box<dyn GameHost>,
        changed: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::open_with_voice(config, games, Box::new(NoopVoiceHost::default()), changed)
    }

    /// Open a room with a custom [`VoiceHost`] for built-in room voice chat.
    pub fn open_with_voice(
        config: RoomConfig,
        games: Box<dyn GameHost>,
        voice: Box<dyn VoiceHost>,
        changed: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let mut id_bytes = [0u8; 16];
        getrandom::fill(&mut id_bytes).map_err(|e| io::Error::other(e.to_string()))?;
        let client_id = crate::hex(&id_bytes);
        Self::open_inner(config, Some(client_id), games, voice, changed)
    }

    /// Same as [`Self::open`], supplying an explicit `X-Fn64-Client-Id` identity token.
    pub fn open_with_client_id(
        config: RoomConfig,
        client_id: Option<String>,
        games: Box<dyn GameHost>,
        changed: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::open_inner(config, client_id, games, Box::new(NoopVoiceHost::default()), changed)
    }

    fn open_inner(
        config: RoomConfig,
        client_id: Option<String>,
        games: Box<dyn GameHost>,
        voice: Box<dyn VoiceHost>,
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
            .spawn(move || run(config, client_id, games, voice, &inbox, &publish))?;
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

    /// Host-only: opt in or out of listing a public room in the relay's
    /// hash-only `LOBBY` directory. Ignored for guests and private rooms.
    pub fn set_public_listing(&self, meta: Option<PublicListingMeta>) {
        self.request(Request::PublicListing(meta));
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
    client_id: Option<String>,
    games: Box<dyn GameHost>,
    mut voice: Box<dyn VoiceHost>,
    inbox: &Receiver<Request>,
    publish: &dyn Fn(RoomView),
) {
    let (mut transport, invite) = match enter(&config, client_id.as_deref()) {
        Ok(entered) => entered,
        Err(error) => {
            return publish(RoomView {
                status: RoomStatus::Closed(refusal(&config.target, &error)),
                ..RoomView::default()
            });
        }
    };
    let me = MemberId(transport.local_peer_id());
    let cipher = if me == MemberId::HOST {
        match RoomCipher::new_host(
            invite.code.clone(),
            invite.join_key.clone(),
            invite.e2ee_secret,
        ) {
            Ok(cipher) => cipher,
            Err(error) => {
                return publish(RoomView {
                    status: RoomStatus::Closed(format!("Room encryption setup failed: {error}")),
                    ..RoomView::default()
                });
            }
        }
    } else {
        match RoomCipher::new_guest(
            me,
            invite.code.clone(),
            invite.join_key.clone(),
            invite.e2ee_secret,
        ) {
            Ok((cipher, hello)) => {
                if let Err(reason) = send_packet(&mut transport, Some(MemberId::HOST), &hello) {
                    return publish(RoomView {
                        status: RoomStatus::Closed(reason.to_owned()),
                        ..RoomView::default()
                    });
                }
                cipher
            }
            Err(error) => {
                return publish(RoomView {
                    status: RoomStatus::Closed(format!("Room encryption setup failed: {error}")),
                    ..RoomView::default()
                });
            }
        }
    };
    let public_lobby = match &config.target {
        RoomTarget::Create {
            private: false,
            public_listing,
        } if me == MemberId::HOST => transport.host_secret().map(|secret| {
            PublicLobbySync::spawn(
                config.relay_url.clone(),
                invite.code.clone(),
                secret.to_owned(),
                public_listing.clone(),
            )
        }),
        _ => None,
    };
    let now = Instant::now();
    let service = RoomService::with_preflight(
        me,
        config.name,
        invite.code.clone(),
        invite.link(),
        now,
        matches!(config.target, RoomTarget::Preview(_)),
    );
    let voice_view = voice.snapshot();
    let mut supervisor = Supervisor {
        transport,
        cipher,
        pending_outbound: VecDeque::new(),
        pending_future: VecDeque::new(),
        service,
        games,
        voice,
        voice_view,
        rate_budget: OutboundBudget::default(),
        packet_logs: SendWindow::default(),
        roster_due: false,
        runner: None,
        public_lobby,
        last_published_listed: false,
        next_frame: now,
        next_voice_snapshot: now,
        view_due: Some(now),
    };
    while !supervisor.service.is_closed() {
        supervisor.step(inbox, publish);
        std::thread::sleep(if supervisor.runner.is_some() {
            MATCH_WAKE
        } else if supervisor.voice_active() {
            VOICE_WAKE
        } else {
            LOBBY_WAKE
        });
    }
    if let Some(runner) = &mut supervisor.runner {
        runner.finish(Instant::now());
    }
    if let Some(lobby) = supervisor.public_lobby.take() {
        lobby.shutdown();
    }
    let mut view = supervisor.current_view();
    view.public_listed = false;
    drop(supervisor);
    publish(view);
}

fn enter(
    config: &RoomConfig,
    client_id: Option<&str>,
) -> Result<(WsRelayTransport, Invite), TransportError> {
    match &config.target {
        RoomTarget::Create { private, .. } => {
            let entry = RoomEntry::Create { private: *private };
            let transport =
                WsRelayTransport::connect_with_client_id(&config.relay_url, entry, client_id)?;
            let room = transport.credentials().ok_or(TransportError::NotAdmitted)?;
            let e2ee_secret = if *private {
                let mut secret = [0u8; 32];
                getrandom::fill(&mut secret)
                    .map_err(|e| TransportError::Io(io::Error::other(e.to_string())))?;
                Some(secret)
            } else {
                None
            };
            let invite = Invite {
                code: room.code.clone(),
                join_key: room.join_key.clone(),
                relay_url: Some(config.relay_url.clone()),
                e2ee_secret,
            };
            Ok((transport, invite))
        }
        RoomTarget::Join(invite) | RoomTarget::Preview(invite) => {
            let relay_url = invite.relay_url.as_ref().unwrap_or(&config.relay_url);
            let entry = RoomEntry::Join {
                code: &invite.code,
                join_key: invite.join_key.as_deref(),
            };
            let transport =
                WsRelayTransport::connect_with_client_id(relay_url, entry, client_id)?;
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
            RoomTarget::Join(_) | RoomTarget::Preview(_) => {
                if error
                    .refused_body()
                    .is_some_and(|body| body.contains("banned_from_room"))
                {
                    "You are banned from this room (banned_from_room).".to_owned()
                } else {
                    "This room opens only with its invite link.".to_owned()
                }
            }
        },
        Some(404) => "No room has that code. Check it with the host.".to_owned(),
        Some(409) => "The room is full.".to_owned(),
        Some(428) => "The relay requires proof of work to create a room.".to_owned(),
        Some(429) => match target {
            RoomTarget::Create { .. } => {
                "Too many rooms created recently. Try again in ten minutes.".to_owned()
            }
            RoomTarget::Join(_) | RoomTarget::Preview(_) => {
                "Too many failed attempts. Try again in ten minutes.".to_owned()
            }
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

enum LobbySyncCmd {
    Upsert(LobbyUpsertPayload),
    Unlist,
}

/// Off-thread public lobby heartbeat/update/unlist worker so HTTP I/O never
/// stalls the room supervisor or active lockstep frame delivery.
struct PublicLobbySync {
    meta: Option<PublicListingMeta>,
    tx: Option<Sender<LobbySyncCmd>>,
    listed: Arc<AtomicBool>,
    retry_after: Arc<Mutex<Option<Instant>>>,
    last_sent: Option<LobbyUpsertPayload>,
    /// True once an `Unlist` has been queued without an intervening `Upsert`,
    /// preventing repeated channel sends while an earlier request is in flight.
    unlist_dispatched: bool,
    next_heartbeat: Instant,
    _thread: Option<JoinHandle<()>>,
}

impl PublicLobbySync {
    fn spawn(
        relay_url: String,
        room_code: String,
        host_secret: String,
        meta: Option<PublicListingMeta>,
    ) -> Self {
        let (tx, rx) = channel::<LobbySyncCmd>();
        let listed = Arc::new(AtomicBool::new(false));
        let retry_after = Arc::new(Mutex::new(None));
        let listed_bg = Arc::clone(&listed);
        let retry_bg = Arc::clone(&retry_after);
        let thread = std::thread::Builder::new()
            .name("fn64-lobby-sync".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    // Coalesce bursty updates: execute only the most recent command.
                    let mut latest = cmd;
                    while let Ok(newer) = rx.try_recv() {
                        latest = newer;
                    }
                    match latest {
                        LobbySyncCmd::Upsert(payload) => {
                            match upsert_public_room(&relay_url, &room_code, &host_secret, &payload)
                            {
                                Ok(_) => {
                                    listed_bg.store(true, Ordering::Release);
                                    *retry_bg.lock().unwrap_or_else(PoisonError::into_inner) = None;
                                }
                                Err(_) => {
                                    *retry_bg.lock().unwrap_or_else(PoisonError::into_inner) =
                                        Some(Instant::now() + LOBBY_RETRY_BACKOFF);
                                }
                            }
                        }
                        LobbySyncCmd::Unlist => {
                            if listed_bg.swap(false, Ordering::AcqRel) {
                                let _ = unlist_public_room(&relay_url, &room_code, &host_secret);
                            }
                            *retry_bg.lock().unwrap_or_else(PoisonError::into_inner) = None;
                        }
                    }
                }
            })
            .ok();
        Self {
            meta,
            tx: Some(tx),
            listed,
            retry_after,
            last_sent: None,
            unlist_dispatched: false,
            next_heartbeat: Instant::now(),
            _thread: thread,
        }
    }

    fn is_listed(&self) -> bool {
        self.listed.load(Ordering::Acquire)
    }

    fn sync(&mut self, desired: Option<LobbyUpsertPayload>, now: Instant) {
        let Some(tx) = &self.tx else {
            return;
        };
        match desired {
            Some(payload) => {
                let in_backoff = self
                    .retry_after
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_some_and(|until| now < until);
                if in_backoff {
                    return;
                }
                let changed = self.last_sent.as_ref() != Some(&payload);
                let heartbeat_due = now >= self.next_heartbeat;
                if (changed || heartbeat_due)
                    && tx.send(LobbySyncCmd::Upsert(payload.clone())).is_ok()
                {
                    self.last_sent = Some(payload);
                    self.unlist_dispatched = false;
                    self.next_heartbeat = now + LOBBY_HEARTBEAT_INTERVAL;
                }
            }
            None => {
                let had_sent = self.last_sent.take().is_some();
                if (had_sent || self.is_listed()) && !self.unlist_dispatched {
                    let _ = tx.send(LobbySyncCmd::Unlist);
                    self.unlist_dispatched = true;
                }
            }
        }
    }

    /// Signal unlist non-blockingly and detach the worker thread so dropping
    /// `RoomClient` never stalls on an 8-second remote HTTP `DELETE` timeout
    /// (`RelayRoom` also auto-unlists immediately when the host socket closes).
    fn shutdown(mut self) {
        if let Some(tx) = self.tx.take() {
            let had_sent = self.last_sent.take().is_some();
            if (had_sent || self.is_listed()) && !self.unlist_dispatched {
                let _ = tx.send(LobbySyncCmd::Unlist);
                self.unlist_dispatched = true;
            }
            drop(tx);
        }
        // Intentionally drop `_thread` without joining so UI/room teardown is non-blocking.
    }
}

#[derive(Default)]
struct OutboundBudget {
    voice: RelayRateBudget,
    sent: SendWindow,
    replies: SendWindow,
    rosters: SendWindow,
}

impl OutboundBudget {
    fn record_priority_send(&mut self, now: Instant) {
        self.sent.record(now);
        self.voice.record_priority_send(now);
    }

    fn try_admit_voice(&mut self, now: Instant) -> bool {
        if !self.voice.try_admit_voice(now) {
            return false;
        }
        self.sent.record(now);
        true
    }

    fn try_admit_reply(&mut self, now: Instant) -> bool {
        if self.sent.count(now) >= FRAME_BUDGET_PER_SEC
            || !self.replies.try_admit(now, REPLIES_PER_SEC)
        {
            return false;
        }
        self.record_priority_send(now);
        true
    }

    fn can_send_frame(&mut self, now: Instant, copies: usize) -> bool {
        self.sent.count(now) + copies <= FRAME_BUDGET_PER_SEC
    }

    fn can_send_roster(&mut self, now: Instant) -> bool {
        self.sent.count(now) < FRAME_BUDGET_PER_SEC && self.rosters.count(now) < ROSTERS_PER_SEC
    }
}

struct Supervisor {
    transport: WsRelayTransport,
    cipher: RoomCipher,
    pending_outbound: VecDeque<(Option<MemberId>, Vec<u8>)>,
    pending_future: VecDeque<(MemberId, Vec<u8>)>,
    service: RoomService,
    games: Box<dyn GameHost>,
    voice: Box<dyn VoiceHost>,
    voice_view: VoiceView,
    rate_budget: OutboundBudget,
    packet_logs: SendWindow,
    roster_due: bool,
    runner: Option<Runner>,
    public_lobby: Option<PublicLobbySync>,
    last_published_listed: bool,
    next_frame: Instant,
    next_voice_snapshot: Instant,
    /// When to publish a changed view.
    view_due: Option<Instant>,
}

fn accepts_voice(service: &RoomService, from: MemberId) -> bool {
    service.roster().member(from).is_some_and(|member| !member.chat_muted)
}

fn removal_message(reason: RemovalReason) -> &'static str {
    match reason {
        RemovalReason::KickedByHost => "You were kicked by the host (kicked_by_host).",
        RemovalReason::BannedFromRoom => "You were banned from this room (banned_from_room).",
    }
}

fn send_packet(
    transport: &mut WsRelayTransport,
    to: Option<MemberId>,
    bytes: &[u8],
) -> Result<(), &'static str> {
    let sent = transport.send_to(to.map(|id| id.0), bytes);
    if transport.is_closed() {
        // The reader can queue Removed and close between the supervisor's
        // last poll and this send. Preserve the reason before ending the room.
        while let Ok(Some(event)) = transport.try_event() {
            if let RelayEvent::Removed(reason) = event {
                return Err(removal_message(reason));
            }
        }
    } else if sent.is_ok() {
        return Ok(());
    }
    Err("Lost the connection to the relay.")
}

impl Supervisor {
    fn voice_active(&self) -> bool {
        !matches!(self.voice_view.mode, VoiceMode::Muted)
            || self.voice_view.local_speaking
            || self.voice_view.peers.values().any(|peer| peer.speaking)
    }

    fn current_view(&self) -> RoomView {
        let mut view = self.service.view();
        view.public_listed = self.public_lobby.as_ref().is_some_and(PublicLobbySync::is_listed);
        view.voice = self.voice_view.clone();
        view
    }

    fn release_runner_ptt(&mut self, now: Instant) {
        self.voice.apply_command(VoiceCommand::SetPushToTalk(false));
        self.voice_view = self.voice.snapshot();
        self.next_voice_snapshot = now + VIEW_INTERVAL;
    }

    fn apply_command(&mut self, command: RoomCommand, now: Instant) {
        match command {
            RoomCommand::Voice(VoiceCommand::RefreshInputDevices) if self.runner.is_some() => {
                // Never run host device enumeration while a match runner is active.
            }
            RoomCommand::Voice(voice_cmd) => {
                self.voice.apply_command(voice_cmd);
                self.voice_view = self.voice.snapshot();
                self.next_voice_snapshot = now + VIEW_INTERVAL;
            }
            other => self.service.command(other, now),
        }
    }

    fn step(&mut self, inbox: &Receiver<Request>, publish: &dyn Fn(RoomView)) {
        let now = Instant::now();
        self.cipher.expire_previous(now);
        self.receive_relay(now);
        self.receive_requests(inbox, now);
        self.pump_runner(now);
        if self.service.tick(now) {
            self.mark_changed(now);
        }
        self.perform_outputs(now);
        if let Some((from, result)) = self.cipher.poll_pending_hello(now) {
            match result {
                Ok(packets) => self.send_handshakes(packets, now),
                Err(error) => self.log_packet_error(from, error, now),
            }
        }
        if self.roster_due && self.rate_budget.can_send_roster(now) {
            self.transmit(
                None,
                &RoomMessage::Control(ControlMessage::Roster {
                    roster: self.service.roster().clone(),
                }),
                now,
            );
        }
        // Leave unsent inputs in lockstep until there is room for every copy.
        if now >= self.next_frame
            && self
                .rate_budget
                .can_send_frame(now, self.service.match_frame_copies())
        {
            self.service.flush_match_frame();
            self.perform_outputs(now);
        }
        self.sync_public_lobby(now);
        self.pump_voice(now);
        if self.view_due.is_some_and(|due| now >= due) {
            self.view_due = None;
            let view = self.current_view();
            self.last_published_listed = view.public_listed;
            let link_dropped = self
                .runner
                .as_mut()
                .is_some_and(|runner| runner.link.show(&view));
            if link_dropped {
                self.release_runner_ptt(now);
                let updated = self.current_view();
                publish(updated);
            } else {
                publish(view);
            }
        }
    }

    fn sync_public_lobby(&mut self, now: Instant) {
        let Some(lobby) = self.public_lobby.as_mut() else {
            return;
        };
        let desired = if self.service.is_closed() {
            None
        } else {
            lobby.meta.as_ref().and_then(|meta| {
                let roster = self.service.roster();
                let rom_sha = roster
                    .game
                    .as_ref()
                    .map(|g| g.rom_sha256.0)
                    .or(meta.rom_sha256)?;
                let seats_max = meta.seats_max.clamp(2, 4);
                let seats_filled = roster
                    .members
                    .iter()
                    .filter(|m| m.seat.is_some())
                    .count()
                    .clamp(1, usize::from(seats_max)) as u8;
                let host_member = roster.member(MemberId::HOST);
                let host_name = host_member
                    .map(|m| m.name.as_str().to_owned())
                    .unwrap_or_else(|| "Host".to_owned());
                let cold_aot_ready = match host_member {
                    Some(member) if roster.game.is_some() => member.cold_aot.is_some(),
                    _ => meta.cold_aot_ready,
                };
                Some(LobbyUpsertPayload {
                    rom_sha256: crate::hex(&rom_sha),
                    protocol_version: SIMULATION_PROTOCOL_VERSION,
                    room_protocol_version: ROOM_PROTOCOL_VERSION,
                    region: meta.region.clone(),
                    seats_filled,
                    seats_max,
                    cold_aot_ready,
                    voice_enabled: meta.voice_enabled,
                    cheats_enabled: roster.cheats.synced().is_some(),
                    in_match: self.service.phase() != MatchPhase::Lobby,
                    host_name,
                })
            })
        };
        lobby.sync(desired, now);
        if lobby.is_listed() != self.last_published_listed {
            self.mark_changed(now);
        }
    }

    fn pump_voice(&mut self, now: Instant) {
        if self.service.is_closed() {
            return;
        }
        for frame in self.voice.poll_outbound(now, 4) {
            if !frame.is_valid() {
                continue;
            }
            if !self.rate_budget.try_admit_voice(now) {
                continue;
            }
            let encoded = RoomMessage::Voice(frame).encode();
            if self.cipher.is_established() {
                self.send_encrypted(None, &encoded, now);
                if self.service.is_closed() {
                    return;
                }
            }
        }
        if now >= self.next_voice_snapshot {
            self.next_voice_snapshot = now + VIEW_INTERVAL;
            let next = self.voice.snapshot();
            if next != self.voice_view {
                self.voice_view = next;
                self.mark_changed(now);
            }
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
                RelayEvent::PeerLeft(id) => {
                    self.voice.peer_left(MemberId(id));
                    let was_member = self.cipher.drop_peer(MemberId(id));
                    if self.service.is_host() && was_member {
                        self.rotate_after_departure(now);
                    }
                    self.service.peer_left(MemberId(id), now);
                }
                RelayEvent::Removed(reason) => self.service.close(removal_message(reason)),
                RelayEvent::Data { from, payload } => {
                    if !self.handle_cipher_payload(MemberId(from), &payload, now) {
                        continue;
                    }
                }
            }
            self.mark_changed(now);
        }
    }

    /// Returns `true` when the view should be marked changed.
    fn handle_cipher_payload(&mut self, from: MemberId, payload: &[u8], now: Instant) -> bool {
        match self.cipher.receive(from, payload, now) {
            Ok(CryptoEvent::SendHandshakes(packets)) => {
                self.send_handshakes(packets, now);
                self.service.is_closed()
            }
            Ok(CryptoEvent::KeyEstablished) => {
                self.flush_pending_outbound(now);
                self.flush_pending_future(now);
                false
            }
            Ok(CryptoEvent::Rekeyed { .. }) => {
                self.flush_pending_future(now);
                false
            }
            Ok(CryptoEvent::VersionMismatch { protocol }) => {
                self.service.close(&format!(
                    "The host runs another version of fn64 (room protocol {protocol}, \
                     yours is {ROOM_PROTOCOL_VERSION})."
                ));
                true
            }
            Ok(CryptoEvent::Plaintext(plain)) => match RoomMessage::decode(&plain) {
                Ok(RoomMessage::Voice(frame)) => {
                    if accepts_voice(&self.service, from) {
                        self.voice.receive_frame(from, frame);
                    } else if self.service.roster().member(from).is_some() {
                        // A mute can span more than half the u16 sequence space.
                        self.voice.reset_peer_jitter(from);
                    }
                    false
                }
                Ok(message) => {
                    let is_frame = matches!(message, RoomMessage::Frame { .. });
                    self.service.receive(from, message, now);
                    !is_frame
                }
                Err(error) => {
                    self.log_packet_error(from, error, now);
                    false
                }
            },
            Err(CryptoError::FutureEpoch(_)) => {
                if self.pending_future.len() == MAX_PENDING_FUTURE {
                    self.pending_future.pop_front();
                }
                self.pending_future.push_back((from, payload.to_vec()));
                false
            }
            Err(error) => {
                self.log_packet_error(from, error, now);
                false
            }
        }
    }

    fn log_packet_error(&mut self, from: MemberId, error: impl std::fmt::Display, now: Instant) {
        if self.packet_logs.try_admit(now, 1) {
            eprintln!("[fn64-net] ignoring packet from member {}: {error}", from.0);
        }
    }

    fn flush_pending_outbound(&mut self, now: Instant) {
        while let Some((to, plain)) = self.pending_outbound.pop_front() {
            self.transmit_bytes(to, &plain, now);
            if self.service.is_closed() {
                break;
            }
        }
    }

    fn flush_pending_future(&mut self, now: Instant) {
        let queued = std::mem::take(&mut self.pending_future);
        for (from, payload) in queued {
            if self.handle_cipher_payload(from, &payload, now) {
                self.mark_changed(now);
            }
            if self.service.is_closed() {
                break;
            }
        }
    }

    fn receive_requests(&mut self, inbox: &Receiver<Request>, now: Instant) {
        loop {
            match inbox.try_recv() {
                Ok(Request::Command(command)) => self.apply_command(command, now),
                Ok(Request::RomStatus(rom_sha256, status, cold_aot)) => {
                    self.service
                        .set_rom_status_with_cold_aot(Hex(rom_sha256), status, cold_aot.map(Hex));
                }
                Ok(Request::PublicListing(meta)) => {
                    if let Some(lobby) = &mut self.public_lobby {
                        lobby.meta = meta;
                    }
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
        let poll = runner.link.poll();
        let mut changed = poll.connected || poll.disconnected || !poll.commands.is_empty();
        for command in poll.commands {
            self.apply_command(command, now);
        }
        if poll.disconnected {
            self.release_runner_ptt(now);
        }
        let Some(runner) = &mut self.runner else {
            return;
        };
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
            self.release_runner_ptt(now);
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
                self.transmit(Some(to), &message, now);
            }
            Output::Announce(message) => self.transmit(None, &RoomMessage::Control(message), now),
            Output::KickPeer { member } => {
                self.rate_budget.record_priority_send(now);
                if self.transport.kick_peer(member.0).is_err() || self.transport.is_closed() {
                    self.service.close("Lost the connection to the relay.");
                    return;
                }
                self.voice.peer_left(member);
                if self.cipher.drop_peer(member) {
                    self.rotate_after_departure(now);
                }
            }
            Output::BanPeer { member } => {
                self.rate_budget.record_priority_send(now);
                if self.transport.ban_peer(member.0).is_err() || self.transport.is_closed() {
                    self.service.close("Lost the connection to the relay.");
                    return;
                }
                self.voice.peer_left(member);
                if self.cipher.drop_peer(member) {
                    self.rotate_after_departure(now);
                }
            }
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

    fn rotate_after_departure(&mut self, now: Instant) {
        if let Ok(rekeys) = self.cipher.rotate_room_key(now) {
            self.send_handshakes(rekeys, now);
        }
    }

    fn send_handshakes(&mut self, packets: Vec<(MemberId, Vec<u8>)>, now: Instant) {
        for (to, bytes) in packets {
            self.rate_budget.record_priority_send(now);
            if let Err(reason) = send_packet(&mut self.transport, Some(to), &bytes) {
                self.service.close(reason);
                return;
            }
        }
    }

    fn transmit(&mut self, to: Option<MemberId>, message: &RoomMessage, now: Instant) {
        match message {
            RoomMessage::Control(
                ControlMessage::Ping { .. }
                | ControlMessage::Pong { .. }
                | ControlMessage::LinkReport { .. }
                | ControlMessage::WrongVersion { .. },
            ) => {
                if self.cipher.is_established() && self.rate_budget.try_admit_reply(now) {
                    self.send_encrypted(to, &message.encode(), now);
                }
                return;
            }
            RoomMessage::Control(ControlMessage::Roster { .. }) => {
                // Repeated name/seat changes need only the latest authoritative snapshot.
                self.roster_due = !self.rate_budget.can_send_roster(now);
                if self.roster_due {
                    return;
                }
                self.rate_budget.rosters.record(now);
            }
            _ => {}
        }
        let plain = message.encode();
        self.transmit_bytes(to, &plain, now);
    }

    fn transmit_bytes(&mut self, to: Option<MemberId>, plain: &[u8], now: Instant) {
        if !self.cipher.is_established() {
            if self.pending_outbound.len() < MAX_PENDING_OUTBOUND {
                self.pending_outbound.push_back((to, plain.to_vec()));
            }
            return;
        }
        self.rate_budget.record_priority_send(now);
        self.send_encrypted(to, plain, now);
    }

    fn send_encrypted(&mut self, to: Option<MemberId>, plain: &[u8], now: Instant) {
        let Ok(sealed) = self.cipher.seal(plain, now) else {
            self.service.close("Room encryption failed.");
            return;
        };
        if let Err(reason) = send_packet(&mut self.transport, to, &sealed) {
            self.service.close(reason);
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
            self.release_runner_ptt(Instant::now());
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
    fn send_after_reader_closes_preserves_queued_removal() {
        let relay = LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default())
            .unwrap();
        let url = relay.ws_base_url();
        let mut host =
            WsRelayTransport::connect(&url, RoomEntry::Create { private: false }).unwrap();
        let mut guest = WsRelayTransport::connect(
            &url,
            RoomEntry::Join {
                code: &host.credentials().unwrap().code,
                join_key: None,
            },
        )
        .unwrap();
        host.kick_peer(guest.local_peer_id()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !guest.is_closed() {
            assert!(Instant::now() < deadline, "relay reader did not finish");
            std::thread::yield_now();
        }
        assert_eq!(
            send_packet(&mut guest, None, b"pending"),
            Err("You were kicked by the host (kicked_by_host).")
        );
    }

    #[test]
    fn control_replies_share_the_voice_and_frame_budget() {
        let mut budget = OutboundBudget::default();
        let now = Instant::now();
        for _ in 0..141 {
            budget.record_priority_send(now);
        }
        for _ in 0..49 {
            assert!(budget.try_admit_voice(now));
        }
        assert_eq!(budget.sent.count(now), 190);
        assert!(!budget.try_admit_voice(now));
        for sent in 190..200 {
            assert!(budget.can_send_frame(now, 200 - sent));
            assert!(!budget.can_send_frame(now, 201 - sent));
            assert!(budget.try_admit_reply(now));
        }
        assert_eq!(budget.sent.count(now), 200);
        assert!(!budget.try_admit_reply(now));
        let next = now + Duration::from_secs(1);
        assert!(budget.can_send_frame(next, 3));
        let admitted = (0..250).filter(|_| budget.try_admit_reply(next)).count();
        assert_eq!(admitted, 24);
        assert!(budget.try_admit_voice(next));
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
                target: RoomTarget::Create {
                    private: true,
                    public_listing: None,
                },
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
                target: RoomTarget::Create {
                    private: false,
                    public_listing: None,
                },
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

    fn wait_view(client: &RoomClient, label: &str, pred: impl Fn(&RoomView) -> bool) -> Arc<RoomView> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let view = client.view();
            if pred(&view) {
                return view;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {label}; last={view:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn host_mute_filters_voice_only_for_the_muted_member() {
        use super::super::message::ControlMessage;

        let now = Instant::now();
        let mut room = RoomService::new(MemberId::HOST, None, String::new(), String::new(), now);
        let guest = MemberId(1);
        let other = MemberId(2);
        assert!(!accepts_voice(&room, guest));
        for id in [guest, other] {
            room.peer_joined(id, now);
            room.receive(
                id,
                RoomMessage::Control(ControlMessage::Hello {
                    protocol: ROOM_PROTOCOL_VERSION,
                    name: MemberName::new(&format!("Peer {}", id.0)).unwrap(),
                }),
                now,
            );
            assert!(accepts_voice(&room, id));
        }
        for muted in [true, false] {
            room.command(RoomCommand::SetPeerChatMuted { member: guest, muted }, now);
            assert_eq!(accepts_voice(&room, guest), !muted);
            assert!(accepts_voice(&room, other));
        }
    }

    #[test]
    fn online_cheats_encrypted_preview_precedes_membership() {
        use super::super::{GameRef, GameTitle, HostSyncedCheats, OnlineCheatsPolicy};

        let relay =
            LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
        let open = |target| {
            RoomClient::open(
                RoomConfig {
                    relay_url: relay.ws_base_url(),
                    target,
                    name: None,
                },
                Box::new(NoopHost),
                || {},
            )
            .unwrap()
        };
        let host = open(RoomTarget::Create {
            private: true,
            public_listing: None,
        });
        let view = wait_status(&host, |s| matches!(s, RoomStatus::Open));
        let rom = Hex([7; 32]);
        host.command(RoomCommand::SelectGame(GameRef {
            rom_sha256: rom,
            title: GameTitle::new("Test cartridge").unwrap(),
            game_code: Hex([0; 4]),
        }));
        let policy = OnlineCheatsPolicy::HostSynced(
            HostSyncedCheats::new("[Boost]\n80100000 0001\n".to_owned(), Hex([4; 32])).unwrap(),
        );
        host.command(RoomCommand::SetCheats {
            rom,
            policy: policy.clone(),
        });
        wait_view(&host, "opt in", |v| v.cheats == policy);
        let guest = open(RoomTarget::Preview(Invite::parse(&view.invite).unwrap()));
        let review = wait_view(&guest, "review", |v| v.review_policy.is_some());
        assert_eq!(review.cheats, policy);
        assert_eq!(host.view().members.len(), 1);
        guest.command(RoomCommand::ConfirmPolicy(review.review_policy.unwrap()));
        wait_view(&host, "confirmed guest", |v| v.members.len() == 2);
        wait_view(&guest, "membership", |v| {
            v.review_policy.is_none() && v.members.len() == 2
        });
    }

    #[test]
    fn room_client_e2e_chat_mute_kick_rejoin_ban_and_unauthorized_guest() {
        use super::super::message::ChatText;

        let relay = LocalRelayServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            RelayConfig::default(),
        )
        .unwrap();

        let host = RoomClient::open(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Create {
                    private: true,
                    public_listing: None,
                },
                name: MemberName::new("Host"),
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let lobby = wait_status(&host, |s| matches!(s, RoomStatus::Open));
        let invite = Invite::parse(&lobby.invite).unwrap();

        let guest1 = RoomClient::open_with_client_id(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Join(invite.clone()),
                name: MemberName::new("GuestOne"),
            },
            Some("guest-one-client-id".to_owned()),
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let guest2 = RoomClient::open_with_client_id(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Join(invite.clone()),
                name: MemberName::new("GuestTwo"),
            },
            Some("guest-two-client-id".to_owned()),
            Box::new(NoopHost),
            || {},
        )
        .unwrap();

        wait_view(&host, "3 members on host", |v| v.members.len() == 3);
        wait_view(&guest1, "3 members on guest1", |v| v.members.len() == 3);
        wait_view(&guest2, "3 members on guest2", |v| v.members.len() == 3);

        let g1_id = guest1.view().me;
        let g2_id = guest2.view().me;

        // 1. Unauthorized guest moderation attempts are rejected fail-closed.
        guest1.command(RoomCommand::SetPeerChatMuted {
            member: g2_id,
            muted: true,
        });
        guest1.command(RoomCommand::KickPeer { member: g2_id });
        guest1.command(RoomCommand::BanPeer {
            member: MemberId::HOST,
        });
        guest2.command(RoomCommand::Chat(ChatText::new("guest2 still here").unwrap()));
        wait_view(&host, "guest2 chat after unauthorized attempt", |v| {
            v.chat.iter().any(|c| c.text == "guest2 still here")
        });
        assert!(!host.view().member(g2_id).unwrap().chat_muted);

        // 2. Host mutes Guest 1 -> PeerView.chat_muted reflects true and Guest 1's chat is dropped.
        host.command(RoomCommand::SetPeerChatMuted {
            member: g1_id,
            muted: true,
        });
        wait_view(&guest1, "guest1 sees chat_muted=true", |v| {
            v.member(g1_id).is_some_and(|m| m.chat_muted)
        });
        wait_view(&guest2, "guest2 sees guest1 chat_muted=true", |v| {
            v.member(g1_id).is_some_and(|m| m.chat_muted)
        });
        guest1.command(RoomCommand::Chat(ChatText::new("muted line").unwrap()));
        wait_view(&guest1, "guest1 local mute notice", |v| {
            v.chat
                .iter()
                .any(|c| c.text.contains("Your chat is muted"))
        });
        assert!(!host.view().chat.iter().any(|c| c.text == "muted line"));
        assert!(!guest2.view().chat.iter().any(|c| c.text == "muted line"));

        // 3. Host unmutes Guest 1 -> Guest 1's chat arrives encrypted end-to-end.
        host.command(RoomCommand::SetPeerChatMuted {
            member: g1_id,
            muted: false,
        });
        wait_view(&guest1, "guest1 unmuted", |v| {
            v.member(g1_id).is_some_and(|m| !m.chat_muted)
        });
        guest1.command(RoomCommand::Chat(ChatText::new("unmuted hello").unwrap()));
        wait_view(&guest2, "guest2 receives unmuted chat", |v| {
            v.chat.iter().any(|c| c.text == "unmuted hello")
        });

        // 4. Host kicks Guest 1 -> Guest 1 closes with kicked_by_host, Host rekeys, Guest 2 stays live.
        host.command(RoomCommand::KickPeer { member: g1_id });
        let g1_kicked = wait_status(&guest1, |s| matches!(s, RoomStatus::Closed(_)));
        assert!(
            matches!(&g1_kicked.status, RoomStatus::Closed(msg) if msg.contains("kicked_by_host")),
            "expected kicked_by_host, got {:?}",
            g1_kicked.status
        );
        wait_view(&host, "2 members after kick", |v| v.members.len() == 2);
        wait_view(&guest2, "2 members on guest2 after kick", |v| {
            v.members.len() == 2
        });

        // Post-kick AEAD key rotation works transparently between Host and Guest 2.
        host.command(RoomCommand::Chat(ChatText::new("post-kick rekeyed").unwrap()));
        wait_view(&guest2, "guest2 decrypts post-kick rekeyed chat", |v| {
            v.chat.iter().any(|c| c.text == "post-kick rekeyed")
        });

        // 5. Kicked Guest 1 can rejoin cleanly!
        let guest1_rejoined = RoomClient::open_with_client_id(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Join(invite.clone()),
                name: MemberName::new("GuestOneAgain"),
            },
            Some("guest-one-client-id".to_owned()),
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        wait_view(&host, "3 members after rejoin", |v| v.members.len() == 3);
        let rejoined_id = guest1_rejoined.view().me;
        assert_ne!(rejoined_id, g1_id);

        // 6. Host bans rejoined Guest 1 -> closes with banned_from_room AND rejects rejoin with 403!
        host.command(RoomCommand::BanPeer {
            member: rejoined_id,
        });
        let g1_banned = wait_status(&guest1_rejoined, |s| matches!(s, RoomStatus::Closed(_)));
        assert!(
            matches!(&g1_banned.status, RoomStatus::Closed(msg) if msg.contains("banned_from_room")),
            "expected banned_from_room, got {:?}",
            g1_banned.status
        );
        wait_view(&host, "2 members after ban", |v| v.members.len() == 2);

        // Subsequent join attempt by banned peer fails with 403 / banned_from_room.
        let banned_retry = RoomClient::open_with_client_id(
            RoomConfig {
                relay_url: relay.ws_base_url(),
                target: RoomTarget::Join(invite),
                name: MemberName::new("BannedRetry"),
            },
            Some("guest-one-client-id".to_owned()),
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let retry_closed = wait_status(&banned_retry, |s| matches!(s, RoomStatus::Closed(_)));
        assert!(
            matches!(&retry_closed.status, RoomStatus::Closed(msg) if msg.contains("banned_from_room")),
            "expected 403 banned_from_room rejection, got {:?}",
            retry_closed.status
        );

        // Remaining Guest 2 continues decrypting post-ban rekeyed chat seamlessly.
        guest2.command(RoomCommand::Chat(ChatText::new("still playing cleanly").unwrap()));
        wait_view(&host, "host receives guest2 post-ban chat", |v| {
            v.chat.iter().any(|c| c.text == "still playing cleanly")
        });
    }

    #[test]
    fn public_lobby_loopback_e2e_hash_match_join_and_auto_unlist() {
        use super::super::lobby::{
            fetch_public_rooms, match_rooms_to_library, LobbyFilter, PublicListingMeta,
        };
        use super::super::message::ChatText;

        let relay = LocalRelayServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            RelayConfig::default(),
        )
        .unwrap();
        let relay_url = relay.ws_base_url();

        let rom_owned = [0x42u8; 32];
        let rom_other = [0x99u8; 32];

        // 1. Private host room NEVER appears in public lobby even if metadata is passed.
        let private_host = RoomClient::open(
            RoomConfig {
                relay_url: relay_url.clone(),
                target: RoomTarget::Create {
                    private: true,
                    public_listing: Some(PublicListingMeta::new(Some(rom_owned)).with_region("US-WEST")),
                },
                name: MemberName::new("PrivateHost"),
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let priv_view = wait_status(&private_host, |s| matches!(s, RoomStatus::Open));
        assert!(!priv_view.public_listed);

        // 2. Public host lists room with exact rom_sha256, region, and cold_aot_ready.
        let host = RoomClient::open(
            RoomConfig {
                relay_url: relay_url.clone(),
                target: RoomTarget::Create {
                    private: false,
                    public_listing: Some(
                        PublicListingMeta::new(Some(rom_owned))
                            .with_region("US-EAST")
                            .with_seats_max(4)
                            .with_cold_aot_ready(true),
                    ),
                },
                name: MemberName::new("PublicHost"),
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        let host_view = wait_view(&host, "host room listed in public lobby", |v| {
            v.is_open() && v.public_listed
        });
        let host_code = host_view.code.clone();

        // Second public host advertises a different ROM hash (should be skipped by guest matcher).
        let other_host = RoomClient::open(
            RoomConfig {
                relay_url: relay_url.clone(),
                target: RoomTarget::Create {
                    private: false,
                    public_listing: Some(
                        PublicListingMeta::new(Some(rom_other)).with_region("EU-WEST"),
                    ),
                },
                name: MemberName::new("OtherHost"),
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        wait_view(&other_host, "other host listed in public lobby", |v| {
            v.is_open() && v.public_listed
        });

        // 3. Guest fetches public lobby via http:// and ws:// URLs -> sees both public rooms,
        //    never the private room!
        let http_url = relay_url.replacen("ws://", "http://", 1);
        let all_rooms = fetch_public_rooms(&http_url, &LobbyFilter::default()).unwrap();
        assert_eq!(all_rooms.len(), 2);
        assert!(all_rooms.iter().all(|r| r.room_code != priv_view.code));

        // 4. Local library hash matcher matches exact rom_sha256 & skips mismatched ROM/protocol.
        let matched_wrong_proto =
            match_rooms_to_library(&all_rooms, [rom_owned], SIMULATION_PROTOCOL_VERSION - 1);
        assert!(matched_wrong_proto.is_empty());

        let matched = match_rooms_to_library(&all_rooms, [rom_owned], SIMULATION_PROTOCOL_VERSION);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].room_code, host_code);
        assert_eq!(matched[0].rom_sha256, crate::hex(&rom_owned));
        assert_eq!(matched[0].region, "US-EAST");
        assert_eq!(matched[0].seats_filled, 1);
        assert_eq!(matched[0].seats_max, 4);
        assert!(matched[0].cold_aot_ready);
        assert_eq!(matched[0].host_name, "PublicHost");

        // 5. Guest joins cleanly using the public room's Invite (no join key needed!).
        let join_invite = matched[0].invite(Some(relay_url.clone())).unwrap();
        let guest = RoomClient::open(
            RoomConfig {
                relay_url: relay_url.clone(),
                target: RoomTarget::Join(join_invite),
                name: MemberName::new("MatchGuest"),
            },
            Box::new(NoopHost),
            || {},
        )
        .unwrap();
        wait_view(&host, "host sees guest joined", |v| v.members.len() == 2);
        wait_view(&guest, "guest sees host in room", |v| v.members.len() == 2);

        // Host automatically updates seats_filled=2 in the public lobby!
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let filtered = fetch_public_rooms(
                &relay_url,
                &LobbyFilter {
                    rom_sha256: Some(rom_owned),
                    protocol_version: Some(SIMULATION_PROTOCOL_VERSION),
                    ..LobbyFilter::default()
                },
            )
            .unwrap();
            if filtered.len() == 1 && filtered[0].seats_filled == 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for seats_filled=2; got {filtered:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }

        // Verify encrypted room chat works cleanly between matched host and guest.
        guest.command(RoomCommand::Chat(ChatText::new("joined from public lobby").unwrap()));
        wait_view(&host, "host receives public guest chat", |v| {
            v.chat.iter().any(|c| c.text == "joined from public lobby")
        });

        // 6. Closing host room automatically unlists it from the relay directory.
        drop(host);
        drop(guest);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = fetch_public_rooms(
                &relay_url,
                &LobbyFilter {
                    rom_sha256: Some(rom_owned),
                    ..LobbyFilter::default()
                },
            )
            .unwrap();
            if remaining.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for auto-unlist after host close; remaining={remaining:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }

        // Clean up remaining rooms and verify empty directory.
        drop(other_host);
        drop(private_host);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = fetch_public_rooms(&relay_url, &LobbyFilter::default()).unwrap();
            if remaining.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for other_host auto-unlist; remaining={remaining:?}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}
