//! Unified lockstep transport abstraction: WebSocket relay + Direct LAN behind
//! one trait (`NetplayTransport`), with zero UDP hole punching.

use crate::pow::{solve_pow, PowChallenge, MAX_POW_BITS};
use crate::server::{
    is_valid_room_code, is_valid_token, BROADCAST_PEER, CTRL_ASSIGN_ID, CTRL_BAN_PEER,
    CTRL_KICK_PEER, CTRL_MAGIC, CTRL_PEER_JOINED, CTRL_PEER_LEFT, CTRL_REMOVED, CTRL_ROOM_CREATED,
    DATA_MAGIC, DEFAULT_MAX_PAYLOAD_BYTES, REMOVAL_BANNED, REMOVAL_KICKED, WS_CLOSE_BANNED,
    WS_CLOSE_KICKED,
};
use crate::stream::{system_tls_config, ReadHalf, RelayStream, WriteHalf};
use crate::ws::{
    client_handshake_with_client_id, client_http_get, client_http_request, write_ws_frame, WsError,
    WsFrameReader, MAX_HTTP_RESPONSE_BYTES, OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use rustls::ClientConfig;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const READ_WAKE: Duration = Duration::from_millis(100);
/// Probe the relay this often, and give up on it after this much silence.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const RELAY_SILENCE_LIMIT: Duration = Duration::from_secs(20);

/// Sender ID of the listening side of a [`DirectLanTransport`].
const LAN_HOST: u8 = 0;
const LAN_GUEST: u8 = 1;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("transport I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("WebSocket error: {0}")]
    Ws(#[from] WsError),
    #[error("invalid relay URL `{0}` (expected ws://host[:port] or wss://host[:port])")]
    InvalidUrl(String),
    #[error("invalid room code `{0}` (expected 6 chars in [2-9A-HJ-NP-Z])")]
    InvalidRoomCode(String),
    #[error("invalid room secret (expected at most 64 chars in [A-Za-z0-9_-])")]
    InvalidSecret,
    #[error("frame payload {len} exceeds transport cap {max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("transport closed")]
    Closed,
    #[error("timed out waiting for peer connection")]
    AcceptTimeout,
    #[error("the relay did not assign a place in the room")]
    NotAdmitted,
    #[error("only the room host can moderate peers")]
    NotHost,
}

impl TransportError {
    /// The relay's HTTP status when it refused the connection.
    pub fn refused_status(&self) -> Option<u16> {
        match self {
            Self::Ws(WsError::HttpRejected { status, .. }) => Some(*status),
            _ => None,
        }
    }

    /// The relay's HTTP rejection body/headers when it refused the connection.
    pub fn refused_body(&self) -> Option<&str> {
        match self {
            Self::Ws(WsError::HttpRejected { body, .. }) => Some(body.as_str()),
            _ => None,
        }
    }
}

/// How to enter a relay room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomEntry<'a> {
    /// Ask the relay for a new room. A `private` one also gets a join key.
    Create { private: bool },
    /// Return to a room this caller created.
    Host { code: &'a str, host_secret: &'a str },
    Join {
        code: &'a str,
        join_key: Option<&'a str>,
    },
}

/// What the relay issued to a room's creator.
#[derive(Clone, PartialEq, Eq)]
pub struct RoomCredentials {
    pub code: String,
    pub host_secret: String,
    pub join_key: Option<String>,
}

impl std::fmt::Debug for RoomCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomCredentials")
            .field("code", &self.code)
            .field("private", &self.join_key.is_some())
            .finish_non_exhaustive()
    }
}

impl RoomCredentials {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let (code, mut rest) = bytes.split_at_checked(6)?;
        let mut secret = || {
            let (&len, tail) = rest.split_first()?;
            let (value, tail) = tail.split_at_checked(usize::from(len))?;
            rest = tail;
            String::from_utf8(value.to_vec()).ok()
        };
        let (host_secret, join_key) = (secret()?, secret()?);
        let code = String::from_utf8(code.to_vec()).ok()?;
        (rest.is_empty() && is_valid_room_code(&code)).then_some(Self {
            code,
            host_secret,
            join_key: Some(join_key).filter(|key| !key.is_empty()),
        })
    }
}

/// One transport seam shared by WebSocket relay and Direct LAN lockstep sessions.
pub trait NetplayTransport: Send {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), TransportError>;
    /// The next frame and the peer that sent it, as named by the transport
    /// rather than by the frame's own contents.
    fn try_recv_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, TransportError>;
    fn remote_peer_count(&self) -> usize;
    fn is_closed(&self) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalReason {
    KickedByHost,
    BannedFromRoom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayEvent {
    PeerJoined(u8),
    PeerLeft(u8),
    Data { from: u8, payload: Vec<u8> },
    Removed(RemovalReason),
}

enum WsInbound {
    AssignedId(u8),
    Created(RoomCredentials),
    Event(RelayEvent),
}

/// WebSocket relay client talking to `fn64-relay-local` or `infra/fn64-relay`.
pub struct WsRelayTransport {
    writer: Arc<Mutex<WriteHalf>>,
    rx: Receiver<WsInbound>,
    /// Received while waiting for admission.
    early: VecDeque<RelayEvent>,
    closed: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
    local_peer_id: u8,
    host_secret: Option<String>,
    credentials: Option<RoomCredentials>,
    remote_peers: BTreeSet<u8>,
}

impl WsRelayTransport {
    /// Connect and wait until the relay has admitted this peer.
    pub fn connect(relay_url: &str, entry: RoomEntry<'_>) -> Result<Self, TransportError> {
        Self::connect_with_client_id(relay_url, entry, None)
    }

    /// Connect with an optional room-scoped `X-Fn64-Client-Id` token.
    pub fn connect_with_client_id(
        relay_url: &str,
        entry: RoomEntry<'_>,
        client_id: Option<&str>,
    ) -> Result<Self, TransportError> {
        let url = RelayUrl::parse(relay_url)?;
        let tls = url.secure.then(system_tls_config).transpose()?;
        Self::open(&url, entry, client_id, tls)
    }

    /// [`Self::connect`] with the caller's TLS trust roots.
    pub fn connect_with_tls(
        relay_url: &str,
        entry: RoomEntry<'_>,
        tls: Arc<ClientConfig>,
    ) -> Result<Self, TransportError> {
        Self::open(&RelayUrl::parse(relay_url)?, entry, None, Some(tls))
    }

    fn open(
        url: &RelayUrl,
        entry: RoomEntry<'_>,
        client_id: Option<&str>,
        tls: Option<Arc<ClientConfig>>,
    ) -> Result<Self, TransportError> {
        if let Some(id) = client_id {
            if !is_valid_token(id) {
                return Err(TransportError::InvalidSecret);
            }
        }
        let (path, secret) = entry_request(entry)?;
        let full_path = format!("{}{path}", url.base_path);
        let (reader, writer) =
            match open_ws_upgrade(url, &full_path, secret, None, client_id, tls.as_ref()) {
                Ok(halves) => halves,
                Err(TransportError::Ws(WsError::HttpRejected { status: 428, .. }))
                    if matches!(entry, RoomEntry::Create { .. }) =>
                {
                    let challenge = fetch_pow_challenge(url, tls.as_ref())?;
                    if challenge.bits > MAX_POW_BITS {
                        return Err(TransportError::Ws(WsError::Handshake(format!(
                            "relay requested unsupported PoW difficulty {} bits",
                            challenge.bits
                        ))));
                    }
                    let pow_token = if challenge.bits > 0 {
                        if challenge.challenge.is_empty() {
                            return Err(TransportError::Ws(WsError::Handshake(
                                "relay returned empty PoW challenge".to_owned(),
                            )));
                        }
                        Some(solve_pow(&challenge.challenge, challenge.bits))
                    } else {
                        None
                    };
                    open_ws_upgrade(
                        url,
                        &full_path,
                        secret,
                        pow_token.as_deref(),
                        client_id,
                        tls.as_ref(),
                    )?
                }
                Err(error) => return Err(error),
            };
        reader.socket().set_read_timeout(Some(READ_WAKE))?;

        let writer = Arc::new(Mutex::new(writer));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let reader_thread = {
            let (writer, closed) = (Arc::clone(&writer), Arc::clone(&closed));
            thread::Builder::new()
                .name("fn64-ws-client-rx".to_owned())
                .spawn(move || {
                    receive_frames(reader, &writer, &closed, &tx);
                    closed.store(true, Ordering::Release);
                })?
        };
        let host_secret = match entry {
            RoomEntry::Host { host_secret, .. } => Some(host_secret.to_owned()),
            _ => None,
        };
        let mut transport = Self {
            writer,
            rx,
            early: VecDeque::new(),
            closed,
            reader_thread: Some(reader_thread),
            local_peer_id: 0,
            host_secret,
            credentials: None,
            remote_peers: BTreeSet::new(),
        };
        transport.await_admission(matches!(entry, RoomEntry::Create { .. }))?;
        Ok(transport)
    }

    fn await_admission(&mut self, creating: bool) -> Result<(), TransportError> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut assigned = false;
        while !assigned || (creating && self.credentials.is_none()) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(WsInbound::AssignedId(id)) => {
                    self.local_peer_id = id;
                    assigned = true;
                }
                Ok(WsInbound::Created(credentials)) => {
                    self.host_secret = Some(credentials.host_secret.clone());
                    self.credentials = Some(credentials);
                }
                Ok(WsInbound::Event(event)) => self.early.push_back(event),
                Err(RecvTimeoutError::Timeout) => return Err(TransportError::NotAdmitted),
                Err(RecvTimeoutError::Disconnected) => return Err(TransportError::Closed),
            }
        }
        Ok(())
    }

    /// This peer's ID in the room; the host is always 0.
    pub fn local_peer_id(&self) -> u8 {
        self.local_peer_id
    }

    /// Present only on the connection that created the room.
    pub fn credentials(&self) -> Option<&RoomCredentials> {
        self.credentials.as_ref()
    }

    /// Host secret when this connection is the authenticated room host (`peer_id == 0`).
    pub fn host_secret(&self) -> Option<&str> {
        self.host_secret
            .as_deref()
            .filter(|_| self.local_peer_id == 0)
    }

    /// The next membership change or data frame, in relay order.
    pub fn try_event(&mut self) -> Result<Option<RelayEvent>, TransportError> {
        let event = loop {
            if let Some(event) = self.early.pop_front() {
                break event;
            }
            match self.rx.try_recv() {
                Ok(WsInbound::Event(event)) => break event,
                Ok(WsInbound::AssignedId(_) | WsInbound::Created(_)) => {}
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err(TransportError::Closed),
            }
        };
        match event {
            RelayEvent::PeerJoined(id) => {
                self.remote_peers.insert(id);
            }
            RelayEvent::PeerLeft(id) => {
                self.remote_peers.remove(&id);
            }
            RelayEvent::Data { .. } | RelayEvent::Removed(_) => {}
        }
        Ok(Some(event))
    }

    /// Host-only: ask the relay to evict `target_peer_id` with `kicked_by_host`.
    pub fn kick_peer(&mut self, target_peer_id: u8) -> Result<(), TransportError> {
        self.send_moderation(CTRL_KICK_PEER, target_peer_id)
    }

    /// Host-only: ask the relay to evict AND room-ban `target_peer_id` (`banned_from_room`).
    pub fn ban_peer(&mut self, target_peer_id: u8) -> Result<(), TransportError> {
        self.send_moderation(CTRL_BAN_PEER, target_peer_id)
    }

    fn send_moderation(&mut self, opcode: u8, target_peer_id: u8) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let Some(secret) = self.host_secret.as_deref().filter(|_| self.local_peer_id == 0) else {
            return Err(TransportError::NotHost);
        };
        let secret_bytes = secret.as_bytes();
        let mut frame = Vec::with_capacity(4 + secret_bytes.len());
        frame.extend([CTRL_MAGIC, opcode, target_peer_id, secret_bytes.len() as u8]);
        frame.extend_from_slice(secret_bytes);
        if let Err(error) = send_client_frame(&self.writer, OPCODE_BINARY, &frame) {
            self.closed.store(true, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }

    /// Send a raw binary WebSocket payload (used by protocol conformance tests).
    #[doc(hidden)]
    pub fn send_raw_binary(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if let Err(error) = send_client_frame(&self.writer, OPCODE_BINARY, frame) {
            self.closed.store(true, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }

    /// Send to one peer, or to everyone when `to` is `None`.
    pub fn send_to(&mut self, to: Option<u8>, payload: &[u8]) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let len = payload.len() + 2;
        if len > DEFAULT_MAX_PAYLOAD_BYTES {
            return Err(TransportError::PayloadTooLarge {
                len,
                max: DEFAULT_MAX_PAYLOAD_BYTES,
            });
        }
        let mut frame = Vec::with_capacity(len);
        frame.extend([DATA_MAGIC, to.unwrap_or(BROADCAST_PEER)]);
        frame.extend_from_slice(payload);
        if let Err(error) = send_client_frame(&self.writer, OPCODE_BINARY, &frame) {
            // A partly written frame cannot be resumed.
            self.closed.store(true, Ordering::Release);
            return Err(error.into());
        }
        Ok(())
    }
}

fn entry_request(entry: RoomEntry<'_>) -> Result<(String, Option<&str>), TransportError> {
    let (code, role, secret) = match entry {
        RoomEntry::Create { private } => {
            return Ok((format!("/room?role=host&private={}", u8::from(private)), None))
        }
        RoomEntry::Host { code, host_secret } => (code, "host", Some(host_secret)),
        RoomEntry::Join { code, join_key } => (code, "join", join_key),
    };
    let code = code.trim().to_ascii_uppercase();
    if !is_valid_room_code(&code) {
        return Err(TransportError::InvalidRoomCode(code));
    }
    if !is_valid_token(secret.unwrap_or("")) {
        return Err(TransportError::InvalidSecret);
    }
    Ok((format!("/room/{code}?role={role}"), secret))
}

fn open_stream(
    url: &RelayUrl,
    tls: Option<&Arc<ClientConfig>>,
) -> Result<(ReadHalf, WriteHalf), TransportError> {
    let socket = connect_any(&url.host, url.port)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    socket.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let stream = match tls.filter(|_| url.secure) {
        Some(config) => RelayStream::tls(socket, &url.host, Arc::clone(config))?,
        None => RelayStream::Plain(socket),
    };
    Ok(stream.split()?)
}

fn open_ws_upgrade(
    url: &RelayUrl,
    full_path: &str,
    secret: Option<&str>,
    pow: Option<&str>,
    client_id: Option<&str>,
    tls: Option<&Arc<ClientConfig>>,
) -> Result<(ReadHalf, WriteHalf), TransportError> {
    let (mut reader, mut writer) = open_stream(url, tls)?;
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(no_randomness)?;
    client_handshake_with_client_id(
        &mut reader,
        &mut writer,
        &url.authority,
        full_path,
        secret,
        pow,
        client_id,
        nonce,
    )?;
    Ok((reader, writer))
}

fn fetch_pow_challenge(
    url: &RelayUrl,
    tls: Option<&Arc<ClientConfig>>,
) -> Result<PowChallenge, TransportError> {
    let (mut reader, mut writer) = open_stream(url, tls)?;
    let path = format!("{}/challenge", url.base_path);
    let (status, body) = client_http_get(&mut reader, &mut writer, &url.authority, &path)?;
    if status != 200 {
        return Err(TransportError::Ws(WsError::HttpRejected { status, body }));
    }
    serde_json::from_str::<PowChallenge>(&body).map_err(|error| {
        TransportError::Ws(WsError::Handshake(format!(
            "invalid /challenge JSON: {error}"
        )))
    })
}

fn no_randomness(error: getrandom::Error) -> io::Error {
    io::Error::other(error.to_string())
}

fn connect_any(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host} has no address"));
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(socket) => return Ok(socket),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn send_client_frame(writer: &Mutex<WriteHalf>, opcode: u8, payload: &[u8]) -> io::Result<()> {
    // Client masking protects intermediaries from chosen plaintext, so each
    // frame needs an unpredictable key.
    let mut mask = [0; 4];
    getrandom::fill(&mut mask).map_err(no_randomness)?;
    let mut writer = writer.lock().unwrap_or_else(|error| error.into_inner());
    write_ws_frame(&mut *writer, opcode, payload, Some(mask))
}

/// Returns when the connection ends; dropping `tx` then tells the transport.
fn receive_frames(
    reader: ReadHalf,
    writer: &Mutex<WriteHalf>,
    closed: &AtomicBool,
    tx: &Sender<WsInbound>,
) {
    let mut frames = WsFrameReader::new(reader, DEFAULT_MAX_PAYLOAD_BYTES);
    let mut last_received = Instant::now();
    let mut last_probe = last_received;
    let mut saw_removed_notice = false;
    while !closed.load(Ordering::Acquire) {
        let received = frames.next_frame();
        let now = Instant::now();
        if received.is_ok() {
            last_received = now;
        }
        if now - last_received >= RELAY_SILENCE_LIMIT {
            return;
        }
        if now - last_probe >= KEEPALIVE_INTERVAL {
            last_probe = now;
            if send_client_frame(writer, OPCODE_PING, b"fn64").is_err() {
                return;
            }
        }
        let inbound = match received {
            Ok((OPCODE_BINARY, payload)) => {
                let decoded = decode_inbound(&payload);
                if matches!(decoded, Some(WsInbound::Event(RelayEvent::Removed(_)))) {
                    saw_removed_notice = true;
                }
                decoded
            }
            Ok((OPCODE_CLOSE, payload)) => {
                if !saw_removed_notice && payload.len() >= 2 {
                    let code = u16::from_be_bytes([payload[0], payload[1]]);
                    let reason = match code {
                        WS_CLOSE_KICKED => Some(RemovalReason::KickedByHost),
                        WS_CLOSE_BANNED => Some(RemovalReason::BannedFromRoom),
                        _ => None,
                    };
                    if let Some(reason) = reason {
                        let _ = tx.send(WsInbound::Event(RelayEvent::Removed(reason)));
                    }
                }
                return;
            }
            Ok((OPCODE_PING, payload)) => {
                if send_client_frame(writer, OPCODE_PONG, &payload).is_err() {
                    return;
                }
                None
            }
            Ok((OPCODE_PONG, _)) => None,
            Err(WsError::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Ok(_) | Err(_) => return,
        };
        if inbound.is_some_and(|inbound| tx.send(inbound).is_err()) {
            return;
        }
    }
}

fn decode_inbound(frame: &[u8]) -> Option<WsInbound> {
    match *frame {
        [CTRL_MAGIC, CTRL_ASSIGN_ID, id] => Some(WsInbound::AssignedId(id)),
        [CTRL_MAGIC, CTRL_PEER_JOINED, id] => Some(WsInbound::Event(RelayEvent::PeerJoined(id))),
        [CTRL_MAGIC, CTRL_PEER_LEFT, id] => Some(WsInbound::Event(RelayEvent::PeerLeft(id))),
        [CTRL_MAGIC, CTRL_REMOVED, REMOVAL_KICKED] => Some(WsInbound::Event(
            RelayEvent::Removed(RemovalReason::KickedByHost),
        )),
        [CTRL_MAGIC, CTRL_REMOVED, REMOVAL_BANNED] => Some(WsInbound::Event(
            RelayEvent::Removed(RemovalReason::BannedFromRoom),
        )),
        [CTRL_MAGIC, CTRL_ROOM_CREATED, ref body @ ..] => {
            RoomCredentials::decode(body).map(WsInbound::Created)
        }
        [DATA_MAGIC, from, ref payload @ ..] => Some(WsInbound::Event(RelayEvent::Data {
            from,
            payload: payload.to_vec(),
        })),
        _ => None,
    }
}

impl NetplayTransport for WsRelayTransport {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), TransportError> {
        self.send_to(None, payload)
    }

    fn try_recv_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, TransportError> {
        loop {
            match self.try_event()? {
                Some(RelayEvent::Data { from, payload }) => return Ok(Some((from, payload))),
                Some(
                    RelayEvent::PeerJoined(_) | RelayEvent::PeerLeft(_) | RelayEvent::Removed(_),
                ) => {}
                None => return Ok(None),
            }
        }
    }

    fn remote_peer_count(&self) -> usize {
        self.remote_peers.len()
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl Drop for WsRelayTransport {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = send_client_frame(&self.writer, OPCODE_CLOSE, &1000u16.to_be_bytes());
        }
        self.writer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .shutdown();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Direct LAN TCP framed lockstep transport (no UDP hole punching).
pub struct DirectLanTransport {
    writer: TcpStream,
    rx: Receiver<Option<Vec<u8>>>,
    remote_id: u8,
    closed: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
}

impl DirectLanTransport {
    pub fn host_listen(bind_addr: SocketAddr) -> io::Result<TcpListener> {
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    pub fn host_accept(listener: &TcpListener, timeout: Duration) -> Result<Self, TransportError> {
        let deadline = Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Self::from_stream(stream, LAN_GUEST),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(TransportError::AcceptTimeout);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(TransportError::Io(e)),
            }
        }
    }

    pub fn connect(remote_addr: SocketAddr) -> Result<Self, TransportError> {
        let stream = TcpStream::connect(remote_addr)?;
        Self::from_stream(stream, LAN_HOST)
    }

    fn from_stream(stream: TcpStream, remote_id: u8) -> Result<Self, TransportError> {
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        let writer = stream.try_clone()?;
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let closed_bg = Arc::clone(&closed);

        let reader_thread = thread::Builder::new()
            .name("fn64-lan-rx".to_owned())
            .spawn(move || {
                let mut reader = stream;
                let _ = reader.set_read_timeout(Some(Duration::from_millis(100)));
                while !closed_bg.load(Ordering::Acquire) {
                    let mut len_buf = [0u8; 4];
                    match reader.read_exact(&mut len_buf) {
                        Ok(()) => {
                            let len = u32::from_be_bytes(len_buf) as usize;
                            if len == 0 || len > DEFAULT_MAX_PAYLOAD_BYTES {
                                break;
                            }
                            let mut payload = vec![0u8; len];
                            if reader.read_exact(&mut payload).is_err() {
                                break;
                            }
                            if tx.send(Some(payload)).is_err() {
                                break;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                closed_bg.store(true, Ordering::Release);
                let _ = tx.send(None);
            })?;

        Ok(Self {
            writer,
            rx,
            remote_id,
            closed,
            reader_thread: Some(reader_thread),
        })
    }
}

impl NetplayTransport for DirectLanTransport {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        if payload.is_empty() || payload.len() > DEFAULT_MAX_PAYLOAD_BYTES {
            return Err(TransportError::PayloadTooLarge {
                len: payload.len(),
                max: DEFAULT_MAX_PAYLOAD_BYTES,
            });
        }
        let len_bytes = (payload.len() as u32).to_be_bytes();
        self.writer.write_all(&len_bytes)?;
        self.writer.write_all(payload)?;
        self.writer.flush()?;
        Ok(())
    }

    fn try_recv_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>, TransportError> {
        match self.rx.try_recv() {
            Ok(Some(frame)) => Ok(Some((self.remote_id, frame))),
            Ok(None) | Err(TryRecvError::Disconnected) => {
                self.closed.store(true, Ordering::Release);
                Err(TransportError::Closed)
            }
            Err(TryRecvError::Empty) => Ok(None),
        }
    }

    fn remote_peer_count(&self) -> usize {
        usize::from(!self.is_closed())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl Drop for DirectLanTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Send a bounded HTTP/1.1 request (`GET`, `PUT`, `DELETE`) to a relay URL.
/// Accepts `ws://`, `wss://`, `http://`, and `https://` base URLs so callers
/// can use the same configured relay endpoint for both WebSocket rooms and
/// plain HTTP endpoints such as `/lobby`.
pub fn relay_http_request(
    relay_url: &str,
    method: &str,
    path_and_query: &str,
    bearer_secret: Option<&str>,
    json_body: Option<&[u8]>,
    tls_override: Option<Arc<ClientConfig>>,
) -> Result<(u16, String), TransportError> {
    let url = RelayUrl::parse_http_or_ws(relay_url)?;
    let tls = match tls_override {
        Some(cfg) if url.secure => Some(cfg),
        _ => url.secure.then(system_tls_config).transpose()?,
    };
    let (mut reader, mut writer) = open_stream(&url, tls.as_ref())?;
    let full_path = format!("{}{path_and_query}", url.base_path);
    let resp = client_http_request(
        &mut reader,
        &mut writer,
        method,
        &url.authority,
        &full_path,
        bearer_secret,
        json_body,
        MAX_HTTP_RESPONSE_BYTES,
    )?;
    Ok(resp)
}

struct RelayUrl {
    secure: bool,
    /// Host without brackets, for resolution and certificate checks.
    host: String,
    port: u16,
    /// `Host` header value.
    authority: String,
    base_path: String,
}

impl RelayUrl {
    fn parse(url: &str) -> Result<Self, TransportError> {
        Self::parse_inner(url, false)
    }

    fn parse_http_or_ws(url: &str) -> Result<Self, TransportError> {
        Self::parse_inner(url, true)
    }

    fn parse_inner(url: &str, allow_http: bool) -> Result<Self, TransportError> {
        let invalid = || TransportError::InvalidUrl(url.to_owned());
        let (scheme, rest) = url.trim().split_once("://").ok_or_else(invalid)?;
        let secure = match scheme {
            "ws" => false,
            "wss" => true,
            "http" if allow_http => false,
            "https" if allow_http => true,
            _ => return Err(invalid()),
        };
        let rest = rest.trim_end_matches('/');
        let (authority, base_path) = rest
            .find('/')
            .map_or((rest, ""), |slash| rest.split_at(slash));
        let bracketed = authority.ends_with(']');
        let (host, port) = match authority.rsplit_once(':').filter(|_| !bracketed) {
            Some((host, port)) => (host, port.parse().map_err(|_| invalid())?),
            None => (authority, if secure { 443 } else { 80 }),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let printable = |text: &str| text.bytes().all(|byte| byte.is_ascii_graphic());
        if host.is_empty() || !printable(rest) || rest.contains(['@', '?', '#']) {
            return Err(invalid());
        }
        Ok(Self {
            secure,
            host: host.to_owned(),
            port,
            authority: authority.to_owned(),
            base_path: base_path.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_urls_pick_scheme_defaults_and_refuse_everything_else() {
        let parsed = |url| {
            let url = RelayUrl::parse(url).unwrap();
            (url.secure, url.host, url.port, url.base_path)
        };
        assert_eq!(
            parsed("wss://relay.example.com/"),
            (true, "relay.example.com".into(), 443, "".into())
        );
        assert_eq!(
            parsed("ws://127.0.0.1:8787/v1"),
            (false, "127.0.0.1".into(), 8787, "/v1".into())
        );
        assert_eq!(parsed("ws://[::1]"), (false, "::1".into(), 80, "".into()));
        assert_eq!(parsed("wss://[::1]:9"), (true, "::1".into(), 9, "".into()));
        for url in [
            "https://relay.example.com",
            "relay.example.com",
            "ws://",
            "ws://a:b",
            "ws://user@host",
            "ws://host/\r\nX: 1",
        ] {
            assert!(RelayUrl::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn credentials_decode_only_from_an_exact_frame() {
        let frame = b"ABC234\x03abc\x00";
        let credentials = RoomCredentials::decode(frame).unwrap();
        assert_eq!(credentials.code, "ABC234");
        assert_eq!(credentials.host_secret, "abc");
        assert_eq!(credentials.join_key, None);
        assert!(!format!("{credentials:?}").contains("abc"));
        for len in 0..frame.len() {
            assert_eq!(RoomCredentials::decode(&frame[..len]), None);
        }
        assert_eq!(RoomCredentials::decode(b"ABC234\x03abc\x00x"), None);
    }
}
