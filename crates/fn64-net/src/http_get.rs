//! Binary HTTP/1.1 GETs using the relay's system-root TLS client. One fresh
//! connection per hop, with no cookies, credentials, or referring URL.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use fn64_relay_local::stream::{system_tls_config, RelayStream};

const MAX_HEADERS: usize = 16 * 1024;
const MAX_REDIRECTS: usize = 3;
const STREAM_CHUNK: usize = 64 * 1024;
const PER_ADDRESS_CONNECT_CAP: Duration = Duration::from_secs(10);
const PER_ADDRESS_CONNECT_FLOOR: Duration = Duration::from_millis(250);

/// When DNS returns multiple addresses (e.g., IPv6 + IPv4 where IPv6 is
/// blackholed), divide the remaining deadline across the remaining addresses
/// (capped at `PER_ADDRESS_CONNECT_CAP`) so one unreachable address cannot burn
/// the entire 10 s catalog timeout or 90 s download budget before failover.
fn per_address_connect_timeout(remaining: Duration, addrs_left: usize) -> Duration {
    if addrs_left > 1 {
        let share = remaining / (addrs_left as u32);
        share
            .min(PER_ADDRESS_CONNECT_CAP)
            .max(PER_ADDRESS_CONNECT_FLOOR.min(remaining))
    } else {
        remaining
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HttpGetError {
    #[error("expected an HTTPS URL or a loopback HTTP URL")]
    InvalidUrl,
    #[error("host is not allowed by HTTP policy")]
    DisallowedHost,
    #[error("HTTPS port 443 is required")]
    DisallowedPort,
    #[error("HTTP redirect is not allowed")]
    RedirectDisallowed,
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
    #[error("HTTP request was cancelled")]
    Cancelled,
    #[error(transparent)]
    Io(#[from] io::Error),
}

use HttpGetError::{
    Cancelled, DisallowedHost, DisallowedPort, InvalidResponse, InvalidUrl, RedirectDisallowed,
    Timeout, TooLarge,
};

/// Security policy enforced on the initial request URL and every redirect hop
/// before DNS lookup or socket connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpPolicy<'a> {
    /// Allowed lowercase hostnames for the initial URL and all redirect hops.
    /// Empty permits any valid non-loopback HTTPS host (or loopback HTTP when enabled).
    pub allowed_hosts: &'a [&'a str],
    /// Maximum redirect hops allowed (`0` forbids redirects completely).
    pub max_redirects: usize,
    /// Permit plain `http://127.0.0.1:<port>` or `http://localhost:<port>` (for tests).
    pub allow_loopback_http: bool,
    /// Require standard port `443` on HTTPS endpoints.
    pub require_standard_https_port: bool,
}

impl HttpPolicy<'_> {
    pub const DEFAULT_PUBLIC: Self = Self {
        allowed_hosts: &[],
        max_redirects: MAX_REDIRECTS,
        allow_loopback_http: true,
        require_standard_https_port: false,
    };
}

#[derive(Debug, Clone)]
struct OwnedHttpPolicy {
    allowed_hosts: Vec<String>,
    max_redirects: usize,
    allow_loopback_http: bool,
    require_standard_https_port: bool,
}

impl From<HttpPolicy<'_>> for OwnedHttpPolicy {
    fn from(policy: HttpPolicy<'_>) -> Self {
        Self {
            allowed_hosts: policy
                .allowed_hosts
                .iter()
                .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
                .collect(),
            max_redirects: policy.max_redirects,
            allow_loopback_http: policy.allow_loopback_http,
            require_standard_https_port: policy.require_standard_https_port,
        }
    }
}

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

    fn check_policy(&self, policy: &OwnedHttpPolicy) -> Result<(), HttpGetError> {
        if !self.tls && !(policy.allow_loopback_http && self.loopback()) {
            return Err(InvalidUrl);
        }
        if !policy.allow_loopback_http {
            if self.loopback() || self.host.parse::<std::net::IpAddr>().is_ok() {
                return Err(DisallowedHost);
            }
        }
        if self.tls && policy.require_standard_https_port && self.port != 443 {
            return Err(DisallowedPort);
        }
        if !policy.allowed_hosts.is_empty() {
            let normalized = self.host.trim_end_matches('.');
            let allowed = policy
                .allowed_hosts
                .iter()
                .any(|host| normalized.eq_ignore_ascii_case(host));
            if !allowed {
                return Err(DisallowedHost);
            }
        }
        Ok(())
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

/// Validate a URL against a strict [`HttpPolicy`] before scheduling any I/O.
pub fn validate_url_with_policy(url: &str, policy: HttpPolicy<'_>) -> Result<(), HttpGetError> {
    let endpoint = Endpoint::parse(url)?;
    endpoint.check_policy(&OwnedHttpPolicy::from(policy))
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

enum Progress<T> {
    Connected(TcpStream),
    Finished(Result<T, HttpGetError>),
}

/// Fetch at most `max_bytes` raw body bytes. The deadline includes DNS, TLS,
/// redirects and body reads, even when a peer trickles bytes indefinitely.
pub fn https_get_bytes(
    url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, HttpGetError> {
    https_get_with_policy(
        url,
        max_bytes,
        timeout,
        HttpPolicy::DEFAULT_PUBLIC,
        Arc::new(AtomicBool::new(false)),
    )
}

/// Fetch at most `max_bytes` raw body bytes while enforcing `policy` on the
/// initial URL and every redirect hop, with cooperative cancellation.
pub fn https_get_with_policy(
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
) -> Result<Vec<u8>, HttpGetError> {
    let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&bytes);
    https_get_stream_with_policy(
        url,
        max_bytes,
        timeout,
        policy,
        cancel,
        move |chunk, content_length| {
            let mut buf = sink.lock().unwrap_or_else(|e| e.into_inner());
            if buf.is_empty() {
                if let Some(len) = content_length {
                    buf.reserve(len.min(max_bytes));
                }
            }
            buf.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    let mut guard = bytes.lock().unwrap_or_else(|e| e.into_inner());
    Ok(std::mem::take(&mut *guard))
}

/// Stream an HTTP/1.1 200 response body in bounded chunks (<= 64 KiB) while
/// enforcing `policy`, a hard `max_bytes` ceiling, total `timeout`, and
/// cooperative `cancel` (immediately closing the active socket on cancel or timeout).
/// Returns the total byte count delivered to `on_chunk`.
pub fn https_get_stream_with_policy<F>(
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
    on_chunk: F,
) -> Result<usize, HttpGetError>
where
    F: FnMut(&[u8], Option<usize>) -> io::Result<()> + Send + 'static,
{
    https_get_stream_with_tls_connector(
        url,
        max_bytes,
        timeout,
        policy,
        cancel,
        |socket, host| RelayStream::tls(socket, host, system_tls_config()?),
        on_chunk,
    )
}

fn https_get_stream_with_tls_connector<F, C>(
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    policy: HttpPolicy<'_>,
    cancel: Arc<AtomicBool>,
    connect_tls: C,
    mut on_chunk: F,
) -> Result<usize, HttpGetError>
where
    F: FnMut(&[u8], Option<usize>) -> io::Result<()> + Send + 'static,
    C: Fn(TcpStream, &str) -> io::Result<RelayStream> + Send + 'static,
{
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled);
    }
    let owned_policy = OwnedHttpPolicy::from(policy);
    Endpoint::parse(url)?.check_policy(&owned_policy)?;
    let deadline = Instant::now().checked_add(timeout).ok_or(Timeout)?;
    let (tx, rx) = mpsc::channel();
    let url = url.to_owned();
    let worker_cancel = Arc::clone(&cancel);
    // Neither system DNS nor the relay's blocking TLS handshake takes a deadline.
    // Keep a cancellation handle to the active socket while waiting for either.
    std::thread::Builder::new()
        .name("fn64-http-get".into())
        .spawn(move || {
            let result = fetch_stream(
                url,
                max_bytes,
                deadline,
                &owned_policy,
                &worker_cancel,
                &tx,
                &connect_tls,
                &mut on_chunk,
            );
            let _ = tx.send(Progress::Finished(result));
        })?;
    let mut active: Option<TcpStream> = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            if let Some(socket) = active {
                let _ = socket.shutdown(Shutdown::Both);
            }
            return Err(Cancelled);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            if let Some(socket) = active {
                let _ = socket.shutdown(Shutdown::Both);
            }
            return Err(Timeout);
        };
        let poll_slice = remaining.min(Duration::from_millis(20));
        match rx.recv_timeout(poll_slice) {
            Ok(Progress::Finished(result)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                return result;
            }
            Ok(Progress::Connected(socket)) => active = Some(socket),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                return Err(io::Error::other("HTTP worker stopped").into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_stream(
    mut url: String,
    max: usize,
    deadline: Instant,
    policy: &OwnedHttpPolicy,
    cancel: &AtomicBool,
    progress: &mpsc::Sender<Progress<usize>>,
    connect_tls: &(impl Fn(TcpStream, &str) -> io::Result<RelayStream> + ?Sized),
    on_chunk: &mut (impl FnMut(&[u8], Option<usize>) -> io::Result<()> + ?Sized),
) -> Result<usize, HttpGetError> {
    let remaining = || {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled);
        }
        deadline
            .checked_duration_since(Instant::now())
            .ok_or(Timeout)
    };
    for hop in 0..=policy.max_redirects {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled);
        }
        let endpoint = Endpoint::parse(&url)?;
        endpoint.check_policy(policy)?;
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
        let addrs: Vec<_> = (host, endpoint.port).to_socket_addrs()?.collect();
        let total_addrs = addrs.len();
        for (idx, address) in addrs.into_iter().enumerate() {
            if address.ip().to_canonical().is_loopback() && !endpoint.loopback() {
                return Err(InvalidUrl);
            }
            let addrs_left = total_addrs - idx;
            let connect_budget = per_address_connect_timeout(remaining()?, addrs_left);
            connected = TcpStream::connect_timeout(&address, connect_budget);
            if connected.is_ok() {
                break;
            }
        }
        let socket = connected.map_err(|err| {
            if cancel.load(Ordering::Relaxed) {
                Cancelled
            } else {
                HttpGetError::Io(err)
            }
        })?;
        socket.set_read_timeout(Some(remaining()?))?;
        socket.set_write_timeout(Some(remaining()?))?;
        progress
            .send(Progress::Connected(socket.try_clone()?))
            .map_err(|_| {
                if cancel.load(Ordering::Relaxed) {
                    Cancelled
                } else {
                    Timeout
                }
            })?;
        let stream = if endpoint.tls {
            connect_tls(socket, endpoint.host)?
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
        let headers = Headers::read(&mut reader).map_err(|err| {
            if cancel.load(Ordering::Relaxed) {
                Cancelled
            } else {
                err
            }
        })?;
        match headers.status {
            200 => {
                return headers.stream_body(&mut reader, max, cancel, on_chunk);
            }
            301 | 302 | 303 | 307 | 308 if policy.max_redirects == 0 => {
                return Err(RedirectDisallowed);
            }
            301 | 302 | 303 | 307 | 308 if hop == policy.max_redirects => {
                return Err(HttpGetError::RedirectLimit);
            }
            301 | 302 | 303 | 307 | 308 => {
                let next_url = endpoint.redirect(&headers.location.ok_or(InvalidResponse)?)?;
                Endpoint::parse(&next_url)?.check_policy(policy)?;
                url = next_url;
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

    #[cfg(test)]
    fn body(&self, reader: &mut impl BufRead, max: usize) -> Result<Vec<u8>, HttpGetError> {
        let mut bytes = Vec::new();
        let cancel = AtomicBool::new(false);
        self.stream_body(reader, max, &cancel, &mut |chunk, _| {
            bytes.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(bytes)
    }

    fn stream_body(
        &self,
        reader: &mut impl BufRead,
        max: usize,
        cancel: &AtomicBool,
        on_chunk: &mut (impl FnMut(&[u8], Option<usize>) -> io::Result<()> + ?Sized),
    ) -> Result<usize, HttpGetError> {
        let mut total = 0usize;
        let mut buf = vec![0u8; STREAM_CHUNK];
        let map_io = |err: io::Error| {
            if cancel.load(Ordering::Relaxed) {
                Cancelled
            } else {
                HttpGetError::Io(err)
            }
        };
        if self.chunked {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                let size = line(reader, 128).map_err(|err| {
                    if cancel.load(Ordering::Relaxed) {
                        Cancelled
                    } else {
                        err
                    }
                })?;
                let mut chunk_rem =
                    usize::from_str_radix(size.split(';').next().unwrap().trim(), 16)
                        .map_err(|_| InvalidResponse)?;
                if chunk_rem == 0 {
                    // Each request closes its connection. Trailers are never reused.
                    let mut budget = MAX_HEADERS;
                    loop {
                        let trailer = line(reader, budget)?;
                        if trailer.is_empty() {
                            return Ok(total);
                        }
                        budget -= trailer.len() + 2;
                    }
                }
                if chunk_rem > max - total {
                    return Err(TooLarge(max));
                }
                while chunk_rem > 0 {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(Cancelled);
                    }
                    let want = chunk_rem.min(buf.len());
                    let read = reader.read(&mut buf[..want]).map_err(map_io)?;
                    if read == 0 {
                        return Err(InvalidResponse);
                    }
                    on_chunk(&buf[..read], None)?;
                    total += read;
                    chunk_rem -= read;
                }
                if !line(reader, 2)?.is_empty() {
                    return Err(InvalidResponse);
                }
            }
        }
        if let Some(length) = self.length {
            if length > max {
                return Err(TooLarge(max));
            }
            let mut rem = length;
            while rem > 0 {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                let want = rem.min(buf.len());
                let read = reader.read(&mut buf[..want]).map_err(map_io)?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated HTTP response body",
                    )
                    .into());
                }
                on_chunk(&buf[..read], Some(length))?;
                total += read;
                rem -= read;
            }
        } else {
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled);
                }
                let read = reader.read(&mut buf).map_err(map_io)?;
                if read == 0 {
                    break;
                }
                if read > max - total {
                    return Err(TooLarge(max));
                }
                on_chunk(&buf[..read], None)?;
                total += read;
            }
        }
        Ok(total)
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

    #[test]
    fn policy_enforces_https_only_standard_port_and_host_allowlist() {
        let strict = HttpPolicy {
            allowed_hosts: &["fn64.app", "github.com", "release-assets.githubusercontent.com"],
            max_redirects: 0,
            allow_loopback_http: false,
            require_standard_https_port: true,
        };
        assert!(validate_url_with_policy("https://fn64.app/homebrew/index.json", strict).is_ok());
        assert!(validate_url_with_policy("https://FN64.APP:443/homebrew/index.json", strict).is_ok());
        assert!(matches!(
            validate_url_with_policy("http://fn64.app/homebrew/index.json", strict),
            Err(InvalidUrl)
        ));
        assert!(matches!(
            validate_url_with_policy("http://127.0.0.1:8080/index.json", strict),
            Err(InvalidUrl)
        ));
        assert!(matches!(
            validate_url_with_policy("https://127.0.0.1/index.json", strict),
            Err(DisallowedHost)
        ));
        assert!(matches!(
            validate_url_with_policy("https://198.51.100.1/index.json", strict),
            Err(DisallowedHost)
        ));
        assert!(matches!(
            validate_url_with_policy("https://evil.example/index.json", strict),
            Err(DisallowedHost)
        ));
        assert!(matches!(
            validate_url_with_policy("https://fn64.app:8443/homebrew/index.json", strict),
            Err(DisallowedPort)
        ));
    }

    #[test]
    fn policy_blocks_disallowed_redirects_and_zero_redirect_hops() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            for target in [
                "https://evil.example/payload.z64".to_owned(),
                format!("http://127.0.0.1:{port}/next"),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                let mut reader = BufReader::new(&stream);
                while !line(&mut reader, 256).unwrap().is_empty() {}
                write!(
                    stream,
                    "HTTP/1.1 302 Found\r\nLocation: {target}\r\n\r\n"
                )
                .unwrap();
            }
        });

        let allow_local = HttpPolicy {
            allowed_hosts: &["127.0.0.1"],
            max_redirects: 3,
            allow_loopback_http: true,
            require_standard_https_port: false,
        };
        let err = https_get_with_policy(
            &format!("http://127.0.0.1:{port}/start"),
            1024,
            WAIT,
            allow_local,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(matches!(err, DisallowedHost), "expected DisallowedHost, got {err:?}");

        let no_redirects = HttpPolicy {
            allowed_hosts: &["127.0.0.1"],
            max_redirects: 0,
            allow_loopback_http: true,
            require_standard_https_port: false,
        };
        let err = https_get_with_policy(
            &format!("http://127.0.0.1:{port}/start"),
            1024,
            WAIT,
            no_redirects,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert!(
            matches!(err, RedirectDisallowed),
            "expected RedirectDisallowed, got {err:?}"
        );
        server.join().unwrap();
    }

    #[test]
    fn streaming_download_can_be_cancelled_mid_transfer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sent_first_tx, sent_first_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut reader = BufReader::new(&stream);
            while !line(&mut reader, 256).unwrap().is_empty() {}
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n");
            let _ = stream.write_all(&[0xAB; 64]);
            let _ = stream.flush();
            let _ = sent_first_tx.send(());
            let _ = release_rx.recv_timeout(WAIT);
        });

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_on_chunk = Arc::clone(&cancel);
        let policy = HttpPolicy {
            allowed_hosts: &["127.0.0.1"],
            max_redirects: 0,
            allow_loopback_http: true,
            require_standard_https_port: false,
        };
        let mut chunks = 0usize;
        let result = https_get_stream_with_policy(
            &format!("http://127.0.0.1:{port}/rom.z64"),
            2048,
            WAIT,
            policy,
            cancel,
            move |_chunk, _total| {
                chunks += 1;
                if chunks == 1 {
                    let _ = sent_first_rx.recv_timeout(WAIT);
                    cancel_on_chunk.store(true, Ordering::Relaxed);
                }
                Ok(())
            },
        );
        let _ = release_tx.send(());
        server.join().unwrap();
        assert!(
            matches!(result, Err(Cancelled)),
            "expected Cancelled, got {result:?}"
        );
    }

    #[test]
    fn multi_address_connect_timeout_bounds_failover_budget() {
        assert_eq!(
            per_address_connect_timeout(Duration::from_secs(90), 1),
            Duration::from_secs(90)
        );
        assert_eq!(
            per_address_connect_timeout(Duration::from_secs(90), 2),
            PER_ADDRESS_CONNECT_CAP
        );
        // Catalog 10s budget with IPv6 + IPv4 must leave time for the second address.
        assert_eq!(
            per_address_connect_timeout(Duration::from_secs(10), 2),
            Duration::from_secs(5)
        );
        assert_eq!(
            per_address_connect_timeout(Duration::from_secs(10), 1),
            Duration::from_secs(10)
        );
        assert_eq!(
            per_address_connect_timeout(Duration::from_secs(3), 2),
            Duration::from_millis(1500)
        );
    }

    fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(body.len() + 5);
        out.push(tag);
        let len = body.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len <= 0xFF {
            out.push(0x81);
            out.push(len as u8);
        } else {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push((len & 0xFF) as u8);
        }
        out.extend_from_slice(body);
        out
    }

    fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for part in parts {
            body.extend_from_slice(part);
        }
        der_tlv(0x30, &body)
    }

    fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(bytes.len() + 1);
        body.push(0);
        body.extend_from_slice(bytes);
        der_tlv(0x03, &body)
    }

    /// Generate a fresh self-signed Ed25519 X.509 v3 certificate for `localhost`
    /// using `aws-lc-rs` so loopback HTTPS tests need no extra dependencies.
    fn generate_localhost_test_cert() -> (Vec<u8>, Vec<u8>) {
        use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&aws_lc_rs::rand::SystemRandom::new()).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();

        // OID 1.3.101.112 (id-Ed25519)
        let alg_id = der_seq(&[der_tlv(0x06, &[0x2B, 0x65, 0x70])]);
        // CN=localhost
        let cn_attr = der_seq(&[
            der_tlv(0x06, &[0x55, 0x04, 0x03]),
            der_tlv(0x0C, b"localhost"),
        ]);
        let name = der_seq(&[der_tlv(0x31, &cn_attr)]);
        let validity = der_seq(&[
            der_tlv(0x17, b"200101000000Z"),
            der_tlv(0x18, b"20991231235959Z"),
        ]);
        let spki = der_seq(&[alg_id.clone(), der_bit_string(key_pair.public_key().as_ref())]);
        // SubjectAltName: DNS:localhost (end-entity self-signed cert; omitting
        // BasicConstraints cA=TRUE satisfies rustls-webpki's CaUsedAsEndEntity check).
        let san_ext = der_seq(&[
            der_tlv(0x06, &[0x55, 0x1D, 0x11]),
            der_tlv(0x04, &der_seq(&[der_tlv(0x82, b"localhost")])),
        ]);
        let extensions = der_tlv(0xA3, &der_seq(&[san_ext]));
        let tbs = der_seq(&[
            der_tlv(0xA0, &der_tlv(0x02, &[0x02])), // v3
            der_tlv(0x02, &[0x01]),                 // serial 1
            alg_id.clone(),
            name.clone(),
            validity,
            name,
            spki,
            extensions,
        ]);
        let sig = key_pair.sign(&tbs);
        let cert_der = der_seq(&[tbs, alg_id, der_bit_string(sig.as_ref())]);
        (cert_der, pkcs8.as_ref().to_vec())
    }

    #[test]
    fn https_stream_over_loopback_tls_handles_over_2_mib_with_16kib_records() {
        use fn64_relay_local::stream::{tls_config_from_der_root, TlsServerStream};

        let (cert_der, key_der) = generate_localhost_test_cert();
        let client_cfg = tls_config_from_der_root(&cert_der).unwrap();

        let mut payload = Vec::with_capacity(2 * 1024 * 1024 + 7_777);
        let mut state: u32 = 0xCAFE_BABE;
        for _ in 0..payload.capacity() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            payload.push((state >> 24) as u8);
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server_payload = payload.clone();
        let server = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let _ = sock.set_nodelay(true);
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut tls = TlsServerStream::accept(sock, cert_der, key_der).unwrap();
            // Read the HTTP/1.1 request line and headers.
            let mut req_buf = Vec::new();
            let mut byte = [0u8; 1];
            while !req_buf.ends_with(b"\r\n\r\n") {
                tls.read_exact(&mut byte).unwrap();
                req_buf.push(byte[0]);
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_payload.len()
            );
            tls.write_all(header.as_bytes()).unwrap();
            tls.flush().unwrap();

            // Write max-size 16 KiB TLS records interleaved with smaller records
            // to reproduce the exact received_plaintext boundary condition.
            let record_plan: &[usize] = &[16_384, 512, 16_384, 1_369, 16_384, 16_384];
            let mut offset = 0usize;
            let mut step = 0usize;
            while offset < server_payload.len() {
                let take =
                    record_plan[step % record_plan.len()].min(server_payload.len() - offset);
                tls.write_all(&server_payload[offset..offset + take])
                    .unwrap();
                tls.flush().unwrap();
                offset += take;
                step += 1;
            }
            tls.send_close_notify().unwrap();
        });

        let policy = HttpPolicy {
            allowed_hosts: &["localhost"],
            max_redirects: 0,
            allow_loopback_http: true,
            require_standard_https_port: false,
        };
        let received = Arc::new(std::sync::Mutex::new(Vec::with_capacity(payload.len())));
        let sink = Arc::clone(&received);
        let total = https_get_stream_with_tls_connector(
            &format!("https://localhost:{port}/driving-strikers.z64"),
            payload.len() + 1024,
            Duration::from_secs(15),
            policy,
            Arc::new(AtomicBool::new(false)),
            move |socket, host| RelayStream::tls(socket, host, Arc::clone(&client_cfg)),
            move |chunk, _| {
                sink.lock().unwrap().extend_from_slice(chunk);
                Ok(())
            },
        )
        .unwrap();

        server.join().unwrap();
        let received = received.lock().unwrap();
        assert_eq!(total, payload.len());
        assert_eq!(received.as_slice(), payload.as_slice());
    }
}
