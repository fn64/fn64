//! UDP driver for [`TwoPartyBridge`]: one connected loopback socket per runner.

use crate::admission::IdentityMismatch;
use crate::bridge::{BridgeStats, Outbound, TwoPartyBridge, SEATS};
use fn64_runtime::multiplayer::wire::{DisconnectReason, NetplayPeer};
use fn64_runtime::{ControllerPollOrdinal, NetplaySessionId};
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const RECEIVE_CAPACITY: usize = 65_536;
const WAKE_INTERVAL: Duration = Duration::from_millis(50);
/// Time to keep answering retried offers after the session closes.
const CLOSE_LINGER: Duration = Duration::from_millis(500);

/// Where the bridge listens for one runner, and where that runner is bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeatAddresses {
    pub listen: SocketAddr,
    pub runner: SocketAddr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeOutcome {
    Refused(IdentityMismatch),
    Disconnected {
        by: NetplayPeer,
        reason: DisconnectReason,
    },
    RejectedByRunner,
    /// Neither runner sent anything for the idle limit after admission. Both
    /// were sent a disconnect.
    Idle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeReport {
    pub outcome: BridgeOutcome,
    pub stats: BridgeStats,
    pub digests_compared: u64,
    pub digest_mismatches: u64,
    pub first_mismatch: Option<ControllerPollOrdinal>,
    /// First relayed offer to the last datagram.
    pub routed_for: Duration,
}

struct Shared {
    bridge: TwoPartyBridge,
    admitted_at: Option<Instant>,
    last_datagram: Option<Instant>,
    closed_at: Option<Instant>,
}

pub struct LoopbackBridge {
    sockets: [UdpSocket; 2],
    session: NetplaySessionId,
}

impl LoopbackBridge {
    pub fn bind(
        session: NetplaySessionId,
        host: SeatAddresses,
        guest: SeatAddresses,
    ) -> io::Result<Self> {
        let open = |seat: SeatAddresses| {
            if !seat.listen.ip().is_loopback() || !seat.runner.ip().is_loopback() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "the bridge connects runners on loopback only",
                ));
            }
            let socket = UdpSocket::bind(seat.listen)?;
            // The kernel then drops datagrams from any other address.
            socket.connect(seat.runner)?;
            socket.set_read_timeout(Some(WAKE_INTERVAL))?;
            Ok(socket)
        };
        Ok(Self {
            sockets: [open(host)?, open(guest)?],
            session,
        })
    }

    pub fn listen_addresses(&self) -> io::Result<[SocketAddr; 2]> {
        let [host, guest] = &self.sockets;
        Ok([host.local_addr()?, guest.local_addr()?])
    }

    /// Route until the session closes, or until no runner has sent anything
    /// for `idle_limit` after admission. Waits for the handshake indefinitely.
    pub fn run(self, idle_limit: Duration) -> io::Result<BridgeReport> {
        let shared = Mutex::new(Shared {
            bridge: TwoPartyBridge::new(self.session),
            admitted_at: None,
            last_datagram: None,
            closed_at: None,
        });
        std::thread::scope(|scope| {
            let workers = SEATS.map(|seat| {
                let (sockets, shared) = (&self.sockets, &shared);
                scope.spawn(move || serve(seat, sockets, shared, idle_limit))
            });
            workers
                .into_iter()
                .try_for_each(|worker| worker.join().expect("bridge worker panicked"))
        })?;

        let shared = shared.into_inner().unwrap_or_else(PoisonError::into_inner);
        let bridge = shared.bridge;
        let outcome = if let Some(mismatch) = bridge.refusal() {
            BridgeOutcome::Refused(mismatch.clone())
        } else if let Some((by, reason)) = bridge.disconnect() {
            BridgeOutcome::Disconnected { by, reason }
        } else if bridge.has_expired() {
            BridgeOutcome::Idle
        } else {
            BridgeOutcome::RejectedByRunner
        };
        Ok(BridgeReport {
            outcome,
            stats: bridge.stats(),
            digests_compared: bridge.digests().compared(),
            digest_mismatches: bridge.digests().mismatches(),
            first_mismatch: bridge.digests().first_mismatch(),
            routed_for: shared
                .admitted_at
                .zip(shared.last_datagram)
                .map_or(Duration::ZERO, |(start, end)| {
                    end.saturating_duration_since(start)
                }),
        })
    }
}

fn serve(
    seat: NetplayPeer,
    sockets: &[UdpSocket; 2],
    shared: &Mutex<Shared>,
    idle_limit: Duration,
) -> io::Result<()> {
    let mut buffer = vec![0; RECEIVE_CAPACITY];
    loop {
        let received = match sockets[seat as usize].recv(&mut buffer) {
            Ok(size) => Some(size),
            Err(error) if is_transient(&error) => None,
            Err(error) => return Err(error),
        };
        let mut state = shared.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if let Some(size) = received {
            let outbound = state.bridge.receive(seat, &buffer[..size]);
            if state.bridge.is_routing() {
                state.admitted_at.get_or_insert(now);
            }
            if !state.bridge.is_closed() {
                state.last_datagram = Some(now);
            }
            send_all(sockets, outbound)?;
        }
        let idle = state.admitted_at.is_some()
            && state
                .last_datagram
                .is_some_and(|last| now.saturating_duration_since(last) >= idle_limit);
        if idle {
            let notices = state.bridge.expire();
            send_all(sockets, notices)?;
        }
        if state.bridge.is_closed() {
            let closed_at = *state.closed_at.get_or_insert(now);
            if now.saturating_duration_since(closed_at) >= CLOSE_LINGER {
                return Ok(());
            }
        }
    }
}

/// Call with the bridge locked, so relayed datagrams keep their order.
fn send_all(sockets: &[UdpSocket; 2], outbound: Vec<Outbound>) -> io::Result<()> {
    for datagram in outbound {
        match sockets[datagram.to as usize].send(&datagram.bytes) {
            Err(error) if !is_transient(&error) => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// `ConnectionRefused` is a runner that has not bound yet or already left.
fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock
            | ErrorKind::TimedOut
            | ErrorKind::Interrupted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::tests::{identity, offer};
    use crate::{IdentityField, SemanticIdentity};
    use fn64_runtime::multiplayer::transport::{
        LoopbackUdpTransport, UdpTransportError, UdpTransportEvent,
    };
    use fn64_runtime::multiplayer::wire::{HandshakeConfig, HandshakeMismatch};
    use fn64_runtime::multiplayer::{InputPollRequest, LockstepPollDigest};
    use fn64_runtime::{
        BrokeredInputSource, ContInput, ControllerInputSource, InputBundle, SimulationStateDigest,
    };

    type Runner = (LoopbackUdpTransport, BrokeredInputSource);

    fn connect(
        offers: [HandshakeConfig; 2],
        idle_limit: Duration,
    ) -> ([Runner; 2], std::thread::JoinHandle<BridgeReport>) {
        let runner_sockets = SEATS.map(|_| UdpSocket::bind("127.0.0.1:0").unwrap());
        let [host, guest] = runner_sockets.each_ref().map(|socket| SeatAddresses {
            listen: "127.0.0.1:0".parse().unwrap(),
            runner: socket.local_addr().unwrap(),
        });
        let bridge = LoopbackBridge::bind(offers[0].session, host, guest).unwrap();
        let listens = bridge.listen_addresses().unwrap();
        let worker = std::thread::spawn(move || bridge.run(idle_limit).unwrap());
        let mut sockets = runner_sockets.into_iter();
        let runners = SEATS.map(|seat| {
            LoopbackUdpTransport::connect(
                sockets.next().unwrap(),
                listens[seat as usize],
                seat,
                offers[seat as usize],
            )
            .unwrap()
        });
        (runners, worker)
    }

    const IDLE: Duration = Duration::from_secs(5);

    fn establish(runners: &mut [Runner; 2]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !runners.iter().all(|(runner, _)| runner.is_established()) {
            assert!(Instant::now() < deadline, "handshake never completed");
            for (runner, _) in runners.iter_mut() {
                if !runner.is_established() {
                    runner.tick().unwrap();
                }
                while runner.receive().unwrap() != UdpTransportEvent::Idle {}
            }
            pause();
        }
    }

    /// Receive until the transport ends the session.
    fn terminal_error(runner: &mut LoopbackUdpTransport, tick: bool) -> UdpTransportError {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "the session never ended");
            if let Err(error) = runner.receive() {
                return error;
            }
            if tick {
                if let Err(error) = runner.tick() {
                    return error;
                }
            }
            pause();
        }
    }

    #[test]
    fn a_runner_whose_peer_dies_behind_the_bridge_fails_and_closes_the_bridge() {
        let (mut runners, bridge) = connect([offer(identity()); 2], IDLE);
        establish(&mut runners);
        let [mut survivor, dead] = runners;
        drop(dead);
        assert!(matches!(
            terminal_error(&mut survivor.0, true),
            UdpTransportError::PeerSilent { .. }
        ));
        assert_eq!(
            bridge.join().unwrap().outcome,
            BridgeOutcome::Disconnected {
                by: NetplayPeer::Host,
                reason: DisconnectReason::RetryLimit
            }
        );
    }

    #[test]
    fn an_idle_bridge_disconnects_both_runners() {
        let (mut runners, bridge) = connect([offer(identity()); 2], Duration::from_millis(100));
        establish(&mut runners);
        for (runner, _) in &mut runners {
            assert!(matches!(
                terminal_error(runner, false),
                UdpTransportError::Disconnected(DisconnectReason::RetryLimit)
            ));
        }
        assert_eq!(bridge.join().unwrap().outcome, BridgeOutcome::Idle);
    }

    fn pause() {
        std::thread::sleep(Duration::from_millis(2));
    }

    #[test]
    fn two_runtime_transports_play_through_the_bridge() {
        const POLLS: u64 = 40;
        let config = offer(identity());
        let (mut runners, bridge) = connect([config; 2], IDLE);
        establish(&mut runners);
        let deadline = Instant::now() + Duration::from_secs(10);
        for poll in 0..POLLS {
            let ordinal = ControllerPollOrdinal::new(poll);
            for (seat, (runner, _)) in SEATS.into_iter().zip(&mut runners) {
                let pads = config.ownership.ports(seat).iter().map(|port| {
                    let button = (poll as u16) << 4 | port.index() as u16;
                    (
                        port,
                        ContInput {
                            button,
                            ..ContInput::default()
                        },
                    )
                });
                let bundle = InputBundle::try_new(config.session, ordinal, pads).unwrap();
                runner.queue_input(bundle).unwrap();
            }
            let mut consumed = [None; 2];
            while consumed.iter().any(Option::is_none) {
                assert!(Instant::now() < deadline, "poll {poll} never assembled");
                for (seat, (runner, source)) in runners.iter_mut().enumerate() {
                    runner.tick().unwrap();
                    while runner.receive().unwrap() != UdpTransportEvent::Idle {}
                    if consumed[seat].is_none() {
                        consumed[seat] = source
                            .take_for_poll(InputPollRequest::new(
                                config.session,
                                ordinal,
                                config.ports,
                            ))
                            .ok();
                    }
                }
                pause();
            }
            assert_eq!(consumed[0], consumed[1]);
            for (runner, _) in &mut runners {
                runner
                    .queue_digest(LockstepPollDigest {
                        session: config.session,
                        ordinal,
                        digest: SimulationStateDigest::from_bytes([poll as u8; 32]),
                    })
                    .unwrap();
                runner.tick().unwrap();
            }
        }
        for _ in 0..5 {
            pause();
            for (runner, _) in &mut runners {
                while runner.receive().unwrap() != UdpTransportEvent::Idle {}
            }
        }
        runners[0].0.disconnect(DisconnectReason::Finished).unwrap();
        let report = bridge.join().unwrap();
        assert_eq!(
            report.outcome,
            BridgeOutcome::Disconnected {
                by: NetplayPeer::Host,
                reason: DisconnectReason::Finished
            }
        );
        assert_eq!(
            (report.digests_compared, report.digest_mismatches),
            (POLLS, 0)
        );
    }

    #[test]
    fn a_rom_mismatch_ends_both_runtime_handshakes_with_the_rom_reason() {
        let other = SemanticIdentity {
            rom_sha256: [9; 32],
            ..identity()
        };
        let (mut runners, bridge) = connect([offer(identity()), offer(other)], IDLE);
        let deadline = Instant::now() + Duration::from_secs(10);
        for (runner, _) in &mut runners {
            runner.tick().unwrap();
        }
        for (runner, _) in &mut runners {
            let error = loop {
                assert!(Instant::now() < deadline, "no rejection arrived");
                match runner.receive() {
                    Ok(_) => pause(),
                    Err(error) => break error,
                }
            };
            assert!(matches!(
                error,
                UdpTransportError::HandshakeRejected(HandshakeMismatch::RomIdentity)
            ));
        }
        let BridgeOutcome::Refused(mismatch) = bridge.join().unwrap().outcome else {
            panic!("the bridge admitted two different ROMs");
        };
        assert_eq!(mismatch.field, IdentityField::Rom);
    }
}
