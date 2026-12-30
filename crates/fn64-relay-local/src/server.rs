//! Game-blind Rust WebSocket relay mirroring `infra/fn64-relay`.
//!
//! Enforces the same wire framing (`0xF6` control, `0xF7` data) and access
//! rules (server-issued room code and host secret, optional join key, failed
//! join limit) and resource caps (max rooms, max peers per room, max payload
//! size, per-IP cap with IPv6 `/64` bucket normalization, idle TTL, per-peer
//! message rate cap).

use crate::lobby::{
    LobbyListEnvelope, LobbyListingRecord, LobbyQuery, LobbyUpsertPayload,
    DEFAULT_LOBBY_LISTING_TTL, DEFAULT_MAX_LOBBY_ENTRIES, DEFAULT_MAX_LOBBY_LISTINGS_PER_IP,
    DEFAULT_MAX_LOBBY_MUTATIONS_PER_WINDOW, DEFAULT_MAX_LOBBY_QUERIES_PER_WINDOW,
    LOBBY_MUTATION_WINDOW, LOBBY_QUERY_WINDOW, MIN_UNCHANGED_HEARTBEAT_REWRITE,
};
use crate::pow::{
    parse_pow_header, verify_pow_hash, PowChallenge, DEFAULT_CREATE_POW_BITS,
    MAX_PENDING_CHALLENGES_PER_IP, MAX_POW_BITS, POW_CHALLENGE_TTL,
};
use crate::ws::{
    read_server_request, write_http_error, write_http_error_with_header, write_http_json,
    write_server_upgrade_accept, write_ws_frame, IncomingServerRequest, WsError, WsFrameReader,
    OPCODE_BINARY, OPCODE_CLOSE, OPCODE_PING, OPCODE_PONG,
};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const CTRL_MAGIC: u8 = 0xF6;
pub const DATA_MAGIC: u8 = 0xF7;
pub const CTRL_ASSIGN_ID: u8 = 0x01;
pub const CTRL_PEER_JOINED: u8 = 0x02;
pub const CTRL_PEER_LEFT: u8 = 0x03;
/// Sent once to a room's creator: 6-byte code, then the host secret and the
/// join key, each with a one-byte length. An empty key means the code suffices.
pub const CTRL_ROOM_CREATED: u8 = 0x04;
/// Host -> relay: `[0xF6, 0x05, target_peer_id, secret_len, ...host_secret]`.
pub const CTRL_KICK_PEER: u8 = 0x05;
/// Host -> relay: `[0xF6, 0x06, target_peer_id, secret_len, ...host_secret]`.
pub const CTRL_BAN_PEER: u8 = 0x06;
/// Relay -> target before closing: `[0xF6, 0x07, REMOVAL_KICKED | REMOVAL_BANNED]`.
pub const CTRL_REMOVED: u8 = 0x07;
pub const REMOVAL_KICKED: u8 = 0x01;
pub const REMOVAL_BANNED: u8 = 0x02;
pub const WS_CLOSE_KICKED: u16 = 4001;
pub const WS_CLOSE_BANNED: u16 = 4003;
pub const BROADCAST_PEER: u8 = 0xFF;
const MAX_ROOM_BANS: usize = 64;

pub const DEFAULT_MAX_PEERS_PER_ROOM: usize = 4;
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 143_360; // 140 KiB
pub const DEFAULT_MAX_ROOMS: usize = 256;
pub const DEFAULT_MAX_CONNS_PER_IP: usize = 16;
pub const DEFAULT_MAX_MSGS_PER_SEC: u32 = 240;
pub const DEFAULT_IDLE_ROOM_TTL: Duration = Duration::from_secs(600);
pub const DEFAULT_MAX_FAILED_JOINS: u32 = 20;
/// How long an IP's failed joins count against it, from the first one.
pub const FAILED_JOIN_WINDOW: Duration = Duration::from_secs(600);
pub const DEFAULT_MAX_CREATES_PER_WINDOW: u32 = 30;
pub const DEFAULT_MAX_CHALLENGES_PER_WINDOW: u32 = 60;
/// How long an IP's room creations and challenge requests count against it, from the first one.
pub const CREATE_WINDOW: Duration = Duration::from_secs(600);

const ROOM_CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
/// Frames queued for one slow peer before it is dropped.
const PEER_QUEUE: usize = 1024;
const PEER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub max_rooms: usize,
    pub max_peers_per_room: usize,
    pub max_payload_bytes: usize,
    pub max_conns_per_ip: usize,
    pub max_msgs_per_sec: u32,
    pub idle_room_ttl: Duration,
    pub max_failed_joins: u32,
    pub max_creates_per_window: u32,
    pub max_challenges_per_window: u32,
    /// Leading zero bits required on `X-Fn64-Pow` for room creation (`0` disables PoW).
    pub create_pow_bits: u8,
    /// Maximum total active public lobby listings across all rooms.
    pub max_lobby_entries: usize,
    /// Maximum active public lobby listings per normalized client IP bucket.
    pub max_lobby_listings_per_ip: usize,
    /// Heartbeat TTL for public lobby listings before automatic expiry.
    pub lobby_listing_ttl: Duration,
    /// Maximum `GET /lobby` queries per IP bucket per 60-second window.
    pub max_lobby_queries_per_window: u32,
    /// Maximum `PUT` / `DELETE /lobby/<CODE>` mutations per IP bucket per 60-second window.
    pub max_lobby_mutations_per_window: u32,
    /// Take client addresses from `X-Forwarded-For`. Only safe behind a proxy
    /// that sets it; otherwise clients choose their own address.
    pub trust_forwarded_for: bool,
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
            max_failed_joins: DEFAULT_MAX_FAILED_JOINS,
            max_creates_per_window: DEFAULT_MAX_CREATES_PER_WINDOW,
            max_challenges_per_window: DEFAULT_MAX_CHALLENGES_PER_WINDOW,
            create_pow_bits: DEFAULT_CREATE_POW_BITS,
            max_lobby_entries: DEFAULT_MAX_LOBBY_ENTRIES,
            max_lobby_listings_per_ip: DEFAULT_MAX_LOBBY_LISTINGS_PER_IP,
            lobby_listing_ttl: DEFAULT_LOBBY_LISTING_TTL,
            max_lobby_queries_per_window: DEFAULT_MAX_LOBBY_QUERIES_PER_WINDOW,
            max_lobby_mutations_per_window: DEFAULT_MAX_LOBBY_MUTATIONS_PER_WINDOW,
            trust_forwarded_for: false,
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

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("the operating system supplies randomness");
    bytes
}

fn random_room_code() -> String {
    // 256 is a multiple of 32, so the remainder is unbiased.
    random_bytes::<6>()
        .map(|byte| char::from(ROOM_CODE_ALPHABET[usize::from(byte) % 32]))
        .iter()
        .collect()
}

fn random_secret() -> String {
    random_bytes::<16>()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Compares without revealing how many leading bytes matched.
fn secrets_match(expected: &str, offered: &str) -> bool {
    expected.len() == offered.len()
        && expected
            .bytes()
            .zip(offered.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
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
    outbox: SyncSender<(u8, Vec<u8>)>,
    socket: TcpStream,
    ip_bucket: String,
    client_id: String,
    tombstoned: Arc<AtomicBool>,
}

impl PeerHandle {
    /// Never blocks: a peer that stops reading is cut off, not waited for.
    fn send(&self, opcode: u8, payload: &[u8]) {
        if self.outbox.try_send((opcode, payload.to_vec())).is_err() {
            self.disconnect();
        }
    }

    fn disconnect(&self) {
        self.tombstoned.store(true, Ordering::Release);
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    fn close_with_reason(&self, code: u16, reason: &str) {
        self.tombstoned.store(true, Ordering::Release);
        let mut close_payload = Vec::with_capacity(2 + reason.len());
        close_payload.extend_from_slice(&code.to_be_bytes());
        close_payload.extend_from_slice(reason.as_bytes());
        self.send(OPCODE_CLOSE, &close_payload);
        // Stop accepting further inbound frames immediately while allowing the
        // writer thread to flush CTRL_REMOVED + OPCODE_CLOSE cleanly.
        let _ = self.socket.shutdown(std::net::Shutdown::Read);
    }
}

fn write_outbox(mut socket: TcpStream, outbox: Receiver<(u8, Vec<u8>)>) {
    let _ = socket.set_write_timeout(Some(PEER_WRITE_TIMEOUT));
    for (opcode, payload) in outbox {
        if write_ws_frame(&mut socket, opcode, &payload, None).is_err() || opcode == OPCODE_CLOSE {
            break;
        }
    }
    let _ = socket.shutdown(std::net::Shutdown::Both);
}

struct RoomState {
    host_secret: String,
    /// Empty when the room code alone admits a guest.
    join_key: String,
    peers: HashMap<u8, PeerHandle>,
    banned_ip_buckets: HashSet<String>,
    banned_client_ids: HashSet<String>,
    last_guest_id: u8,
    last_activity: Instant,
}

impl RoomState {
    /// Frames already on their way to a peer who left must not reach a
    /// newcomer, so an ID returns only after all the others had their turn.
    fn next_guest_id(&self) -> u8 {
        let last = self.last_guest_id;
        (last + 1..BROADCAST_PEER)
            .chain(1..=last)
            .find(|id| !self.peers.contains_key(id))
            .expect("a room has fewer peers than IDs")
    }
}

struct WindowCount {
    count: u32,
    since: Instant,
}

struct PendingChallenge {
    challenge: String,
    bits: u8,
    expires_at: Instant,
}

struct StoredLobbyListing {
    listing: LobbyListingRecord,
    /// Internal only for per-IP listing cap; never returned in `GET /lobby`.
    ip_bucket: String,
    updated_at: Instant,
}

fn epoch_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

struct RelayState {
    config: RelayConfig,
    clock: Arc<dyn RelayClock>,
    rooms: HashMap<String, RoomState>,
    ip_counts: HashMap<String, usize>,
    failed_joins: HashMap<String, WindowCount>,
    room_creates: HashMap<String, WindowCount>,
    challenge_requests: HashMap<String, WindowCount>,
    pow_challenges: HashMap<String, Vec<PendingChallenge>>,
    lobby_listings: HashMap<String, StoredLobbyListing>,
    lobby_queries: HashMap<String, WindowCount>,
    lobby_mutations: HashMap<String, WindowCount>,
}

impl RelayState {
    fn evict_idle_rooms(&mut self) {
        let now = self.clock.now();
        let ttl = self.config.idle_room_ttl;
        let lobby_ttl = self.config.lobby_listing_ttl;
        self.failed_joins
            .retain(|_, failed| now.saturating_duration_since(failed.since) < FAILED_JOIN_WINDOW);
        self.room_creates
            .retain(|_, creates| now.saturating_duration_since(creates.since) < CREATE_WINDOW);
        self.challenge_requests
            .retain(|_, issued| now.saturating_duration_since(issued.since) < CREATE_WINDOW);
        self.lobby_queries
            .retain(|_, queries| now.saturating_duration_since(queries.since) < LOBBY_QUERY_WINDOW);
        self.lobby_mutations.retain(|_, mutations| {
            now.saturating_duration_since(mutations.since) < LOBBY_MUTATION_WINDOW
        });
        self.lobby_listings
            .retain(|_, entry| now.saturating_duration_since(entry.updated_at) < lobby_ttl);
        self.pow_challenges.retain(|_, pending| {
            pending.retain(|entry| now < entry.expires_at);
            !pending.is_empty()
        });
        let expired: Vec<String> = self
            .rooms
            .iter()
            .filter(|(_, room)| now.saturating_duration_since(room.last_activity) >= ttl)
            .map(|(code, _)| code.clone())
            .collect();
        for code in expired {
            self.lobby_listings.remove(&code);
            if let Some(room) = self.rooms.remove(&code) {
                for (_, peer) in room.peers {
                    peer.send(OPCODE_CLOSE, &1001u16.to_be_bytes());
                    decrement_ip(&mut self.ip_counts, &peer.ip_bucket);
                }
            }
        }
    }

    fn count_failed_join(&mut self, ip_bucket: &str) {
        let now = self.clock.now();
        self.failed_joins
            .entry(ip_bucket.to_owned())
            .or_insert(WindowCount {
                count: 0,
                since: now,
            })
            .count += 1;
    }

    fn count_room_create(&mut self, ip_bucket: &str) {
        let now = self.clock.now();
        self.room_creates
            .entry(ip_bucket.to_owned())
            .or_insert(WindowCount {
                count: 0,
                since: now,
            })
            .count += 1;
    }

    fn count_challenge_request(&mut self, ip_bucket: &str) {
        let now = self.clock.now();
        self.challenge_requests
            .entry(ip_bucket.to_owned())
            .or_insert(WindowCount {
                count: 0,
                since: now,
            })
            .count += 1;
    }

    fn issue_challenge(&mut self, ip_bucket: &str) -> Result<PowChallenge, Refusal> {
        let creates = self.room_creates.get(ip_bucket).map_or(0, |w| w.count);
        if creates >= self.config.max_creates_per_window.max(1) {
            return Err(Refusal::new(429, "Too many requests"));
        }
        let issued = self.challenge_requests.get(ip_bucket).map_or(0, |w| w.count);
        if issued >= self.config.max_challenges_per_window.max(1) {
            return Err(Refusal::new(429, "Too many requests"));
        }
        self.count_challenge_request(ip_bucket);
        let bits = self.config.create_pow_bits.min(MAX_POW_BITS);
        if bits == 0 {
            return Ok(PowChallenge {
                bits: 0,
                challenge: String::new(),
                expires_in_ms: 0,
            });
        }
        let now = self.clock.now();
        let challenge = random_secret();
        let expires_at = now + POW_CHALLENGE_TTL;
        let list = self.pow_challenges.entry(ip_bucket.to_owned()).or_default();
        list.retain(|entry| now < entry.expires_at);
        list.push(PendingChallenge {
            challenge: challenge.clone(),
            bits,
            expires_at,
        });
        while list.len() > MAX_PENDING_CHALLENGES_PER_IP {
            list.remove(0);
        }
        Ok(PowChallenge {
            bits,
            challenge,
            expires_in_ms: POW_CHALLENGE_TTL.as_millis() as u64,
        })
    }

    /// Decide whether a connection may enter, and as which peer.
    fn admit(
        &mut self,
        entry: &RoomEntryRequest,
        ip_bucket: &str,
        client_id: &str,
    ) -> Result<(String, u8), Refusal> {
        let connections = self.ip_counts.get(ip_bucket).copied().unwrap_or(0);
        if connections >= self.config.max_conns_per_ip {
            return Err(Refusal::new(429, "Per-IP cap exceeded"));
        }
        let (code, host, secret) = match entry {
            RoomEntryRequest::Create { private, pow } => {
                return self.create_room(*private, pow.as_deref(), ip_bucket);
            }
            RoomEntryRequest::Enter { code, host, secret } => (code, *host, secret.as_deref()),
        };
        let failed = self.failed_joins.get(ip_bucket).map_or(0, |failed| failed.count);
        if failed >= self.config.max_failed_joins {
            return Err(Refusal::new(429, "Too many failed joins"));
        }
        let max_peers = self.config.max_peers_per_room.clamp(2, 4);
        let secret = secret.unwrap_or("");
        let refused = match self.rooms.get(code) {
            None => Refusal::new(404, "Room not found"),
            Some(room) if host && !secrets_match(&room.host_secret, secret) => {
                Refusal::new(403, "Host secret required")
            }
            Some(room) if host && room.peers.contains_key(&0) => {
                return Err(Refusal::new(409, "Room already has a host"));
            }
            Some(_) if host => return Ok((code.clone(), 0)),
            Some(room)
                if room.banned_ip_buckets.contains(ip_bucket)
                    || (!client_id.is_empty() && room.banned_client_ids.contains(client_id)) =>
            {
                Refusal::new(403, "banned_from_room")
            }
            Some(room) if !room.join_key.is_empty() && !secrets_match(&room.join_key, secret) => {
                Refusal::new(403, "Join key required")
            }
            Some(room) if !room.peers.contains_key(&0) => {
                return Err(Refusal::new(404, "Room has no active host"));
            }
            Some(room) if room.peers.len() >= max_peers => {
                return Err(Refusal::new(409, "Room is full"));
            }
            Some(room) => return Ok((code.clone(), room.next_guest_id())),
        };
        self.count_failed_join(ip_bucket);
        Err(refused)
    }

    fn create_room(
        &mut self,
        private: bool,
        pow: Option<&str>,
        ip_bucket: &str,
    ) -> Result<(String, u8), Refusal> {
        let pow_bits = self.config.create_pow_bits.min(MAX_POW_BITS);
        // Mirror Worker edge fast-path: reject missing/malformed/unsolved PoW
        // before consulting the per-IP create rate limit.
        let offered_challenge = if pow_bits > 0 {
            let Some(raw) = pow.map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(Refusal::pow_required(pow_bits));
            };
            let Some((challenge, nonce)) = parse_pow_header(raw) else {
                return Err(Refusal::new(403, "Invalid proof of work"));
            };
            if !verify_pow_hash(challenge, nonce, pow_bits) {
                return Err(Refusal::new(403, "Invalid proof of work"));
            }
            Some(challenge)
        } else {
            None
        };

        let creates = self.room_creates.get(ip_bucket).map_or(0, |w| w.count);
        if creates >= self.config.max_creates_per_window.max(1) {
            return Err(Refusal::new(429, "Too many rooms created"));
        }

        if let Some(challenge) = offered_challenge {
            let now = self.clock.now();
            let consumed = if let Some(pending) = self.pow_challenges.get_mut(ip_bucket) {
                pending.retain(|entry| now < entry.expires_at);
                if let Some(pos) = pending
                    .iter()
                    .position(|entry| entry.challenge == challenge && entry.bits >= pow_bits)
                {
                    pending.remove(pos);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !consumed {
                return Err(Refusal::new(403, "Invalid or expired proof of work"));
            }
        }

        if self.rooms.len() >= self.config.max_rooms {
            return Err(Refusal::new(503, "Room capacity reached"));
        }
        let code = std::iter::repeat_with(random_room_code)
            .find(|code| !self.rooms.contains_key(code))
            .expect("room codes outnumber rooms");
        let room = RoomState {
            host_secret: random_secret(),
            join_key: if private { random_secret() } else { String::new() },
            peers: HashMap::new(),
            banned_ip_buckets: HashSet::new(),
            banned_client_ids: HashSet::new(),
            last_guest_id: 0,
            last_activity: self.clock.now(),
        };
        self.rooms.insert(code.clone(), room);
        self.count_room_create(ip_bucket);
        Ok((code, 0))
    }

    fn remove_peer(&mut self, code: &str, peer_id: u8) {
        let Some(room) = self.rooms.get_mut(code) else {
            return;
        };
        let Some(peer) = room.peers.remove(&peer_id) else {
            return;
        };
        peer.tombstoned.store(true, Ordering::Release);
        decrement_ip(&mut self.ip_counts, &peer.ip_bucket);
        for remaining in room.peers.values() {
            remaining.send(OPCODE_BINARY, &[CTRL_MAGIC, CTRL_PEER_LEFT, peer_id]);
        }
        if peer_id == 0 || room.peers.is_empty() {
            self.lobby_listings.remove(code);
        }
        if room.peers.is_empty() {
            self.rooms.remove(code);
        }
    }

    fn count_lobby_query(&mut self, ip_bucket: &str) -> bool {
        let now = self.clock.now();
        let limit = self.config.max_lobby_queries_per_window.max(1);
        let entry = self
            .lobby_queries
            .entry(ip_bucket.to_owned())
            .or_insert(WindowCount {
                count: 0,
                since: now,
            });
        if entry.count >= limit {
            return false;
        }
        entry.count += 1;
        true
    }

    fn count_lobby_mutation(&mut self, ip_bucket: &str) -> bool {
        let now = self.clock.now();
        let limit = self.config.max_lobby_mutations_per_window.max(1);
        let entry = self
            .lobby_mutations
            .entry(ip_bucket.to_owned())
            .or_insert(WindowCount {
                count: 0,
                since: now,
            });
        if entry.count >= limit {
            return false;
        }
        entry.count += 1;
        true
    }

    fn list_lobby_rooms(
        &mut self,
        query: &str,
        ip_bucket: &str,
    ) -> Result<LobbyListEnvelope, Refusal> {
        if !self.count_lobby_query(ip_bucket) {
            return Err(Refusal::new(429, "Too many lobby queries"));
        }
        let filter = LobbyQuery::parse(query).map_err(|msg| Refusal::new(400, msg))?;
        let mut rooms: Vec<LobbyListingRecord> = self
            .lobby_listings
            .values()
            .map(|entry| &entry.listing)
            .filter(|l| {
                filter
                    .rom_sha256
                    .as_deref()
                    .is_none_or(|sha| l.rom_sha256 == sha)
                    && filter
                        .protocol_version
                        .is_none_or(|v| l.protocol_version == v)
                    && filter
                        .room_protocol_version
                        .is_none_or(|v| l.room_protocol_version == v)
                    && filter
                        .region
                        .as_deref()
                        .is_none_or(|r| l.region.eq_ignore_ascii_case(r))
            })
            .cloned()
            .collect();
        rooms.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.room_code.cmp(&b.room_code))
        });
        let total = rooms.len();
        Ok(LobbyListEnvelope {
            rooms,
            total,
            ttl_ms: self.config.lobby_listing_ttl.as_millis() as u64,
        })
    }

    fn upsert_lobby_room(
        &mut self,
        raw_code: &str,
        secret: Option<&str>,
        ip_bucket: &str,
        body: &[u8],
    ) -> Result<LobbyListingRecord, Refusal> {
        let code = raw_code.to_ascii_uppercase();
        if !is_valid_room_code(&code) {
            return Err(Refusal::new(
                400,
                "Invalid room code (expected 6 chars in [2-9A-HJ-NP-Z])",
            ));
        }
        let secret = secret.map(str::trim).unwrap_or("");
        if secret.is_empty() {
            return Err(Refusal::new(403, "Host secret required"));
        }
        if !is_valid_token(secret) {
            return Err(Refusal::new(400, "Invalid secret"));
        }
        if !self.count_lobby_mutation(ip_bucket) {
            return Err(Refusal::new(429, "Too many lobby mutations"));
        }
        let payload: LobbyUpsertPayload =
            serde_json::from_slice(body).map_err(|_| Refusal::new(400, "Invalid JSON body"))?;
        let payload = payload
            .validate_and_normalize()
            .map_err(|msg| Refusal::new(400, msg))?;

        let Some(room) = self.rooms.get(&code) else {
            return Err(Refusal::new(404, "Room not found"));
        };
        if !room.peers.contains_key(&0) {
            return Err(Refusal::new(404, "Room not found"));
        }
        if !secrets_match(&room.host_secret, secret) {
            return Err(Refusal::new(403, "Host secret required"));
        }
        if !room.join_key.is_empty() {
            return Err(Refusal::new(403, "private_room_cannot_be_listed"));
        }

        let now_instant = self.clock.now();
        let max_per_ip = self.config.max_lobby_listings_per_ip.max(1);
        let max_entries = self.config.max_lobby_entries.clamp(1, 256);
        let existing = self.lobby_listings.get(&code);
        if let Some(existing) = existing {
            if existing.ip_bucket == ip_bucket
                && existing.listing.rom_sha256 == payload.rom_sha256
                && existing.listing.protocol_version == payload.protocol_version
                && existing.listing.room_protocol_version == payload.room_protocol_version
                && existing.listing.region == payload.region
                && existing.listing.seats_filled == payload.seats_filled
                && existing.listing.seats_max == payload.seats_max
                && existing.listing.cold_aot_ready == payload.cold_aot_ready
                && existing.listing.voice_enabled == payload.voice_enabled
                && existing.listing.cheats_enabled == payload.cheats_enabled
                && existing.listing.in_match == payload.in_match
                && existing.listing.host_name == payload.host_name
                && now_instant.saturating_duration_since(existing.updated_at)
                    < MIN_UNCHANGED_HEARTBEAT_REWRITE
            {
                return Ok(existing.listing.clone());
            }
        }
        if existing.is_none() {
            let ip_count = self
                .lobby_listings
                .values()
                .filter(|entry| entry.ip_bucket == ip_bucket)
                .count();
            if ip_count >= max_per_ip {
                return Err(Refusal::new(429, "per_ip_lobby_cap_exceeded"));
            }
            if self.lobby_listings.len() >= max_entries {
                return Err(Refusal::new(503, "lobby_capacity_reached"));
            }
        } else if existing.is_some_and(|e| e.ip_bucket != ip_bucket) {
            let ip_count = self
                .lobby_listings
                .values()
                .filter(|entry| entry.ip_bucket == ip_bucket)
                .count();
            if ip_count >= max_per_ip {
                return Err(Refusal::new(429, "per_ip_lobby_cap_exceeded"));
            }
        }

        let now_ms = epoch_ms_now();
        let created_at_ms = existing.map_or(now_ms, |e| e.listing.created_at_ms);
        let listing = LobbyListingRecord {
            room_code: code.clone(),
            rom_sha256: payload.rom_sha256,
            protocol_version: payload.protocol_version,
            room_protocol_version: payload.room_protocol_version,
            region: payload.region,
            seats_filled: payload.seats_filled,
            seats_max: payload.seats_max,
            cold_aot_ready: payload.cold_aot_ready,
            voice_enabled: payload.voice_enabled,
            cheats_enabled: payload.cheats_enabled,
            in_match: payload.in_match,
            host_name: payload.host_name,
            created_at_ms,
            updated_at_ms: now_ms,
        };
        self.lobby_listings.insert(
            code,
            StoredLobbyListing {
                listing: listing.clone(),
                ip_bucket: ip_bucket.to_owned(),
                updated_at: now_instant,
            },
        );
        Ok(listing)
    }

    fn delete_lobby_room(
        &mut self,
        raw_code: &str,
        secret: Option<&str>,
        ip_bucket: &str,
    ) -> Result<(), Refusal> {
        let code = raw_code.to_ascii_uppercase();
        if !is_valid_room_code(&code) {
            return Err(Refusal::new(
                400,
                "Invalid room code (expected 6 chars in [2-9A-HJ-NP-Z])",
            ));
        }
        let secret = secret.map(str::trim).unwrap_or("");
        if secret.is_empty() {
            return Err(Refusal::new(403, "Host secret required"));
        }
        if !is_valid_token(secret) {
            return Err(Refusal::new(400, "Invalid secret"));
        }
        if !self.count_lobby_mutation(ip_bucket) {
            return Err(Refusal::new(429, "Too many lobby mutations"));
        }
        let Some(room) = self.rooms.get(&code) else {
            return Err(Refusal::new(404, "Room not found"));
        };
        if !room.peers.contains_key(&0) {
            return Err(Refusal::new(404, "Room not found"));
        }
        if !secrets_match(&room.host_secret, secret) {
            return Err(Refusal::new(403, "Host secret required"));
        }
        self.lobby_listings.remove(&code);
        Ok(())
    }

    /// Host-only moderation (`CTRL_KICK_PEER` / `CTRL_BAN_PEER`).
    /// Returns `false` if the sender failed authority/framing checks and must be closed fail-closed.
    fn moderate_peer(&mut self, code: &str, sender_id: u8, payload: &[u8]) -> bool {
        if payload.len() < 4 {
            return false;
        }
        let opcode = payload[1];
        let is_ban = opcode == CTRL_BAN_PEER;
        if opcode != CTRL_KICK_PEER && !is_ban {
            return false;
        }
        let target_id = payload[2];
        let secret_len = usize::from(payload[3]);
        if payload.len() != 4 + secret_len {
            return false;
        }
        let Ok(offered_secret) = std::str::from_utf8(&payload[4..]) else {
            return false;
        };
        let active_at = self.clock.now();
        let Some(room) = self.rooms.get_mut(code) else {
            return false;
        };
        if sender_id != 0 || !secrets_match(&room.host_secret, offered_secret) {
            return false;
        }
        room.last_activity = active_at;
        if target_id == 0 || target_id == BROADCAST_PEER {
            return true;
        }
        let Some(target) = room.peers.remove(&target_id) else {
            return true;
        };
        if is_ban {
            if room.banned_ip_buckets.len() < MAX_ROOM_BANS {
                room.banned_ip_buckets.insert(target.ip_bucket.clone());
            }
            if !target.client_id.is_empty() && room.banned_client_ids.len() < MAX_ROOM_BANS {
                room.banned_client_ids.insert(target.client_id.clone());
            }
        }
        let (notice_code, ws_code, reason) = if is_ban {
            (REMOVAL_BANNED, WS_CLOSE_BANNED, "banned_from_room")
        } else {
            (REMOVAL_KICKED, WS_CLOSE_KICKED, "kicked_by_host")
        };
        target.send(OPCODE_BINARY, &[CTRL_MAGIC, CTRL_REMOVED, notice_code]);
        target.close_with_reason(ws_code, reason);
        decrement_ip(&mut self.ip_counts, &target.ip_bucket);
        for remaining in room.peers.values() {
            remaining.send(OPCODE_BINARY, &[CTRL_MAGIC, CTRL_PEER_LEFT, target_id]);
        }
        if room.peers.is_empty() {
            self.rooms.remove(code);
        }
        true
    }

    fn close_all(&mut self) {
        for (_, room) in self.rooms.drain() {
            for peer in room.peers.into_values() {
                peer.disconnect();
            }
        }
        self.ip_counts.clear();
        self.lobby_listings.clear();
    }
}

struct Refusal {
    status: u16,
    message: &'static str,
    extra_header: Option<(&'static str, String)>,
}

impl Refusal {
    const fn new(status: u16, message: &'static str) -> Self {
        Self {
            status,
            message,
            extra_header: None,
        }
    }

    fn pow_required(bits: u8) -> Self {
        Self {
            status: 428,
            message: "Proof of work required",
            extra_header: Some(("X-Fn64-Pow-Bits", bits.to_string())),
        }
    }

    const fn reason(&self) -> &'static str {
        match self.status {
            400 => "Bad Request",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            428 => "Precondition Required",
            429 => "Too Many Requests",
            _ => "Service Unavailable",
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
            failed_joins: HashMap::new(),
            room_creates: HashMap::new(),
            challenge_requests: HashMap::new(),
            pow_challenges: HashMap::new(),
            lobby_listings: HashMap::new(),
            lobby_queries: HashMap::new(),
            lobby_mutations: HashMap::new(),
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

    pub fn shutdown(self) {}
}

impl Drop for LocalRelayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Peer threads exit once their sockets close.
        if let Ok(mut guard) = self.state.lock() {
            guard.close_all();
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

enum RoomEntryRequest {
    Create {
        private: bool,
        pow: Option<String>,
    },
    Enter {
        code: String,
        host: bool,
        secret: Option<String>,
    },
}

fn parse_entry(
    path_and_query: &str,
    secret: Option<String>,
    pow: Option<String>,
) -> Result<RoomEntryRequest, Refusal> {
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let mut host = false;
    let mut private = false;
    for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
        match (key, value) {
            ("role", "host") => host = true,
            ("role", "join") => host = false,
            ("role", _) => return Err(Refusal::new(400, "Invalid role")),
            ("private", value) => private = value == "1",
            _ => {}
        }
    }
    if path == "/room" {
        return if host {
            Ok(RoomEntryRequest::Create { private, pow })
        } else {
            Err(Refusal::new(400, "Only a host can create a room"))
        };
    }
    let code = path
        .strip_prefix("/room/")
        .filter(|code| !code.contains('/'))
        .ok_or(Refusal::new(404, "Not Found"))?
        .to_ascii_uppercase();
    if !is_valid_room_code(&code) {
        return Err(Refusal::new(400, "Invalid room code"));
    }
    if !is_valid_token(secret.as_deref().unwrap_or("")) {
        return Err(Refusal::new(400, "Invalid secret"));
    }
    Ok(RoomEntryRequest::Enter { code, host, secret })
}

fn resolve_ip_bucket(forwarded_for: Option<&str>, trust_forwarded_for: bool, peer_addr: SocketAddr) -> String {
    let client_ip = forwarded_for
        .filter(|_| trust_forwarded_for)
        .and_then(|address| address.parse::<IpAddr>().ok())
        .unwrap_or_else(|| peer_addr.ip());
    normalize_ip_bucket(client_ip)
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

    let upgrade = match read_server_request(&mut stream) {
        Ok(IncomingServerRequest::Health) => {
            write_http_json(
                &mut stream,
                200,
                "OK",
                r#"{"status":"ok","service":"fn64-relay"}"#,
            );
            return;
        }
        Ok(IncomingServerRequest::Challenge { forwarded_for }) => {
            let result = {
                let mut guard = state.lock().unwrap();
                guard.evict_idle_rooms();
                let ip_bucket = resolve_ip_bucket(
                    forwarded_for.as_deref(),
                    guard.config.trust_forwarded_for,
                    peer_addr,
                );
                guard.issue_challenge(&ip_bucket)
            };
            match result {
                Ok(challenge) => {
                    let body = serde_json::to_string(&challenge)
                        .expect("PowChallenge serializes to JSON");
                    write_http_json(&mut stream, 200, "OK", &body);
                }
                Err(refusal) => {
                    write_http_error_with_header(
                        &mut stream,
                        refusal.status,
                        refusal.reason(),
                        refusal.message,
                        refusal
                            .extra_header
                            .as_ref()
                            .map(|(k, v)| (*k, v.as_str())),
                    );
                }
            }
            return;
        }
        Ok(IncomingServerRequest::LobbyList {
            query,
            forwarded_for,
        }) => {
            let result = {
                let mut guard = state.lock().unwrap();
                guard.evict_idle_rooms();
                let ip_bucket = resolve_ip_bucket(
                    forwarded_for.as_deref(),
                    guard.config.trust_forwarded_for,
                    peer_addr,
                );
                guard.list_lobby_rooms(&query, &ip_bucket)
            };
            match result {
                Ok(envelope) => {
                    let body = serde_json::to_string(&envelope)
                        .expect("LobbyListEnvelope serializes to JSON");
                    write_http_json(&mut stream, 200, "OK", &body);
                }
                Err(refusal) => {
                    write_http_error(&mut stream, refusal.status, refusal.reason(), refusal.message);
                }
            }
            return;
        }
        Ok(IncomingServerRequest::LobbyUpsert {
            code,
            secret,
            forwarded_for,
            body,
        }) => {
            let result = {
                let mut guard = state.lock().unwrap();
                guard.evict_idle_rooms();
                let ip_bucket = resolve_ip_bucket(
                    forwarded_for.as_deref(),
                    guard.config.trust_forwarded_for,
                    peer_addr,
                );
                guard.upsert_lobby_room(&code, secret.as_deref(), &ip_bucket, &body)
            };
            match result {
                Ok(listing) => {
                    let body = serde_json::to_string(&listing)
                        .expect("LobbyListingRecord serializes to JSON");
                    write_http_json(&mut stream, 200, "OK", &body);
                }
                Err(refusal) => {
                    write_http_error(&mut stream, refusal.status, refusal.reason(), refusal.message);
                }
            }
            return;
        }
        Ok(IncomingServerRequest::LobbyDelete {
            code,
            secret,
            forwarded_for,
        }) => {
            let result = {
                let mut guard = state.lock().unwrap();
                guard.evict_idle_rooms();
                let ip_bucket = resolve_ip_bucket(
                    forwarded_for.as_deref(),
                    guard.config.trust_forwarded_for,
                    peer_addr,
                );
                guard.delete_lobby_room(&code, secret.as_deref(), &ip_bucket)
            };
            match result {
                Ok(()) => {
                    write_http_json(&mut stream, 200, "OK", r#"{"unlisted":true}"#);
                }
                Err(refusal) => {
                    write_http_error(&mut stream, refusal.status, refusal.reason(), refusal.message);
                }
            }
            return;
        }
        Ok(IncomingServerRequest::MethodNotAllowed) => {
            write_http_error(&mut stream, 405, "Method Not Allowed", "Method Not Allowed");
            return;
        }
        Ok(IncomingServerRequest::PayloadTooLarge) => {
            write_http_error(&mut stream, 413, "Payload Too Large", "Lobby payload too large");
            return;
        }
        Ok(IncomingServerRequest::Upgrade(upgrade)) => upgrade,
        Err(_) => {
            write_http_error(&mut stream, 426, "Upgrade Required", "Expected WebSocket upgrade");
            return;
        }
    };
    let client_id = upgrade.client_id.unwrap_or_default();
    if !is_valid_token(&client_id) {
        write_http_error(&mut stream, 400, "Bad Request", "Invalid client id");
        return;
    }
    let entry = match parse_entry(&upgrade.path_and_query, upgrade.secret, upgrade.pow) {
        Ok(entry) => entry,
        Err(refusal) => {
            write_http_error_with_header(
                &mut stream,
                refusal.status,
                refusal.reason(),
                refusal.message,
                refusal
                    .extra_header
                    .as_ref()
                    .map(|(k, v)| (*k, v.as_str())),
            );
            return;
        }
    };
    let (Ok(socket), Ok(writer)) = (stream.try_clone(), stream.try_clone()) else {
        return;
    };

    let (room_code, peer_id, outbox, tombstoned, max_payload, max_msgs_per_sec) = {
        let mut guard = state.lock().unwrap();
        guard.evict_idle_rooms();
        let ip_bucket = resolve_ip_bucket(
            upgrade.forwarded_for.as_deref(),
            guard.config.trust_forwarded_for,
            peer_addr,
        );
        let admitted = guard.admit(&entry, &ip_bucket, &client_id);
        let (room_code, peer_id) = match admitted {
            Ok(admitted) => admitted,
            Err(refusal) => {
                drop(guard);
                write_http_error_with_header(
                    &mut stream,
                    refusal.status,
                    refusal.reason(),
                    refusal.message,
                    refusal
                        .extra_header
                        .as_ref()
                        .map(|(k, v)| (*k, v.as_str())),
                );
                return;
            }
        };
        let now = guard.clock.now();
        let (max_payload, max_msgs) =
            (guard.config.max_payload_bytes, guard.config.max_msgs_per_sec);
        *guard.ip_counts.entry(ip_bucket.clone()).or_insert(0) += 1;
        let room = guard.rooms.get_mut(&room_code).expect("admitted to it");
        room.last_activity = now;
        if peer_id != 0 {
            room.last_guest_id = peer_id;
        }

        // Every frame for a peer is queued under this lock, so all peers see
        // joins, departures and data in one order, and a reused peer ID never
        // joins before its previous holder has left.
        let (outbox, queue) = sync_channel(PEER_QUEUE);
        let tombstoned = Arc::new(AtomicBool::new(false));
        let peer = PeerHandle {
            outbox: outbox.clone(),
            socket,
            ip_bucket,
            client_id,
            tombstoned: Arc::clone(&tombstoned),
        };
        peer.send(OPCODE_BINARY, &[CTRL_MAGIC, CTRL_ASSIGN_ID, peer_id]);
        if matches!(entry, RoomEntryRequest::Create { .. }) {
            let mut created = vec![CTRL_MAGIC, CTRL_ROOM_CREATED];
            created.extend(room_code.as_bytes());
            for secret in [&room.host_secret, &room.join_key] {
                created.push(secret.len() as u8);
                created.extend(secret.as_bytes());
            }
            peer.send(OPCODE_BINARY, &created);
        }
        for (&existing_id, existing) in &room.peers {
            peer.send(OPCODE_BINARY, &[CTRL_MAGIC, CTRL_PEER_JOINED, existing_id]);
            existing.send(OPCODE_BINARY, &[CTRL_MAGIC, CTRL_PEER_JOINED, peer_id]);
        }
        room.peers.insert(peer_id, peer);
        let client_key = upgrade.client_key;
        thread::spawn(move || {
            let mut writer = writer;
            if write_server_upgrade_accept(&mut writer, &client_key).is_ok() {
                write_outbox(writer, queue);
            }
        });
        (room_code, peer_id, outbox, tombstoned, max_payload, max_msgs)
    };

    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut window_start = Instant::now();
    let mut window_msgs: u32 = 0;
    let mut frames = WsFrameReader::new(stream, max_payload);

    while !stop.load(Ordering::Acquire) && !tombstoned.load(Ordering::Acquire) {
        match frames.next_frame() {
            Ok((OPCODE_BINARY, mut payload)) => {
                if tombstoned.load(Ordering::Acquire) {
                    break;
                }
                let now = Instant::now();
                if now.saturating_duration_since(window_start) >= Duration::from_secs(1) {
                    window_start = now;
                    window_msgs = 0;
                }
                window_msgs += 1;
                if window_msgs > max_msgs_per_sec {
                    let _ = outbox.try_send((OPCODE_CLOSE, 1008u16.to_be_bytes().to_vec()));
                    break;
                }
                if payload.len() < 2 {
                    break;
                }
                if payload[0] == CTRL_MAGIC {
                    let ok = {
                        let mut guard = state.lock().unwrap();
                        if tombstoned.load(Ordering::Acquire) {
                            false
                        } else {
                            guard.moderate_peer(&room_code, peer_id, &payload)
                        }
                    };
                    if !ok {
                        let mut close = 1008u16.to_be_bytes().to_vec();
                        close.extend_from_slice(b"host authority required");
                        let _ = outbox.try_send((OPCODE_CLOSE, close));
                        break;
                    }
                    continue;
                }
                if payload[0] != DATA_MAGIC {
                    break;
                }
                let dest = std::mem::replace(&mut payload[1], peer_id);
                let mut guard = state.lock().unwrap();
                // Tombstone check under the lock guarantees a kicked/banned
                // peer can never forward a post-kick frame.
                if tombstoned.load(Ordering::Acquire) {
                    break;
                }
                let active_at = guard.clock.now();
                let Some(room) = guard.rooms.get_mut(&room_code) else {
                    break;
                };
                if !room.peers.contains_key(&peer_id) {
                    break;
                }
                room.last_activity = active_at;
                for (&id, peer) in &room.peers {
                    if id != peer_id && (dest == BROADCAST_PEER || dest == id) {
                        peer.send(OPCODE_BINARY, &payload);
                    }
                }
            }
            Ok((OPCODE_PING, payload)) => {
                let _ = outbox.try_send((OPCODE_PONG, payload));
            }
            Ok((OPCODE_PONG, _)) => {}
            Ok(_) => break,
            Err(WsError::Io(e))
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    state.lock().unwrap().remove_peer(&room_code, peer_id);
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
