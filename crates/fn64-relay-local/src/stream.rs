//! A connected relay socket, plain or TLS, split into independently owned
//! read and write halves.

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Bounded so one read never overfills rustls' 16 KiB plaintext buffer.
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
                ReadHalf(Half::Plain(socket.try_clone()?)),
                WriteHalf(Half::Plain(socket)),
            ),
            Self::Tls(session, socket) => {
                let shared = Arc::new(TlsShared {
                    session: Mutex::new(*session),
                    socket,
                });
                (
                    ReadHalf(Half::Tls(Arc::clone(&shared))),
                    WriteHalf(Half::Tls(shared)),
                )
            }
        })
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

pub struct ReadHalf(Half);

impl ReadHalf {
    pub fn socket(&self) -> &TcpStream {
        self.0.socket()
    }
}

impl Read for ReadHalf {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let shared = match &mut self.0 {
            Half::Plain(socket) => return socket.read(out),
            Half::Tls(shared) => shared,
        };
        loop {
            match shared.session().reader().read(out) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                done => return done,
            }
            // The session stays unlocked while this blocks, so the write half
            // can send in the meantime.
            let mut chunk = [0; TLS_READ_CHUNK];
            let size = (&shared.socket).read(&mut chunk)?;
            let mut session = shared.session();
            let mut received = &chunk[..size];
            loop {
                session.read_tls(&mut received)?;
                session
                    .process_new_packets()
                    .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
                if received.is_empty() {
                    break;
                }
            }
            shared.send_pending(&mut session)?;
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
