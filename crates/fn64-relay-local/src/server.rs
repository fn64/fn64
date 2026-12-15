//! Game-blind Rust WebSocket relay mirroring `infra/fn64-relay`.
//!
//! Enforces the same wire framing (`0xF6` control, `0xF7` data) and resource
//! caps (room code format, max rooms, max peers per room, max payload size,
//! per-IP cap with IPv6 `/64` bucket normalization, room token, idle TTL,
//! per-peer message rate cap).

use crate::ws::{
    read_server_upgrade, read_ws_frame, write_http_error, write_server_upgrade_accept,
    write_ws_frame, WsError, OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const CTRL_MAGIC: u8 = 0xF6;
pub const DATA_MAGIC: u8 = 0xF7;
pub const CTRL_ASSIGN_ID: u8 = 0x01;
pub const CTRL_PEER_JOINED: u8 = 0x02;
pub const CTRL_PEER_LEFT: u8 = 0x03;
pub const BROADCAST_PEER: u8 = 0xFF;

pub const DEFAULT_MAX_PEERS_PER_ROOM: usize = 4;
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 143_360; // 140 KiB
pub const DEFAULT_MAX_ROOMS: usize = 256;
pub const DEFAULT_MAX_CONNS_PER_IP: usize = 6;
pub const DEFAULT_MAX_MSGS_PER_SEC: u32 = 240;
pub const DEFAULT_IDLE_ROOM_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub max_rooms: usize,
    pub max_peers_per_room: usize,
    pub max_payload_bytes: usize,
    pub max_conns_per_ip: usize,
    pub max_msgs_per_sec: u32,
    pub idle_room_ttl: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            max_rooms: DEFAULT_MAX_ROOMS,
            max_peers_per_room: DEFAULT_MAX_PEERS_PER_ROOM,
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            max_conns_per_ip: DEFAULT_MAX_CONNS_PER_IP,
            max_msgs_per_sec: DEFAULT_MAX_MSGS_PER_SEC,
            idle_room_ttl: DEFAULT_IDLE_ROOM_TTL,
        }
    }
}

/// The time the relay uses for room activity and idle-room eviction. Production reads the
/// system clock; a test passes a [`ManualClock`] so a room's age is what the test says it is,
/// not how fast the host ran the steps in between.
pub trait RelayClock: Send + Sync {
    fn now(&self) -> Instant;
}

pub struct SystemClock;

impl RelayClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A clock that moves only when [`ManualClock::advance`] is called.
#[derive(Clone)]
pub struct ManualClock(Arc<Mutex<Instant>>);

impl ManualClock {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    pub fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayClock for ManualClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

pub fn is_valid_room_code(code: &str) -> bool {
    code.len() == 6
        && code.bytes().all(|b| {
            matches!(
                b,
                b'2'..=b'9' | b'A'..=b'H' | b'J'..=b'N' | b'P'..=b'Z'
            )
        })
}

pub fn is_valid_token(token: &str) -> bool {
    token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Normalize client IP so IPv6 hosts share their `/64` rate-limit bucket.
pub fn normalize_ip_bucket(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            format!(
                "{:04x}:{:04x}:{:04x}:{:04x}::/64",
                seg[0], seg[1], seg[2], seg[3]
            )
        }
    }
}

struct PeerHandle {
    writer: Arc<Mutex<TcpStream>>,
    ip_bucket: String,
}

struct RoomState {
    token: String,
    peers: HashMap<u8, PeerHandle>,
    last_activity: Instant,
}

struct RelayState {
    config: RelayConfig,
    clock: Arc<dyn RelayClock>,
    rooms: HashMap<String, RoomState>,
    ip_counts: HashMap<String, usize>,
}

impl RelayState {
    fn evict_idle_rooms(&mut self) {
        let now = self.clock.now();
        let ttl = self.config.idle_room_ttl;
        let expired: Vec<String> = self
            .rooms
            .iter()
            .filter(|(_, room)| now.saturating_duration_since(room.last_activity) >= ttl)
            .map(|(code, _)| code.clone())
            .collect();
        for code in expired {
            if let Some(room) = self.rooms.remove(&code) {
                for (_, peer) in room.peers {
                    if let Ok(mut stream) = peer.writer.lock() {
                        let _ = write_ws_frame(&mut *stream, OPCODE_CLOSE, &1001u16.to_be_bytes(), None);
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                    decrement_ip(&mut self.ip_counts, &peer.ip_bucket);
                }
            }
        }
    }
}

fn decrement_ip(ip_counts: &mut HashMap<String, usize>, bucket: &str) {
    if let Some(count) = ip_counts.get_mut(bucket) {
        if *count <= 1 {
            ip_counts.remove(bucket);
        } else {
            *count -= 1;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayMetrics {
    pub active_rooms: usize,
    pub active_peers: usize,
}

/// Self-hostable & CI local WebSocket relay server.
pub struct LocalRelayServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<RelayState>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl LocalRelayServer {
    pub fn bind(addr: SocketAddr, config: RelayConfig) -> io::Result<Self> {
        Self::bind_with_clock(addr, config, Arc::new(SystemClock))
    }

    pub fn bind_with_clock(
        addr: SocketAddr,
        config: RelayConfig,
        clock: Arc<dyn RelayClock>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let bound_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(RelayState {
            config,
            clock,
            rooms: HashMap::new(),
            ip_counts: HashMap::new(),
        }));

        let stop_bg = Arc::clone(&stop);
        let state_bg = Arc::clone(&state);
        let accept_thread = thread::Builder::new()
            .name("fn64-relay-accept".to_owned())
            .spawn(move || {
                let mut last_sweep = Instant::now();
                while !stop_bg.load(Ordering::Acquire) {
                    if last_sweep.elapsed() >= Duration::from_millis(250) {
                        if let Ok(mut guard) = state_bg.lock() {
                            guard.evict_idle_rooms();
                        }
                        last_sweep = Instant::now();
                    }
                    match listener.accept() {
                        Ok((stream, peer_addr)) => {
                            let state_conn = Arc::clone(&state_bg);
                            let stop_conn = Arc::clone(&stop_bg);
                            let _ = thread::Builder::new()
                                .name("fn64-relay-peer".to_owned())
                                .spawn(move || {
                                    handle_connection(stream, peer_addr, state_conn, stop_conn);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            addr: bound_addr,
            stop,
            state,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn ws_base_url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    pub fn metrics(&self) -> RelayMetrics {
        let guard = self.state.lock().unwrap();
        let active_peers = guard.rooms.values().map(|r| r.peers.len()).sum();
        RelayMetrics {
            active_rooms: guard.rooms.len(),
            active_peers,
        }
    }

    /// Force an immediate idle-room eviction pass (useful for deterministic TTL tests).
    pub fn sweep_idle_now(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.evict_idle_rooms();
        }
    }

    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        // Close all live peer sockets so peer threads exit promptly.
        if let Ok(mut guard) = self.state.lock() {
            for (_, room) in guard.rooms.drain() {
                for (_, peer) in room.peers {
                    if let Ok(stream) = peer.writer.lock() {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
            guard.ip_counts.clear();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LocalRelayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.state.lock() {
            for (_, room) in guard.rooms.drain() {
                for (_, peer) in room.peers {
                    if let Ok(stream) = peer.writer.lock() {
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
            guard.ip_counts.clear();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn parse_room_path(path_and_query: &str) -> Result<(String, String, String), (u16, &'static str)> {
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, q),
        None => (path_and_query, ""),
    };
    let Some(raw_code) = path.strip_prefix("/room/") else {
        return Err((404, "Not Found"));
    };
    if raw_code.contains('/') {
        return Err((404, "Not Found"));
    }
    let room_code = raw_code.to_ascii_uppercase();
    if !is_valid_room_code(&room_code) {
        return Err((400, "Invalid room code"));
    }
    let mut role = "join".to_owned();
    let mut token = String::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "role" => role = v.to_owned(),
                "token" => token = v.to_owned(),
                _ => {}
            }
        }
    }
    if role != "host" && role != "join" {
        return Err((400, "Invalid role"));
    }
    if !is_valid_token(&token) {
        return Err((400, "Invalid token"));
    }
    Ok((room_code, role, token))
}

fn handle_connection(
    mut stream: TcpStream,
    peer_addr: SocketAddr,
    state: Arc<Mutex<RelayState>>,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

    let upgrade = match read_server_upgrade(&mut stream) {
        Ok(u) => u,
        Err(_) => {
            write_http_error(&mut stream, 426, "Upgrade Required", "Expected WebSocket upgrade");
            return;
        }
    };

    let (room_code, role, token) = match parse_room_path(&upgrade.path_and_query) {
        Ok(v) => v,
        Err((code, msg)) => {
            write_http_error(&mut stream, code, msg, msg);
            return;
        }
    };

    let client_ip = upgrade
        .forwarded_for
        .as_deref()
        .and_then(|s| s.parse::<IpAddr>().ok())
        .unwrap_or_else(|| peer_addr.ip());
    let ip_bucket = normalize_ip_bucket(client_ip);

    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let writer = Arc::new(Mutex::new(writer_stream));

    let (peer_id, existing_writers, max_payload, max_msgs_per_sec) = {
        let mut guard = state.lock().unwrap();
        let now = guard.clock.now();
        guard.evict_idle_rooms();

        let ip_count = guard.ip_counts.get(&ip_bucket).copied().unwrap_or(0);
        if ip_count >= guard.config.max_conns_per_ip {
            write_http_error(&mut stream, 429, "Too Many Requests", "Per-IP cap exceeded");
            return;
        }

        let max_peers = guard.config.max_peers_per_room.clamp(2, 4);
        let max_rooms = guard.config.max_rooms;
        let max_payload = guard.config.max_payload_bytes;
        let max_msgs = guard.config.max_msgs_per_sec;

        if role == "host" {
            if !guard.rooms.contains_key(&room_code) && guard.rooms.len() >= max_rooms {
                write_http_error(&mut stream, 503, "Service Unavailable", "Room capacity reached");
                return;
            }
            if guard
                .rooms
                .get(&room_code)
                .is_some_and(|r| r.peers.contains_key(&0))
            {
                write_http_error(&mut stream, 409, "Conflict", "Room already has a host");
                return;
            }
        } else {
            let Some(room) = guard.rooms.get(&room_code) else {
                write_http_error(&mut stream, 404, "Not Found", "Room not found");
                return;
            };
            if !room.peers.contains_key(&0) {
                write_http_error(&mut stream, 404, "Not Found", "Room has no active host");
                return;
            }
            if room.token != token {
                write_http_error(&mut stream, 403, "Forbidden", "Room token mismatch");
                return;
            }
            if room.peers.len() >= max_peers {
                write_http_error(&mut stream, 409, "Conflict", "Room is full");
                return;
            }
        }

        if write_server_upgrade_accept(&mut stream, &upgrade.client_key).is_err() {
            return;
        }

        let room = guard
            .rooms
            .entry(room_code.clone())
            .or_insert_with(|| RoomState {
                token: token.clone(),
                peers: HashMap::new(),
                last_activity: now,
            });
        room.last_activity = now;

        let assigned_id: u8 = if role == "host" {
            0
        } else {
            (1..(max_peers as u8))
                .find(|id| !room.peers.contains_key(id))
                .expect("checked room capacity above")
        };

        let existing: Vec<(u8, Arc<Mutex<TcpStream>>)> = room
            .peers
            .iter()
            .map(|(&id, p)| (id, Arc::clone(&p.writer)))
            .collect();

        room.peers.insert(
            assigned_id,
            PeerHandle {
                writer: Arc::clone(&writer),
                ip_bucket: ip_bucket.clone(),
            },
        );
        *guard.ip_counts.entry(ip_bucket.clone()).or_insert(0) += 1;

        (assigned_id, existing, max_payload, max_msgs)
    };

    // Send CTRL_ASSIGN_ID + existing peers to new client, and CTRL_PEER_JOINED to existing peers.
    if let Ok(mut w) = writer.lock() {
        let _ = write_ws_frame(&mut *w, OPCODE_BINARY, &[CTRL_MAGIC, CTRL_ASSIGN_ID, peer_id], None);
        for &(existing_id, _) in &existing_writers {
            let _ = write_ws_frame(
                &mut *w,
                OPCODE_BINARY,
                &[CTRL_MAGIC, CTRL_PEER_JOINED, existing_id],
                None,
            );
        }
    }
    for (_, existing_w) in existing_writers {
        if let Ok(mut w) = existing_w.lock() {
            let _ = write_ws_frame(
                &mut *w,
                OPCODE_BINARY,
                &[CTRL_MAGIC, CTRL_PEER_JOINED, peer_id],
                None,
            );
        }
    }

    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut window_start = Instant::now();
    let mut window_msgs: u32 = 0;

    while !stop.load(Ordering::Acquire) {
        match read_ws_frame(&mut stream, max_payload) {
            Ok((OPCODE_BINARY, payload)) => {
                let now = Instant::now();
                if now.saturating_duration_since(window_start) >= Duration::from_secs(1) {
                    window_start = now;
                    window_msgs = 0;
                }
                window_msgs += 1;
                if window_msgs > max_msgs_per_sec {
                    if let Ok(mut w) = writer.lock() {
                        let _ = write_ws_frame(
                            &mut *w,
                            OPCODE_CLOSE,
                            &1008u16.to_be_bytes(),
                            None,
                        );
                    }
                    break;
                }
                if payload.len() < 2 || payload[0] != DATA_MAGIC {
                    break;
                }
                let dest = payload[1];
                let mut forwarded = payload;
                forwarded[1] = peer_id;

                let targets: Vec<Arc<Mutex<TcpStream>>> = {
                    let mut guard = state.lock().unwrap();
                    let active_at = guard.clock.now();
                    let Some(room) = guard.rooms.get_mut(&room_code) else {
                        break;
                    };
                    room.last_activity = active_at;
                    if dest == BROADCAST_PEER {
                        room.peers
                            .iter()
                            .filter(|(&id, _)| id != peer_id)
                            .map(|(_, p)| Arc::clone(&p.writer))
                            .collect()
                    } else {
                        room.peers
                            .get(&dest)
                            .filter(|_| dest != peer_id)
                            .map(|p| vec![Arc::clone(&p.writer)])
                            .unwrap_or_default()
                    }
                };
                for target in targets {
                    if let Ok(mut w) = target.lock() {
                        let _ = write_ws_frame(&mut *w, OPCODE_BINARY, &forwarded, None);
                    }
                }
            }
            Ok((OPCODE_PING, payload)) => {
                if let Ok(mut w) = writer.lock() {
                    let _ = write_ws_frame(&mut *w, OPCODE_PONG, &payload, None);
                }
            }
            Ok((OPCODE_PONG, _)) => {}
            Ok((OPCODE_CLOSE, _)) => break,
            Ok(_) => break,
            Err(WsError::Io(e))
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    // Remove peer and notify remaining peers in the room.
    let remaining_writers: Vec<Arc<Mutex<TcpStream>>> = {
        let mut guard = state.lock().unwrap();
        decrement_ip(&mut guard.ip_counts, &ip_bucket);
        let mut notify = Vec::new();
        let mut empty = false;
        if let Some(room) = guard.rooms.get_mut(&room_code) {
            room.peers.remove(&peer_id);
            for p in room.peers.values() {
                notify.push(Arc::clone(&p.writer));
            }
            empty = room.peers.is_empty();
        }
        if empty {
            guard.rooms.remove(&room_code);
        }
        notify
    };

    for target in remaining_writers {
        if let Ok(mut w) = target.lock() {
            let _ = write_ws_frame(
                &mut *w,
                OPCODE_BINARY,
                &[CTRL_MAGIC, CTRL_PEER_LEFT, peer_id],
                None,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;

    #[test]
    fn room_code_and_ipv6_prefix_normalization_enforce_strict_caps() {
        assert!(is_valid_room_code("A2B3C4"));
        assert!(!is_valid_room_code("A0B1O2")); // ambiguous 0/1/O disallowed
        assert!(!is_valid_room_code("SHORT"));
        assert!(!is_valid_room_code("TOOLONG"));

        let a = IpAddr::V6("2001:db8:abcd:0012::1".parse::<Ipv6Addr>().unwrap());
        let b = IpAddr::V6("2001:db8:abcd:0012:ffff:ffff:ffff:ffff".parse::<Ipv6Addr>().unwrap());
        let c = IpAddr::V6("2001:db8:abcd:0013::1".parse::<Ipv6Addr>().unwrap());
        assert_eq!(normalize_ip_bucket(a), normalize_ip_bucket(b));
        assert_ne!(normalize_ip_bucket(a), normalize_ip_bucket(c));
    }
}
