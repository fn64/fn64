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
/// Probe an established runner after this much silence so one waiting on
/// remote peers proves it is still alive.
const PROBE_AFTER: Duration = Duration::from_secs(2);
const PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// A live runner answers a probe even while its game waits, so this much
/// silence (including at least [`PROBE_GRACE`] after the first probe) means
/// it hung.
const SILENCE_LIMIT: Duration = Duration::from_secs(10);
const PROBE_GRACE: Duration = Duration::from_secs(2);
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
    /// Connected clone of the transport socket for active keepalive probes
    /// (the transport's own retry policy is unlimited, so its built-in
    /// silence probe would not fire before [`SILENCE_LIMIT`]).
    probe_socket: UdpSocket,
    /// Complete polls, drained only to keep the transport's mailbox empty.
    merged: BrokeredInputSource,
    config: HandshakeConfig,
    next_merged: u64,
    next_from_runner: u64,
    next_tick: Instant,
    last_heard: Instant,
    probed_since: Option<Instant>,
    next_probe: Instant,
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
        let probe_socket = socket.try_clone()?;
        let (transport, merged) = LoopbackUdpTransport::connect_with_retry_policy(
            socket,
            runner,
            NetplayPeer::Guest,
            config,
            UdpRetryPolicy::new(unlimited, unlimited),
        )?;
        self.state = State::Playing(Box::new(Playing {
            transport,
            probe_socket,
            merged,
            config,
            next_merged: 0,
            next_from_runner: 0,
            next_tick: now,
            last_heard: now,
            probed_since: None,
            next_probe: now,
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
            self.probed_since = None;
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
        let silent = now.saturating_duration_since(self.last_heard);
        if diverged.is_none() && silent >= PROBE_AFTER {
            if self.probed_since.is_none() || now >= self.next_probe {
                if self.transport.is_established() {
                    let probe = WireDatagram::HandshakeOffer {
                        peer: NetplayPeer::Guest,
                        config: self.config,
                    };
                    let _ = self.probe_socket.send(&probe.encode());
                }
                self.probed_since.get_or_insert(now);
                self.next_probe = now + PROBE_INTERVAL;
            }
            let probed = self
                .probed_since
                .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
            if silent >= SILENCE_LIMIT && probed >= PROBE_GRACE {
                eprintln!("[fn64-net] the runner stopped responding");
                return Ok(Some(RunnerEvent::Ended(RunnerExit::Crashed)));
            }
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

#[cfg(test)]
mod tests {
    use super::super::message::{Hex, MatchPlayer, Seat};
    use super::*;
    use fn64_runtime::multiplayer::wire::{
        NETPLAY_PROTOCOL_VERSION, PortOwnership, SimulationPolicyDigest,
    };
    use fn64_runtime::{ControllerPort, InputDelay, TvType};

    fn established_pair(now: Instant) -> (RunnerPort, Lockstep, LoopbackUdpTransport, Instant) {
        let plan = MatchPlan {
            id: Hex([0x42; 16]),
            rom_sha256: Hex([0x5A; 32]),
            players: vec![
                MatchPlayer {
                    id: MemberId(0),
                    seat: Some(Seat::ALL[0]),
                },
                MatchPlayer {
                    id: MemberId(1),
                    seat: Some(Seat::ALL[1]),
                },
            ],
            delay: 4,
            saves: vec![],
            cold_aot: None,
        };
        let mut port = RunnerPort::bind(&plan).unwrap();
        let mut lockstep = Lockstep::new(&plan, MemberId(0)).unwrap();
        let config = HandshakeConfig {
            session: NetplaySessionId::from_bytes(plan.id.0),
            protocol_version: NETPLAY_PROTOCOL_VERSION,
            rom_sha256: plan.rom_sha256.0,
            runtime_build: [0x11; 32],
            tv_type: TvType::Ntsc,
            ports: ControllerPortSet::from_ports([ControllerPort::PORT_1, ControllerPort::PORT_2]),
            ownership: PortOwnership {
                host: ControllerPortSet::from_ports([ControllerPort::PORT_1]),
                guest: ControllerPortSet::from_ports([ControllerPort::PORT_2]),
            },
            input_delay: InputDelay::new(u64::from(plan.delay)),
            capacity: NonZeroU16::new(plan.capacity()).unwrap(),
            simulation_policy: SimulationPolicyDigest::from_bytes([0x22; 32]),
        };
        let attempts = NonZeroU16::new(5000).unwrap();
        let (mut runner, _source) = LoopbackUdpTransport::connect_with_retry_policy(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            port.local_addr().unwrap(),
            NetplayPeer::Host,
            config,
            UdpRetryPolicy::new(attempts, attempts),
        )
        .unwrap();

        runner.tick().unwrap();
        let mut ready = false;
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < ready_deadline {
            if matches!(port.pump(&mut lockstep, now), Some(RunnerEvent::Ready(_))) {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(ready, "port did not receive runner offer");
        port.start(now).unwrap();

        let mut t = now;
        let handshake_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < handshake_deadline {
            assert!(port.pump(&mut lockstep, t).is_none());
            while runner.receive().unwrap() != UdpTransportEvent::Idle {}
            if !runner.is_established() {
                runner.tick().unwrap();
            }
            let established =
                matches!(&port.state, State::Playing(p) if p.transport.is_established());
            if established && runner.is_established() {
                return (port, lockstep, runner, t);
            }
            t += RETRY_INTERVAL;
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("runner and port did not finish handshake");
    }

    #[test]
    fn a_waiting_runner_answers_keepalive_probes_past_the_silence_limit() {
        let (mut port, mut lockstep, mut runner, start) = established_pair(Instant::now());
        let mut now = start;
        let end = start + SILENCE_LIMIT * 3;
        while now <= end {
            assert!(
                port.pump(&mut lockstep, now).is_none(),
                "live waiting runner timed out at {:?}",
                now - start
            );
            while runner.receive().unwrap() != UdpTransportEvent::Idle {}
            now += Duration::from_millis(250);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_scheduling_pause_past_the_silence_limit_probes_before_ending_a_live_runner() {
        let (mut port, mut lockstep, mut runner, mut now) = established_pair(Instant::now());
        // Interleaving closed: `established_pair` returns as soon as both sides
        // observe `is_established()`, while the runner's final handshake reply
        // may still be in flight on loopback UDP. If `port.pump(..., resumed)`
        // drains that late datagram, `Playing::pump` refreshes `last_heard` to
        // `resumed` and legitimately skips emitting a probe (`silent == 0`).
        // Re-advance past `SILENCE_LIMIT` from the updated `last_heard` until
        // the paused pump actually enters the probed state.
        const MAX_INFLIGHT_DRAINS: usize = 16;
        let resumed = {
            let mut probe_at = None;
            for _ in 0..MAX_INFLIGHT_DRAINS {
                let candidate = now + SILENCE_LIMIT + Duration::from_secs(5);
                // First pump after a long scheduling pause sends a probe instead of immediately failing.
                assert!(port.pump(&mut lockstep, candidate).is_none());
                let State::Playing(playing) = &port.state else {
                    panic!("expected Playing state");
                };
                if playing.probed_since.is_some() {
                    probe_at = Some(candidate);
                    break;
                }
                assert!(
                    playing.last_heard > now,
                    "paused pump neither emitted a keepalive probe nor drained an in-flight datagram"
                );
                now = playing.last_heard;
            }
            probe_at.expect(
                "paused pump did not emit a keepalive probe after draining in-flight datagrams",
            )
        };
        let mut answered = false;
        let probe_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < probe_deadline {
            if runner.receive().unwrap() != UdpTransportEvent::Idle {
                answered = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(answered, "runner did not receive keepalive probe");
        let after_reply = resumed + Duration::from_millis(10);
        let reply_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < reply_deadline {
            assert!(port.pump(&mut lockstep, after_reply).is_none());
            let State::Playing(playing) = &port.state else {
                panic!("expected Playing state");
            };
            if playing.probed_since.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("port did not receive keepalive reply");
    }

    #[test]
    fn a_hung_runner_that_ignores_probes_is_ended_at_the_silence_limit() {
        let (mut port, mut lockstep, _hung_runner, start) = established_pair(Instant::now());
        // The runner's last handshake reply may still be in flight, so count
        // from whenever the port last heard it.
        let mut now = start;
        loop {
            let State::Playing(playing) = &port.state else {
                panic!("expected Playing state");
            };
            let heard = playing.last_heard;
            now += Duration::from_secs(1);
            assert!(now <= start + SILENCE_LIMIT * 2, "never ended");
            let ended = port.pump(&mut lockstep, now);
            if now - heard < SILENCE_LIMIT {
                assert!(ended.is_none(), "ended early at {:?}", now - heard);
            } else if ended.is_some() {
                assert!(matches!(
                    ended,
                    Some(RunnerEvent::Ended(RunnerExit::Crashed))
                ));
                assert_eq!(now - heard, SILENCE_LIMIT);
                return;
            }
        }
    }
}
