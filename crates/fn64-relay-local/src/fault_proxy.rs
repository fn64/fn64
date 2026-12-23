//! Deterministic fault-injecting TCP/WebSocket proxy for netplay tests.
//!
//! Sits transparently between clients and `LocalRelayServer` (or Direct LAN peers)
//! to inject realistic latency, jitter, loss stalls, and mid-session drops.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, Default)]
pub struct FaultProfile {
    /// One-way delay in each direction.
    pub base_delay_ms: u64,
    /// Extra one-way delay, uniform in `0..=jitter_ms`.
    pub jitter_ms: u64,
    /// Chunks per thousand that are "lost". TCP never drops bytes, so a loss
    /// appears as the retransmission it causes: this chunk, and everything
    /// queued behind it, arrives one round trip late.
    pub loss_per_mille: u64,
    /// When `Some(n)`, sever the proxied connection after forwarding `n` chunks.
    pub drop_connection_after_chunks: Option<u64>,
    /// Deterministic PRNG seed for jitter and loss.
    pub seed: u64,
}

pub struct FaultProxy {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    counters: Arc<Counters>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Counters {
    forwarded_chunks: AtomicU64,
    lost_chunks: AtomicU64,
}

impl FaultProxy {
    pub fn start(upstream: SocketAddr, profile: FaultProfile) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let listen_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(Counters::default());

        let stop_bg = Arc::clone(&stop);
        let counters_bg = Arc::clone(&counters);
        let thread = thread::Builder::new()
            .name("fn64-fault-proxy".to_owned())
            .spawn(move || {
                let mut conn_id = 0u64;
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            conn_id += 1;
                            let _ = proxy(client, upstream, profile, conn_id, &stop_bg, &counters_bg);
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            listen_addr,
            stop,
            counters,
            thread: Some(thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn ws_base_url(&self) -> String {
        format!("ws://{}", self.listen_addr)
    }

    pub fn forwarded_chunks(&self) -> u64 {
        self.counters.forwarded_chunks.load(Ordering::Relaxed)
    }

    pub fn lost_chunks(&self) -> u64 {
        self.counters.lost_chunks.load(Ordering::Relaxed)
    }
}

impl Drop for FaultProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn proxy(
    client: TcpStream,
    upstream: SocketAddr,
    profile: FaultProfile,
    conn_id: u64,
    stop: &Arc<AtomicBool>,
    counters: &Arc<Counters>,
) -> io::Result<()> {
    let server = TcpStream::connect(upstream)?;
    for socket in [&client, &server] {
        socket.set_nodelay(true)?;
        socket.set_nonblocking(false)?;
    }
    let directions = [
        (client.try_clone()?, server.try_clone()?),
        (server, client),
    ];
    for (salt, (src, dst)) in (conn_id * 2..).zip(directions) {
        let (stop, counters) = (Arc::clone(stop), Arc::clone(counters));
        thread::spawn(move || pump_stream(src, dst, profile, salt, &stop, &counters));
    }
    Ok(())
}

/// Forward each chunk once its own delay has passed. Reading never waits for
/// an earlier chunk, so latency does not limit throughput.
fn pump_stream(
    mut src: TcpStream,
    dst: TcpStream,
    profile: FaultProfile,
    stream_salt: u64,
    stop: &AtomicBool,
    counters: &Counters,
) {
    let _ = src.set_read_timeout(Some(Duration::from_millis(100)));
    let (queue, queued) = channel();
    let writer = thread::spawn(move || write_delayed(dst, queued));
    let mut buf = [0u8; 4096];
    let mut prng = profile.seed ^ stream_salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut random = move |bound: u64| {
        prng = prng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (prng >> 32) % bound
    };
    let mut release = Instant::now();

    while !stop.load(Ordering::Acquire) {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let seq = counters.forwarded_chunks.fetch_add(1, Ordering::Relaxed) + 1;
                if profile
                    .drop_connection_after_chunks
                    .is_some_and(|limit| seq > limit)
                {
                    let _ = src.shutdown(std::net::Shutdown::Both);
                    break;
                }
                let mut delay = profile.base_delay_ms + random(profile.jitter_ms + 1);
                if random(1000) < profile.loss_per_mille {
                    counters.lost_chunks.fetch_add(1, Ordering::Relaxed);
                    delay += 2 * profile.base_delay_ms;
                }
                release = release.max(Instant::now() + Duration::from_millis(delay));
                if queue.send((release, buf[..n].to_vec())).is_err() {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
    }
    drop(queue);
    let _ = writer.join();
}

fn write_delayed(mut dst: TcpStream, queued: Receiver<(Instant, Vec<u8>)>) {
    for (release, bytes) in queued {
        thread::sleep(release.saturating_duration_since(Instant::now()));
        if dst.write_all(&bytes).is_err() {
            break;
        }
    }
    let _ = dst.shutdown(std::net::Shutdown::Write);
}
