//! Binary HTTP/1.1 GETs using the relay's system-root TLS client. One fresh
//! connection per hop, with no cookies, credentials, or referring URL.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use fn64_relay_local::stream::{system_tls_config, RelayStream};

const MAX_HEADERS: usize = 16 * 1024;
const MAX_REDIRECTS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum HttpGetError {
    #[error("expected an HTTPS URL or a loopback HTTP URL")]
    InvalidUrl,
    #[error("invalid or unsupported HTTP response")]
    InvalidResponse,
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("too many redirects")]
    RedirectLimit,
    #[error("HTTP body exceeds {0} bytes")]
    TooLarge(usize),
    #[error("HTTP request timed out")]
    Timeout,
    #[error(transparent)]
    Io(#[from] io::Error),
}

use HttpGetError::{InvalidResponse, InvalidUrl, Timeout, TooLarge};

struct Endpoint<'a> {
    tls: bool,
    authority: &'a str,
    host: &'a str,
    port: u16,
    target: String,
}

impl<'a> Endpoint<'a> {
    fn parse(url: &'a str) -> Result<Self, HttpGetError> {
        if url.len() > 8192
            || !url.bytes().all(|b| b.is_ascii_graphic())
            || url.contains(['#', '\\'])
        {
            return Err(InvalidUrl);
        }
        let (scheme, rest) = url.split_once("://").ok_or(InvalidUrl)?;
        let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
        let tls = scheme == "https";
        let (host, port) = match authority
            .rsplit_once(':')
            .filter(|_| !authority.ends_with(']'))
        {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
                (host, port.parse::<u16>().map_err(|_| InvalidUrl)?)
            }
            Some(_) => return Err(InvalidUrl),
            None => (authority, if tls { 443 } else { 80 }),
        };
        let host = if let Some(ip) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            ip.parse::<std::net::Ipv6Addr>().map_err(|_| InvalidUrl)?;
            ip
        } else {
            if host.is_empty()
                || !host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            {
                return Err(InvalidUrl);
            }
            host
        };
        if port == 0 || !(tls || scheme == "http" && matches!(host, "127.0.0.1" | "localhost")) {
            return Err(InvalidUrl);
        }
        let target = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        Ok(Self {
            tls,
            authority,
            host,
            port,
            target,
        })
    }

    fn loopback(&self) -> bool {
        self.host
            .trim_end_matches('.')
            .eq_ignore_ascii_case("localhost")
            || self
                .host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.to_canonical().is_loopback())
    }

    fn redirect(&self, location: &str) -> Result<String, HttpGetError> {
        let scheme = if self.tls { "https" } else { "http" };
        let origin = format!("{scheme}://{}", self.authority);
        let url = if location.starts_with("//") {
            format!("{scheme}:{location}")
        } else if location.starts_with('/') {
            format!("{origin}{location}")
        } else if location.starts_with('?') {
            format!(
                "{origin}{}{location}",
                self.target.split('?').next().unwrap()
            )
        } else if location.split('/').next().unwrap().contains(':') {
            location.to_owned()
        } else {
            let path = self.target.split('?').next().unwrap();
            format!("{origin}{}/{location}", path.rsplit_once('/').unwrap().0)
        };
        let next = Endpoint::parse(&url)?;
        if location.is_empty() || self.tls && !next.tls || !self.loopback() && next.loopback() {
            return Err(InvalidUrl);
        }
        Ok(url)
    }
}

/// Validate a configured GET location before saving it or scheduling any I/O.
pub fn validate_https_url(url: &str) -> Result<(), HttpGetError> {
    Endpoint::parse(url).map(|_| ())
}

/// A public catalog must never direct the client to a local service.
pub fn validate_resource_url(index: &str, resource: &str) -> Result<(), HttpGetError> {
    let source = Endpoint::parse(index)?;
    let target = Endpoint::parse(resource)?;
    if target.loopback() && !source.loopback() {
        return Err(InvalidUrl);
    }
    Ok(())
}

enum Progress {
    Connected(TcpStream),
    Finished(Result<Vec<u8>, HttpGetError>),
}

/// Fetch at most `max_bytes` raw body bytes. The deadline includes DNS, TLS,
/// redirects and body reads, even when a peer trickles bytes indefinitely.
pub fn https_get_bytes(
    url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, HttpGetError> {
    validate_https_url(url)?;
    let deadline = Instant::now().checked_add(timeout).ok_or(Timeout)?;
    let (tx, rx) = mpsc::channel();
    let url = url.to_owned();
    // Neither system DNS nor the relay's blocking TLS handshake takes a deadline.
    // Keep a cancellation handle to the active socket while waiting for either.
    std::thread::Builder::new()
        .name("fn64-http-get".into())
        .spawn(move || {
            let result = fetch(url, max_bytes, deadline, &tx);
            let _ = tx.send(Progress::Finished(result));
        })?;
    let mut active: Option<TcpStream> = None;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Progress::Finished(result)) => return result,
            Ok(Progress::Connected(socket)) => active = Some(socket),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("HTTP worker stopped").into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(socket) = active {
                    let _ = socket.shutdown(Shutdown::Both);
                }
                return Err(Timeout);
            }
        }
    }
}

fn fetch(
    mut url: String,
    max: usize,
    deadline: Instant,
    progress: &mpsc::Sender<Progress>,
) -> Result<Vec<u8>, HttpGetError> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(Timeout)
    };
    for hop in 0..=MAX_REDIRECTS {
        let endpoint = Endpoint::parse(&url)?;
        // Never let a hosts-file override route plain HTTP off loopback.
        let host = if endpoint.tls {
            endpoint.host
        } else {
            "127.0.0.1"
        };
        let mut connected = Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "no address",
        ));
        for address in (host, endpoint.port).to_socket_addrs()? {
            if address.ip().to_canonical().is_loopback() && !endpoint.loopback() {
                return Err(InvalidUrl);
            }
            connected = TcpStream::connect_timeout(&address, remaining()?);
            if connected.is_ok() {
                break;
            }
        }
        let socket = connected?;
        socket.set_read_timeout(Some(remaining()?))?;
        socket.set_write_timeout(Some(remaining()?))?;
        progress
            .send(Progress::Connected(socket.try_clone()?))
            .map_err(|_| Timeout)?;
        let stream = if endpoint.tls {
            RelayStream::tls(socket, endpoint.host, system_tls_config()?)?
        } else {
            RelayStream::Plain(socket)
        };
        let (reader, mut writer) = stream.split()?;
        write!(
            writer,
            "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            endpoint.target, endpoint.authority
        )?;
        writer.flush()?;
        let mut reader = BufReader::new(reader);
        let headers = Headers::read(&mut reader)?;
        match headers.status {
            200 => return headers.body(&mut reader, max),
            301 | 302 | 303 | 307 | 308 if hop == MAX_REDIRECTS => {
                return Err(HttpGetError::RedirectLimit)
            }
            301 | 302 | 303 | 307 | 308 => {
                url = endpoint.redirect(&headers.location.ok_or(InvalidResponse)?)?;
            }
            status => return Err(HttpGetError::Status(status)),
        }
    }
    unreachable!("the last response cannot redirect")
}

fn line(reader: &mut impl BufRead, limit: usize) -> Result<String, HttpGetError> {
    let mut value = String::new();
    reader.take(limit as u64).read_line(&mut value)?;
    if !value.ends_with("\r\n") {
        return Err(InvalidResponse);
    }
    value.truncate(value.len() - 2);
    Ok(value)
}

#[derive(Default)]
struct Headers {
    status: u16,
    location: Option<String>,
    length: Option<usize>,
    chunked: bool,
}

impl Headers {
    fn read(reader: &mut impl BufRead) -> Result<Self, HttpGetError> {
        let status_line = line(reader, MAX_HEADERS)?;
        let mut budget = MAX_HEADERS - status_line.len() - 2;
        let mut parts = status_line.split_ascii_whitespace();
        if !matches!(parts.next(), Some("HTTP/1.1" | "HTTP/1.0")) {
            return Err(InvalidResponse);
        }
        let status = parts
            .next()
            .ok_or(InvalidResponse)?
            .parse()
            .map_err(|_| InvalidResponse)?;
        let mut headers = Self {
            status,
            ..Self::default()
        };
        loop {
            let field = line(reader, budget)?;
            if field.is_empty() {
                return Ok(headers);
            }
            budget -= field.len() + 2;
            let (name, value) = field.split_once(':').ok_or(InvalidResponse)?;
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "location" => headers.location = Some(value.to_owned()),
                "content-length" if headers.length.is_none() && !headers.chunked => {
                    headers.length = Some(value.parse().map_err(|_| InvalidResponse)?);
                }
                "transfer-encoding"
                    if headers.length.is_none()
                        && !headers.chunked
                        && value.eq_ignore_ascii_case("chunked") =>
                {
                    headers.chunked = true
                }
                "content-length" | "transfer-encoding" => return Err(InvalidResponse),
                _ => {}
            }
        }
    }

    fn body(&self, reader: &mut impl BufRead, max: usize) -> Result<Vec<u8>, HttpGetError> {
        let mut bytes = Vec::new();
        if self.chunked {
            loop {
                let size = line(reader, 128)?;
                let n = usize::from_str_radix(size.split(';').next().unwrap().trim(), 16)
                    .map_err(|_| InvalidResponse)?;
                if n == 0 {
                    // Each request closes its connection. Trailers are never reused.
                    let mut budget = MAX_HEADERS;
                    loop {
                        let trailer = line(reader, budget)?;
                        if trailer.is_empty() {
                            return Ok(bytes);
                        }
                        budget -= trailer.len() + 2;
                    }
                }
                if n > max - bytes.len() {
                    return Err(TooLarge(max));
                }
                let start = bytes.len();
                bytes.resize(start + n, 0);
                reader.read_exact(&mut bytes[start..])?;
                if !line(reader, 2)?.is_empty() {
                    return Err(InvalidResponse);
                }
            }
        }
        if let Some(length) = self.length {
            if length > max {
                return Err(TooLarge(max));
            }
            bytes.resize(length, 0);
            reader.read_exact(&mut bytes)?;
        } else {
            reader
                .take((max as u64).saturating_add(1))
                .read_to_end(&mut bytes)?;
            if bytes.len() > max {
                return Err(TooLarge(max));
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    const WAIT: Duration = Duration::from_secs(3);

    #[test]
    fn urls_are_validated_before_connecting_and_redirects_cannot_downgrade_tls() {
        for bad in [
            "http://example.invalid/a",
            "http://localhost.invalid",
            "http://localhost@host",
            "http://127.0.0.1:0/",
            "https://host/\r\nInjected:1",
            "https://a:b/",
            "https:///",
            "file:///a",
            "https://name@host/a",
            "https://host/#fragment",
        ] {
            assert!(matches!(validate_https_url(bad), Err(InvalidUrl)), "{bad}");
        }
        let origin = Endpoint::parse("https://example.invalid:443/a/b?c").unwrap();
        assert_eq!(
            origin.redirect("https://cdn.invalid/asset?x=1").unwrap(),
            "https://cdn.invalid/asset?x=1"
        );
        assert_eq!(
            origin.redirect("image.png").unwrap(),
            "https://example.invalid:443/a/image.png"
        );
        assert!(origin.redirect("http://localhost/").is_err());
        assert!(origin.redirect("//user@host/").is_err());
    }

    fn parse(mut wire: &[u8]) -> Result<Vec<u8>, HttpGetError> {
        Headers::read(&mut wire)?.body(&mut wire, 3)
    }

    #[test]
    fn body_cap_covers_fixed_chunked_and_close_delimited_responses() {
        let fixed = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n\x89\0\xff";
        assert_eq!(parse(fixed).unwrap(), [137, 0, 255]);
        let chunks = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1;a=1\r\na\r\n2\r\nbc\r\n0\r\n\r\n";
        assert_eq!(parse(chunks).unwrap(), b"abc");
        for large in [
            "Content-Length: 4\r\n\r\n",
            "Transfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n",
            "\r\nabcd",
        ] {
            assert!(matches!(
                parse(format!("HTTP/1.1 200 OK\r\n{large}").as_bytes()),
                Err(TooLarge(3))
            ));
        }
        for bad in [
            "Content-Length: 2\r\nContent-Length: 3\r\n\r\nabc",
            "Transfer-Encoding: chunked\r\nContent-Length: 0\r\n\r\n",
            "Transfer-Encoding: chunked\r\n\r\n1\r\na!!",
            "Content-Length: 3\r\n\r\na",
        ] {
            assert!(parse(format!("HTTP/1.1 200 OK\r\n{bad}").as_bytes()).is_err());
        }
        assert!(parse(&vec![b'a'; MAX_HEADERS + 1]).is_err());
    }

    #[test]
    fn loopback_redirect_limit_and_no_referrer() {
        for redirects in [3, 4] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!(
                "http://localhost:{}/0",
                listener.local_addr().unwrap().port()
            );
            let server = thread::spawn(move || {
                for hop in 0..=3 {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.set_read_timeout(Some(WAIT)).unwrap();
                    let mut reader = BufReader::new(&stream);
                    assert_eq!(
                        line(&mut reader, 256).unwrap(),
                        format!("GET /{hop} HTTP/1.1")
                    );
                    loop {
                        let header = line(&mut reader, 256).unwrap();
                        assert!(!header.to_ascii_lowercase().contains("referer"));
                        if header.is_empty() {
                            break;
                        }
                    }
                    if hop == redirects {
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .unwrap();
                    } else {
                        write!(
                            stream,
                            "HTTP/1.1 302 Found\r\nLocation: /{}\r\n\r\n",
                            hop + 1
                        )
                        .unwrap();
                    }
                }
            });
            let result = https_get_bytes(&url, 2, WAIT);
            if redirects == 3 {
                assert_eq!(result.unwrap(), b"ok");
            } else {
                assert!(matches!(result, Err(HttpGetError::RedirectLimit)));
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn stalled_peer_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let result = https_get_bytes(&url, 2, Duration::from_millis(50));
        assert!(matches!(result, Err(Timeout) | Err(HttpGetError::Io(_))));
    }
}
