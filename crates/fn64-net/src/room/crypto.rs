//! End-to-end authenticated encryption (AEAD) for online room payloads.
//!
//! Every `RoomMessage` (control, chat, lockstep match frames, and boot saves)
//! is encrypted and authenticated with RFC 8439 ChaCha20-Poly1305 before
//! crossing the relay, so the relay remains a strictly blind binary forwarder.
//!
//! ## Key schedule
//! - The host generates a fresh random 256-bit `room_key` at `epoch = 1`.
//! - Each joining guest generates an ephemeral X25519 keypair and sends a
//!   `KeyHello` (`protocol`, `client_pubkey`, `client_nonce`) to the host.
//! - The host generates a per-guest ephemeral X25519 keypair + `server_nonce`,
//!   derives a pairwise wrap key with HKDF-SHA256 bound to `room_code`,
//!   `join_key`, `guest_id`, and both nonces, and returns `KeyGrant` wrapping
//!   `(room_key, epoch)` under ChaCha20-Poly1305 with handshake AAD.
//! - For each `(epoch, sender_id)`, a distinct 256-bit directional sender key
//!   is derived via HKDF-SHA256 from `room_key`, paired with a 96-bit nonce
//!   `[epoch_le(4) || counter_le(8)]` (`counter >= 1`, strictly monotonic per
//!   sender). AAD binds `room_code`, `sender_id`, `epoch`, and `counter`.
//! - On host kick/ban, `rotate_room_key()` installs `epoch + 1` with a fresh
//!   256-bit `room_key`, distributes it to remaining peers via `KeyRekey` over
//!   their pairwise keys, and retains the previous epoch briefly for in-flight
//!   frames from surviving peers while immediately excluding the removed peer.

use super::message::{MemberId, ROOM_PROTOCOL_VERSION};
use aws_lc_rs::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
use aws_lc_rs::hkdf::{HKDF_SHA256, KeyType, Salt};
use aws_lc_rs::rand::SystemRandom;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Disjoint from plaintext `FN6R\x01`: plaintext frames are rejected fail-closed.
pub const ENVELOPE_MAGIC: [u8; 5] = *b"FN6E\x01";

const KIND_KEY_HELLO: u8 = 0x01;
const KIND_KEY_GRANT: u8 = 0x02;
const KIND_KEY_REKEY: u8 = 0x03;
const KIND_VERSION_MISMATCH: u8 = 0x04;
const KIND_SEALED: u8 = 0x10;

const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const PUBKEY_LEN: usize = 32;
const HANDSHAKE_NONCE_LEN: usize = 16;
const WRAPPED_KEY_LEN: usize = KEY_LEN + TAG_LEN;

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
    #[error("room encryption key not yet established")]
    NotEstablished,
    #[error("unknown encryption epoch {0}")]
    UnknownEpoch(u32),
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
    /// Host -> Guest handshake reply to transmit verbatim over the relay.
    SendHandshake { to: MemberId, bytes: Vec<u8> },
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
    sender_keys: BTreeMap<MemberId, LessSafeKey>,
    last_counter: BTreeMap<MemberId, u64>,
}

impl EpochKeys {
    fn new(epoch: u32, room_key: [u8; KEY_LEN]) -> Self {
        Self {
            epoch,
            room_key,
            sender_keys: BTreeMap::new(),
            last_counter: BTreeMap::new(),
        }
    }

    fn sender_key(&mut self, room_code: &str, sender: MemberId) -> &LessSafeKey {
        let epoch = self.epoch;
        let room_key = self.room_key;
        self.sender_keys.entry(sender).or_insert_with(|| {
            let key_bytes = derive_sender_key(&room_key, room_code, epoch, sender);
            let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
                .expect("32-byte ChaCha20-Poly1305 key");
            LessSafeKey::new(unbound)
        })
    }

    fn drop_peer(&mut self, peer: MemberId) {
        self.sender_keys.remove(&peer);
        self.last_counter.remove(&peer);
    }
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

enum Role {
    Host {
        /// Pairwise keys established with each guest, for key rotation on kick/ban.
        pairwise: BTreeMap<MemberId, PairwiseLink>,
    },
    Guest {
        pending: Option<GuestHandshake>,
        pairwise: Option<PairwiseLink>,
    },
}

/// Per-member E2EE state wrapping all `RoomMessage` traffic over the relay.
pub struct RoomCipher {
    me: MemberId,
    room_code: String,
    join_key: String,
    role: Role,
    current: Option<EpochKeys>,
    previous: Option<EpochKeys>,
    outbound_counter: u64,
}

impl RoomCipher {
    /// Host initializes a fresh 256-bit room key at epoch 1 immediately.
    pub fn new_host(room_code: String, join_key: Option<String>) -> Result<Self, CryptoError> {
        let mut room_key = [0u8; KEY_LEN];
        getrandom::fill(&mut room_key).map_err(|_| CryptoError::Rng)?;
        Ok(Self {
            me: MemberId::HOST,
            room_code,
            join_key: join_key.unwrap_or_default(),
            role: Role::Host {
                pairwise: BTreeMap::new(),
            },
            current: Some(EpochKeys::new(1, room_key)),
            previous: None,
            outbound_counter: 0,
        })
    }

    /// Guest initializes an ephemeral X25519 keypair and returns `(cipher, key_hello_packet)`
    /// to send immediately to `MemberId::HOST`.
    pub fn new_guest(
        me: MemberId,
        room_code: String,
        join_key: Option<String>,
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
            role: Role::Guest {
                pending: Some(GuestHandshake {
                    private_key,
                    client_pubkey,
                    client_nonce,
                }),
                pairwise: None,
            },
            current: None,
            previous: None,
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

    /// Remove a departed/kicked/banned peer's pairwise key and replay state.
    pub fn drop_peer(&mut self, peer: MemberId) {
        if let Role::Host { pairwise } = &mut self.role {
            pairwise.remove(&peer);
        }
        if let Some(cur) = &mut self.current {
            cur.drop_peer(peer);
        }
        if let Some(prev) = &mut self.previous {
            prev.drop_peer(peer);
        }
    }

    /// Host-only: rotate the room key to `epoch + 1` (e.g., after kicking or banning
    /// a peer) and return `(peer, rekey_packet)` frames for every remaining peer.
    pub fn rotate_room_key(&mut self) -> Result<Vec<(MemberId, Vec<u8>)>, CryptoError> {
        let Role::Host { pairwise } = &mut self.role else {
            return Err(CryptoError::UnexpectedHandshake(self.me));
        };
        let prev = self.current.take().ok_or(CryptoError::NotEstablished)?;
        let next_epoch = prev.epoch.checked_add(1).ok_or(CryptoError::CounterExhausted)?;
        let mut next_key = [0u8; KEY_LEN];
        getrandom::fill(&mut next_key).map_err(|_| CryptoError::Rng)?;

        let mut packets = Vec::with_capacity(pairwise.len());
        for (&peer, link) in pairwise.iter_mut() {
            let seq = link.next_rekey_seq;
            link.next_rekey_seq = seq.checked_add(1).ok_or(CryptoError::CounterExhausted)?;
            let wrapped = wrap_room_key_rekey(
                &link.key,
                &self.room_code,
                peer,
                seq,
                next_epoch,
                &next_key,
            )?;
            packets.push((peer, encode_key_rekey(seq, next_epoch, &wrapped)));
        }

        self.previous = Some(prev);
        self.current = Some(EpochKeys::new(next_epoch, next_key));
        self.outbound_counter = 0;
        Ok(packets)
    }

    /// Encrypt and authenticate a serialized `RoomMessage` for transmission over the relay.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let cur = self.current.as_mut().ok_or(CryptoError::NotEstablished)?;
        let counter = self
            .outbound_counter
            .checked_add(1)
            .ok_or(CryptoError::CounterExhausted)?;
        self.outbound_counter = counter;
        let epoch = cur.epoch;
        let key = cur.sender_key(&self.room_code, self.me);
        let nonce = make_message_nonce(epoch, counter);
        let aad = make_message_aad(&self.room_code, self.me, epoch, counter);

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
    /// Rejects plaintext (`FN6R\x01`), tampered ciphertexts, wrong-sender frames,
    /// wrong-room frames, and replayed counters fail-closed.
    pub fn receive(&mut self, from: MemberId, wire: &[u8]) -> Result<CryptoEvent, CryptoError> {
        let (&kind, body) = wire
            .strip_prefix(&ENVELOPE_MAGIC)
            .and_then(<[u8]>::split_first)
            .ok_or(CryptoError::InvalidHeader)?;

        match kind {
            KIND_KEY_HELLO => self.on_key_hello(from, body),
            KIND_KEY_GRANT => self.on_key_grant(from, body),
            KIND_KEY_REKEY => self.on_key_rekey(from, body),
            KIND_VERSION_MISMATCH => self.on_version_mismatch(from, body),
            KIND_SEALED => self.open_sealed(from, body),
            _ => Err(CryptoError::InvalidHeader),
        }
    }

    fn on_key_hello(&mut self, from: MemberId, body: &[u8]) -> Result<CryptoEvent, CryptoError> {
        let Role::Host { pairwise } = &mut self.role else {
            return Err(CryptoError::UnexpectedHandshake(from));
        };
        if from == MemberId::HOST {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        let (protocol, client_pubkey, client_nonce) = decode_key_hello(body)?;
        if protocol != ROOM_PROTOCOL_VERSION {
            return Ok(CryptoEvent::SendHandshake {
                to: from,
                bytes: encode_version_mismatch(ROOM_PROTOCOL_VERSION),
            });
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
        let pairwise_bytes = agree_ephemeral(
            host_sk,
            peer_pub,
            CryptoError::AuthenticationFailed,
            |shared_secret| {
                Ok(derive_pairwise_key(
                    shared_secret,
                    &room_code,
                    &join_key,
                    from,
                    &client_nonce,
                    &server_nonce,
                ))
            },
        )?;
        let pairwise_key = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &pairwise_bytes)
                .expect("32-byte ChaCha20-Poly1305 key"),
        );

        let cur = self.current.as_ref().ok_or(CryptoError::NotEstablished)?;
        let wrapped = wrap_room_key_grant(
            &pairwise_key,
            &self.room_code,
            from,
            protocol,
            &host_pubkey,
            &client_pubkey,
            &client_nonce,
            &server_nonce,
            cur.epoch,
            &cur.room_key,
        )?;
        pairwise.insert(
            from,
            PairwiseLink {
                key: pairwise_key,
                next_rekey_seq: 1,
            },
        );
        Ok(CryptoEvent::SendHandshake {
            to: from,
            bytes: encode_key_grant(
                ROOM_PROTOCOL_VERSION,
                &host_pubkey,
                &server_nonce,
                cur.epoch,
                &wrapped,
            ),
        })
    }

    fn on_key_grant(&mut self, from: MemberId, body: &[u8]) -> Result<CryptoEvent, CryptoError> {
        if from != MemberId::HOST {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        let Role::Guest { pending, pairwise } = &mut self.role else {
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
        let me = self.me;
        let client_nonce = handshake.client_nonce;
        let client_pubkey = handshake.client_pubkey;
        let pairwise_bytes = agree_ephemeral(
            handshake.private_key,
            peer_pub,
            CryptoError::AuthenticationFailed,
            |shared_secret| {
                Ok(derive_pairwise_key(
                    shared_secret,
                    &room_code,
                    &join_key,
                    me,
                    &client_nonce,
                    &server_nonce,
                ))
            },
        )?;
        let pairwise_key = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &pairwise_bytes)
                .expect("32-byte ChaCha20-Poly1305 key"),
        );

        let room_key = unwrap_room_key_grant(
            &pairwise_key,
            &self.room_code,
            self.me,
            protocol,
            &host_pubkey,
            &client_pubkey,
            &client_nonce,
            &server_nonce,
            epoch,
            &wrapped,
        )?;
        *pairwise = Some(PairwiseLink {
            key: pairwise_key,
            next_rekey_seq: 1,
        });
        self.previous = None;
        self.current = Some(EpochKeys::new(epoch, room_key));
        self.outbound_counter = 0;
        Ok(CryptoEvent::KeyEstablished)
    }

    fn on_key_rekey(&mut self, from: MemberId, body: &[u8]) -> Result<CryptoEvent, CryptoError> {
        if from != MemberId::HOST {
            return Err(CryptoError::UnexpectedHandshake(from));
        }
        let Role::Guest {
            pairwise: Some(link),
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
        let next_key = unwrap_room_key_rekey(
            &link.key,
            &self.room_code,
            self.me,
            rekey_seq,
            epoch,
            &wrapped,
        )?;
        link.next_rekey_seq = rekey_seq
            .checked_add(1)
            .ok_or(CryptoError::CounterExhausted)?;
        self.previous = self.current.take();
        self.current = Some(EpochKeys::new(epoch, next_key));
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
        if body.len() < 4 + 8 + TAG_LEN {
            return Err(CryptoError::InvalidHeader);
        }
        let epoch = u32::from_le_bytes(body[0..4].try_into().unwrap());
        let counter = u64::from_le_bytes(body[4..12].try_into().unwrap());
        if counter == 0 {
            return Err(CryptoError::Replayed { counter: 0, last: 0 });
        }
        let ciphertext = &body[12..];

        let epoch_keys = match (&mut self.current, &mut self.previous) {
            (Some(cur), _) if cur.epoch == epoch => cur,
            (_, Some(prev)) if prev.epoch == epoch => prev,
            (None, None) => return Err(CryptoError::NotEstablished),
            _ => return Err(CryptoError::UnknownEpoch(epoch)),
        };

        let last = epoch_keys.last_counter.get(&from).copied().unwrap_or(0);
        if counter <= last {
            return Err(CryptoError::Replayed { counter, last });
        }

        let key = epoch_keys.sender_key(&self.room_code, from);
        let nonce = make_message_nonce(epoch, counter);
        let aad = make_message_aad(&self.room_code, from, epoch, counter);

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

fn derive_pairwise_key(
    shared_secret: &[u8],
    room_code: &str,
    join_key: &str,
    guest_id: MemberId,
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
) -> [u8; KEY_LEN] {
    let mut salt_hash = Sha256::new();
    salt_hash.update(b"fn64-room-e2ee-v1");
    salt_hash.update(room_code.as_bytes());
    salt_hash.update([0]);
    salt_hash.update(join_key.as_bytes());
    salt_hash.update(client_nonce);
    salt_hash.update(server_nonce);
    let salt_bytes: [u8; 32] = salt_hash.finalize().into();

    let salt = Salt::new(HKDF_SHA256, &salt_bytes);
    let prk = salt.extract(shared_secret);
    let info = [b"fn64-pairwise-key-v1".as_slice(), &[guest_id.0]];
    let okm = prk
        .expand(&info, Raw32)
        .expect("HKDF-SHA256 32-byte expand");
    let mut key = [0u8; KEY_LEN];
    okm.fill(&mut key).expect("fill 32-byte pairwise key");
    key
}

fn derive_sender_key(
    room_key: &[u8; KEY_LEN],
    room_code: &str,
    epoch: u32,
    sender: MemberId,
) -> [u8; KEY_LEN] {
    let mut salt_buf = Vec::with_capacity(24 + room_code.len() + 4);
    salt_buf.extend_from_slice(b"fn64-room-sender-v1");
    salt_buf.extend_from_slice(room_code.as_bytes());
    salt_buf.extend_from_slice(&epoch.to_le_bytes());

    let salt = Salt::new(HKDF_SHA256, &salt_buf);
    let prk = salt.extract(room_key);
    let info = [b"fn64-sender-subkey".as_slice(), &[sender.0]];
    let okm = prk
        .expand(&info, Raw32)
        .expect("HKDF-SHA256 32-byte expand");
    let mut key = [0u8; KEY_LEN];
    okm.fill(&mut key).expect("fill 32-byte sender key");
    key
}

fn make_message_nonce(epoch: u32, counter: u64) -> Nonce {
    let mut bytes = [0u8; NONCE_LEN];
    bytes[0..4].copy_from_slice(&epoch.to_le_bytes());
    bytes[4..12].copy_from_slice(&counter.to_le_bytes());
    Nonce::assume_unique_for_key(bytes)
}

fn make_message_aad(room_code: &str, sender: MemberId, epoch: u32, counter: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(8 + room_code.len() + 1 + 4 + 8);
    aad.extend_from_slice(b"FN6E\x01msg");
    aad.extend_from_slice(room_code.as_bytes());
    aad.push(sender.0);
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
) -> Result<[u8; WRAPPED_KEY_LEN], CryptoError> {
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
    let mut buf = room_key.to_vec();
    pairwise_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key([0u8; NONCE_LEN]),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    buf.try_into()
        .map_err(|_| CryptoError::AuthenticationFailed)
}

#[allow(clippy::too_many_arguments)]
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
    wrapped: &[u8; WRAPPED_KEY_LEN],
) -> Result<[u8; KEY_LEN], CryptoError> {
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
    plain
        .try_into()
        .map_err(|_| CryptoError::AuthenticationFailed)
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
) -> Result<[u8; WRAPPED_KEY_LEN], CryptoError> {
    let aad = make_rekey_aad(room_code, guest_id, rekey_seq, epoch);
    let mut buf = room_key.to_vec();
    pairwise_key
        .seal_in_place_append_tag(make_rekey_nonce(rekey_seq), Aad::from(aad), &mut buf)
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    buf.try_into()
        .map_err(|_| CryptoError::AuthenticationFailed)
}

fn unwrap_room_key_rekey(
    pairwise_key: &LessSafeKey,
    room_code: &str,
    guest_id: MemberId,
    rekey_seq: u64,
    epoch: u32,
    wrapped: &[u8; WRAPPED_KEY_LEN],
) -> Result<[u8; KEY_LEN], CryptoError> {
    let aad = make_rekey_aad(room_code, guest_id, rekey_seq, epoch);
    let mut buf = wrapped.to_vec();
    let plain = pairwise_key
        .open_in_place(make_rekey_nonce(rekey_seq), Aad::from(aad), &mut buf)
        .map_err(|_| CryptoError::AuthenticationFailed)?;
    plain
        .try_into()
        .map_err(|_| CryptoError::AuthenticationFailed)
}

fn encode_key_hello(
    protocol: u16,
    client_pubkey: &[u8; PUBKEY_LEN],
    client_nonce: &[u8; HANDSHAKE_NONCE_LEN],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_KEY_HELLO);
    out.extend_from_slice(&protocol.to_le_bytes());
    out.extend_from_slice(client_pubkey);
    out.extend_from_slice(client_nonce);
    out
}

fn decode_key_hello(
    body: &[u8],
) -> Result<(u16, [u8; PUBKEY_LEN], [u8; HANDSHAKE_NONCE_LEN]), CryptoError> {
    if body.len() != 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN {
        return Err(CryptoError::MalformedHandshake);
    }
    let protocol = u16::from_le_bytes(body[0..2].try_into().unwrap());
    let pubkey = body[2..34].try_into().unwrap();
    let nonce = body[34..50].try_into().unwrap();
    Ok((protocol, pubkey, nonce))
}

fn encode_key_grant(
    protocol: u16,
    host_pubkey: &[u8; PUBKEY_LEN],
    server_nonce: &[u8; HANDSHAKE_NONCE_LEN],
    epoch: u32,
    wrapped: &[u8; WRAPPED_KEY_LEN],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        ENVELOPE_MAGIC.len() + 1 + 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN + 4 + WRAPPED_KEY_LEN,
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
    body: &[u8],
) -> Result<
    (
        u16,
        [u8; PUBKEY_LEN],
        [u8; HANDSHAKE_NONCE_LEN],
        u32,
        [u8; WRAPPED_KEY_LEN],
    ),
    CryptoError,
> {
    if body.len() != 2 + PUBKEY_LEN + HANDSHAKE_NONCE_LEN + 4 + WRAPPED_KEY_LEN {
        return Err(CryptoError::MalformedHandshake);
    }
    let protocol = u16::from_le_bytes(body[0..2].try_into().unwrap());
    let host_pubkey = body[2..34].try_into().unwrap();
    let server_nonce = body[34..50].try_into().unwrap();
    let epoch = u32::from_le_bytes(body[50..54].try_into().unwrap());
    let wrapped = body[54..102].try_into().unwrap();
    Ok((protocol, host_pubkey, server_nonce, epoch, wrapped))
}

fn encode_key_rekey(rekey_seq: u64, epoch: u32, wrapped: &[u8; WRAPPED_KEY_LEN]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 8 + 4 + WRAPPED_KEY_LEN);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_KEY_REKEY);
    out.extend_from_slice(&rekey_seq.to_le_bytes());
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(wrapped);
    out
}

fn decode_key_rekey(body: &[u8]) -> Result<(u64, u32, [u8; WRAPPED_KEY_LEN]), CryptoError> {
    if body.len() != 8 + 4 + WRAPPED_KEY_LEN {
        return Err(CryptoError::MalformedHandshake);
    }
    let rekey_seq = u64::from_le_bytes(body[0..8].try_into().unwrap());
    let epoch = u32::from_le_bytes(body[8..12].try_into().unwrap());
    let wrapped = body[12..60].try_into().unwrap();
    Ok((rekey_seq, epoch, wrapped))
}

fn encode_version_mismatch(expected_protocol: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENVELOPE_MAGIC.len() + 1 + 2);
    out.extend_from_slice(&ENVELOPE_MAGIC);
    out.push(KIND_VERSION_MISMATCH);
    out.extend_from_slice(&expected_protocol.to_le_bytes());
    out
}

fn decode_version_mismatch(body: &[u8]) -> Result<u16, CryptoError> {
    if body.len() != 2 {
        return Err(CryptoError::MalformedHandshake);
    }
    Ok(u16::from_le_bytes([body[0], body[1]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room::message::{ChatText, ControlMessage, RoomMessage};

    fn pair(code: &str, join_key: Option<&str>) -> (RoomCipher, RoomCipher) {
        let mut host = RoomCipher::new_host(code.into(), join_key.map(str::to_owned)).unwrap();
        let (mut guest, hello) =
            RoomCipher::new_guest(MemberId(1), code.into(), join_key.map(str::to_owned)).unwrap();
        let CryptoEvent::SendHandshake { to, bytes: grant } =
            host.receive(MemberId(1), &hello).unwrap()
        else {
            panic!("expected SendHandshake");
        };
        assert_eq!(to, MemberId(1));
        assert_eq!(
            guest.receive(MemberId::HOST, &grant).unwrap(),
            CryptoEvent::KeyEstablished
        );
        (host, guest)
    }

    #[test]
    fn aead_encrypts_room_messages_and_hides_plaintext_from_relay() {
        let (mut host, mut guest) = pair("ABC234", Some("secret-join-key"));
        let msg = RoomMessage::Control(ControlMessage::Chat {
            text: ChatText::new("secret lobby chat line").unwrap(),
        });
        let plain = msg.encode();
        let sealed = host.seal(&plain).unwrap();

        // Wire envelope is FN6E, NOT plaintext FN6R, and does not contain plaintext substring.
        assert!(sealed.starts_with(&ENVELOPE_MAGIC));
        assert!(RoomMessage::decode(&sealed).is_err());
        assert!(!sealed
            .windows(6)
            .any(|w| w == b"secret" || w == b"FN6R\x01\x01"));

        let CryptoEvent::Plaintext(opened) = guest.receive(MemberId::HOST, &sealed).unwrap() else {
            panic!("expected Plaintext");
        };
        assert_eq!(RoomMessage::decode(&opened).unwrap(), msg);
    }

    #[test]
    fn tampered_packets_wrong_sender_replays_and_plaintext_are_rejected_fail_closed() {
        let (mut host, mut guest) = pair("ABC234", Some("key123"));
        let plain = RoomMessage::Control(ControlMessage::Ping { sent_ms: 42 }).encode();
        let sealed = host.seal(&plain).unwrap();

        // 1. Plaintext FN6R packet is rejected fail-closed.
        assert_eq!(
            guest.receive(MemberId::HOST, &plain),
            Err(CryptoError::InvalidHeader)
        );

        // 2. Flipping ANY byte in epoch, counter, ciphertext, or Poly1305 tag fails auth.
        for bit_idx in (ENVELOPE_MAGIC.len() + 1)..sealed.len() {
            let mut tampered = sealed.clone();
            tampered[bit_idx] ^= 0x01;
            let err = guest.receive(MemberId::HOST, &tampered).unwrap_err();
            assert!(
                matches!(
                    err,
                    CryptoError::AuthenticationFailed
                        | CryptoError::UnknownEpoch(_)
                        | CryptoError::Replayed { .. }
                ),
                "byte {bit_idx} tamper unexpectedly yielded {err:?}"
            );
        }

        // 3. Spoofed sender ID (relay/peer claiming member 2 sent host's packet) fails AAD + key check.
        assert_eq!(
            guest.receive(MemberId(2), &sealed),
            Err(CryptoError::AuthenticationFailed)
        );

        // 4. Legitimate packet still decrypts cleanly (failed tampers never poisoned replay watermark).
        assert_eq!(
            guest.receive(MemberId::HOST, &sealed).unwrap(),
            CryptoEvent::Plaintext(plain.clone())
        );

        // 5. Exact replay of the authenticated packet is rejected fail-closed.
        assert_eq!(
            guest.receive(MemberId::HOST, &sealed),
            Err(CryptoError::Replayed { counter: 1, last: 1 })
        );
    }

    #[test]
    fn key_rotation_excludes_dropped_peer_while_survivors_decrypt_inflight_and_new_epoch() {
        let mut host = RoomCipher::new_host("ROT234".into(), None).unwrap();
        let (mut g1, h1) = RoomCipher::new_guest(MemberId(1), "ROT234".into(), None).unwrap();
        let (mut g2, h2) = RoomCipher::new_guest(MemberId(2), "ROT234".into(), None).unwrap();

        let CryptoEvent::SendHandshake { bytes: grant1, .. } =
            host.receive(MemberId(1), &h1).unwrap()
        else {
            panic!();
        };
        let CryptoEvent::SendHandshake { bytes: grant2, .. } =
            host.receive(MemberId(2), &h2).unwrap()
        else {
            panic!();
        };
        assert_eq!(
            g1.receive(MemberId::HOST, &grant1).unwrap(),
            CryptoEvent::KeyEstablished
        );
        assert_eq!(
            g2.receive(MemberId::HOST, &grant2).unwrap(),
            CryptoEvent::KeyEstablished
        );

        // Guest 2 sends an epoch-1 frame that is still in flight during Guest 1's kick.
        let inflight_from_g2 = g2.seal(b"inflight-lockstep").unwrap();

        // Host kicks Guest 1 and rotates room key to epoch 2.
        host.drop_peer(MemberId(1));
        let rekeys = host.rotate_room_key().unwrap();
        assert_eq!(rekeys.len(), 1);
        assert_eq!(rekeys[0].0, MemberId(2));

        // Guest 2 installs epoch 2; host still decrypts Guest 2's in-flight epoch-1 frame!
        assert_eq!(
            g2.receive(MemberId::HOST, &rekeys[0].1).unwrap(),
            CryptoEvent::Rekeyed { epoch: 2 }
        );
        assert_eq!(
            host.receive(MemberId(2), &inflight_from_g2).unwrap(),
            CryptoEvent::Plaintext(b"inflight-lockstep".to_vec())
        );

        // Host's epoch-2 message decrypts for Guest 2, but Guest 1 (kicked) CANNOT decrypt it!
        let epoch2_msg = host.seal(b"post-kick-secret").unwrap();
        assert_eq!(
            g2.receive(MemberId::HOST, &epoch2_msg).unwrap(),
            CryptoEvent::Plaintext(b"post-kick-secret".to_vec())
        );
        assert_eq!(
            g1.receive(MemberId::HOST, &epoch2_msg),
            Err(CryptoError::UnknownEpoch(2))
        );
        // Replay of rekey packet to Guest 2 is rejected.
        assert!(matches!(
            g2.receive(MemberId::HOST, &rekeys[0].1),
            Err(CryptoError::Replayed { .. })
        ));
    }

    #[test]
    fn mismatched_protocol_version_returns_explicit_version_mismatch_before_e2ee() {
        let mut host = RoomCipher::new_host("VER234".into(), None).unwrap();
        let bad_hello = encode_key_hello(ROOM_PROTOCOL_VERSION + 1, &[7; 32], &[9; 16]);
        let CryptoEvent::SendHandshake { to, bytes } =
            host.receive(MemberId(1), &bad_hello).unwrap()
        else {
            panic!("expected version mismatch reply");
        };
        assert_eq!(to, MemberId(1));
        let (mut guest, _) = RoomCipher::new_guest(MemberId(1), "VER234".into(), None).unwrap();
        assert_eq!(
            guest.receive(MemberId::HOST, &bytes).unwrap(),
            CryptoEvent::VersionMismatch {
                protocol: ROOM_PROTOCOL_VERSION
            }
        );
    }

    #[test]
    fn wrong_room_code_or_join_key_fails_handshake_authentication() {
        let mut host = RoomCipher::new_host("ABC234".into(), Some("right-key".into())).unwrap();
        let (mut guest, hello) =
            RoomCipher::new_guest(MemberId(1), "ABC234".into(), Some("wrong-key".into())).unwrap();
        let CryptoEvent::SendHandshake { bytes: grant, .. } =
            host.receive(MemberId(1), &hello).unwrap()
        else {
            panic!();
        };
        assert_eq!(
            guest.receive(MemberId::HOST, &grant),
            Err(CryptoError::AuthenticationFailed)
        );
        assert!(!guest.is_established());
    }
}
