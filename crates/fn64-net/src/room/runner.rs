//! The app's end of its runner's netplay socket.
//!
//! The runner speaks the two-party `FN64NP01` protocol. This end plays its
//! opposite peer and owns every port the runner does not, whoever holds them.

use super::lockstep::{Lockstep, StateReport};
use super::message::{BootSave, MatchPlan, MemberId};
use super::service::RunnerExit;
use fn64_runtime::multiplayer::transport::{
    LoopbackUdpTransport, UdpRetryPolicy, UdpTransportError, UdpTransportEvent,
};
use fn64_runtime::multiplayer::wire::{
    DisconnectReason, HandshakeConfig, MAX_NETPLAY_DATAGRAM_SIZE, NetplayPeer, WireDatagram,
};
use fn64_runtime::multiplayer::{InputPollRequest, LockstepPollDigest};
use fn64_runtime::{
    BrokeredInputSource, ControllerInputSource, ControllerPollOrdinal, ControllerPortSet,
    NetplaySessionId,
};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::num::NonZeroU16;
use std::time::{Duration, Instant};

const RETRY_INTERVAL: Duration = Duration::from_millis(25);
/// A live runner answers within its retry budget even while its game waits, so
/// this much silence means it hung.
const SILENCE_LIMIT: Duration = Duration::from_secs(10);
const BOOT_LIMIT: Duration = Duration::from_secs(120);

/// Everything a runner process needs to join one match.
#[derive(Clone, Debug)]
pub struct RunnerSpec {
    pub plan: MatchPlan,
    pub me: MemberId,
    pub saves: Vec<BootSave>,
    /// The app's UDP end, for lockstep.
    pub peer: SocketAddr,
    /// The app's TCP end, for the room view and drawer commands.
    pub room_link: SocketAddr,
}

impl RunnerSpec {
    pub fn own_ports(&self) -> ControllerPortSet {
        self.plan
            .player(self.me)
            .map_or(ControllerPortSet::empty(), |player| player.ports())
    }

    /// Command-line options that make `fn64` play this match. The runner is
    /// always the "host" of its two-party session with the app.
    pub fn netplay_args(&self) -> Vec<String> {
        let own = self.own_ports();
        let others = self.plan.ports().iter().filter(|port| !own.contains(*port));
        let list = |ports: ControllerPortSet| {
            let numbers: Vec<String> = ports
                .iter()
                .map(|port| (port.index() + 1).to_string())
                .collect();
            if numbers.is_empty() {
                "none".to_owned()
            } else {
                numbers.join(",")
            }
        };
        let options = [
            ("--netplay-role", "host".to_owned()),
            ("--netplay-bind", "127.0.0.1:0".to_owned()),
            ("--netplay-peer", self.peer.to_string()),
            ("--netplay-session", crate::hex(&self.plan.id.0)),
            ("--netplay-delay", self.plan.delay.to_string()),
            ("--netplay-capacity", self.plan.capacity().to_string()),
            ("--netplay-host-ports", list(own)),
            (
                "--netplay-guest-ports",
                list(ControllerPortSet::from_ports(others)),
            ),
            (
                "--netplay-handshake-timeout-ms",
                BOOT_LIMIT.as_millis().to_string(),
            ),
            ("--room-link", self.room_link.to_string()),
        ];
        options
            .into_iter()
            .flat_map(|(option, value)| [option.to_owned(), value])
            .collect()
    }
}

pub(super) enum RunnerEvent {
    Ready(HandshakeConfig),
    Diverged { poll: u64, odd: Option<MemberId> },
    Ended(RunnerExit),
}

enum State {
    /// The runner is booting; its address is unknown until it offers.
    Booting(UdpSocket),
    /// Offers go unanswered until the host starts the match.
    Offered {
        socket: UdpSocket,
        runner: SocketAddr,
        config: HandshakeConfig,
    },
    Playing(Box<Playing>),
    Closed,
}

struct Playing {
    transport: LoopbackUdpTransport,
    /// Complete polls, drained only to keep the transport's mailbox empty.
    merged: BrokeredInputSource,
    config: HandshakeConfig,
    next_merged: u64,
    next_from_runner: u64,
    next_tick: Instant,
    last_heard: Instant,
}

pub(super) struct RunnerPort {
    session: NetplaySessionId,
    state: State,
}

impl RunnerPort {
    pub fn bind(plan: &MatchPlan) -> io::Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            session: NetplaySessionId::from_bytes(plan.id.0),
            state: State::Booting(socket),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        match &self.state {
            State::Booting(socket) | State::Offered { socket, .. } => socket.local_addr(),
            State::Playing(_) | State::Closed => Err(io::ErrorKind::NotConnected.into()),
        }
    }

    /// Let the runner finish its handshake.
    pub fn start(&mut self, now: Instant) -> Result<(), UdpTransportError> {
        let State::Offered {
            socket,
            runner,
            config,
        } = std::mem::replace(&mut self.state, State::Closed)
        else {
            return Err(UdpTransportError::HandshakePending);
        };
        // A dead runner is noticed by its process or by SILENCE_LIMIT; ticks
        // follow traffic here, so counting them would measure nothing.
        let unlimited = NonZeroU16::MAX;
        let (transport, merged) = LoopbackUdpTransport::connect_with_retry_policy(
            socket,
            runner,
            NetplayPeer::Guest,
            config,
            UdpRetryPolicy::new(unlimited, unlimited),
        )?;
        self.state = State::Playing(Box::new(Playing {
            transport,
            merged,
            config,
            next_merged: 0,
            next_from_runner: 0,
            next_tick: now,
            last_heard: now,
        }));
        Ok(())
    }

    /// Tell the runner the match is over.
    pub fn stop(&mut self) {
        match std::mem::replace(&mut self.state, State::Closed) {
            State::Offered { socket, runner, .. } => {
                let goodbye = WireDatagram::Disconnect {
                    session: self.session,
                    reason: DisconnectReason::Finished,
                };
                let _ = socket.send_to(&goodbye.encode(), runner);
            }
            State::Playing(mut playing) => {
                let _ = playing.transport.disconnect(DisconnectReason::Finished);
            }
            State::Booting(_) | State::Closed => {}
        }
    }

    /// Exchange everything available with the runner, without blocking.
    pub fn pump(&mut self, lockstep: &mut Lockstep, now: Instant) -> Option<RunnerEvent> {
        match &mut self.state {
            State::Booting(_) | State::Offered { .. } => self.await_offer(),
            State::Playing(playing) => {
                let event = match playing.pump(lockstep, now) {
                    Ok(event) => event,
                    Err(UdpTransportError::Disconnected(DisconnectReason::Finished)) => {
                        Some(RunnerEvent::Ended(RunnerExit::Closed))
                    }
                    Err(error) => {
                        eprintln!("[fn64-net] runner link failed: {error}");
                        Some(RunnerEvent::Ended(RunnerExit::Crashed))
                    }
                };
                if matches!(event, Some(RunnerEvent::Ended(_))) {
                    self.state = State::Closed;
                }
                event
            }
            State::Closed => None,
        }
    }

    fn await_offer(&mut self) -> Option<RunnerEvent> {
        let mut buffer = [0; MAX_NETPLAY_DATAGRAM_SIZE + 1];
        loop {
            let (State::Booting(socket) | State::Offered { socket, .. }) = &self.state else {
                return None;
            };
            // Nothing more to read, or a transient ICMP error from a runner
            // that has not bound yet.
            let (size, from) = socket.recv_from(&mut buffer).ok()?;
            let datagram = match WireDatagram::decode(&buffer[..size]) {
                Ok(datagram) if datagram.session() == self.session => datagram,
                _ => continue,
            };
            match (std::mem::replace(&mut self.state, State::Closed), datagram) {
                (
                    State::Booting(socket),
                    WireDatagram::HandshakeOffer {
                        peer: NetplayPeer::Host,
                        config,
                    },
                ) => {
                    self.state = State::Offered {
                        socket,
                        runner: from,
                        config,
                    };
                    return Some(RunnerEvent::Ready(config));
                }
                (State::Offered { runner, .. }, WireDatagram::Disconnect { .. })
                    if from == runner =>
                {
                    return Some(RunnerEvent::Ended(RunnerExit::Closed));
                }
                (state, _) => self.state = state,
            }
        }
    }
}

impl Playing {
    fn pump(
        &mut self,
        lockstep: &mut Lockstep,
        now: Instant,
    ) -> Result<Option<RunnerEvent>, UdpTransportError> {
        loop {
            match self.transport.receive()? {
                UdpTransportEvent::Idle => break,
                UdpTransportEvent::RemoteDigest(report) => {
                    lockstep.local_digest(report.ordinal.get(), report.digest);
                }
                UdpTransportEvent::Progress
                | UdpTransportEvent::Established
                | UdpTransportEvent::Discarded(_) => {}
            }
            self.last_heard = now;
        }
        while let Some(bundle) = self
            .transport
            .remote_contribution(ControllerPollOrdinal::new(self.next_from_runner))
        {
            lockstep.local_input(bundle);
            self.next_from_runner += 1;
        }
        let mut queued = false;
        let mut diverged = None;
        if self.transport.is_established() {
            while let Some(bundle) = lockstep.remote_input() {
                match self.transport.queue_input(bundle) {
                    Ok(()) => lockstep.remote_input_sent(),
                    Err(
                        UdpTransportError::SendWindowFull { .. }
                        | UdpTransportError::OutsideWindow { .. },
                    ) => break,
                    Err(error) => return Err(error),
                }
                queued = true;
            }
            self.drain_merged();
            while let Some((poll, report)) = lockstep.state_report() {
                let (digest, odd) = match report {
                    StateReport::Agreed(digest) => (digest, None),
                    // The runner stops itself at this exact poll on seeing a
                    // state unlike its own.
                    StateReport::Diverged { other, odd } => (other, Some(odd)),
                };
                let report = LockstepPollDigest {
                    session: self.config.session,
                    ordinal: ControllerPollOrdinal::new(poll),
                    digest,
                };
                match self.transport.queue_digest(report) {
                    Ok(()) => lockstep.state_reported(),
                    Err(
                        UdpTransportError::SendWindowFull { .. }
                        | UdpTransportError::UnsubmittedPoll { .. },
                    ) => break,
                    Err(error) => return Err(error),
                }
                queued = true;
                if let Some(odd) = odd {
                    diverged = Some(RunnerEvent::Diverged { poll, odd });
                    break;
                }
            }
        }
        if queued || now >= self.next_tick {
            self.transport.tick()?;
            self.next_tick = now + RETRY_INTERVAL;
        }
        if diverged.is_none() && now.saturating_duration_since(self.last_heard) >= SILENCE_LIMIT {
            eprintln!("[fn64-net] the runner stopped responding");
            return Ok(Some(RunnerEvent::Ended(RunnerExit::Crashed)));
        }
        Ok(diverged)
    }

    fn drain_merged(&mut self) {
        loop {
            let request = InputPollRequest::new(
                self.config.session,
                ControllerPollOrdinal::new(self.next_merged),
                self.config.ports,
            );
            // A real fault surfaces when the transport next submits.
            if self.merged.take_for_poll(request).is_err() {
                return;
            }
            self.next_merged += 1;
        }
    }
}
