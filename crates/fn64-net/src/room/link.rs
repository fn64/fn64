//! RoomLink: the app shows its runner the room, and takes the drawer's
//! commands back.
//!
//! JSON lines over loopback TCP. The runner's first line is the match ID,
//! which only the process the app launched knows. Then the app sends a
//! [`RoomView`] whenever it changes and the runner sends [`RoomCommand`]s.

use super::message::MatchId;
use super::service::RoomCommand;
use super::view::RoomView;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const MAX_COMMAND_LINE: usize = 8 * 1024;
/// The runner's reader never blocks for long, so a full socket means a hung
/// runner.
const WRITE_TIMEOUT: Duration = Duration::from_millis(100);

struct Connection {
    stream: TcpStream,
    received: Vec<u8>,
    authenticated: bool,
}

/// Result of polling [`RoomLinkServer`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct LinkPoll {
    pub commands: Vec<RoomCommand>,
    /// True when a runner just authenticated and needs the current view.
    pub connected: bool,
    /// True when a previously authenticated runner link closed or errored.
    pub disconnected: bool,
}

/// The app's end.
pub(super) struct RoomLinkServer {
    listener: TcpListener,
    token: String,
    connection: Option<Connection>,
}

impl RoomLinkServer {
    pub fn bind(id: &MatchId) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            token: crate::hex(&id.0),
            connection: None,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Commands received since the last call, plus link connect/disconnect edges.
    pub fn poll(&mut self) -> LinkPoll {
        let authenticated = |link: &Self| {
            link.connection
                .as_ref()
                .is_some_and(|connection| connection.authenticated)
        };
        let before = authenticated(self);
        if !before {
            if let Ok((stream, _)) = self.listener.accept() {
                let ready = stream
                    .set_nonblocking(true)
                    .and_then(|()| stream.set_nodelay(true));
                self.connection = ready.ok().map(|()| Connection {
                    stream,
                    received: Vec::new(),
                    authenticated: false,
                });
            }
        }
        let commands = match &mut self.connection {
            None => Vec::new(),
            Some(connection) => connection.read(&self.token).unwrap_or_else(|_| {
                self.connection = None;
                Vec::new()
            }),
        };
        let after = authenticated(self);
        LinkPoll {
            commands,
            connected: after && !before,
            disconnected: before && !after,
        }
    }

    /// Push a view to the connected runner. Returns `true` if the authenticated
    /// connection dropped during the write.
    pub fn show(&mut self, view: &RoomView) -> bool {
        let Some(connection) = self.connection.as_mut().filter(|link| link.authenticated) else {
            return false;
        };
        let mut line = serde_json::to_vec(view).expect("a room view serializes");
        line.push(b'\n');
        if connection.write(&line).is_err() {
            self.connection = None;
            return true;
        }
        false
    }
}

impl Connection {
    fn read(&mut self, token: &str) -> io::Result<Vec<RoomCommand>> {
        let mut chunk = [0; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(size) => self.received.extend_from_slice(&chunk[..size]),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
            if self.received.len() > MAX_COMMAND_LINE {
                break;
            }
        }
        let mut commands = Vec::new();
        while let Some(end) = self.received.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.received.drain(..=end).collect();
            let line = &line[..end];
            if !self.authenticated {
                if line != token.as_bytes() {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                self.authenticated = true;
                continue;
            }
            commands.push(serde_json::from_slice(line)?);
        }
        if self.received.len() > MAX_COMMAND_LINE {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(commands)
    }

    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        self.stream.set_nonblocking(false)?;
        self.stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        self.stream.write_all(line)?;
        self.stream.set_nonblocking(true)
    }
}

/// The runner's end.
pub struct RoomLinkClient {
    stream: TcpStream,
    view: Arc<Mutex<Option<Arc<RoomView>>>>,
    connected: Arc<AtomicBool>,
}

impl RoomLinkClient {
    /// `changed` runs on a background thread after each new view, and once
    /// when the app goes away.
    pub fn connect(
        address: SocketAddr,
        session: &[u8; 16],
        changed: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        if !address.ip().is_loopback() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "the room link is loopback only",
            ));
        }
        let mut stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        stream.write_all(format!("{}\n", crate::hex(session)).as_bytes())?;
        let view = Arc::new(Mutex::new(None));
        let connected = Arc::new(AtomicBool::new(true));
        let reader = BufReader::new(stream.try_clone()?);
        let (latest, alive) = (Arc::clone(&view), Arc::clone(&connected));
        std::thread::Builder::new()
            .name("fn64-room-link".into())
            .spawn(move || {
                for line in reader.lines().map_while(Result::ok) {
                    match serde_json::from_str::<RoomView>(&line) {
                        Ok(next) => {
                            *latest.lock().unwrap_or_else(PoisonError::into_inner) =
                                Some(Arc::new(next));
                            changed();
                        }
                        Err(error) => {
                            eprintln!("[fn64-net] unreadable room view: {error}");
                            break;
                        }
                    }
                }
                alive.store(false, Ordering::Release);
                changed();
            })?;
        Ok(Self {
            stream,
            view,
            connected,
        })
    }

    pub fn connect_for_match(
        address: SocketAddr,
        session: &[u8; 16],
    ) -> io::Result<(Self, Arc<RoomView>)> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let client = Self::connect(address, session, move || {
            let _ = tx.try_send(());
        })?;
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .map_err(io::Error::other)?;
        let view = client
            .view()
            .filter(|view| {
                view.is_open()
                    && view.phase == super::MatchPhase::Preparing
                    && view.review_policy.is_none()
                    && view.link.is_some()
            })
            .ok_or_else(|| io::Error::other("no confirmed match"))?;
        Ok((client, view))
    }

    /// `None` until the app has sent the first view.
    pub fn view(&self) -> Option<Arc<RoomView>> {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn send(&self, command: &RoomCommand) -> io::Result<()> {
        let mut line = serde_json::to_vec(command)?;
        line.push(b'\n');
        (&self.stream).write_all(&line)
    }
}

impl Drop for RoomLinkClient {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::super::message::{ChatText, Hex};
    use super::*;
    use std::time::Instant;

    fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = check() {
                return value;
            }
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn online_cheats_runner_waits_for_confirmed_room_view() {
        use super::super::{
            HostSyncedCheats, LinkStats, MatchPhase, OnlineCheatsPolicy, RoomStatus,
        };
        let mut server = RoomLinkServer::bind(&Hex([4; 16])).unwrap();
        let address = server.local_addr().unwrap();
        let runner = std::thread::spawn(move || {
            RoomLinkClient::connect_for_match(address, &[4; 16]).unwrap()
        });
        until(|| server.poll().connected.then_some(()));
        let view = RoomView {
            status: RoomStatus::Open,
            phase: MatchPhase::Preparing,
            link: Some(LinkStats {
                delay_ms: 33,
                ping_ms: 12,
            }),
            cheats: OnlineCheatsPolicy::HostSynced(
                HostSyncedCheats::new("[Boost]\n80100000 0001\n".into(), Hex([7; 32])).unwrap(),
            ),
            ..RoomView::default()
        };
        assert!(!server.show(&view));
        let (_client, snapshot) = runner.join().unwrap();
        assert_eq!(*snapshot, view);
    }

    #[test]
    fn a_runner_sees_the_room_and_sends_commands_only_with_the_match_id() {
        let mut server = RoomLinkServer::bind(&Hex([4; 16])).unwrap();
        let address = server.local_addr().unwrap();
        let intruder = RoomLinkClient::connect(address, &[5; 16], || {}).unwrap();
        until(|| {
            assert_eq!(server.poll(), LinkPoll::default());
            (!intruder.is_connected()).then_some(())
        });
        assert_eq!(intruder.view(), None);

        let runner = RoomLinkClient::connect(address, &[4; 16], || {}).unwrap();
        until(|| server.poll().connected.then_some(()));
        let view = RoomView {
            code: "ABC234".into(),
            ..RoomView::default()
        };
        assert!(!server.show(&view));
        assert_eq!(*until(|| runner.view()), view);
        let commands = [
            RoomCommand::Chat(ChatText::new("line one").unwrap()),
            RoomCommand::LeaveRoom,
        ];
        for command in &commands {
            runner.send(command).unwrap();
        }
        let mut received = Vec::new();
        until(|| {
            received.extend(server.poll().commands);
            (received.len() == commands.len()).then_some(())
        });
        assert_eq!(received, commands);
        drop(runner);
        until(|| server.poll().disconnected.then_some(()));

        let runner2 = RoomLinkClient::connect(address, &[4; 16], || {}).unwrap();
        until(|| server.poll().connected.then_some(()));
        drop(server);
        until(|| (!runner2.is_connected()).then_some(()));
    }
}
