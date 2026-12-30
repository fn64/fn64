//! Who the relay lets into a room, over real sockets.

use fn64_relay_local::stream::tls_config;
use fn64_relay_local::ws::{client_handshake, client_http_get};
use fn64_relay_local::{
    solve_pow, LocalRelayServer, ManualClock, NetplayTransport, PowChallenge, RelayConfig,
    RelayEvent, RemovalReason, RoomEntry, TransportError, WsRelayTransport, CTRL_BAN_PEER,
    CTRL_KICK_PEER, CTRL_MAGIC, DEFAULT_MAX_CHALLENGES_PER_WINDOW, DEFAULT_MAX_CREATES_PER_WINDOW,
    DEFAULT_MAX_FAILED_JOINS, POW_CHALLENGE_TTL,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{RootCertStore, ServerConfig, ServerConnection};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn relay_with(config: RelayConfig, clock: &ManualClock) -> LocalRelayServer {
    let address = "127.0.0.1:0".parse().unwrap();
    LocalRelayServer::bind_with_clock(address, config, Arc::new(clock.clone())).unwrap()
}

fn relay() -> LocalRelayServer {
    relay_with(RelayConfig::default(), &ManualClock::new())
}

fn create(relay: &LocalRelayServer, private: bool) -> WsRelayTransport {
    WsRelayTransport::connect(&relay.ws_base_url(), RoomEntry::Create { private }).unwrap()
}

fn join(relay: &LocalRelayServer, code: &str) -> Result<WsRelayTransport, TransportError> {
    let join_key = None;
    WsRelayTransport::connect(&relay.ws_base_url(), RoomEntry::Join { code, join_key })
}

fn status(result: Result<WsRelayTransport, TransportError>) -> u16 {
    let error = result.err().expect("the relay let the connection in");
    error.refused_status().unwrap_or_else(|| panic!("{error}"))
}

fn next_event(peer: &mut WsRelayTransport) -> RelayEvent {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(event) = peer.try_event().unwrap() {
            return event;
        }
        assert!(Instant::now() < deadline, "no event arrived");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn code_of(host: &WsRelayTransport) -> String {
    host.credentials().unwrap().code.clone()
}

#[test]
fn health_endpoint_returns_json_ok_matching_cloudflare_worker() {
    let relay = relay();
    let mut socket = TcpStream::connect(relay.local_addr()).unwrap();
    write!(
        socket,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "reply={reply:?}");
    assert!(
        reply
            .to_ascii_lowercase()
            .contains("content-type: application/json"),
        "reply={reply:?}"
    );
    let (_, body) = reply.split_once("\r\n\r\n").expect("HTTP headers/body");
    assert_eq!(body, r#"{"status":"ok","service":"fn64-relay"}"#);
}

#[test]
fn a_second_host_needs_the_host_secret() {
    let relay = relay();
    let host = create(&relay, false);
    let code = code_of(&host);
    let secret = host.credentials().unwrap().host_secret.clone();
    let claim = |host_secret: &str| {
        let entry = RoomEntry::Host {
            code: &code,
            host_secret,
        };
        WsRelayTransport::connect(&relay.ws_base_url(), entry)
    };
    assert_eq!(status(claim("")), 403);
    assert_eq!(status(claim("0123456789abcdef0123456789abcdef")), 403);
    // The secret is right, but the seat is taken.
    assert_eq!(status(claim(&secret)), 409);

    // The seat reopens for the secret's holder while a guest keeps the room.
    let mut guest = join(&relay, &code).unwrap();
    drop(host);
    assert_eq!(next_event(&mut guest), RelayEvent::PeerJoined(0));
    assert_eq!(next_event(&mut guest), RelayEvent::PeerLeft(0));
    assert_eq!(status(claim("")), 403);
    assert_eq!(claim(&secret).unwrap().local_peer_id(), 0);
}

#[test]
fn twenty_failed_joins_lock_an_address_out_until_the_window_passes() {
    assert_eq!(DEFAULT_MAX_FAILED_JOINS, 20);
    let clock = ManualClock::new();
    let relay = relay_with(
        RelayConfig {
            idle_room_ttl: Duration::from_secs(3600),
            ..RelayConfig::default()
        },
        &clock,
    );
    let host = create(&relay, false);
    let code = code_of(&host);
    let wrong = if code == "ZZZZZZ" { "ZZZZZ2" } else { "ZZZZZZ" };
    for _ in 0..20 {
        assert_eq!(status(join(&relay, wrong)), 404);
    }
    assert_eq!(status(join(&relay, wrong)), 429);
    // Guessing right after the limit must look the same as guessing wrong.
    assert_eq!(status(join(&relay, &code)), 429);
    clock.advance(Duration::from_secs(601));
    join(&relay, &code).unwrap();
}

#[test]
fn a_client_cannot_choose_its_address_unless_the_relay_trusts_its_proxy() {
    let attempt = |relay: &LocalRelayServer, forwarded: &str| {
        let mut socket = TcpStream::connect(relay.local_addr()).unwrap();
        write!(
            socket,
            "GET /room/ZZZZZZ?role=join HTTP/1.1\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nX-Forwarded-For: {forwarded}\r\n\r\n"
        )
        .unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        reply.split(' ').nth(1).unwrap().parse::<u16>().unwrap()
    };
    let limits = |trust_forwarded_for| RelayConfig {
        max_failed_joins: 1,
        trust_forwarded_for,
        ..RelayConfig::default()
    };
    let direct = relay_with(limits(false), &ManualClock::new());
    assert_eq!(attempt(&direct, "192.0.2.1"), 404);
    assert_eq!(attempt(&direct, "192.0.2.2"), 429);

    let proxied = relay_with(limits(true), &ManualClock::new());
    assert_eq!(attempt(&proxied, "192.0.2.1"), 404);
    assert_eq!(attempt(&proxied, "192.0.2.2"), 404);
    // Only the entry the proxy itself appended counts.
    assert_eq!(attempt(&proxied, "198.51.100.7, 192.0.2.1"), 429);
}

#[test]
fn frames_carry_the_senders_id_and_reach_only_their_target() {
    let relay = relay();
    let mut host = create(&relay, false);
    let code = code_of(&host);
    let mut guests = [join(&relay, &code).unwrap(), join(&relay, &code).unwrap()];
    assert_eq!(guests.each_ref().map(|guest| guest.local_peer_id()), [1, 2]);
    guests[1].send_to(Some(0), b"private").unwrap();
    guests[1].send_to(None, b"public").unwrap();
    let data = |payload: &[u8]| RelayEvent::Data {
        from: 2,
        payload: payload.to_vec(),
    };
    for expected in [
        RelayEvent::PeerJoined(1),
        RelayEvent::PeerJoined(2),
        data(b"private"),
        data(b"public"),
    ] {
        assert_eq!(next_event(&mut host), expected);
    }
    for expected in [
        RelayEvent::PeerJoined(0),
        RelayEvent::PeerJoined(2),
        data(b"public"),
    ] {
        assert_eq!(next_event(&mut guests[0]), expected);
    }
}

#[test]
fn a_newcomer_never_inherits_the_id_of_a_peer_who_just_left() {
    let relay = relay();
    let mut host = create(&relay, false);
    let code = code_of(&host);
    // Past the end of the ID space, with one guest staying throughout.
    let staying = join(&relay, &code).unwrap();
    assert_eq!(staying.local_peer_id(), 1);
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(1));
    for turn in 0..260 {
        let guest = join(&relay, &code).unwrap();
        let id = guest.local_peer_id();
        assert_eq!(id, (turn % 253) as u8 + 2);
        assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(id));
        drop(guest);
        assert_eq!(next_event(&mut host), RelayEvent::PeerLeft(id));
    }
}

/// Terminates TLS in front of a plain relay, as a production proxy would.
fn tls_front(upstream: SocketAddr) -> (SocketAddr, RootCertStore) {
    let certified = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
        certified.signing_key.serialize_der(),
    ));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let config = Arc::clone(&config);
            std::thread::spawn(move || {
                let _ = serve_tls(client.unwrap(), upstream, config);
            });
        }
    });
    (address, roots)
}

fn forward_plaintext(
    session: &mut ServerConnection,
    server: &mut TcpStream,
) -> std::io::Result<()> {
    let state = session
        .process_new_packets()
        .map_err(std::io::Error::other)?;
    let mut plain = vec![0; state.plaintext_bytes_to_read()];
    session.reader().read_exact(&mut plain)?;
    server.write_all(&plain)
}

fn serve_tls(
    mut client: TcpStream,
    upstream: SocketAddr,
    config: Arc<ServerConfig>,
) -> std::io::Result<()> {
    let mut session = ServerConnection::new(config).unwrap();
    while session.is_handshaking() {
        session.complete_io(&mut client)?;
    }
    let mut server = TcpStream::connect(upstream)?;
    // The client's first request can arrive with the end of the handshake.
    forward_plaintext(&mut session, &mut server)?;
    let session = Arc::new(Mutex::new(session));
    let (down, mut from_server, mut to_client) = (
        Arc::clone(&session),
        server.try_clone()?,
        client.try_clone()?,
    );
    std::thread::spawn(move || -> std::io::Result<()> {
        let mut buffer = [0; 4096];
        loop {
            let size = from_server.read(&mut buffer)?;
            let mut session = down.lock().unwrap();
            if size == 0 {
                session.send_close_notify();
            }
            session.writer().write_all(&buffer[..size])?;
            while session.wants_write() {
                session.write_tls(&mut to_client)?;
            }
            if size == 0 {
                return to_client.shutdown(std::net::Shutdown::Both);
            }
        }
    });
    let mut buffer = [0; 4096];
    loop {
        let size = client.read(&mut buffer)?;
        if size == 0 {
            return server.shutdown(std::net::Shutdown::Both);
        }
        let mut session = session.lock().unwrap();
        let mut received = &buffer[..size];
        while !received.is_empty() {
            session.read_tls(&mut received)?;
            forward_plaintext(&mut session, &mut server)?;
        }
    }
}

#[test]
fn wss_carries_large_frames_both_ways_and_verifies_the_certificate() {
    let relay = relay();
    let (address, roots) = tls_front(relay.local_addr());
    let url = format!("wss://localhost:{}", address.port());
    let tls = tls_config(roots).unwrap();
    let connect = |entry| WsRelayTransport::connect_with_tls(&url, entry, Arc::clone(&tls));
    let mut host = connect(RoomEntry::Create { private: true }).unwrap();
    let room = host.credentials().unwrap().clone();
    let mut guest = connect(RoomEntry::Join {
        code: &room.code,
        join_key: room.join_key.as_deref(),
    })
    .unwrap();

    let save: Vec<u8> = (0..128 * 1024).map(|n| ((n * 31) >> 3) as u8).collect();
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(1));
    assert_eq!(next_event(&mut guest), RelayEvent::PeerJoined(0));
    for (from, to) in [(0, 1), (1, 0)] {
        let [sender, receiver] = if from == 0 {
            [&mut host, &mut guest]
        } else {
            [&mut guest, &mut host]
        };
        sender.send_to(Some(to), &save).unwrap();
        let payload = save.clone();
        assert_eq!(next_event(receiver), RelayEvent::Data { from, payload });
    }

    let stranger = tls_config(tls_front(relay.local_addr()).1).unwrap();
    let entry = RoomEntry::Create { private: false };
    let refused = WsRelayTransport::connect_with_tls(&url, entry, stranger);
    assert!(matches!(refused, Err(TransportError::Io(_))));
}

#[test]
fn thirty_room_creates_lock_an_address_out_until_the_window_passes() {
    assert_eq!(DEFAULT_MAX_CREATES_PER_WINDOW, 30);
    let clock = ManualClock::new();
    let relay = relay_with(
        RelayConfig {
            idle_room_ttl: Duration::from_secs(3600),
            ..RelayConfig::default()
        },
        &clock,
    );
    for _ in 0..DEFAULT_MAX_CREATES_PER_WINDOW {
        let host = create(&relay, false);
        drop(host);
    }
    assert_eq!(
        status(WsRelayTransport::connect(
            &relay.ws_base_url(),
            RoomEntry::Create { private: false }
        )),
        429
    );
    // Failed-join bucket is separate: joining a non-existent code still gets 404, not 429.
    assert_eq!(status(join(&relay, "ZZZZZZ")), 404);
    // GET /challenge is also gated when room creation is rate-limited.
    let mut socket = TcpStream::connect(relay.local_addr()).unwrap();
    let (chal_status, _) =
        client_http_get(&mut socket.try_clone().unwrap(), &mut socket, "127.0.0.1", "/challenge")
            .unwrap();
    assert_eq!(chal_status, 429);

    clock.advance(Duration::from_secs(601));
    let recovered = create(&relay, false);
    assert_eq!(recovered.local_peer_id(), 0);
}

#[test]
fn room_create_pow_enforces_428_403_replay_and_auto_solves_16_bits() {
    let clock = ManualClock::new();
    let relay = relay_with(
        RelayConfig {
            create_pow_bits: 16,
            max_creates_per_window: 4,
            ..RelayConfig::default()
        },
        &clock,
    );
    let addr = relay.local_addr();

    let raw_create = |pow: Option<&str>| -> Result<(), u16> {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut r = s.try_clone().unwrap();
        match client_handshake(
            &mut r,
            &mut s,
            &addr.to_string(),
            "/room?role=host&private=0",
            None,
            pow,
            [1; 16],
        ) {
            Ok(()) => Ok(()),
            Err(fn64_relay_local::ws::WsError::HttpRejected { status, .. }) => Err(status),
            Err(other) => panic!("unexpected ws error: {other}"),
        }
    };

    // Missing PoW header returns 428 and does NOT consume create quota.
    assert_eq!(raw_create(None), Err(428));
    // Malformed or unsolved PoW header returns 403.
    assert_eq!(raw_create(Some("not-a-pow")), Err(403));
    assert_eq!(
        raw_create(Some("0123456789abcdef0123456789abcdef:0")),
        Err(403)
    );

    // Fetch a real challenge from GET /challenge.
    let fetch_challenge = || -> PowChallenge {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut r = s.try_clone().unwrap();
        let (st, body) =
            client_http_get(&mut r, &mut s, &addr.to_string(), "/challenge").unwrap();
        assert_eq!(st, 200);
        serde_json::from_str(&body).unwrap()
    };

    let chal = fetch_challenge();
    assert_eq!(chal.bits, 16);
    assert_eq!(chal.challenge.len(), 32);
    let solved = solve_pow(&chal.challenge, chal.bits);

    // Valid PoW succeeds (create #1).
    assert_eq!(raw_create(Some(&solved)), Ok(()));
    // Replaying the exact same valid PoW is rejected with 403.
    assert_eq!(raw_create(Some(&solved)), Err(403));

    // Expired challenge is rejected with 403 even if the SHA-256 hash is valid.
    let expiring = fetch_challenge();
    let solved_expiring = solve_pow(&expiring.challenge, expiring.bits);
    clock.advance(POW_CHALLENGE_TTL + Duration::from_secs(1));
    assert_eq!(raw_create(Some(&solved_expiring)), Err(403));

    // WsRelayTransport automatically handles 428 -> GET /challenge -> solve -> retry (ws://, create #2).
    let host = create(&relay, true);
    let room = host.credentials().unwrap().clone();
    assert_eq!(host.local_peer_id(), 0);
    let guest = WsRelayTransport::connect(
        &relay.ws_base_url(),
        RoomEntry::Join {
            code: &room.code,
            join_key: room.join_key.as_deref(),
        },
    )
    .unwrap();
    assert_eq!(guest.local_peer_id(), 1);

    // Works over wss:// TLS too (create #3).
    let (tls_addr, roots) = tls_front(addr);
    let tls_url = format!("wss://localhost:{}", tls_addr.port());
    let tls = tls_config(roots).unwrap();
    let tls_host =
        WsRelayTransport::connect_with_tls(&tls_url, RoomEntry::Create { private: false }, tls)
            .unwrap();
    assert_eq!(tls_host.local_peer_id(), 0);

    // Create #4 succeeds; create #5 hits max_creates_per_window = 4 -> 429.
    let _host4 = create(&relay, false);
    // Raw unauthenticated create returns 428 first (matching Worker edge fast-path),
    // while GET /challenge and WsRelayTransport::connect both return 429.
    assert_eq!(raw_create(None), Err(428));
    assert_eq!(
        status(WsRelayTransport::connect(
            &relay.ws_base_url(),
            RoomEntry::Create { private: false }
        )),
        429
    );
}

#[test]
fn challenge_issuance_is_metered_per_ip_window() {
    assert_eq!(DEFAULT_MAX_CHALLENGES_PER_WINDOW, 60);
    let clock = ManualClock::new();
    let relay = relay_with(
        RelayConfig {
            create_pow_bits: 16,
            max_challenges_per_window: 3,
            ..RelayConfig::default()
        },
        &clock,
    );
    let addr = relay.local_addr();
    let get_chal = || {
        let mut s = TcpStream::connect(addr).unwrap();
        let mut r = s.try_clone().unwrap();
        client_http_get(&mut r, &mut s, &addr.to_string(), "/challenge")
            .unwrap()
            .0
    };
    assert_eq!(get_chal(), 200);
    assert_eq!(get_chal(), 200);
    assert_eq!(get_chal(), 200);
    assert_eq!(get_chal(), 429);

    clock.advance(Duration::from_secs(601));
    assert_eq!(get_chal(), 200);
}

#[test]
fn host_kick_evicts_peer_notifies_room_and_allows_rejoin() {
    let relay = relay();
    let mut host = create(&relay, false);
    let code = code_of(&host);
    let mut guest1 = join(&relay, &code).unwrap();
    let mut guest2 = join(&relay, &code).unwrap();
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(1));
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(2));
    assert_eq!(next_event(&mut guest1), RelayEvent::PeerJoined(0));
    assert_eq!(next_event(&mut guest1), RelayEvent::PeerJoined(2));
    let mut g2_seen = [next_event(&mut guest2), next_event(&mut guest2)];
    g2_seen.sort_by_key(|ev| match ev {
        RelayEvent::PeerJoined(id) => *id,
        other => panic!("unexpected event: {other:?}"),
    });
    assert_eq!(g2_seen, [RelayEvent::PeerJoined(0), RelayEvent::PeerJoined(1)]);

    host.kick_peer(1).unwrap();

    assert_eq!(
        next_event(&mut guest1),
        RelayEvent::Removed(RemovalReason::KickedByHost)
    );
    assert_eq!(next_event(&mut host), RelayEvent::PeerLeft(1));
    assert_eq!(next_event(&mut guest2), RelayEvent::PeerLeft(1));

    // Kicked socket closes promptly and cannot inject post-kick frames.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !guest1.is_closed() {
        let _ = guest1.try_event();
        assert!(Instant::now() < deadline, "kicked guest socket stayed open");
        std::thread::sleep(Duration::from_millis(5));
    }

    // Kicked guest may rejoin cleanly with a fresh guest ID.
    let rejoined = join(&relay, &code).unwrap();
    assert_eq!(rejoined.local_peer_id(), 3);
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(3));
}

#[test]
fn host_ban_evicts_and_rejects_rejoin_with_403_banned_from_room() {
    let relay = relay_with(
        RelayConfig {
            trust_forwarded_for: true,
            ..RelayConfig::default()
        },
        &ManualClock::new(),
    );
    let mut host = create(&relay, false);
    let code = code_of(&host);
    let mut guest = WsRelayTransport::connect_with_client_id(
        &relay.ws_base_url(),
        RoomEntry::Join {
            code: &code,
            join_key: None,
        },
        Some("banned-client-identity"),
    )
    .unwrap();
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(1));
    assert_eq!(next_event(&mut guest), RelayEvent::PeerJoined(0));

    host.ban_peer(1).unwrap();
    assert_eq!(
        next_event(&mut guest),
        RelayEvent::Removed(RemovalReason::BannedFromRoom)
    );
    assert_eq!(next_event(&mut host), RelayEvent::PeerLeft(1));

    // Rejoin from the same IP (even with a brand new client ID) gets 403 banned_from_room.
    let err = WsRelayTransport::connect_with_client_id(
        &relay.ws_base_url(),
        RoomEntry::Join {
            code: &code,
            join_key: None,
        },
        Some("new-client-identity"),
    )
    .err()
    .expect("banned IP must be rejected");
    assert_eq!(err.refused_status(), Some(403));
    assert!(
        err.refused_body()
            .is_some_and(|body| body.contains("banned_from_room")),
        "expected banned_from_room body, got {:?}",
        err.refused_body()
    );

    // Rejoin from a different forwarded IP with the banned client ID ALSO gets 403 banned_from_room.
    let mut raw = TcpStream::connect(relay.local_addr()).unwrap();
    write!(
        raw,
        "GET /room/{code}?role=join HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nX-Forwarded-For: 198.51.100.44\r\n\
         X-Fn64-Client-Id: banned-client-identity\r\n\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    raw.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 403 "), "reply={reply:?}");
    assert!(reply.contains("banned_from_room"), "reply={reply:?}");

    // An unbanned peer from a different forwarded IP + fresh client ID is still admitted.
    let mut clean = TcpStream::connect(relay.local_addr()).unwrap();
    write!(
        clean,
        "GET /room/{code}?role=join HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nX-Forwarded-For: 198.51.100.99\r\n\
         X-Fn64-Client-Id: clean-client-id\r\n\r\n"
    )
    .unwrap();
    let mut head = [0u8; 64];
    let n = clean.read(&mut head).unwrap();
    let head = String::from_utf8_lossy(&head[..n]);
    assert!(head.starts_with("HTTP/1.1 101 "), "head={head:?}");
}

#[test]
fn guest_moderation_attempts_are_rejected_fail_closed() {
    let relay = relay();
    let mut host = create(&relay, false);
    let code = code_of(&host);
    let secret = host.credentials().unwrap().host_secret.clone();
    let mut guest1 = join(&relay, &code).unwrap();
    let mut guest2 = join(&relay, &code).unwrap();
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(1));
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(2));
    let mut g2_seen = [next_event(&mut guest2), next_event(&mut guest2)];
    g2_seen.sort_by_key(|ev| match ev {
        RelayEvent::PeerJoined(id) => *id,
        other => panic!("unexpected event: {other:?}"),
    });
    assert_eq!(g2_seen, [RelayEvent::PeerJoined(0), RelayEvent::PeerJoined(1)]);

    // High-level client API refuses guest moderation locally.
    assert!(matches!(guest1.kick_peer(2), Err(TransportError::NotHost)));
    assert!(matches!(guest1.ban_peer(2), Err(TransportError::NotHost)));

    // Even if a rogue guest crafts raw CTRL_KICK_PEER / CTRL_BAN_PEER frames
    // (even carrying the host secret), the relay closes the rogue guest fail-closed
    // and leaves guest2 untouched.
    let mut forged = vec![CTRL_MAGIC, CTRL_KICK_PEER, 2, secret.len() as u8];
    forged.extend_from_slice(secret.as_bytes());
    guest1.send_raw_binary(&forged).unwrap();

    assert_eq!(next_event(&mut host), RelayEvent::PeerLeft(1));
    assert_eq!(next_event(&mut guest2), RelayEvent::PeerLeft(1));

    // Guest 2 is still alive and can communicate with the host cleanly.
    guest2.send_to(Some(0), b"still-here").unwrap();
    assert_eq!(
        next_event(&mut host),
        RelayEvent::Data {
            from: 2,
            payload: b"still-here".to_vec()
        }
    );

    // Same for raw CTRL_BAN_PEER from guest2 targeting host.
    let mut forged_ban = vec![CTRL_MAGIC, CTRL_BAN_PEER, 0, 0];
    forged_ban[3] = 0;
    guest2.send_raw_binary(&forged_ban).unwrap();
    assert_eq!(next_event(&mut host), RelayEvent::PeerLeft(2));
    assert!(!host.is_closed());
}

/// The Worker in `infra/fn64-relay` must follow the rules tested above:
/// `FN64_RELAY_TEST_URL=ws://127.0.0.1:8787 cargo test -p fn64-relay-local
/// --test relay_access -- --ignored`. It uses up this address's failed joins
/// and room creates.
#[test]
#[ignore = "needs a running relay in FN64_RELAY_TEST_URL"]
fn a_running_worker_follows_the_same_access_rules() {
    let url = std::env::var("FN64_RELAY_TEST_URL").expect("FN64_RELAY_TEST_URL names the relay");
    let authority = url
        .strip_prefix("ws://")
        .expect("FN64_RELAY_TEST_URL uses ws://host:port for local worker parity")
        .trim_end_matches('/');

    // Verify GET /challenge and PoW enforcement (428 missing, 403 invalid, 403 replay).
    let fetch_challenge = || -> (u16, String) {
        let mut s = TcpStream::connect(authority).unwrap();
        let mut r = s.try_clone().unwrap();
        client_http_get(&mut r, &mut s, authority, "/challenge").unwrap()
    };
    let (chal_status, chal_body) = fetch_challenge();
    assert_eq!(chal_status, 200, "body={chal_body:?}");
    let chal: PowChallenge = serde_json::from_str(&chal_body).unwrap();
    let mut created_rooms = 0u32;
    if chal.bits > 0 {
        let raw_create = |pow: Option<&str>| -> Result<(), u16> {
            let mut s = TcpStream::connect(authority).unwrap();
            let mut r = s.try_clone().unwrap();
            match client_handshake(
                &mut r,
                &mut s,
                authority,
                "/room?role=host&private=0",
                None,
                pow,
                [2; 16],
            ) {
                Ok(()) => Ok(()),
                Err(fn64_relay_local::ws::WsError::HttpRejected { status, .. }) => Err(status),
                Err(other) => panic!("unexpected ws error: {other}"),
            }
        };
        assert_eq!(raw_create(None), Err(428));
        assert_eq!(raw_create(Some("invalid-pow")), Err(403));
        let solved = solve_pow(&chal.challenge, chal.bits);
        assert_eq!(raw_create(Some(&solved)), Ok(()));
        created_rooms += 1;
        // Single-use replay must be rejected with 403.
        assert_eq!(raw_create(Some(&solved)), Err(403));
    }

    let connect = |entry| WsRelayTransport::connect(&url, entry);
    let mut host = connect(RoomEntry::Create { private: true }).unwrap();
    created_rooms += 1;
    let room = host.credentials().unwrap().clone();
    let key = room.join_key.as_deref();
    let (code, secret) = (room.code.as_str(), room.host_secret.as_str());
    let claim = |host_secret| RoomEntry::Host { code, host_secret };
    let enter = |join_key| RoomEntry::Join { code, join_key };

    assert_eq!(status(connect(claim(""))), 403);
    assert_eq!(status(connect(claim(secret))), 409);
    assert_eq!(status(connect(enter(None))), 403);
    let mut guest = connect(enter(key)).unwrap();
    assert_eq!(next_event(&mut host), RelayEvent::PeerJoined(1));
    let payload = vec![7; 128 * 1024];
    guest.send_to(Some(0), &payload).unwrap();
    assert_eq!(next_event(&mut host), RelayEvent::Data { from: 1, payload });
    let brief = connect(enter(key)).unwrap();
    assert_eq!(brief.local_peer_id(), 2);
    drop(brief);
    for expected in [RelayEvent::PeerJoined(2), RelayEvent::PeerLeft(2)] {
        assert_eq!(next_event(&mut host), expected);
    }
    let next = connect(enter(key)).unwrap();
    assert_eq!(next.local_peer_id(), 3);
    drop(next);
    for expected in [RelayEvent::PeerJoined(3), RelayEvent::PeerLeft(3)] {
        assert_eq!(next_event(&mut host), expected);
    }
    drop(host);
    for expected in [
        RelayEvent::PeerJoined(0),
        RelayEvent::PeerJoined(2),
        RelayEvent::PeerLeft(2),
        RelayEvent::PeerJoined(3),
        RelayEvent::PeerLeft(3),
        RelayEvent::PeerLeft(0),
    ] {
        assert_eq!(next_event(&mut guest), expected);
    }
    assert_eq!(connect(claim(secret)).unwrap().local_peer_id(), 0);

    let wrong = if code == "ZZZZZZ" { "ZZZZZ2" } else { "ZZZZZZ" };
    let guess = || {
        let (code, join_key) = (wrong, None);
        status(connect(RoomEntry::Join { code, join_key }))
    };
    // Two of the twenty went to the missing secrets above.
    for _ in 0..18 {
        assert_eq!(guess(), 404);
    }
    assert_eq!(guess(), 429);
    assert_eq!(status(connect(enter(key))), 429);

    // Exhaust remaining room-create window quota and verify 429 parity.
    for _ in created_rooms..DEFAULT_MAX_CREATES_PER_WINDOW {
        let extra = connect(RoomEntry::Create { private: false }).unwrap();
        drop(extra);
    }
    assert_eq!(status(connect(RoomEntry::Create { private: false })), 429);
    let (capped_status, _) = fetch_challenge();
    assert_eq!(capped_status, 429);
}

#[test]
fn local_relay_public_lobby_auth_caps_ttl_and_zero_ip_leakage() {
    use fn64_relay_local::{
        relay_http_request, LobbyListEnvelope, LobbyListingRecord, LobbyUpsertPayload, ManualClock,
    };

    let clock = Arc::new(ManualClock::new());
    let server = LocalRelayServer::bind_with_clock(
        "127.0.0.1:0".parse().unwrap(),
        RelayConfig {
            max_lobby_entries: 3,
            max_lobby_listings_per_ip: 2,
            lobby_listing_ttl: Duration::from_secs(90),
            max_lobby_queries_per_window: 10,
            ..RelayConfig::default()
        },
        clock.clone(),
    )
    .unwrap();
    let url = server.ws_base_url();
    let rom_a = "a".repeat(64);
    let rom_b = "b".repeat(64);

    let payload = |rom: &str, name: &str| {
        serde_json::to_vec(&LobbyUpsertPayload {
            rom_sha256: rom.to_owned(),
            protocol_version: 32,
            room_protocol_version: 3,
            region: "US-EAST\x00\u{2603}".to_owned(),
            seats_filled: 1,
            seats_max: 4,
            cold_aot_ready: true,
            voice_enabled: false,
            cheats_enabled: false,
            in_match: false,
            host_name: name.to_owned(),
        })
        .unwrap()
    };

    // Private room cannot be publicly listed (403 private_room_cannot_be_listed).
    let priv_host = WsRelayTransport::connect(&url, RoomEntry::Create { private: true }).unwrap();
    let priv_creds = priv_host.credentials().unwrap().clone();
    let (st, body) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", priv_creds.code),
        Some(&priv_creds.host_secret),
        Some(&payload(&rom_a, "PrivHost")),
        None,
    )
    .unwrap();
    assert_eq!(st, 403);
    assert!(body.contains("private_room_cannot_be_listed"));

    // Public room 1: wrong secret / missing secret rejected fail-closed with 403.
    let pub1 = WsRelayTransport::connect(&url, RoomEntry::Create { private: false }).unwrap();
    let creds1 = pub1.credentials().unwrap().clone();
    let (st, _) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds1.code),
        None,
        Some(&payload(&rom_a, "Host1")),
        None,
    )
    .unwrap();
    assert_eq!(st, 403);
    let (st, _) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds1.code),
        Some("wrong-secret"),
        Some(&payload(&rom_a, "Host1")),
        None,
    )
    .unwrap();
    assert_eq!(st, 403);

    // Unknown field (game_title) rejected with 400.
    let bad_json = format!(
        r#"{{"rom_sha256":"{rom_a}","protocol_version":32,"room_protocol_version":3,"region":"US","seats_filled":1,"seats_max":4,"cold_aot_ready":false,"voice_enabled":false,"host_name":"Host","game_title":"forbidden"}}"#
    );
    let (st, _) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds1.code),
        Some(&creds1.host_secret),
        Some(bad_json.as_bytes()),
        None,
    )
    .unwrap();
    assert_eq!(st, 400);

    // Valid host PUT succeeds and sanitizes host_name & region.
    let (st, body) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds1.code),
        Some(&creds1.host_secret),
        Some(&payload(&rom_a, "\x00Alice\r\n\u{202E}Bob")),
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let rec1: LobbyListingRecord = serde_json::from_str(&body).unwrap();
    assert_eq!(rec1.host_name, "AliceBob");
    assert_eq!(rec1.region, "US-EAST");

    // Second public room from same IP succeeds; third hits per-IP cap (429).
    let pub2 = WsRelayTransport::connect(&url, RoomEntry::Create { private: false }).unwrap();
    let creds2 = pub2.credentials().unwrap().clone();
    let pub3 = WsRelayTransport::connect(&url, RoomEntry::Create { private: false }).unwrap();
    let creds3 = pub3.credentials().unwrap().clone();

    let (st, _) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds2.code),
        Some(&creds2.host_secret),
        Some(&payload(&rom_b, "Host2")),
        None,
    )
    .unwrap();
    assert_eq!(st, 200);

    let (st, body) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds3.code),
        Some(&creds3.host_secret),
        Some(&payload(&rom_b, "Host3")),
        None,
    )
    .unwrap();
    assert_eq!(st, 429);
    assert!(body.contains("per_ip_lobby_cap_exceeded"));

    // GET /lobby filters by rom_sha256 and never leaks IP or host_secret.
    let (st, raw) = relay_http_request(
        &url,
        "GET",
        &format!("/lobby?rom_sha256={rom_a}&protocol_version=32"),
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    assert!(!raw.contains("127.0.0.1"), "client IP must never leak");
    assert!(!raw.contains(&creds1.host_secret), "host_secret must never leak");
    let env: LobbyListEnvelope = serde_json::from_str(&raw).unwrap();
    assert_eq!(env.total, 1);
    assert_eq!(env.rooms[0].room_code, creds1.code);

    // Guest DELETE with wrong secret fails closed (403).
    let (st, _) = relay_http_request(
        &url,
        "DELETE",
        &format!("/lobby/{}", creds1.code),
        Some("wrong-secret"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(st, 403);

    // Host DELETE succeeds and removes room 1.
    let (st, _) = relay_http_request(
        &url,
        "DELETE",
        &format!("/lobby/{}", creds1.code),
        Some(&creds1.host_secret),
        None,
        None,
    )
    .unwrap();
    assert_eq!(st, 200);

    // Advance ManualClock past 90s TTL -> room 2 expires automatically.
    clock.advance(Duration::from_secs(91));
    let (st, raw) = relay_http_request(&url, "GET", "/lobby", None, None, None).unwrap();
    assert_eq!(st, 200);
    let env: LobbyListEnvelope = serde_json::from_str(&raw).unwrap();
    assert_eq!(env.total, 0);

    drop(pub1);
    drop(pub2);
    drop(pub3);
    drop(priv_host);
}

#[test]
fn local_relay_public_lobby_mutation_rate_limit_and_unchanged_heartbeat_dedup() {
    use fn64_relay_local::{
        relay_http_request, LobbyListingRecord, LobbyUpsertPayload, ManualClock,
        LOBBY_MUTATION_WINDOW, MIN_UNCHANGED_HEARTBEAT_REWRITE,
    };

    let clock = Arc::new(ManualClock::new());
    let server = LocalRelayServer::bind_with_clock(
        "127.0.0.1:0".parse().unwrap(),
        RelayConfig {
            max_lobby_mutations_per_window: 4,
            ..RelayConfig::default()
        },
        clock.clone(),
    )
    .unwrap();
    let url = server.ws_base_url();
    let rom_a = "c".repeat(64);
    let host = WsRelayTransport::connect(&url, RoomEntry::Create { private: false }).unwrap();
    let creds = host.credentials().unwrap().clone();

    let make_body = |seats: u8| {
        serde_json::to_vec(&LobbyUpsertPayload {
            rom_sha256: rom_a.clone(),
            protocol_version: 32,
            room_protocol_version: 3,
            region: "US-EAST".to_owned(),
            seats_filled: seats,
            seats_max: 4,
            cold_aot_ready: true,
            voice_enabled: false,
            cheats_enabled: false,
            in_match: false,
            host_name: "Host".to_owned(),
        })
        .unwrap()
    };

    // Mutation 1: initial PUT succeeds.
    let (st, body1) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds.code),
        Some(&creds.host_secret),
        Some(&make_body(1)),
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let rec1: LobbyListingRecord = serde_json::from_str(&body1).unwrap();

    // Mutation 2: rapid unchanged heartbeat within 10s skips rewrite (preserves updated_at_ms).
    std::thread::sleep(Duration::from_millis(15));
    clock.advance(MIN_UNCHANGED_HEARTBEAT_REWRITE - Duration::from_secs(1));
    let (st, body2) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds.code),
        Some(&creds.host_secret),
        Some(&make_body(1)),
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let rec2: LobbyListingRecord = serde_json::from_str(&body2).unwrap();
    assert_eq!(rec2.updated_at_ms, rec1.updated_at_ms);

    // Mutation 3: changed seats_filled persists immediately even within 10s.
    let (st, body3) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds.code),
        Some(&creds.host_secret),
        Some(&make_body(2)),
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    let rec3: LobbyListingRecord = serde_json::from_str(&body3).unwrap();
    assert_eq!(rec3.seats_filled, 2);

    // Mutation 4: DELETE uses the last mutation slot in this window.
    let (st, _) = relay_http_request(
        &url,
        "DELETE",
        &format!("/lobby/{}", creds.code),
        Some(&creds.host_secret),
        None,
        None,
    )
    .unwrap();
    assert_eq!(st, 200);

    // Mutation 5 & 6: excess PUT and DELETE rejected with 429 before touching rooms.
    let (st, _) = relay_http_request(
        &url,
        "PUT",
        "/lobby/ZZZ999",
        Some("wrong-secret"),
        Some(&make_body(1)),
        None,
    )
    .unwrap();
    assert_eq!(st, 429);
    let (st, _) = relay_http_request(
        &url,
        "DELETE",
        "/lobby/ZZZ999",
        Some("wrong-secret"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(st, 429);

    // After mutation window elapses, PUT succeeds again.
    clock.advance(LOBBY_MUTATION_WINDOW);
    let (st, _) = relay_http_request(
        &url,
        "PUT",
        &format!("/lobby/{}", creds.code),
        Some(&creds.host_secret),
        Some(&make_body(1)),
        None,
    )
    .unwrap();
    assert_eq!(st, 200);
    drop(host);
}
