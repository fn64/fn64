//! Standalone self-hostable `fn64-relay-local` WebSocket relay server.

use clap::Parser;
use fn64_relay_local::{
    LocalRelayServer, RelayConfig, DEFAULT_CREATE_POW_BITS, DEFAULT_MAX_CHALLENGES_PER_WINDOW,
    DEFAULT_MAX_CONNS_PER_IP, DEFAULT_MAX_CREATES_PER_WINDOW, DEFAULT_MAX_FAILED_JOINS,
    DEFAULT_MAX_MSGS_PER_SEC, DEFAULT_MAX_PAYLOAD_BYTES, DEFAULT_MAX_PEERS_PER_ROOM,
    DEFAULT_MAX_ROOMS,
};
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(
    name = "fn64-relay-local",
    version,
    about = "Game-blind WebSocket relay mirroring infra/fn64-relay for CI, LAN, and self-hosting"
)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1:8787")]
    bind: SocketAddr,
    #[arg(long, default_value_t = DEFAULT_MAX_ROOMS)]
    max_rooms: usize,
    #[arg(long, default_value_t = DEFAULT_MAX_PEERS_PER_ROOM)]
    max_peers_per_room: usize,
    #[arg(long, default_value_t = DEFAULT_MAX_PAYLOAD_BYTES)]
    max_payload_bytes: usize,
    #[arg(long, default_value_t = DEFAULT_MAX_CONNS_PER_IP)]
    max_conns_per_ip: usize,
    #[arg(long, default_value_t = DEFAULT_MAX_MSGS_PER_SEC)]
    max_msgs_per_sec: u32,
    #[arg(long, default_value_t = 600)]
    idle_ttl_secs: u64,
    /// Failed joins from one IP within ten minutes before it is refused.
    #[arg(long, default_value_t = DEFAULT_MAX_FAILED_JOINS)]
    max_failed_joins: u32,
    /// Room creations from one IP within ten minutes before it is refused.
    #[arg(long, default_value_t = DEFAULT_MAX_CREATES_PER_WINDOW)]
    max_creates_per_window: u32,
    /// PoW challenge requests from one IP within ten minutes before it is refused.
    #[arg(long, default_value_t = DEFAULT_MAX_CHALLENGES_PER_WINDOW)]
    max_challenges_per_window: u32,
    /// Required SHA-256 leading zero bits for room creation (0 disables PoW).
    #[arg(long, default_value_t = DEFAULT_CREATE_POW_BITS)]
    create_pow_bits: u8,
    /// Read client addresses from X-Forwarded-For. Use only behind a proxy
    /// that sets it.
    #[arg(long)]
    trust_forwarded_for: bool,
}

fn main() {
    let cli = Cli::parse();
    let cfg = RelayConfig {
        max_rooms: cli.max_rooms,
        max_peers_per_room: cli.max_peers_per_room,
        max_payload_bytes: cli.max_payload_bytes,
        max_conns_per_ip: cli.max_conns_per_ip,
        max_msgs_per_sec: cli.max_msgs_per_sec,
        idle_room_ttl: Duration::from_secs(cli.idle_ttl_secs),
        max_failed_joins: cli.max_failed_joins,
        max_creates_per_window: cli.max_creates_per_window,
        max_challenges_per_window: cli.max_challenges_per_window,
        create_pow_bits: cli.create_pow_bits,
        trust_forwarded_for: cli.trust_forwarded_for,
        ..RelayConfig::default()
    };
    let server = match LocalRelayServer::bind(cli.bind, cfg) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("fn64-relay-local: failed to bind {}: {err}", cli.bind);
            std::process::exit(1);
        }
    };
    println!(
        "[fn64-relay-local] listening on {} (Ctrl+C to stop)",
        server.ws_base_url()
    );
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}
