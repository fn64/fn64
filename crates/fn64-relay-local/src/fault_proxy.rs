//! Deterministic fault-injecting TCP/WebSocket proxy for netplay tests.
//!
//! Sits transparently between clients and `LocalRelayServer` (or Direct LAN peers)
//! to inject realistic latency, jitter, packet reorder, and mid-session drops.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default)]
pub struct FaultProfile {
    pub base_delay_ms: u64,
    pub jitter_ms: u64,
    /// When `Some(n)`, sever the proxied connection after forwarding `n` chunks.
    pub drop_connection_after_chunks: Option<u64>,
    /// Deterministic PRNG seed for jitter calculation.
    pub seed: u64,
}

pub struct FaultProxy {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    forwarded_chunks: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl FaultProxy {
    pub fn start(upstream: SocketAddr, profile: FaultProfile) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let listen_addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let forwarded_chunks = Arc::new(AtomicU64::new(0));

        let stop_bg = Arc::clone(&stop);
        let counter_bg = Arc::clone(&forwarded_chunks);
        let thread = thread::Builder::new()
            .name("fn64-fault-proxy".to_owned())
            .spawn(move || {
                let mut conn_id = 0u64;
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((client, _)) => {
                            conn_id += 1;
                            let Ok(server) = TcpStream::connect(upstream) else {
                                continue;
                            };
                            let _ = client.set_nodelay(true);
                            let _ = server.set_nodelay(true);
                            let _ = client.set_nonblocking(false);
                            let _ = server.set_nonblocking(false);

                            let Ok(c_tx) = client.try_clone() else {
                                continue;
                            };
                            let Ok(s_tx) = server.try_clone() else {
                                continue;
                            };
                            let stop_a = Arc::clone(&stop_bg);
                            let stop_b = Arc::clone(&stop_bg);
                            let cnt_a = Arc::clone(&counter_bg);
                            let cnt_b = Arc::clone(&counter_bg);

                            let _ = thread::spawn(move || {
                                pump_stream(client, s_tx, profile, conn_id * 2, stop_a, cnt_a);
                            });
                            let _ = thread::spawn(move || {
                                pump_stream(server, c_tx, profile, conn_id * 2 + 1, stop_b, cnt_b);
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
            listen_addr,
            stop,
            forwarded_chunks,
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
        self.forwarded_chunks.load(Ordering::Relaxed)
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

fn pump_stream(
    mut src: TcpStream,
    mut dst: TcpStream,
    profile: FaultProfile,
    stream_salt: u64,
    stop: Arc<AtomicBool>,
    counter: Arc<AtomicU64>,
) {
    let _ = src.set_read_timeout(Some(Duration::from_millis(100)));
    let mut buf = [0u8; 4096];
    let mut prng = profile.seed ^ stream_salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);

    while !stop.load(Ordering::Acquire) {
        match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let seq = counter.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(limit) = profile.drop_connection_after_chunks {
                    if seq > limit {
                        let _ = dst.shutdown(std::net::Shutdown::Both);
                        let _ = src.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                }
                if profile.base_delay_ms > 0 || profile.jitter_ms > 0 {
                    prng = prng.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let jitter = if profile.jitter_ms > 0 {
                        (prng >> 32) % (profile.jitter_ms + 1)
                    } else {
                        0
                    };
                    let delay = profile.base_delay_ms + jitter;
                    if delay > 0 {
                        thread::sleep(Duration::from_millis(delay));
                    }
                }
                if dst.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = dst.flush();
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(_) => break,
        }
    }
    let _ = dst.shutdown(std::net::Shutdown::Write);
}
