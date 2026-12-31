//! A connected relay socket, plain or TLS, split into independently owned
//! read and write halves.

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Fixed per-socket-read ciphertext chunk size. Unconsumed ciphertext stays in
/// `ReadHalf` until `session.reader()` is drained, so `read_tls()` is never
/// called while rustls holds unread plaintext.
const TLS_READ_CHUNK: usize = 4096;

struct TlsShared {
    session: Mutex<ClientConnection>,
    socket: TcpStream,
}

impl TlsShared {
    fn session(&self) -> MutexGuard<'_, ClientConnection> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send_pending(&self, session: &mut ClientConnection) -> io::Result<()> {
        while session.wants_write() {
            session.write_tls(&mut &self.socket)?;
        }
        Ok(())
    }
}

/// Client configuration trusting the operating system's root certificates.
pub fn system_tls_config() -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    let found = rustls_native_certs::load_native_certs();
    roots.add_parsable_certificates(found.certs);
    if roots.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("no usable system root certificates: {:?}", found.errors),
        ));
    }
    tls_config(roots)
}

pub fn tls_config(roots: RootCertStore) -> io::Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Client configuration trusting a single DER-encoded root certificate.
pub fn tls_config_from_der_root(cert_der: &[u8]) -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(cert_der.to_vec()))
        .map_err(io::Error::other)?;
    tls_config(roots)
}

/// Server-side TLS stream wrapping a completed `ServerConnection` and socket.
pub struct TlsServerStream {
    session: ServerConnection,
    socket: TcpStream,
}

impl TlsServerStream {
    /// Complete a server-side TLS handshake on `socket` using a DER certificate
    /// and PKCS#8 DER private key.
    pub fn accept(
        mut socket: TcpStream,
        cert_der: Vec<u8>,
        pkcs8_key_der: Vec<u8>,
    ) -> io::Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(pkcs8_key_der));
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![CertificateDer::from(cert_der)], key)
            .map_err(io::Error::other)?;
        let mut session = ServerConnection::new(Arc::new(config)).map_err(io::Error::other)?;
        while session.is_handshaking() {
            session.complete_io(&mut socket)?;
        }
        Ok(Self { session, socket })
    }

    pub fn send_close_notify(&mut self) -> io::Result<()> {
        self.session.send_close_notify();
        while self.session.wants_write() {
            self.session.write_tls(&mut self.socket)?;
        }
        Ok(())
    }
}

impl Read for TlsServerStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            match self.session.reader().read(out) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                done => return done,
            }
            self.session.read_tls(&mut self.socket)?;
            self.session
                .process_new_packets()
                .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
            while self.session.wants_write() {
                self.session.write_tls(&mut self.socket)?;
            }
        }
    }
}

impl Write for TlsServerStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.session.writer().write(bytes)?;
        while self.session.wants_write() {
            self.session.write_tls(&mut self.socket)?;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        while self.session.wants_write() {
            self.session.write_tls(&mut self.socket)?;
        }
        self.socket.flush()
    }
}

pub enum RelayStream {
    Plain(TcpStream),
    Tls(Box<ClientConnection>, TcpStream),
}

impl RelayStream {
    /// Run the TLS handshake on `socket`, verifying it against `host`.
    pub fn tls(mut socket: TcpStream, host: &str, config: Arc<ClientConfig>) -> io::Result<Self> {
        let name = ServerName::try_from(host.to_owned())
            .map_err(|error| io::Error::new(ErrorKind::InvalidInput, error))?;
        let mut session = ClientConnection::new(config, name).map_err(io::Error::other)?;
        session.set_buffer_limit(None);
        while session.is_handshaking() {
            session.complete_io(&mut socket)?;
        }
        Ok(Self::Tls(Box::new(session), socket))
    }

    pub fn split(self) -> io::Result<(ReadHalf, WriteHalf)> {
        Ok(match self {
            Self::Plain(socket) => (
                ReadHalf(ReadHalfInner::Plain(socket.try_clone()?)),
                WriteHalf(Half::Plain(socket)),
            ),
            Self::Tls(session, socket) => {
                let shared = Arc::new(TlsShared {
                    session: Mutex::new(*session),
                    socket,
                });
                (
                    ReadHalf(ReadHalfInner::Tls(
                        Arc::clone(&shared),
                        PendingCiphertext::new(),
                    )),
                    WriteHalf(Half::Tls(shared)),
                )
            }
        })
    }
}

struct PendingCiphertext {
    buf: Box<[u8; TLS_READ_CHUNK]>,
    pos: usize,
    len: usize,
}

impl PendingCiphertext {
    fn new() -> Self {
        Self {
            buf: Box::new([0; TLS_READ_CHUNK]),
            pos: 0,
            len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.len
    }

    fn remaining(&self) -> &[u8] {
        &self.buf[self.pos..self.len]
    }

    fn consume(&mut self, count: usize) {
        self.pos = (self.pos + count).min(self.len);
        if self.pos == self.len {
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.pos = 0;
        self.len = 0;
    }

    fn refill_from(&mut self, socket: &TcpStream) -> io::Result<usize> {
        debug_assert!(self.is_empty());
        let size = (&*socket).read(&mut *self.buf)?;
        self.pos = 0;
        self.len = size;
        Ok(size)
    }
}

enum Half {
    Plain(TcpStream),
    Tls(Arc<TlsShared>),
}

impl Half {
    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(socket) => socket,
            Self::Tls(shared) => &shared.socket,
        }
    }
}

enum ReadHalfInner {
    Plain(TcpStream),
    Tls(Arc<TlsShared>, PendingCiphertext),
}

impl ReadHalfInner {
    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(socket) => socket,
            Self::Tls(shared, _) => &shared.socket,
        }
    }
}

pub struct ReadHalf(ReadHalfInner);

impl ReadHalf {
    pub fn socket(&self) -> &TcpStream {
        self.0.socket()
    }
}

impl Read for ReadHalf {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (shared, pending) = match &mut self.0 {
            ReadHalfInner::Plain(socket) => return socket.read(out),
            ReadHalfInner::Tls(shared, pending) => (shared, pending),
        };
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            {
                let mut session = shared.session();
                loop {
                    match session.reader().read(out) {
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                        done => return done,
                    }
                    if pending.is_empty() {
                        break;
                    }
                    // `session.reader().read(out)` returned `WouldBlock` with a
                    // non-empty `out`, so rustls' `received_plaintext` buffer is
                    // empty here. Feed one slice of pending ciphertext and loop
                    // back to drain plaintext before feeding any more, preventing
                    // rustls' "received plaintext buffer full" error when a full
                    // 16 KiB record completes with unread ciphertext left over.
                    let mut slice = pending.remaining();
                    let consumed = session.read_tls(&mut slice)?;
                    if consumed == 0 {
                        // Only reachable after `close_notify` has already been
                        // processed; discard trailing wire bytes so we never spin.
                        pending.clear();
                    } else {
                        pending.consume(consumed);
                    }
                    session
                        .process_new_packets()
                        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
                    shared.send_pending(&mut session)?;
                }
            }
            // The session stays unlocked while this blocks, so the write half
            // can send in the meantime.
            let size = pending.refill_from(&shared.socket)?;
            if size == 0 {
                let mut session = shared.session();
                let mut eof: &[u8] = &[];
                session.read_tls(&mut eof)?;
                session
                    .process_new_packets()
                    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
                shared.send_pending(&mut session)?;
            }
        }
    }
}

pub struct WriteHalf(Half);

impl WriteHalf {
    pub fn shutdown(&self) {
        let _ = self.0.socket().shutdown(Shutdown::Both);
    }
}

impl Write for WriteHalf {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Half::Plain(socket) => socket.write(bytes),
            Half::Tls(shared) => {
                let mut session = shared.session();
                let written = session.writer().write(bytes)?;
                shared.send_pending(&mut session)?;
                Ok(written)
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn loopback_tls_configs() -> (Arc<ServerConfig>, Arc<ClientConfig>) {
        let certified = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(certified.cert.der().clone()).unwrap();
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
            certified.signing_key.serialize_der(),
        ));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certified.cert.der().clone()], key)
            .unwrap();
        let client_cfg = tls_config(roots).unwrap();
        (Arc::new(server_cfg), client_cfg)
    }

    fn write_tls_record_flushed(
        server: &mut ServerConnection,
        sock: &mut TcpStream,
        payload: &[u8],
    ) {
        server.writer().write_all(payload).unwrap();
        while server.wants_write() {
            server.write_tls(sock).unwrap();
        }
    }

    fn deterministic_pattern(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut state: u32 = 0x1234_5678;
        for _ in 0..len {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            out.push((state >> 24) as u8);
        }
        out
    }

    #[test]
    fn tls_read_half_streams_over_2_mib_across_awkward_read_sizes_and_record_boundaries() {
        let (server_cfg, client_cfg) = loopback_tls_configs();
        // >= 2 MiB + uneven tail to exercise both pure 16 KiB records and mixed
        // 16 KiB + small records that leave unconsumed ciphertext in the 4 KiB
        // read chunk while `received_plaintext` exceeds rustls' 16 KiB limit.
        let payload = deterministic_pattern(2 * 1024 * 1024 + 13_371);
        let expected_read_sizes: &[usize] = &[1, 1024, 4096, 8192, 65_536];

        let record_plans: &[&[usize]] = &[
            &[16_384, 512, 16_384, 1_024, 16_384, 1_369, 16_384, 16_384],
            &[16_384],
        ];

        for &record_plan in record_plans {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();

            let server_payload = payload.clone();
            let server_cfg = Arc::clone(&server_cfg);
            let server_thread = thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                let _ = sock.set_nodelay(true);
                let mut server = ServerConnection::new(server_cfg).unwrap();
                while server.is_handshaking() {
                    server.complete_io(&mut sock).unwrap();
                }
                let mut offset = 0usize;
                let mut step = 0usize;
                while offset < server_payload.len() {
                    let take =
                        record_plan[step % record_plan.len()].min(server_payload.len() - offset);
                    write_tls_record_flushed(
                        &mut server,
                        &mut sock,
                        &server_payload[offset..offset + take],
                    );
                    offset += take;
                    step += 1;
                }
                server.send_close_notify();
                while server.wants_write() {
                    server.write_tls(&mut sock).unwrap();
                }
                let _ = sock.shutdown(Shutdown::Write);
            });

            let client_sock = TcpStream::connect(addr).unwrap();
            client_sock
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let stream =
                RelayStream::tls(client_sock, "localhost", Arc::clone(&client_cfg)).unwrap();
            let (mut reader, _writer) = stream.split().unwrap();

            let mut received = Vec::with_capacity(payload.len());
            let mut scratch = vec![0u8; 65_536];
            let mut read_idx = 0usize;
            loop {
                let want = expected_read_sizes[read_idx % expected_read_sizes.len()];
                read_idx += 1;
                let n = reader.read(&mut scratch[..want]).unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&scratch[..n]);
            }

            server_thread.join().unwrap();
            assert_eq!(received.len(), payload.len());
            assert_eq!(received, payload);
        }
    }

    #[test]
    fn tls_read_half_handles_clean_close_notify_with_trailing_bytes_and_abrupt_eof() {
        let (server_cfg, client_cfg) = loopback_tls_configs();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_cfg_clone = Arc::clone(&server_cfg);
        let server_thread = thread::spawn(move || {
            // Connection 1: clean close_notify followed by trailing bytes on the wire.
            {
                let (mut sock, _) = listener.accept().unwrap();
                let mut server = ServerConnection::new(Arc::clone(&server_cfg_clone)).unwrap();
                while server.is_handshaking() {
                    server.complete_io(&mut sock).unwrap();
                }
                write_tls_record_flushed(&mut server, &mut sock, b"clean-eof");
                server.send_close_notify();
                while server.wants_write() {
                    server.write_tls(&mut sock).unwrap();
                }
                let _ = sock.write_all(&[0x17, 0x03, 0x03, 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef]);
                let _ = sock.shutdown(Shutdown::Write);
            }
            // Connection 2: abrupt TCP close without close_notify.
            {
                let (mut sock, _) = listener.accept().unwrap();
                let mut server = ServerConnection::new(server_cfg_clone).unwrap();
                while server.is_handshaking() {
                    server.complete_io(&mut sock).unwrap();
                }
                write_tls_record_flushed(&mut server, &mut sock, b"abrupt-eof");
                let _ = sock.shutdown(Shutdown::Both);
            }
        });

        // 1. Clean close_notify must yield payload then Ok(0) without spinning.
        let sock1 = TcpStream::connect(addr).unwrap();
        sock1
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (mut reader1, _) = RelayStream::tls(sock1, "localhost", Arc::clone(&client_cfg))
            .unwrap()
            .split()
            .unwrap();
        let mut out1 = Vec::new();
        reader1.read_to_end(&mut out1).unwrap();
        assert_eq!(out1, b"clean-eof");
        let mut extra = [0u8; 16];
        assert_eq!(reader1.read(&mut extra).unwrap(), 0);

        // 2. Abrupt EOF without close_notify must yield payload then UnexpectedEof without spinning.
        let sock2 = TcpStream::connect(addr).unwrap();
        sock2
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (mut reader2, _) = RelayStream::tls(sock2, "localhost", client_cfg)
            .unwrap()
            .split()
            .unwrap();
        let mut buf = [0u8; 10];
        reader2.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"abrupt-eof");
        let err = reader2.read(&mut extra).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::UnexpectedEof);

        server_thread.join().unwrap();
    }

    #[test]
    fn tls_split_write_half_proceeds_while_read_half_blocks_on_socket() {
        let (server_cfg, client_cfg) = loopback_tls_configs();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut server = ServerConnection::new(server_cfg).unwrap();
            while server.is_handshaking() {
                server.complete_io(&mut sock).unwrap();
            }
            // Wait until the client's WriteHalf sends "ping" (which can only
            // succeed if the blocked ReadHalf is NOT holding the session mutex).
            let mut received = Vec::new();
            let mut buf = [0u8; 16];
            while received.len() < 4 {
                server.read_tls(&mut sock).unwrap();
                server.process_new_packets().unwrap();
                match server.reader().read(&mut buf) {
                    Ok(n) => received.extend_from_slice(&buf[..n]),
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {}
                    Err(err) => panic!("server read failed: {err}"),
                }
            }
            assert_eq!(&received, b"ping");
            write_tls_record_flushed(&mut server, &mut sock, b"pong");
            server.send_close_notify();
            while server.wants_write() {
                server.write_tls(&mut sock).unwrap();
            }
        });

        let client_sock = TcpStream::connect(addr).unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (mut reader, mut writer) = RelayStream::tls(client_sock, "localhost", client_cfg)
            .unwrap()
            .split()
            .unwrap();

        let (started_tx, started_rx) = mpsc::channel::<()>();
        let reader_thread = thread::spawn(move || {
            let _ = started_tx.send(());
            let mut reply = [0u8; 4];
            reader.read_exact(&mut reply).unwrap();
            reply
        });

        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Give the reader thread a brief window to enter the blocking socket read.
        thread::sleep(Duration::from_millis(50));
        writer.write_all(b"ping").unwrap();
        writer.flush().unwrap();

        let reply = reader_thread.join().unwrap();
        assert_eq!(&reply, b"pong");
        server_thread.join().unwrap();
    }
}
