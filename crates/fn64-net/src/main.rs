//! `fn64-net-bridge`: connect two local fn64 runners.

use clap::Parser;
use fn64_net::{parse_hex, BridgeOutcome, LoopbackBridge, SeatAddresses};
use fn64_runtime::multiplayer::wire::DisconnectReason;
use fn64_runtime::NetplaySessionId;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

/// Bridge two local fn64 runners, admitting them only when they agree on the
/// ROM, TV type, simulation settings and semantic build fingerprint.
#[derive(Parser)]
struct Cli {
    /// The runners' --netplay-session, exactly 32 hexadecimal digits.
    #[arg(long, value_name = "HEX32", value_parser = session)]
    session: NetplaySessionId,
    /// Address the host runner uses as its --netplay-peer.
    #[arg(long, value_name = "SOCKET_ADDR")]
    host_listen: SocketAddr,
    /// The host runner's --netplay-bind address.
    #[arg(long, value_name = "SOCKET_ADDR")]
    host_runner: SocketAddr,
    /// Address the guest runner uses as its --netplay-peer.
    #[arg(long, value_name = "SOCKET_ADDR")]
    guest_listen: SocketAddr,
    /// The guest runner's --netplay-bind address.
    #[arg(long, value_name = "SOCKET_ADDR")]
    guest_runner: SocketAddr,
    /// Exit when neither runner sends anything for this long after admission.
    #[arg(long, value_name = "MS", default_value_t = 10_000)]
    idle_timeout_ms: u64,
}

fn session(value: &str) -> Result<NetplaySessionId, &'static str> {
    parse_hex(value)
        .map(NetplaySessionId::from_bytes)
        .ok_or("expected exactly 32 hexadecimal digits")
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let run = || {
        let bridge = LoopbackBridge::bind(
            cli.session,
            SeatAddresses {
                listen: cli.host_listen,
                runner: cli.host_runner,
            },
            SeatAddresses {
                listen: cli.guest_listen,
                runner: cli.guest_runner,
            },
        )?;
        bridge.run(Duration::from_millis(cli.idle_timeout_ms))
    };
    let report = match run() {
        Ok(report) => report,
        Err(error) => {
            eprintln!("[fn64-net] bridge failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    match &report.outcome {
        BridgeOutcome::Refused(mismatch) => eprintln!("[fn64-net] refused: {mismatch}"),
        outcome => println!("[fn64-net] outcome={outcome:?}"),
    }
    let seconds = report.routed_for.as_secs_f64();
    println!(
        "[fn64-net] digests_compared={} digest_mismatches={} first_mismatch={:?} \
         routed_seconds={seconds:.1} stats={:?}",
        report.digests_compared,
        report.digest_mismatches,
        report.first_mismatch.map(|poll| poll.get()),
        report.stats,
    );
    let finished = matches!(
        report.outcome,
        BridgeOutcome::Disconnected {
            reason: DisconnectReason::Finished,
            ..
        }
    );
    if finished && report.digest_mismatches == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
