//! Unified lockstep transport abstraction: WebSocket relay + Direct LAN behind
//! one trait (`NetplayTransport`), with zero UDP hole punching.

use crate::server::{
    is_valid_room_code, BROADCAST_PEER, CTRL_ASSIGN_ID, CTRL_MAGIC, CTRL_PEER_JOINED,
    CTRL_PEER_LEFT, DATA_MAGIC, DEFAULT_MAX_PAYLOAD_BYTES,
};
use crate::ws::{client_handshake, read_ws_frame, write_ws_frame, WsError, OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("transport I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("WebSocket error: {0}")]
    Ws(#[from] WsError),
    #[error("invalid relay URL `{0}` (expected ws://host:port)")]
    InvalidUrl(String),
    #[error("invalid room code `{0}` (expected 6 chars in [2-9A-HJ-NP-Z])")]
    InvalidRoomCode(String),
    #[error("frame payload {len} exceeds transport cap {max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("transport closed")]
    Closed,
    #[error("timed out waiting for peer connection")]
    AcceptTimeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayRole {
    Host,
    Join,
}

impl RelayRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Join => "join",
        }
    }
}

/// One transport seam shared by WebSocket relay and Direct LAN lockstep sessions.
pub trait NetplayTransport: Send {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), TransportError>;
    fn try_recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError>;
    fn remote_peer_count(&self) -> usize;
    fn is_closed(&self) -> bool;
}

enum WsInbound {
    AssignedId(u8),
    PeerJoined(u8),
    PeerLeft(u8),
    Data { _src_peer: u8, payload: Vec<u8> },
    Closed,
}

/// WebSocket relay client talking to `fn64-relay-local` or `infra/fn64-relay`.
pub struct WsRelayTransport {
    writer: Arc<Mutex<TcpStream>>,
    rx: Receiver<WsInbound>,
    closed: Arc<AtomicBool>,
    reader_thread: Option<JoinHandle<()>>,
    local_peer_id: Option<u8>,
    remote_peers: BTreeSet<u8>,
    mask_seq: u32,
}

impl WsRelayTransport {
    pub fn connect(
        relay_url: &str,
        room_code: &str,
        role: RelayRole,
        token: &str,
    ) -> Result<Self, TransportError> {
        let code = room_code.trim().to_ascii_uppercase();
        if !is_valid_room_code(&code) {
            return Err(TransportError::InvalidRoomCode(code));
        }
        let (host_port, base_path) = parse_ws_url(relay_url)?;
        let mut stream = TcpStream::connect(&host_port)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;

        let query = if token.is_empty() {
            format!("role={}", role.as_str())
        } else {
            format!("role={}&token={token}", role.as_str())
        };
        let path = format!("{base_path}/room/{code}?{query}");
        let nonce = Instant::now().elapsed().as_nanos() as u64 ^ 0x464E_3634_5753_0001;
        client_handshake(&mut stream, &host_port, &path, nonce)?;

        let writer_stream = stream.try_clone()?;
        let writer = Arc::new(Mutex::new(writer_stream));
        let closed = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();

        let writer_pong = Arc::clone(&writer);
        let closed_bg = Arc::clone(&closed);
        let reader_thread = thread::Builder::new()
            .name("fn64-ws-client-rx".to_owned())
            .spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                while !closed_bg.load(Ordering::Acquire) {
                    match read_ws_frame(&mut stream, DEFAULT_MAX_PAYLOAD_BYTES) {
                        Ok((OPCODE_BINARY, payload)) => {
                            if payload.len() >= 3 && payload[0] == CTRL_MAGIC {
                                let ev = match payload[1] {
                                    CTRL_ASSIGN_ID => Some(WsInbound::AssignedId(payload[2])),
                                    CTRL_PEER_JOINED => Some(WsInbound::PeerJoined(payload[2])),
                                    CTRL_PEER_LEFT => Some(WsInbound::PeerLeft(payload[2])),
                                    _ => None,
                                };
                                if let Some(ev) = ev {
                                    if tx.send(ev).is_err() {
                                        break;
                                    }
                                }
                            } else if payload.len() >= 2 && payload[0] == DATA_MAGIC {
                                let src = payload[1];
                                let body = payload[2..].to_vec();
                                if tx
                                    .send(WsInbound::Data {
                                        _src_peer: src,
                                        payload: body,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Ok((OPCODE_PING, payload)) => {
                            if let Ok(mut w) = writer_pong.lock() {
                                let _ = write_ws_frame(
                                    &mut *w,
                                    OPCODE_PONG,
                                    &payload,
                                    Some([0x12, 0x34, 0x56, 0x78]),
                                );
                            }
                        }
                        Ok((OPCODE_PONG, _)) => {}
                        Ok((OPCODE_CLOSE, _)) => break,
                        Ok(_) => break,
                        Err(WsError::Io(e))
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
                let _ = tx.send(WsInbound::Closed);
            })?;

        Ok(Self {
            writer,
            rx,
            closed,
            reader_thread: Some(reader_thread),
            local_peer_id: None,
            remote_peers: BTreeSet::new(),
            mask_seq: 0x464E_3634,
        })
    }

    pub fn local_peer_id(&self) -> Option<u8> {
        self.local_peer_id
    }

    fn drain_control(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        loop {
            match self.rx.try_recv() {
                Ok(WsInbound::AssignedId(id)) => {
                    self.local_peer_id = Some(id);
                }
                Ok(WsInbound::PeerJoined(id)) => {
                    self.remote_peers.insert(id);
                }
                Ok(WsInbound::PeerLeft(id)) => {
                    self.remote_peers.remove(&id);
                }
                Ok(WsInbound::Data { payload, .. }) => return Ok(Some(payload)),
                Ok(WsInbound::Closed) => {
                    self.closed.store(true, Ordering::Release);
                    return Err(TransportError::Closed);
                }
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => {
                    self.closed.store(true, Ordering::Release);
                    return Err(TransportError::Closed);
                }
            }
        }
    }
}

impl NetplayTransport for WsRelayTransport {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError::Closed);
        }
        let wire_len = payload.len() + 2;
        if wire_len > DEFAULT_MAX_PAYLOAD_BYTES {
            return Err(TransportError::PayloadTooLarge {
                len: wire_len,
                max: DEFAULT_MAX_PAYLOAD_BYTES,
            });
        }
        let mut frame = Vec::with_capacity(wire_len);
        frame.push(DATA_MAGIC);
        frame.push(BROADCAST_PEER);
        frame.extend_from_slice(payload);
        self.mask_seq = self.mask_seq.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let mask = self.mask_seq.to_le_bytes();
        let mut writer = self.writer.lock().unwrap();
        write_ws_frame(&mut *writer, OPCODE_BINARY, &frame, Some(mask))?;
        Ok(())
    }

    fn try_recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        self.drain_control()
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
        self.closed.store(true, Ordering::Release);
        if let Ok(mut w) = self.writer.lock() {
            let _ = write_ws_frame(
                &mut *w,
                OPCODE_CLOSE,
                &1000u16.to_be_bytes(),
                Some([0xAB, 0xCD, 0xEF, 0x01]),
            );
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Direct LAN TCP framed lockstep transport (no UDP hole punching).
pub struct DirectLanTransport {
    writer: TcpStream,
    rx: Receiver<Option<Vec<u8>>>,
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
                Ok((stream, _)) => return Self::from_stream(stream),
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
        Self::from_stream(stream)
    }

    fn from_stream(stream: TcpStream) -> Result<Self, TransportError> {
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

    fn try_recv_frame(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        match self.rx.try_recv() {
            Ok(Some(frame)) => Ok(Some(frame)),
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

fn parse_ws_url(url: &str) -> Result<(String, String), TransportError> {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("ws://")
        .ok_or_else(|| TransportError::InvalidUrl(url.to_owned()))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp.to_owned(), format!("/{p}")),
        None => (rest.to_owned(), String::new()),
    };
    if host_port.is_empty() {
        return Err(TransportError::InvalidUrl(url.to_owned()));
    }
    Ok((host_port, path))
}
