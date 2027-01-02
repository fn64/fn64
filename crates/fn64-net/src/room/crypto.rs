//! End-to-end authenticated encryption (AEAD) for online room payloads.
//!
//! Every `RoomMessage` (control, chat, lockstep match frames, and boot saves)
//! is encrypted and authenticated with RFC 8439 ChaCha20-Poly1305 before
//! crossing the relay.
//!
//! ## Security model
//! - **Private invite rooms (with `psk=` / `e2ee_secret`):** the host generates
//!   a 256-bit client-side pre-shared key carried only in the invite link's
//!   `psk=<64-hex>` fragment (never transmitted to the relay) and mixes it into
//!   the HKDF-SHA256 pairwise key derivation alongside the ephemeral X25519
//!   shared secret. This authenticates the handshake against an active relay
//!   MITM (true ciphertext-blind E2EE).
//! - **Code-only / public rooms (without `e2ee_secret`):** peers perform an
//!   unauthenticated ephemeral X25519 handshake over TLS, providing forward-
//!   secret encryption against passive or logging relays without an out-of-band
//!   client PSK.
//!
//! ## Key schedule & epoch invariants
//! - Each peer join has a unique 32-byte `join_binding` derived from its
//!   ephemeral X25519 handshake transcript (`client_pubkey`, `client_nonce`,
//!   `server_nonce`), or a fresh random 32-byte host binding on room creation.
//! - Every epoch tracks an explicit `allowed_senders: BTreeMap<MemberId, [u8; 32]>`
//!   mapping each active member ID to its exact per-join binding. Sender keys
//!   are derived via HKDF-SHA256 over `(room_key, room_code, epoch, sender_id,
//!   join_binding)` and NEVER built on demand for unlisted senders.
//! - The host rotates to `epoch + 1` with a fresh 256-bit `room_key` on every
//!   admitted `KeyHello` and when a peer with a key leaves or is removed.
//!   Even if a malicious relay immediately reassigns a departed
//!   `peer_id`, both the fresh epoch/room key and the distinct per-join binding
//!   guarantee a ChaCha20-Poly1305 `(key, nonce)` pair can never repeat.
//! - Removing a peer strips it from BOTH `current` and `previous` epoch
//!   `allowed_senders` immediately so evicted peers cannot inject old-epoch
//!   frames. Each retained epoch expires automatically after
//!   [`PREVIOUS_EPOCH_GRACE`] (`5 s`).
//! - Duplicate `KeyHello` frames for an already-established `peer_id` are
//!   rejected fail-closed.

use super::message::{MemberId, ROOM_PROTOCOL_VERSION};
use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use aws_lc_rs::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::hkdf::{KeyType, Prk, Salt, HKDF_SHA256};
use aws_lc_rs::rand::SystemRandom;
use sha2::{Digest, Sha256};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// Disjoint from plaintext `FN6R\x01`: plaintext frames are rejected fail-closed.
pub const ENVELOPE_MAGIC: [u8; 5] = *b"FN6E\x01";

/// Maximum grace window during which surviving peers' in-flight frames from the
/// preceding epochs remain decryptable after a key rotation.
pub const PREVIOUS_EPOCH_GRACE: Duration = Duration::from_secs(5);

const KIND_KEY_HELLO: u8 = 0x01;
const KIND_KEY_GRANT: u8 = 0x02;
const KIND_KEY_REKEY: u8 = 0x03;
const KIND_VERSION_MISMATCH: u8 = 0x04;
const KIND_SEALED: u8 = 0x10;

const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const PUBKEY_LEN: usize = 32;
const BINDING_LEN: usize = 32;
const HANDSHAKE_NONCE_LEN: usize = 16;
const MAX_ROOM_MEMBERS: usize = 16;
const MAX_FUTURE_EPOCH_AHEAD: u32 = 4;
const MAX_PREVIOUS_EPOCHS: usize = 32;
const JOIN_BURST: u32 = 4;
const JOIN_SPACING: Duration = Duration::from_millis(500);

struct Raw32;
impl KeyType for Raw32 {
    fn len(&self) -> usize {
        KEY_LEN
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CryptoError {
    #[error("not an encrypted room envelope")]
    InvalidHeader,
    #[error("malformed room handshake packet")]
    MalformedHandshake,
    #[error("unexpected handshake packet from member {0:?}")]
    UnexpectedHandshake(MemberId),
    #[error("duplicate handshake for already-established member {0:?}")]
    DuplicateHandshake(MemberId),
    #[error("room encryption key not yet established")]
    NotEstablished,
    #[error("sender {0:?} is not authorized in this epoch")]
    UnauthorizedSender(MemberId),
    #[error("unknown encryption epoch {0}")]
    UnknownEpoch(u32),
    #[error("message belongs to upcoming epoch {0} awaiting host rekey")]
    FutureEpoch(u32),
    #[error("replayed or out-of-order message counter {counter} (last {last})")]
    Replayed { counter: u64, last: u64 },
    #[error("message counter exhausted")]
    CounterExhausted,
    #[error("authenticated decryption failed (tampered or wrong key)")]
    AuthenticationFailed,
    #[error("cryptographic RNG failure")]
    Rng,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CryptoEvent {
    /// Host -> Guest handshake / rekey packets to transmit verbatim over the relay.
    SendHandshakes(Vec<(MemberId, Vec<u8>)>),
    /// Guest finished handshake and installed the room key (flush queued outbound).
    KeyEstablished,
    /// Guest installed a rotated room key from the host.
    Rekeyed { epoch: u32 },
    /// Host reported a room protocol mismatch before encryption was established.
    VersionMismatch { protocol: u16 },
    /// Decrypted and authenticated `RoomMessage` bytes.
    Plaintext(Vec<u8>),
}

struct EpochKeys {
    epoch: u32,
    room_key: [u8; KEY_LEN],
    /// Explicit set of authorized senders and their unique 32-byte per-join
    /// bindings. Senders absent from this map are rejected immediately.
    allowed_senders: BTreeMap<MemberId, [u8; BINDING_LEN]>,
    sender_keys: BTreeMap<MemberId, LessSafeKey>,
    last_counter: BTreeMap<MemberId, u64>,
}

impl EpochKeys {
    fn new(
        epoch: u32,
        room_key: [u8; KEY_LEN],
        allowed_senders: BTreeMap<MemberId, [u8; BINDING_LEN]>,
    ) -> Self {
        Self {
            epoch,
            room_key,
            allowed_senders,
            sender_keys: BTreeMap::new(),
            last_counter: BTreeMap::new(),
        }
    }

    fn sender_key_and_binding(
        &mut self,
        room_code: &str,
        sender: MemberId,
    ) -> Result<(&LessSafeKey, [u8; BINDING_LEN]), CryptoError> {
        let Some(&binding) = self.allowed_senders.get(&sender) else {
            return Err(CryptoError::UnauthorizedSender(sender));
        };
        let key = match self.sender_keys.entry(sender) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(derive_sender_key(
                &self.room_key,
                room_code,
                self.epoch,
                sender,
                &binding,
            )?),
        };
        Ok((key, binding))
    }

    fn drop_peer(&mut self, peer: MemberId) {
        self.allowed_senders.remove(&peer);
        self.sender_keys.remove(&peer);
        self.last_counter.remove(&peer);
    }

    /// Keep only senders that remain authorized with the exact same per-join binding.
    fn retain_senders(&mut self, still_allowed: &BTreeMap<MemberId, [u8; BINDING_LEN]>) {
        self.allowed_senders
            .retain(|id, binding| still_allowed.get(id) == Some(binding));
        let allowed = &self.allowed_senders;
        self.sender_keys.retain(|id, _| allowed.contains_key(id));
        self.last_counter.retain(|id, _| allowed.contains_key(id));
    }
}

struct PreviousEpoch {
    keys: EpochKeys,
    expires_at: Instant,
}

struct PairwiseLink {
    key: LessSafeKey,
    next_rekey_seq: u64,
}

struct GuestHandshake {
    private_key: EphemeralPrivateKey,
    client_pubkey: [u8; PUBKEY_LEN],
    client_nonce: [u8; HANDSHAKE_NONCE_LEN],
}

type HandshakePackets = Vec<(MemberId, Vec<u8>)>;

struct KeyHello {
    from: MemberId,
    protocol: u16,
    client_pubkey: [u8; PUBKEY_LEN],
    client_nonce: [u8; HANDSHAKE_NONCE_LEN],
}

#[derive(Default)]
struct JoinQueue {
    pending: VecDeque<KeyHello>,
    // Time at which the bucket will be full again, one token per JOIN_SPACING.
    full_at: Option<Instant>,
}

impl JoinQueue {
    fn admit(&mut self, now: Instant) -> bool {
        let full_at = self.full_at.unwrap_or(now).max(now) + JOIN_SPACING;
        if full_at > now + JOIN_SPACING * JOIN_BURST {
            return false;
        }
        self.full_at = Some(full_at);
        true
    }
}

enum Role {
    Host {
        /// Pairwise keys established with each live guest, for key rotation.
        pairwise: BTreeMap<MemberId, PairwiseLink>,
        joins: JoinQueue,
    },
    Guest {
        pending: Option<GuestHandshake>,
        pairwise: Option<PairwiseLink>,
        local_binding: Option<[u8; BINDING_LEN]>,
    },
}

/// Per-member E2EE state wrapping all `RoomMessage` traffic over the relay.
pub struct RoomCipher {
    me: MemberId,
    room_code: String,
    join_key: String,
    e2ee_secret: Option<[u8; KEY_LEN]>,
    role: Role,
    current: Option<EpochKeys>,
    previous: VecDeque<PreviousEpoch>,
    outbound_counter: u64,
}

impl RoomCipher {
    /// Host initializes a fresh 256-bit room key and host binding at epoch 1.
    pub fn new_host(
        room_code: String,
        join_key: Option<String>,
        e2ee_secret: Option<[u8; KEY_LEN]>,
    ) -> Result<Self, CryptoError> {
        let mut room_key = [0u8; KEY_LEN];
        let mut host_binding = [0u8; BINDING_LEN];
        getrandom::fill(&mut room_key).map_err(|_| CryptoError::Rng)?;
        getrandom::fill(&mut host_binding).map_err(|_| CryptoError::Rng)?;
        let allowed = BTreeMap::from([(MemberId::HOST, host_binding)]);
        Ok(Self {
            me: MemberId::HOST,
            room_code,
            join_key: join_key.unwrap_or_default(),
            e2ee_secret,
            role: Role::Host {
                pairwise: BTreeMap::new(),
                joins: JoinQueue::default(),
            },
            current: Some(EpochKeys::new(1, room_key, allowed)),
            previous: VecDeque::new(),
            outbound_counter: 0,
        })
    }

    /// Guest initializes an ephemeral X25519 keypair and returns `(cipher, key_hello_packet)`
    /// to send immediately to `MemberId::HOST`.
    pub fn new_guest(
        me: MemberId,
        room_code: String,
        join_key: Option<String>,
        e2ee_secret: Option<[u8; KEY_LEN]>,
    ) -> Result<(Self, Vec<u8>), CryptoError> {
        let rng = SystemRandom::new();
        let private_key =
            EphemeralPrivateKey::generate(&X25519, &rng).map_err(|_| CryptoError::Rng)?;
        let pub_bytes = private_key
            .compute_public_key()
            .map_err(|_| CryptoError::Rng)?;
        let client_pubkey: [u8; PUBKEY_LEN] = pub_bytes
            .as_ref()
            .try_into()
            .map_err(|_| CryptoError::Rng)?;
        let mut client_nonce = [0u8; HANDSHAKE_NONCE_LEN];
        getrandom::fill(&mut client_nonce).map_err(|_| CryptoError::Rng)?;

        let hello = encode_key_hello(ROOM_PROTOCOL_VERSION, &client_pubkey, &client_nonce);
        let cipher = Self {
            me,
            room_code,
            join_key: join_key.unwrap_or_default(),
            e2ee_secret,
            role: Role::Guest {
                pending: Some(GuestHandshake {
                    private_key,
                    client_pubkey,
                    client_nonce,
                }),
                pairwise: None,
                local_binding: None,
            },
            current: None,
            previous: VecDeque::new(),
            outbound_counter: 0,
        };
        Ok((cipher, hello))
    }

    pub fn is_established(&self) -> bool {
        self.current.is_some()
    }

    pub fn current_epoch(&self) -> Option<u32> {
        self.current.as_ref().map(|e| e.epoch)
    }

    /// Expire previous epochs whose [`PREVIOUS_EPOCH_GRACE`] window has elapsed.
    pub fn expire_previous(&mut self, now: Instant) {
        self.previous.retain(|prev| now < prev.expires_at);
    }

    fn push_previous(&mut self, keys: EpochKeys, now: Instant) {
        self.expire_previous(now);
        if self.previous.len() == MAX_PREVIOUS_EPOCHS {
            self.previous.pop_front();
        }
        self.previous.push_back(PreviousEpoch {
            keys,
            expires_at: now + PREVIOUS_EPOCH_GRACE,
        });
    }

    /// Remove a departed/kicked/banned peer's pairwise key and exclude it
    /// immediately from `current` and every retained `previous` epoch.
    /// Returns `true` if the peer had an active key or authorization entry.
    pub fn drop_peer(&mut self, peer: MemberId) -> bool {
        let mut removed = false;
        if let Role::Host { pairwise, joins } = &mut self.role {
            joins.pending.retain(|hello| hello.from != peer);
            removed |= pairwise.remove(&peer).is_some();
        }
        if let Some(cur) = &mut self.current {
            removed |= cur.allowed_senders.contains_key(&peer);
            cur.drop_peer(peer);
        }
        for prev in &mut self.previous {
            removed |= prev.keys.allowed_senders.contains_key(&peer);
            prev.keys.drop_peer(peer);
        }
        removed
    }

    /// Host-only: rotate the room key to `epoch + 1` (after a departure, kick,
    /// or ban) and return `(peer, rekey_packet)` frames for every remaining peer.
    pub fn rotate_room_key(
        &mut self,
        now: Instant,
    ) -> Result<Vec<(MemberId, Vec<u8>)>, CryptoError> {
        self.expire_previous(now);
        let Role::Host { pairwise, .. } = &mut self.role else {
            return Err(CryptoError::UnexpectedHandshake(self.me));
        };
        let prev = self.current.take().ok_or(CryptoError::NotEstablished)?;
        let next_epoch = prev.epoch.checked_add(1).ok_or(CryptoError::CounterExhausted)?;
        let mut next_key = [0u8; KEY_LEN];
        getrandom::fill(&mut next_key).map_err(|_| CryptoError::Rng)?;
        let next_allowed = prev.allowed_senders.clone();

        let packets = build_rekey_packets(
            pairwise,
            &self.room_code,
            next_epoch,
            &next_key,
            &next_allowed,
        )?;

        self.push_previous(prev, now);
        self.current = Some(EpochKeys::new(next_epoch, next_key, next_allowed));
        self.outbound_counter = 0;
        Ok(packets)
    }

    /// Encrypt and authenticate a serialized `RoomMessage` for transmission over the relay.
    pub fn seal(&mut self, plaintext: &[u8], now: Instant) -> Result<Vec<u8>, CryptoError> {
        self.expire_previous(now);
        let cur = self.current.as_mut().ok_or(CryptoError::NotEstablished)?;
        let counter = self
            .outbound_counter
            .checked_add(1)
            .ok_or(CryptoError::CounterExhausted)?;
        let epoch = cur.epoch;
        let (key, binding) = cur.sender_key_and_binding(&self.room_code, self.me)?;
        self.outbound_counter = counter;
        let nonce = make_message_nonce(epoch, counter);
        let aad = make_message_aad(&self.room_code, self.me, &binding, epoch, counter);

        let mut in_out = plaintext.to_vec();
        key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
            .map_err(|_| CryptoError::AuthenticationFailed)?;

        let mut wire = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 4 + 8 + in_out.len());
        wire.extend_from_slice(&ENVELOPE_MAGIC);
        wire.push(KIND_SEALED);
        wire.extend_from_slice(&epoch.to_le_bytes());
        wire.extend_from_slice(&counter.to_le_bytes());
        wire.extend_from_slice(&in_out);
        Ok(wire)
    }

    /// Process an incoming binary payload from `from` over the relay.
    /// An empty `SendHandshakes` defers a join until [`Self::poll_pending_hello`].
    /// Rejects plaintext (`FN6R\x01`), unauthorized/evicted senders, tampered
    /// ciphertexts, wrong-sender frames, wrong-room frames, expired epochs, and
    /// replayed counters fail-closed.
    pub fn receive(
        &mut self,
        from: MemberId,
        wire: &[u8],
        now: Instant,
    ) -> Result<CryptoEvent, CryptoError> {
        self.expire_previous(now);
        let (&kind, body) = wire
            .strip_prefix(&ENVELOPE_MAGIC)
            .and_then(<[u8]>::split_first)
            .ok_or(CryptoError::InvalidHeader)?;

        match kind {
            KIND_KEY_HELLO => self.on_key_hello(from, body, now),
            KIND_KEY_GRANT => self.on_key_grant(from, body),
            KIND_KEY_REKEY => self.on_key_rekey(from, body, now),
            KIND_VERSION_MISMATCH => self.on_version_mismatch(from, body),
            KIND_SEALED => self.open_sealed(from, body),
            _ => Err(CryptoError::InvalidHeader),
        }
    }

    fn on_key_hello(
        &mut self,
        from: MemberId,
        body: &[u8],
        now: Instant,
    ) -> Result<CryptoEvent, CryptoError> {
        let Role::Host { pairwise, joins } = &mut self.role else {
            return Err(CryptoError::UnexpectedHandshake(from));
        };
        if from == MemberId::HOST {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        // Reject duplicate KeyHello for an already-established peer so a
        // replayed or spoofed handshake can never overwrite a live pairwise key.
        if pairwise.contains_key(&from) || joins.pending.iter().any(|hello| hello.from == from) {
            return Err(CryptoError::DuplicateHandshake(from));
        }
        let hello = decode_key_hello(from, body)?;
        if !joins.pending.is_empty() || !joins.admit(now) {
            if joins.pending.len() >= MAX_ROOM_MEMBERS {
                return Err(CryptoError::MalformedHandshake);
            }
            // The guest sends KeyHello only once. Keep one validated request per live peer.
            joins.pending.push_back(hello);
            return Ok(CryptoEvent::SendHandshakes(Vec::new()));
        }
        self.grant_hello(hello, now)
            .map(CryptoEvent::SendHandshakes)
    }

    /// Hosts poll after processing departures and moderation each tick. Returns
    /// the joining peer and the grant/rekey packets to send, or its error.
    pub fn poll_pending_hello(
        &mut self,
        now: Instant,
    ) -> Option<(MemberId, Result<HandshakePackets, CryptoError>)> {
        let Role::Host { joins, .. } = &mut self.role else {
            return None;
        };
        if joins.pending.is_empty() || !joins.admit(now) {
            return None;
        }
        let hello = joins.pending.pop_front()?;
        Some((hello.from, self.grant_hello(hello, now)))
    }

    fn grant_hello(
        &mut self,
        hello: KeyHello,
        now: Instant,
    ) -> Result<HandshakePackets, CryptoError> {
        let KeyHello {
            from,
            protocol,
            client_pubkey,
            client_nonce,
        } = hello;
        let Role::Host { pairwise, .. } = &mut self.role else {
            return Err(CryptoError::UnexpectedHandshake(from));
        };
        if protocol != ROOM_PROTOCOL_VERSION {
            return Ok(vec![(from, encode_version_mismatch(ROOM_PROTOCOL_VERSION))]);
        }

        let cur_members = self
            .current
            .as_ref()
            .ok_or(CryptoError::NotEstablished)?
            .allowed_senders
            .len();
        if cur_members >= MAX_ROOM_MEMBERS {
            return Err(CryptoError::MalformedHandshake);
        }

        let rng = SystemRandom::new();
        let host_sk = EphemeralPrivateKey::generate(&X25519, &rng).map_err(|_| CryptoError::Rng)?;
        let host_pub_bytes = host_sk
            .compute_public_key()
            .map_err(|_| CryptoError::Rng)?;
        let host_pubkey: [u8; PUBKEY_LEN] = host_pub_bytes
            .as_ref()
            .try_into()
            .map_err(|_| CryptoError::Rng)?;
        let mut server_nonce = [0u8; HANDSHAKE_NONCE_LEN];
        getrandom::fill(&mut server_nonce).map_err(|_| CryptoError::Rng)?;

        let peer_pub = UnparsedPublicKey::new(&X25519, &client_pubkey);
        let room_code = self.room_code.clone();
        let join_key = self.join_key.clone();
        let e2ee_secret = self.e2ee_secret;
        let pairwise_key = agree_ephemeral(
            host_sk,
            peer_pub,
            CryptoError::AuthenticationFailed,
            |shared_secret| {
                derive_pairwise_key(
                    shared_secret,
                    e2ee_secret.as_ref(),
                    &room_code,
                    &join_key,
                    from,
                    &client_nonce,
                    &server_nonce,
                )
            },
        )?;

        let join_binding = derive_join_binding(&client_pubkey, &client_nonce, &server_nonce);

        // Rotate to epoch + 1 with a fresh room_key and updated allowed_senders
        // (including the newcomer's unique per-join binding) so every peer
        // immediately knows the newcomer's binding and keys never collide.
        let prev = self.current.take().ok_or(CryptoError::NotEstablished)?;
        let next_epoch = prev.epoch.checked_add(1).ok_or(CryptoError::CounterExhausted)?;
        let mut next_room_key = [0u8; KEY_LEN];
        getrandom::fill(&mut next_room_key).map_err(|_| CryptoError::Rng)?;
        let mut next_allowed = prev.allowed_senders.clone();
        next_allowed.insert(from, join_binding);

        let mut packets = build_rekey_packets(
            pairwise,
            &self.room_code,
            next_epoch,
            &next_room_key,
            &next_allowed,
        )?;

        let wrapped_grant = wrap_room_key_grant(
            &pairwise_key,
            &self.room_code,
            from,
            protocol,
            &host_pubkey,
            &client_pubkey,
            &client_nonce,
            &server_nonce,
            next_epoch,
            &next_room_key,
            &next_allowed,
        )?;
        pairwise.insert(
            from,
            PairwiseLink {
                key: pairwise_key,
                next_rekey_seq: 1,
            },
        );
        packets.push((
            from,
            encode_key_grant(
                ROOM_PROTOCOL_VERSION,
                &host_pubkey,
                &server_nonce,
                next_epoch,
                &wrapped_grant,
            ),
        ));

        self.push_previous(prev, now);
        self.current = Some(EpochKeys::new(next_epoch, next_room_key, next_allowed));
        self.outbound_counter = 0;

        Ok(packets)
    }

    fn on_key_grant(&mut self, from: MemberId, body: &[u8]) -> Result<CryptoEvent, CryptoError> {
        if from != MemberId::HOST {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        let Role::Guest {
            pending,
            pairwise,
            local_binding,
        } = &mut self.role
        else {
            return Err(CryptoError::UnexpectedHandshake(from));
        };
        let (protocol, host_pubkey, server_nonce, epoch, wrapped) = decode_key_grant(body)?;
        if protocol != ROOM_PROTOCOL_VERSION {
            return Ok(CryptoEvent::VersionMismatch { protocol });
        }
        if epoch == 0 {
            return Err(CryptoError::MalformedHandshake);
        }
        let Some(handshake) = pending.take() else {
            return Err(CryptoError::UnexpectedHandshake(from));
        };

        let peer_pub = UnparsedPublicKey::new(&X25519, &host_pubkey);
        let room_code = self.room_code.clone();
        let join_key = self.join_key.clone();
        let e2ee_secret = self.e2ee_secret;
        let me = self.me;
        let client_nonce = handshake.client_nonce;
        let client_pubkey = handshake.client_pubkey;
        let pairwise_key = agree_ephemeral(
            handshake.private_key,
            peer_pub,
            CryptoError::AuthenticationFailed,
            |shared_secret| {
                derive_pairwise_key(
                    shared_secret,
                    e2ee_secret.as_ref(),
                    &room_code,
                    &join_key,
                    me,
                    &client_nonce,
                    &server_nonce,
                )
            },
        )?;

        let (room_key, allowed_senders) = unwrap_room_key_grant(
            &pairwise_key,
            &self.room_code,
            self.me,
            protocol,
            &host_pubkey,
            &client_pubkey,
            &client_nonce,
            &server_nonce,
            epoch,
            wrapped,
        )?;
        let expected_binding = derive_join_binding(&client_pubkey, &client_nonce, &server_nonce);
        if allowed_senders.get(&self.me) != Some(&expected_binding)
            || !allowed_senders.contains_key(&MemberId::HOST)
        {
            return Err(CryptoError::MalformedHandshake);
        }
        *pairwise = Some(PairwiseLink {
            key: pairwise_key,
            next_rekey_seq: 1,
        });
        *local_binding = Some(expected_binding);
        self.previous.clear();
        self.current = Some(EpochKeys::new(epoch, room_key, allowed_senders));
        self.outbound_counter = 0;
        Ok(CryptoEvent::KeyEstablished)
    }

    fn on_key_rekey(
        &mut self,
        from: MemberId,
        body: &[u8],
        now: Instant,
    ) -> Result<CryptoEvent, CryptoError> {
        if from != MemberId::HOST {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        let Role::Guest {
            pairwise: Some(link),
            local_binding: Some(expected_binding),
            ..
        } = &mut self.role
        else {
            return Err(CryptoError::UnexpectedHandshake(from));
        };
        let (rekey_seq, epoch, wrapped) = decode_key_rekey(body)?;
        if rekey_seq < link.next_rekey_seq {
            return Err(CryptoError::Replayed {
                counter: rekey_seq,
                last: link.next_rekey_seq.saturating_sub(1),
            });
        }
        let current_epoch = self.current.as_ref().map_or(0, |c| c.epoch);
        if epoch <= current_epoch {
            return Err(CryptoError::UnknownEpoch(epoch));
        }
        let (next_key, next_allowed) = unwrap_room_key_rekey(
            &link.key,
            &self.room_code,
            self.me,
            rekey_seq,
            epoch,
            wrapped,
        )?;
        if next_allowed.get(&self.me) != Some(expected_binding)
            || !next_allowed.contains_key(&MemberId::HOST)
        {
            return Err(CryptoError::MalformedHandshake);
        }
        link.next_rekey_seq = rekey_seq
            .checked_add(1)
            .ok_or(CryptoError::CounterExhausted)?;
        // Immediately drop any evicted/departed peers from every retained
        // previous epoch's allowed_senders so they cannot inject old-epoch
        // frames during the 5-second grace window.
        for retained in &mut self.previous {
            retained.keys.retain_senders(&next_allowed);
        }
        if let Some(mut prev) = self.current.take() {
            prev.retain_senders(&next_allowed);
            self.push_previous(prev, now);
        }
        self.current = Some(EpochKeys::new(epoch, next_key, next_allowed));
        self.outbound_counter = 0;
        Ok(CryptoEvent::Rekeyed { epoch })
    }

    fn on_version_mismatch(
        &mut self,
        from: MemberId,
        body: &[u8],
    ) -> Result<CryptoEvent, CryptoError> {
        if from != MemberId::HOST || matches!(self.role, Role::Host { .. }) {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        let protocol = decode_version_mismatch(body)?;
        Ok(CryptoEvent::VersionMismatch { protocol })
    }

    fn open_sealed(&mut self, from: MemberId, body: &[u8]) -> Result<CryptoEvent, CryptoError> {
        let (epoch, rest) = body.split_first_chunk().ok_or(CryptoError::InvalidHeader)?;
        let (counter, ciphertext) = rest.split_first_chunk().ok_or(CryptoError::InvalidHeader)?;
        if ciphertext.len() < TAG_LEN {
            return Err(CryptoError::InvalidHeader);
        }
        let epoch = u32::from_le_bytes(*epoch);
        let counter = u64::from_le_bytes(*counter);
        if counter == 0 {
            return Err(CryptoError::Replayed { counter: 0, last: 0 });
        }

        let is_guest = matches!(self.role, Role::Guest { .. });
        let epoch_keys = if let Some(cur) = self.current.as_mut().filter(|c| c.epoch == epoch) {
            cur
        } else if let Some(prev) = self.previous.iter_mut().find(|p| p.keys.epoch == epoch) {
            &mut prev.keys
        } else if is_guest
            && self
                .current
                .as_ref()
                .is_some_and(|cur| epoch > cur.epoch && epoch <= cur.epoch.saturating_add(MAX_FUTURE_EPOCH_AHEAD))
        {
            return Err(CryptoError::FutureEpoch(epoch));
        } else if self.current.is_none() && self.previous.is_empty() {
            return Err(CryptoError::NotEstablished);
        } else {
            return Err(CryptoError::UnknownEpoch(epoch));
        };

        let last = epoch_keys.last_counter.get(&from).copied().unwrap_or(0);
        if counter <= last {
            return Err(CryptoError::Replayed { counter, last });
        }

        let (key, binding) = epoch_keys.sender_key_and_binding(&self.room_code, from)?;
        let nonce = make_message_nonce(epoch, counter);
        let aad = make_message_aad(&self.room_code, from, &binding, epoch, counter);

        let mut in_out = ciphertext.to_vec();
        let plaintext = key
            .open_in_place(nonce, Aad::from(aad), &mut in_out)
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        let len = plaintext.len();
        in_out.truncate(len);

        // Update replay watermark ONLY after AEAD authentication succeeds.
        epoch_keys.last_counter.insert(from, counter);
        Ok(CryptoEvent::Plaintext(in_out))
    }
}

fn build_rekey_packets(
    pairwise: &mut BTreeMap<MemberId, PairwiseLink>,
    room_code: &str,
    next_epoch: u32,
    next_room_key: &[u8; KEY_LEN],
    next_allowed: &BTreeMap<MemberId, [u8; BINDING_LEN]>,
) -> Result<Vec<(MemberId, Vec<u8>)>, CryptoError> {
    let mut packets = Vec::with_capacity(pairwise.len());
    for (&peer, link) in pairwise.iter_mut() {
        let seq = link.next_rekey_seq;
        link.next_rekey_seq = seq.checked_add(1).ok_or(CryptoError::CounterExhausted)?;
        let wrapped = wrap_room_key_rekey(
            &link.key,
            room_code,
            peer,
            seq,
            next_epoch,
            next_room_key,
            next_allowed,
        )?;
        packets.push((peer, encode_key_rekey(seq, next_epoch, &wrapped)));
    }
    Ok(packets)
}

fn derive_join_binding(
    client_pubkey: &[u8; PUBKEY_LEN],
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
) -> [u8; BINDING_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(b"fn64-join-binding-v1");
    hasher.update(client_pubkey);
    hasher.update(client_nonce);
    hasher.update(server_nonce);
    hasher.finalize().into()
}

fn derive_pairwise_key(
    shared_secret: &[u8],
    e2ee_secret: Option<&[u8; KEY_LEN]>,
    room_code: &str,
    join_key: &str,
    guest_id: MemberId,
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
) -> Result<LessSafeKey, CryptoError> {
    let mut salt_hash = Sha256::new();
    salt_hash.update(b"fn64-room-e2ee-v2");
    salt_hash.update(room_code.as_bytes());
    salt_hash.update([0]);
    salt_hash.update(join_key.as_bytes());
    salt_hash.update([u8::from(e2ee_secret.is_some())]);
    salt_hash.update(client_nonce);
    salt_hash.update(server_nonce);
    let salt_bytes: [u8; 32] = salt_hash.finalize().into();

    // Mix client-side PSK directly into HKDF IKM alongside the X25519 shared
    // secret so an active relay MITM without `e2ee_secret` cannot derive the
    // pairwise key even if it knows `room_code` and `join_key`.
    let mut ikm = Vec::with_capacity(shared_secret.len() + 1 + KEY_LEN);
    ikm.extend_from_slice(shared_secret);
    if let Some(psk) = e2ee_secret {
        ikm.push(1);
        ikm.extend_from_slice(psk);
    } else {
        ikm.push(0);
    }

    let salt = Salt::new(HKDF_SHA256, &salt_bytes);
    let prk = salt.extract(&ikm);
    let info = [b"fn64-pairwise-key-v2".as_slice(), &[guest_id.0]];
    expand_key(&prk, &info)
}

fn derive_sender_key(
    room_key: &[u8; KEY_LEN],
    room_code: &str,
    epoch: u32,
    sender: MemberId,
    join_binding: &[u8; BINDING_LEN],
) -> Result<LessSafeKey, CryptoError> {
    let mut salt_buf = Vec::with_capacity(24 + room_code.len() + 4 + BINDING_LEN);
    salt_buf.extend_from_slice(b"fn64-room-sender-v2");
    salt_buf.extend_from_slice(room_code.as_bytes());
    salt_buf.extend_from_slice(&epoch.to_le_bytes());
    salt_buf.extend_from_slice(join_binding);

    let salt = Salt::new(HKDF_SHA256, &salt_buf);
    let prk = salt.extract(room_key);
    let info = [b"fn64-sender-subkey".as_slice(), &[sender.0]];
    expand_key(&prk, &info)
}

fn expand_key(prk: &Prk, info: &[&[u8]]) -> Result<LessSafeKey, CryptoError> {
    let mut key = [0u8; KEY_LEN];
    prk.expand(info, Raw32)
        .and_then(|okm| okm.fill(&mut key))
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    UnboundKey::new(&CHACHA20_POLY1305, &key)
        .map(LessSafeKey::new)
        .map_err(|_| CryptoError::AuthenticationFailed)
}

fn encode_epoch_payload(
    room_key: &[u8; KEY_LEN],
    allowed_senders: &BTreeMap<MemberId, [u8; BINDING_LEN]>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(KEY_LEN + 1 + allowed_senders.len() * (1 + BINDING_LEN));
    out.extend_from_slice(room_key);
    out.push(allowed_senders.len() as u8);
    for (&id, binding) in allowed_senders {
        out.push(id.0);
        out.extend_from_slice(binding);
    }
    out
}

fn take_handshake<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], CryptoError> {
    let (head, rest) = bytes
        .split_first_chunk()
        .ok_or(CryptoError::MalformedHandshake)?;
    *bytes = rest;
    Ok(*head)
}

#[allow(clippy::type_complexity)]
fn decode_epoch_payload(
    mut plain: &[u8],
) -> Result<([u8; KEY_LEN], BTreeMap<MemberId, [u8; BINDING_LEN]>), CryptoError> {
    let room_key = take_handshake(&mut plain)?;
    let [count] = take_handshake(&mut plain)?;
    if !(1..=MAX_ROOM_MEMBERS).contains(&usize::from(count)) {
        return Err(CryptoError::MalformedHandshake);
    }
    let mut allowed = BTreeMap::new();
    for _ in 0..count {
        let [id] = take_handshake(&mut plain)?;
        let binding = take_handshake(&mut plain)?;
        if allowed.insert(MemberId(id), binding).is_some() {
            return Err(CryptoError::MalformedHandshake);
        }
    }
    if !plain.is_empty() {
        return Err(CryptoError::MalformedHandshake);
    }
    Ok((room_key, allowed))
}

fn make_message_nonce(epoch: u32, counter: u64) -> Nonce {
    let mut bytes = [0u8; NONCE_LEN];
    bytes[0..4].copy_from_slice(&epoch.to_le_bytes());
    bytes[4..12].copy_from_slice(&counter.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

fn make_message_aad(
    room_code: &str,
    sender: MemberId,
    join_binding: &[u8; BINDING_LEN],
    epoch: u32,
    counter: u64,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(8 + room_code.len() + 1 + BINDING_LEN + 4 + 8);
    aad.extend_from_slice(b"FN6E\x01msg");
    aad.extend_from_slice(room_code.as_bytes());
    aad.push(sender.0);
    aad.extend_from_slice(join_binding);
    aad.extend_from_slice(&epoch.to_le_bytes());
    aad.extend_from_slice(&counter.to_le_bytes());
    aad
}

#[allow(clippy::too_many_arguments)]
fn make_grant_aad(
    room_code: &str,
    guest_id: MemberId,
    protocol: u16,
    host_pubkey: &[u8; PUBKEY_LEN],
    client_pubkey: &[u8; PUBKEY_LEN],
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    epoch: u32,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(10 + room_code.len() + 1 + 2 + 64 + 32 + 4);
    aad.extend_from_slice(b"FN6E\x01grant");
    aad.extend_from_slice(room_code.as_bytes());
    aad.push(guest_id.0);
    aad.extend_from_slice(&protocol.to_le_bytes());
    aad.extend_from_slice(host_pubkey);
    aad.extend_from_slice(client_pubkey);
    aad.extend_from_slice(client_nonce);
    aad.extend_from_slice(server_nonce);
    aad.extend_from_slice(&epoch.to_le_bytes());
    aad
}

#[allow(clippy::too_many_arguments)]
fn wrap_room_key_grant(
    pairwise_key: &LessSafeKey,
    room_code: &str,
    guest_id: MemberId,
    protocol: u16,
    host_pubkey: &[u8; PUBKEY_LEN],
    client_pubkey: &[u8; PUBKEY_LEN],
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    epoch: u32,
    room_key: &[u8; KEY_LEN],
    allowed_senders: &BTreeMap<MemberId, [u8; BINDING_LEN]>,
) -> Result<Vec<u8>, CryptoError> {
    let aad = make_grant_aad(
        room_code,
        guest_id,
        protocol,
        host_pubkey,
        client_pubkey,
        client_nonce,
        server_nonce,
        epoch,
    );
    let mut buf = encode_epoch_payload(room_key, allowed_senders);
    pairwise_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key([0u8; NONCE_LEN]),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    Ok(buf)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn unwrap_room_key_grant(
    pairwise_key: &LessSafeKey,
    room_code: &str,
    guest_id: MemberId,
    protocol: u16,
    host_pubkey: &[u8; PUBKEY_LEN],
    client_pubkey: &[u8; PUBKEY_LEN],
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    epoch: u32,
    wrapped: &[u8],
) -> Result<([u8; KEY_LEN], BTreeMap<MemberId, [u8; BINDING_LEN]>), CryptoError> {
    let aad = make_grant_aad(
        room_code,
        guest_id,
        protocol,
        host_pubkey,
        client_pubkey,
        client_nonce,
        server_nonce,
        epoch,
    );
    let mut buf = wrapped.to_vec();
    let plain = pairwise_key
        .open_in_place(
            Nonce::assume_unique_for_key([0u8; NONCE_LEN]),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    decode_epoch_payload(plain)
}

fn make_rekey_nonce(rekey_seq: u64) -> Nonce {
    let mut bytes = [0u8; NONCE_LEN];
    bytes[4..12].copy_from_slice(&rekey_seq.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

fn make_rekey_aad(room_code: &str, guest_id: MemberId, rekey_seq: u64, epoch: u32) -> Vec<u8> {
    let mut aad = Vec::with_capacity(10 + room_code.len() + 1 + 8 + 4);
    aad.extend_from_slice(b"FN6E\x01rekey");
    aad.extend_from_slice(room_code.as_bytes());
    aad.push(guest_id.0);
    aad.extend_from_slice(&rekey_seq.to_le_bytes());
    aad.extend_from_slice(&epoch.to_le_bytes());
    aad
}

fn wrap_room_key_rekey(
    pairwise_key: &LessSafeKey,
    room_code: &str,
    guest_id: MemberId,
    rekey_seq: u64,
    epoch: u32,
    room_key: &[u8; KEY_LEN],
    allowed_senders: &BTreeMap<MemberId, [u8; BINDING_LEN]>,
) -> Result<Vec<u8>, CryptoError> {
    let aad = make_rekey_aad(room_code, guest_id, rekey_seq, epoch);
    let mut buf = encode_epoch_payload(room_key, allowed_senders);
    pairwise_key
        .seal_in_place_append_tag(make_rekey_nonce(rekey_seq), Aad::from(aad), &mut buf)
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    Ok(buf)
}

#[allow(clippy::type_complexity)]
fn unwrap_room_key_rekey(
    pairwise_key: &LessSafeKey,
    room_code: &str,
    guest_id: MemberId,
    rekey_seq: u64,
    epoch: u32,
    wrapped: &[u8],
) -> Result<([u8; KEY_LEN], BTreeMap<MemberId, [u8; BINDING_LEN]>), CryptoError> {
    let aad = make_rekey_aad(room_code, guest_id, rekey_seq, epoch);
    let mut buf = wrapped.to_vec();
    let plain = pairwise_key
        .open_in_place(make_rekey_nonce(rekey_seq), Aad::from(aad), &mut buf)
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    decode_epoch_payload(plain)
}

fn encode_key_hello(
    protocol: u16,
    client_pubkey: &[u8; PUBKEY_LEN],
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_KEY_HELLO);
    out.extend_from_slice(&protocol.to_le_bytes());
    out.extend_from_slice(client_pubkey);
    out.extend_from_slice(client_nonce);
    out
}

fn decode_key_hello(from: MemberId, mut body: &[u8]) -> Result<KeyHello, CryptoError> {
    let protocol = u16::from_le_bytes(take_handshake(&mut body)?);
    let client_pubkey = take_handshake(&mut body)?;
    let client_nonce = body
        .try_into()
        .map_err(|_| CryptoError::MalformedHandshake)?;
    Ok(KeyHello {
        from,
        protocol,
        client_pubkey,
        client_nonce,
    })
}

fn encode_key_grant(
    protocol: u16,
    host_pubkey: &[u8; PUBKEY_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    epoch: u32,
    wrapped: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        ENVELOPE_MAGIC.len() + 1 + 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN + 4 + wrapped.len(),
    );
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_KEY_GRANT);
    out.extend_from_slice(&protocol.to_le_bytes());
    out.extend_from_slice(host_pubkey);
    out.extend_from_slice(server_nonce);
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(wrapped);
    out
}

#[allow(clippy::type_complexity)]
fn decode_key_grant(
    mut body: &[u8],
) -> Result<(u16, [u8; PUBKEY_LEN], [u8; HANDSHAKE_NONCE_LEN], u32, &[u8]), CryptoError> {
    let protocol = u16::from_le_bytes(take_handshake(&mut body)?);
    let host_pubkey = take_handshake(&mut body)?;
    let server_nonce = take_handshake(&mut body)?;
    let epoch = u32::from_le_bytes(take_handshake(&mut body)?);
    let wrapped = wrapped_payload(body)?;
    Ok((protocol, host_pubkey, server_nonce, epoch, wrapped))
}

fn encode_key_rekey(rekey_seq: u64, epoch: u32, wrapped: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 8 + 4 + wrapped.len());
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_KEY_REKEY);
    out.extend_from_slice(&rekey_seq.to_le_bytes());
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(wrapped);
    out
}

fn decode_key_rekey(mut body: &[u8]) -> Result<(u64, u32, &[u8]), CryptoError> {
    let rekey_seq = u64::from_le_bytes(take_handshake(&mut body)?);
    let epoch = u32::from_le_bytes(take_handshake(&mut body)?);
    Ok((rekey_seq, epoch, wrapped_payload(body)?))
}

fn wrapped_payload(body: &[u8]) -> Result<&[u8], CryptoError> {
    let min = KEY_LEN + 1 + (1 + BINDING_LEN) + TAG_LEN;
    let max = KEY_LEN + 1 + MAX_ROOM_MEMBERS * (1 + BINDING_LEN) + TAG_LEN;
    if !(min..=max).contains(&body.len()) {
        return Err(CryptoError::MalformedHandshake);
    }
    Ok(body)
}

fn encode_version_mismatch(expected_protocol: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 2);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_VERSION_MISMATCH);
    out.extend_from_slice(&expected_protocol.to_le_bytes());
    out
}

fn decode_version_mismatch(body: &[u8]) -> Result<u16, CryptoError> {
    Ok(u16::from_le_bytes(
        body.try_into()
            .map_err(|_| CryptoError::MalformedHandshake)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::message::{ChatText, ControlMessage, RoomMessage};

    #[test]
    fn malformed_handshakes_reject_short_oversized_and_duplicate_fields() {
        let peer = MemberId(1);
        let hello = [0; 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN];
        for len in 0..hello.len() {
            assert!(matches!(
                decode_key_hello(peer, &hello[..len]),
                Err(CryptoError::MalformedHandshake)
            ));
        }
        assert!(decode_key_hello(peer, &hello).is_ok());
        let min = KEY_LEN + 1 + 1 + BINDING_LEN + TAG_LEN;
        let max = KEY_LEN + 1 + MAX_ROOM_MEMBERS * (1 + BINDING_LEN) + TAG_LEN;
        let grant_header = hello.len() + 4;
        let rekey_header = 8 + 4;
        let bytes = vec![0; grant_header + max + 1];
        for len in 0..=bytes.len() {
            let body = &bytes[..len];
            assert_eq!(
                decode_key_grant(body).is_ok(),
                (grant_header + min..=grant_header + max).contains(&len)
            );
            assert_eq!(
                decode_key_rekey(body).is_ok(),
                (rekey_header + min..=rekey_header + max).contains(&len)
            );
            assert_eq!(decode_version_mismatch(body).is_ok(), len == 2);
        }
        assert!(decode_key_hello(peer, &bytes).is_err());

        let allowed = BTreeMap::from([(peer, [7; BINDING_LEN])]);
        let mut payload = encode_epoch_payload(&[3; KEY_LEN], &allowed);
        for len in 0..payload.len() {
            assert_eq!(
                decode_epoch_payload(&payload[..len]),
                Err(CryptoError::MalformedHandshake)
            );
        }
        assert_eq!(decode_epoch_payload(&payload), Ok(([3; KEY_LEN], allowed)));
        payload.push(0);
        assert_eq!(
            decode_epoch_payload(&payload),
            Err(CryptoError::MalformedHandshake)
        );
        payload.pop();
        payload.extend_from_within(KEY_LEN + 1..);
        for count in [0, 2, u8::MAX] {
            payload[KEY_LEN] = count;
            assert_eq!(
                decode_epoch_payload(&payload),
                Err(CryptoError::MalformedHandshake)
            );
        }
    }

    #[test]
    fn malformed_room_frames_leave_the_valid_counter_available() -> Result<(), CryptoError> {
        let now = Instant::now();
        let (mut host, mut guest) = pair("ABC234", None, None, now);
        let mut frame = host.seal(b"payload", now)?;
        for len in 0..frame.len() {
            assert!(guest.receive(MemberId::HOST, &frame[..len], now).is_err());
        }
        frame[0] ^= 1;
        assert_eq!(
            guest.receive(MemberId::HOST, &frame, now),
            Err(CryptoError::InvalidHeader)
        );
        frame[0] ^= 1;
        frame.push(0);
        assert_eq!(
            guest.receive(MemberId::HOST, &frame, now),
            Err(CryptoError::AuthenticationFailed)
        );
        frame.pop();
        assert_eq!(
            guest.receive(MemberId::HOST, &frame, now)?,
            CryptoEvent::Plaintext(b"payload".to_vec())
        );
        Ok(())
    }

    fn pair(
        code: &str,
        join_key: Option<&str>,
        psk: Option<[u8; 32]>,
        now: Instant,
    ) -> (RoomCipher, RoomCipher) {
        let mut host =
            RoomCipher::new_host(code.into(), join_key.map(str::to_owned), psk).unwrap();
        let (mut guest, hello) = RoomCipher::new_guest(
            MemberId(1),
            code.into(),
            join_key.map(str::to_owned),
            psk,
        )
        .unwrap();
        let CryptoEvent::SendHandshakes(packets) = host.receive(MemberId(1), &hello, now).unwrap()
        else {
            panic!("expected SendHandshakes");
        };
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, MemberId(1));
        assert_eq!(
            guest.receive(MemberId::HOST, &packets[0].1, now).unwrap(),
            CryptoEvent::KeyEstablished
        );
        (host, guest)
    }

    fn join_guest(
        host: &mut RoomCipher,
        existing: &mut [(MemberId, &mut RoomCipher)],
        id: MemberId,
        code: &str,
        join_key: Option<&str>,
        psk: Option<[u8; 32]>,
        now: Instant,
    ) -> RoomCipher {
        let (mut guest, hello) =
            RoomCipher::new_guest(id, code.into(), join_key.map(str::to_owned), psk).unwrap();
        let CryptoEvent::SendHandshakes(packets) = host.receive(id, &hello, now).unwrap() else {
            panic!("expected SendHandshakes");
        };
        for (to, bytes) in packets {
            if to == id {
                assert_eq!(
                    guest.receive(MemberId::HOST, &bytes, now).unwrap(),
                    CryptoEvent::KeyEstablished
                );
            } else {
                let target = existing
                    .iter_mut()
                    .find(|(peer_id, _)| *peer_id == to)
                    .expect("existing peer");
                assert!(matches!(
                    target.1.receive(MemberId::HOST, &bytes, now).unwrap(),
                    CryptoEvent::Rekeyed { .. }
                ));
            }
        }
        guest
    }

    #[test]
    fn aead_encrypts_room_messages_and_hides_plaintext_from_relay() {
        let now = Instant::now();
        let psk = Some([0x77; 32]);
        let (mut host, mut guest) = pair("ABC234", Some("secret-join-key"), psk, now);
        let msg = RoomMessage::Control(ControlMessage::Chat {
            text: ChatText::new("secret lobby chat line").unwrap(),
        });
        let plain = msg.encode();
        let sealed = host.seal(&plain, now).unwrap();

        assert!(sealed.starts_with(&ENVELOPE_MAGIC));
        assert!(RoomMessage::decode(&sealed).is_err());
        assert!(!sealed
            .windows(6)
            .any(|w| w == b"secret" || w == b"FN6R\x01\x01"));

        let CryptoEvent::Plaintext(opened) = guest.receive(MemberId::HOST, &sealed, now).unwrap()
        else {
            panic!("expected Plaintext");
        };
        assert_eq!(RoomMessage::decode(&opened).unwrap(), msg);
    }

    #[test]
    fn active_relay_mitm_without_e2ee_secret_cannot_decrypt_or_forge_private_room() {
        let now = Instant::now();
        let psk = [0x9E; 32];
        let wrong_psk = [0x9F; 32];

        // Test both absent PSK (None) AND a wrong non-None PSK (Some(wrong_psk))
        // in both directions so removing the PSK bytes from HKDF IKM would fail.
        for (idx, attacker_psk) in [None, Some(wrong_psk)].into_iter().enumerate() {
            let mut real_host = RoomCipher::new_host(
                "MITM23".into(),
                Some("relay-known-join-key".into()),
                Some(psk),
            )
            .unwrap();
            let (mut real_guest, guest_hello) = RoomCipher::new_guest(
                MemberId(1),
                "MITM23".into(),
                Some("relay-known-join-key".into()),
                Some(psk),
            )
            .unwrap();

            // Malicious relay knows `room_code` and `join_key`, intercepts Guest's
            // KeyHello, and impersonates the host with its own X25519 keypair.
            let mut mitm_relay_as_host = RoomCipher::new_host(
                "MITM23".into(),
                Some("relay-known-join-key".into()),
                attacker_psk,
            )
            .unwrap();
            let CryptoEvent::SendHandshakes(forged_packets) = mitm_relay_as_host
                .receive(MemberId(1), &guest_hello, now)
                .unwrap()
            else {
                panic!();
            };
            assert_eq!(
                real_guest.receive(MemberId::HOST, &forged_packets[0].1, now),
                Err(CryptoError::AuthenticationFailed),
                "guest accepted forged host KeyGrant for case {idx}"
            );
            assert!(!real_guest.is_established());

            // Likewise, a MITM relay impersonating the guest (knowing room_code + join_key)
            // cannot unwrap the real host's KeyGrant or decrypt frames.
            let (mut mitm_relay_as_guest, mitm_hello) = RoomCipher::new_guest(
                MemberId(2),
                "MITM23".into(),
                Some("relay-known-join-key".into()),
                attacker_psk,
            )
            .unwrap();
            let CryptoEvent::SendHandshakes(host_packets) = real_host
                .receive(MemberId(2), &mitm_hello, now)
                .unwrap()
            else {
                panic!();
            };
            assert_eq!(
                mitm_relay_as_guest.receive(MemberId::HOST, &host_packets[0].1, now),
                Err(CryptoError::AuthenticationFailed),
                "attacker unwrapped host KeyGrant for case {idx}"
            );
            assert!(!mitm_relay_as_guest.is_established());
        }
    }

    #[test]
    fn in_flight_match_frame_survives_eight_rotations_only_until_its_deadline() {
        use crate::room::{Hex, MatchFrame};

        let now = Instant::now();
        let (mut host, mut guest) = pair("ABC234", None, None, now);
        let epoch = host.current_epoch().unwrap();
        let frame = RoomMessage::Frame {
            id: Hex([7; 16]),
            frame: MatchFrame {
                inputs: vec![(1, vec![fn64_runtime::ContInput::default()])],
                digests: Vec::new(),
            },
        }
        .encode();
        let first = guest.seal(&frame, now).unwrap();
        let late = guest.seal(&frame, now).unwrap();
        for _ in 0..8 {
            let packets = host.rotate_room_key(now).unwrap();
            guest.receive(MemberId::HOST, &packets[0].1, now).unwrap();
        }
        let expires = now + PREVIOUS_EPOCH_GRACE;
        assert_eq!(
            host.receive(MemberId(1), &first, expires - Duration::from_millis(1)),
            Ok(CryptoEvent::Plaintext(frame))
        );
        assert_eq!(
            host.receive(MemberId(1), &late, expires),
            Err(CryptoError::UnknownEpoch(epoch))
        );
        assert!(host.previous.is_empty());
        for _ in 0..40 {
            host.rotate_room_key(expires).unwrap();
        }
        assert_eq!(host.previous.len(), 32);
    }

    #[test]
    fn host_spaces_repeated_key_hellos_after_the_initial_burst() {
        let now = Instant::now();
        let mut host = RoomCipher::new_host("ABC234".into(), None, None).unwrap();
        for id in 1..=4 {
            let peer = MemberId(id);
            let (_, hello) = RoomCipher::new_guest(peer, "ABC234".into(), None, None).unwrap();
            let CryptoEvent::SendHandshakes(packets) = host.receive(peer, &hello, now).unwrap()
            else {
                panic!("expected handshake");
            };
            assert_eq!(packets.len(), 1);
            assert!(host.drop_peer(peer));
            host.rotate_room_key(now).unwrap();
        }
        let enqueue = |host: &mut RoomCipher, peer| {
            let (guest, hello) = RoomCipher::new_guest(peer, "ABC234".into(), None, None).unwrap();
            assert_eq!(
                host.receive(peer, &hello, now),
                Ok(CryptoEvent::SendHandshakes(Vec::new()))
            );
            assert_eq!(
                host.receive(peer, &hello, now),
                Err(CryptoError::DuplicateHandshake(peer))
            );
            guest
        };
        let mut fifth = enqueue(&mut host, MemberId(5));
        let _sixth = enqueue(&mut host, MemberId(6));
        assert!(host
            .poll_pending_hello(now + Duration::from_millis(499))
            .is_none());
        assert_eq!(host.current_epoch(), Some(9));
        let ready = now + Duration::from_millis(500);
        let (peer, packets) = host.poll_pending_hello(ready).unwrap();
        assert_eq!(peer, MemberId(5));
        assert_eq!(
            fifth.receive(MemberId::HOST, &packets.unwrap()[0].1, ready),
            Ok(CryptoEvent::KeyEstablished)
        );
        assert!(host.poll_pending_hello(ready).is_none());
        assert!(!host.drop_peer(MemberId(6)));
        assert!(host
            .poll_pending_hello(now + Duration::from_secs(1))
            .is_none());
        assert_eq!(host.current_epoch(), Some(10));
    }

    #[test]
    fn back_to_back_rotations_retain_bounded_previous_epochs_and_exclude_kicked_peer() {
        let t0 = Instant::now();
        let mut host = RoomCipher::new_host("B2B234".into(), None, None).unwrap();
        let mut g1 = join_guest(&mut host, &mut [], MemberId(1), "B2B234", None, None, t0);
        let mut g2 = join_guest(
            &mut host,
            &mut [(MemberId(1), &mut g1)],
            MemberId(2),
            "B2B234",
            None,
            None,
            t0,
        );
        let epoch_e = host.current_epoch().unwrap();

        // Both Guest 1 and Guest 2 seal frames at epoch E.
        let g1_epoch_e = g1.seal(b"kicked-epoch-e", t0).unwrap();
        let g2_epoch_e_1 = g2.seal(b"survivor-epoch-e-1", t0).unwrap();
        let g2_epoch_e_2 = g2.seal(b"survivor-epoch-e-2", t0).unwrap();

        // Rotation 1 (E -> E+1): Guest 3 joins.
        let mut g3 = join_guest(
            &mut host,
            &mut [(MemberId(1), &mut g1), (MemberId(2), &mut g2)],
            MemberId(3),
            "B2B234",
            None,
            None,
            t0 + Duration::from_millis(200),
        );
        assert_eq!(host.current_epoch(), Some(epoch_e + 1));

        // Rotation 2 (E+1 -> E+2): Host immediately kicks Guest 1!
        let t_kick = t0 + Duration::from_millis(400);
        assert!(host.drop_peer(MemberId(1)));
        let rekeys = host.rotate_room_key(t_kick).unwrap();
        assert_eq!(host.current_epoch(), Some(epoch_e + 2));
        for (to, bytes) in rekeys {
            match to {
                MemberId(2) => assert!(matches!(
                    g2.receive(MemberId::HOST, &bytes, t_kick).unwrap(),
                    CryptoEvent::Rekeyed { .. }
                )),
                MemberId(3) => assert!(matches!(
                    g3.receive(MemberId::HOST, &bytes, t_kick).unwrap(),
                    CryptoEvent::Rekeyed { .. }
                )),
                other => panic!("unexpected rekey recipient {other:?}"),
            }
        }

        // Surviving Guest 2's in-flight epoch-E frame STILL decrypts on Host after two
        // back-to-back rotations within the 5-second grace window!
        assert_eq!(
            host.receive(MemberId(2), &g2_epoch_e_1, t0 + Duration::from_secs(2))
                .unwrap(),
            CryptoEvent::Plaintext(b"survivor-epoch-e-1".to_vec())
        );

        // Kicked Guest 1's epoch-E frame is REJECTED with UnauthorizedSender on BOTH
        // Host and Guest 2 across every retained previous epoch!
        assert_eq!(
            host.receive(MemberId(1), &g1_epoch_e, t0 + Duration::from_secs(2)),
            Err(CryptoError::UnauthorizedSender(MemberId(1)))
        );
        assert_eq!(
            g2.receive(MemberId(1), &g1_epoch_e, t0 + Duration::from_secs(2)),
            Err(CryptoError::UnauthorizedSender(MemberId(1)))
        );

        // After PREVIOUS_EPOCH_GRACE (5s) from when epoch E was pushed (t0 + 200ms),
        // epoch E expires and even surviving Guest 2's remaining epoch-E frame fails with UnknownEpoch.
        let after_expiry = t0 + Duration::from_millis(200) + PREVIOUS_EPOCH_GRACE + Duration::from_millis(1);
        assert_eq!(
            host.receive(MemberId(2), &g2_epoch_e_2, after_expiry),
            Err(CryptoError::UnknownEpoch(epoch_e))
        );
    }

    #[test]
    fn reused_peer_id_gets_independent_sender_key_and_rejects_old_frames() {
        let now = Instant::now();
        let mut host = RoomCipher::new_host("REU234".into(), None, None).unwrap();
        let mut g1_first = join_guest(&mut host, &mut [], MemberId(1), "REU234", None, None, now);

        // First guest on peer_id=1 encrypts two frames at counter 1 and 2.
        let old_frame_1 = g1_first.seal(b"from-departed-peer-1", now).unwrap();
        let old_frame_2 = g1_first.seal(b"late-departed-frame", now).unwrap();
        assert_eq!(
            host.receive(MemberId(1), &old_frame_1, now).unwrap(),
            CryptoEvent::Plaintext(b"from-departed-peer-1".to_vec())
        );

        // First guest leaves: host drops peer 1 and rotates epoch.
        assert!(host.drop_peer(MemberId(1)));
        let _ = host.rotate_room_key(now).unwrap();

        // A malicious relay immediately reassigns the EXACT SAME peer_id=1 to a newcomer!
        let mut g1_newcomer =
            join_guest(&mut host, &mut [], MemberId(1), "REU234", None, None, now);
        let newcomer_frame_1 = g1_newcomer.seal(b"from-newcomer-peer-1", now).unwrap();

        // Newcomer's counter-1 frame decrypts cleanly with its own independent key.
        assert_eq!(
            host.receive(MemberId(1), &newcomer_frame_1, now).unwrap(),
            CryptoEvent::Plaintext(b"from-newcomer-peer-1".to_vec())
        );

        // Old peer_id=1 frame cannot be replayed as the newcomer (different epoch + binding).
        assert!(host.receive(MemberId(1), &old_frame_2, now).is_err());

        // Even if the departed peer tried to forge a frame with the newcomer's epoch header,
        // its sender key differs (different room_key AND different per-join binding).
        let mut epoch_swapped = old_frame_2;
        epoch_swapped[6..10].copy_from_slice(&host.current_epoch().unwrap().to_le_bytes());
        assert_eq!(
            host.receive(MemberId(1), &epoch_swapped, now),
            Err(CryptoError::AuthenticationFailed)
        );
    }

    #[test]
    fn dropped_peer_cannot_inject_old_epoch_frames_after_kick_and_previous_expires() {
        let t0 = Instant::now();
        let mut host = RoomCipher::new_host("KCK234".into(), None, None).unwrap();
        let mut g1 = join_guest(&mut host, &mut [], MemberId(1), "KCK234", None, None, t0);
        let mut g2 = join_guest(
            &mut host,
            &mut [(MemberId(1), &mut g1)],
            MemberId(2),
            "KCK234",
            None,
            None,
            t0,
        );

        // Both guests seal valid frames on the current epoch BEFORE kick.
        let kicked_old_epoch_frame = g1.seal(b"post-kick-injection", t0).unwrap();
        let survivor_inflight_1 = g2.seal(b"survivor-inflight-1", t0).unwrap();
        let survivor_inflight_2 = g2.seal(b"survivor-inflight-2", t0).unwrap();

        // Host kicks Guest 1 and rotates room key; Guest 2 applies KeyRekey.
        assert!(host.drop_peer(MemberId(1)));
        let rekeys = host.rotate_room_key(t0).unwrap();
        assert_eq!(rekeys.len(), 1);
        assert_eq!(rekeys[0].0, MemberId(2));
        assert!(matches!(
            g2.receive(MemberId::HOST, &rekeys[0].1, t0).unwrap(),
            CryptoEvent::Rekeyed { .. }
        ));

        // 1. Immediately after eviction (WHILE previous epoch is still active),
        //    kicked Guest 1's validly-encrypted old-epoch frame is REJECTED by BOTH host and Guest 2!
        assert_eq!(
            host.receive(MemberId(1), &kicked_old_epoch_frame, t0),
            Err(CryptoError::UnauthorizedSender(MemberId(1)))
        );
        assert_eq!(
            g2.receive(MemberId(1), &kicked_old_epoch_frame, t0),
            Err(CryptoError::UnauthorizedSender(MemberId(1)))
        );

        // 2. Surviving Guest 2's in-flight old-epoch frame STILL decrypts within the 5s grace window!
        assert_eq!(
            host.receive(MemberId(2), &survivor_inflight_1, t0 + Duration::from_secs(2))
                .unwrap(),
            CryptoEvent::Plaintext(b"survivor-inflight-1".to_vec())
        );

        // 3. Once PREVIOUS_EPOCH_GRACE (5s) elapses, the previous epoch expires completely
        //    and even surviving Guest 2's stale old-epoch frame is rejected with UnknownEpoch!
        let after_grace = t0 + PREVIOUS_EPOCH_GRACE + Duration::from_millis(1);
        assert!(matches!(
            host.receive(MemberId(2), &survivor_inflight_2, after_grace),
            Err(CryptoError::UnknownEpoch(_))
        ));

        // 4. New-epoch traffic between Host and Guest 2 continues normally, while kicked
        //    Guest 1 cannot decrypt it.
        let new_epoch_msg = host.seal(b"post-kick-clean", after_grace).unwrap();
        assert_eq!(
            g2.receive(MemberId::HOST, &new_epoch_msg, after_grace).unwrap(),
            CryptoEvent::Plaintext(b"post-kick-clean".to_vec())
        );
        assert!(matches!(
            g1.receive(MemberId::HOST, &new_epoch_msg, after_grace),
            Err(CryptoError::FutureEpoch(_))
        ));
    }

    #[test]
    fn duplicate_key_hello_for_established_peer_is_rejected_fail_closed() {
        let now = Instant::now();
        let mut host = RoomCipher::new_host("DUP234".into(), None, None).unwrap();
        let (mut g1, hello1) =
            RoomCipher::new_guest(MemberId(1), "DUP234".into(), None, None).unwrap();
        let CryptoEvent::SendHandshakes(packets) =
            host.receive(MemberId(1), &hello1, now).unwrap()
        else {
            panic!();
        };
        assert_eq!(
            g1.receive(MemberId::HOST, &packets[0].1, now).unwrap(),
            CryptoEvent::KeyEstablished
        );

        // Replaying hello1 OR sending a fresh KeyHello for already-live MemberId(1) fails closed.
        assert_eq!(
            host.receive(MemberId(1), &hello1, now),
            Err(CryptoError::DuplicateHandshake(MemberId(1)))
        );
        let (_attacker, hello2) =
            RoomCipher::new_guest(MemberId(1), "DUP234".into(), None, None).unwrap();
        assert_eq!(
            host.receive(MemberId(1), &hello2, now),
            Err(CryptoError::DuplicateHandshake(MemberId(1)))
        );

        // Live Guest 1's session remains completely unaffected.
        let msg = g1.seal(b"still-valid", now).unwrap();
        assert_eq!(
            host.receive(MemberId(1), &msg, now).unwrap(),
            CryptoEvent::Plaintext(b"still-valid".to_vec())
        );
    }

    #[test]
    fn tampered_packets_wrong_sender_replays_and_plaintext_are_rejected_fail_closed() {
        let now = Instant::now();
        let (mut host, mut guest) = pair("ABC234", Some("key123"), Some([0x33; 32]), now);
        let plain = RoomMessage::Control(ControlMessage::Ping { sent_ms: 42 }).encode();
        let sealed = host.seal(&plain, now).unwrap();

        assert_eq!(
            guest.receive(MemberId::HOST, &plain, now),
            Err(CryptoError::InvalidHeader)
        );

        for bit_idx in (ENVELOPE_MAGIC.len() + 1)..sealed.len() {
            let mut tampered = sealed.clone();
            tampered[bit_idx] ^= 0x01;
            let err = guest.receive(MemberId::HOST, &tampered, now).unwrap_err();
            assert!(
                matches!(
                    err,
                    CryptoError::AuthenticationFailed
                        | CryptoError::UnknownEpoch(_)
                        | CryptoError::FutureEpoch(_)
                        | CryptoError::Replayed { .. }
                ),
                "byte {bit_idx} tamper unexpectedly yielded {err:?}"
            );
        }

        // Spoofed sender ID (unlisted peer 2) fails authorization immediately.
        assert_eq!(
            guest.receive(MemberId(2), &sealed, now),
            Err(CryptoError::UnauthorizedSender(MemberId(2)))
        );

        assert_eq!(
            guest.receive(MemberId::HOST, &sealed, now).unwrap(),
            CryptoEvent::Plaintext(plain)
        );

        assert_eq!(
            guest.receive(MemberId::HOST, &sealed, now),
            Err(CryptoError::Replayed { counter: 1, last: 1 })
        );
    }

    #[test]
    fn mismatched_protocol_version_returns_explicit_version_mismatch_before_e2ee() {
        let now = Instant::now();
        let mut host = RoomCipher::new_host("VER234".into(), None, None).unwrap();
        let bad_hello = encode_key_hello(ROOM_PROTOCOL_VERSION + 1, &[7; 32], &[9; 16]);
        let CryptoEvent::SendHandshakes(packets) =
            host.receive(MemberId(1), &bad_hello, now).unwrap()
        else {
            panic!("expected version mismatch reply");
        };
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, MemberId(1));
        let (mut guest, _) =
            RoomCipher::new_guest(MemberId(1), "VER234".into(), None, None).unwrap();
        assert_eq!(
            guest.receive(MemberId::HOST, &packets[0].1, now).unwrap(),
            CryptoEvent::VersionMismatch {
                protocol: ROOM_PROTOCOL_VERSION
            }
        );
    }

    #[test]
    fn wrong_room_code_or_join_key_fails_handshake_authentication() {
        let now = Instant::now();
        let mut host =
            RoomCipher::new_host("ABC234".into(), Some("right-key".into()), None).unwrap();
        let (mut guest, hello) =
            RoomCipher::new_guest(MemberId(1), "ABC234".into(), Some("wrong-key".into()), None)
                .unwrap();
        let CryptoEvent::SendHandshakes(packets) =
            host.receive(MemberId(1), &hello, now).unwrap()
        else {
            panic!();
        };
        assert_eq!(
            guest.receive(MemberId::HOST, &packets[0].1, now),
            Err(CryptoError::AuthenticationFailed)
        );
        assert!(!guest.is_established());
    }
}
