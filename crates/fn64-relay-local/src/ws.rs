//! Minimal, strict RFC 6455 WebSocket handshake and binary frame codec.
//!
//! Keeps `fn64-relay-local` and `fn64-shell` free of heavy async runtimes while
//! speaking standard WebSocket binary frames wire-compatible with
//! `infra/fn64-relay` (Cloudflare Workers + Durable Objects).

use std::io::{self, Read, Write};
use std::net::TcpStream;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub const OPCODE_BINARY: u8 = 0x2;
pub const OPCODE_CLOSE: u8 = 0x8;
pub const OPCODE_PING: u8 = 0x9;
pub const OPCODE_PONG: u8 = 0xA;

#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("WebSocket I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP upgrade failed (status {status}): {body}")]
    HttpRejected { status: u16, body: String },
    #[error("malformed WebSocket handshake: {0}")]
    Handshake(String),
    #[error("WebSocket frame payload {len} exceeds cap {max}")]
    PayloadTooLarge { len: usize, max: usize },
    #[error("fragmented or extended WebSocket frame")]
    Fragmented,
    #[error("unsupported WebSocket opcode 0x{0:02x}")]
    UnsupportedOpcode(u8),
    #[error("WebSocket connection closed (code {0})")]
    Closed(u16),
}

/// Compute `Sec-WebSocket-Accept` per RFC 6455 §1.3: `base64(SHA1(key + WS_GUID))`.
pub fn websocket_accept_key(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + WS_GUID.len());
    input.push_str(client_key.trim());
    input.push_str(WS_GUID);
    let digest = sha1(input.as_bytes());
    base64_encode(&digest)
}

/// Client-side RFC 6455 HTTP Upgrade handshake. `secret` travels in a header
/// so it stays out of URL logs.
pub fn client_handshake(
    reader: &mut impl Read,
    writer: &mut impl Write,
    host_header: &str,
    path_and_query: &str,
    secret: Option<&str>,
    pow: Option<&str>,
    nonce: [u8; 16],
) -> Result<(), WsError> {
    client_handshake_with_client_id(
        reader,
        writer,
        host_header,
        path_and_query,
        secret,
        pow,
        None,
        nonce,
    )
}

/// Client-side RFC 6455 HTTP Upgrade handshake with optional `X-Fn64-Client-Id`.
#[allow(clippy::too_many_arguments)]
pub fn client_handshake_with_client_id(
    reader: &mut impl Read,
    writer: &mut impl Write,
    host_header: &str,
    path_and_query: &str,
    secret: Option<&str>,
    pow: Option<&str>,
    client_id: Option<&str>,
    nonce: [u8; 16],
) -> Result<(), WsError> {
    let key_b64 = base64_encode(&nonce);
    let expected_accept = websocket_accept_key(&key_b64);

    let authorization = secret.map_or_else(String::new, |secret| {
        format!("Authorization: Bearer {secret}\r\n")
    });
    let pow_header = pow.map_or_else(String::new, |token| format!("X-Fn64-Pow: {token}\r\n"));
    let client_id_header = client_id
        .filter(|id| !id.is_empty())
        .map_or_else(String::new, |id| format!("X-Fn64-Client-Id: {id}\r\n"));
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key_b64}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         {authorization}{pow_header}{client_id_header}\r\n"
    );
    writer.write_all(req.as_bytes())?;
    writer.flush()?;

    let headers_raw = read_http_headers(reader)?;
    let headers_str = String::from_utf8_lossy(&headers_raw);
    let mut lines = headers_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| WsError::Handshake("empty HTTP response".to_owned()))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| WsError::Handshake(format!("invalid status line `{status_line}`")))?;

    if status_code != 101 {
        let mut content_length: Option<usize> = None;
        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("content-length") {
                    content_length = val.trim().parse().ok();
                }
            }
        }
        let body = if let Some(len) = content_length.filter(|&len| len > 0 && len <= 4096) {
            let mut buf = vec![0u8; len];
            if reader.read_exact(&mut buf).is_ok() {
                format!("{headers_str}{}", String::from_utf8_lossy(&buf))
            } else {
                headers_str.into_owned()
            }
        } else {
            headers_str.into_owned()
        };
        return Err(WsError::HttpRejected {
            status: status_code,
            body,
        });
    }

    let mut accept_ok = false;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && val.trim() == expected_accept
            {
                accept_ok = true;
            }
        }
    }
    if !accept_ok {
        return Err(WsError::Handshake(
            "missing or mismatched Sec-WebSocket-Accept header".to_owned(),
        ));
    }
    Ok(())
}

/// Maximum HTTP response body accepted by `client_http_request` (128 KiB).
pub const MAX_HTTP_RESPONSE_BYTES: usize = 131_072;

/// Perform a bounded plain HTTP/1.1 `GET` request (e.g. `GET /challenge`),
/// supporting both `Content-Length` and `Transfer-Encoding: chunked` replies.
pub fn client_http_get(
    reader: &mut impl Read,
    writer: &mut impl Write,
    host_header: &str,
    path_and_query: &str,
) -> Result<(u16, String), WsError> {
    client_http_request(
        reader,
        writer,
        "GET",
        host_header,
        path_and_query,
        None,
        None,
        8192,
    )
}

/// Perform a bounded HTTP/1.1 request (`GET`, `PUT`, `DELETE`) with optional
/// `Authorization: Bearer <secret>` and JSON body, supporting both
/// `Content-Length` and `Transfer-Encoding: chunked` responses.
#[allow(clippy::too_many_arguments)]
pub fn client_http_request(
    reader: &mut impl Read,
    writer: &mut impl Write,
    method: &str,
    host_header: &str,
    path_and_query: &str,
    bearer_secret: Option<&str>,
    json_body: Option<&[u8]>,
    max_response_bytes: usize,
) -> Result<(u16, String), WsError> {
    let authorization = bearer_secret
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |s| format!("Authorization: Bearer {s}\r\n"));
    let body_headers = match json_body {
        Some(body) => format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ),
        None => String::new(),
    };
    let req = format!(
        "{method} {path_and_query} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Accept: application/json\r\n\
         {authorization}{body_headers}\
         Connection: close\r\n\r\n"
    );
    writer.write_all(req.as_bytes())?;
    if let Some(body) = json_body {
        writer.write_all(body)?;
    }
    writer.flush()?;

    let headers_raw = read_http_headers(reader)?;
    let headers_str = String::from_utf8_lossy(&headers_raw);
    let mut lines = headers_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| WsError::Handshake("empty HTTP response".to_owned()))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| WsError::Handshake(format!("invalid status line `{status_line}`")))?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim();
            let val = val.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let body_bytes = if chunked {
        read_chunked_body(reader, max_response_bytes)?
    } else if let Some(len) = content_length {
        if len > max_response_bytes {
            return Err(WsError::PayloadTooLarge {
                len,
                max: max_response_bytes,
            });
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n > max_response_bytes {
                        return Err(WsError::PayloadTooLarge {
                            len: buf.len() + n,
                            max: max_response_bytes,
                        });
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(WsError::Io(e)),
            }
        }
        buf
    };
    let body = String::from_utf8(body_bytes)
        .map_err(|_| WsError::Handshake("HTTP body is not valid UTF-8".to_owned()))?;
    Ok((status_code, body))
}

fn read_crlf_line(reader: &mut impl Read, max_len: usize) -> Result<String, WsError> {
    let mut buf = Vec::with_capacity(32);
    let mut byte = [0u8; 1];
    while buf.len() < max_len {
        let n = reader.read(&mut byte)?;
        if n == 0 {
            return Err(WsError::Handshake("EOF inside chunked HTTP body".to_owned()));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n") {
            buf.truncate(buf.len() - 2);
            return String::from_utf8(buf)
                .map_err(|_| WsError::Handshake("non-UTF8 chunk header".to_owned()));
        }
    }
    Err(WsError::Handshake("chunk header line too long".to_owned()))
}

fn read_chunked_body(reader: &mut impl Read, max_bytes: usize) -> Result<Vec<u8>, WsError> {
    let mut out = Vec::new();
    loop {
        let size_line = read_crlf_line(reader, 128)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| WsError::Handshake(format!("invalid chunk size `{size_hex}`")))?;
        if size == 0 {
            break;
        }
        if out.len() + size > max_bytes {
            return Err(WsError::PayloadTooLarge {
                len: out.len() + size,
                max: max_bytes,
            });
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(WsError::Handshake("missing CRLF after HTTP chunk".to_owned()));
        }
    }
    Ok(out)
}

/// Parsed incoming HTTP Upgrade request on the server side.
#[derive(Debug, Clone)]
pub struct ServerUpgradeRequest {
    pub path_and_query: String,
    pub client_key: String,
    /// Last `X-Forwarded-For` entry: the one the nearest proxy appended.
    pub forwarded_for: Option<String>,
    /// `Authorization: Bearer` value.
    pub secret: Option<String>,
    /// `X-Fn64-Pow` value (`<challenge>:<nonce>`).
    pub pow: Option<String>,
    /// Optional `X-Fn64-Client-Id` room-scoped client identity token.
    pub client_id: Option<String>,
}

/// Incoming HTTP request on the relay server socket: plain HTTP endpoints
/// (`/health`, `/challenge`, `/lobby`) or a WebSocket upgrade request.
#[derive(Debug, Clone)]
pub enum IncomingServerRequest {
    Health,
    Challenge {
        forwarded_for: Option<String>,
    },
    LobbyList {
        query: String,
        forwarded_for: Option<String>,
    },
    LobbyUpsert {
        code: String,
        secret: Option<String>,
        forwarded_for: Option<String>,
        body: Vec<u8>,
    },
    LobbyDelete {
        code: String,
        secret: Option<String>,
        forwarded_for: Option<String>,
    },
    MethodNotAllowed,
    PayloadTooLarge,
    Upgrade(ServerUpgradeRequest),
}

/// Read and parse an incoming HTTP request (`/health`, `/challenge`, `/lobby`,
/// or WebSocket Upgrade).
pub fn read_server_request(stream: &mut TcpStream) -> Result<IncomingServerRequest, WsError> {
    let raw = read_http_headers(stream)?;
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| WsError::Handshake("empty HTTP request".to_owned()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path_and_query = parts
        .next()
        .ok_or_else(|| WsError::Handshake("missing request path".to_owned()))?
        .to_owned();
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query.as_str(), ""));

    let mut upgrade_ws = false;
    let mut client_key = None;
    let mut forwarded_for = None;
    let mut secret = None;
    let mut pow = None;
    let mut client_id = None;
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim();
            let val = val.trim();
            if key.eq_ignore_ascii_case("upgrade") && val.eq_ignore_ascii_case("websocket") {
                upgrade_ws = true;
            } else if key.eq_ignore_ascii_case("sec-websocket-key") {
                client_key = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("x-forwarded-for") {
                forwarded_for = Some(val.rsplit(',').next().unwrap_or(val).trim().to_owned());
            } else if key.eq_ignore_ascii_case("authorization") {
                secret = val.strip_prefix("Bearer ").map(|value| value.trim().to_owned());
            } else if key.eq_ignore_ascii_case("x-fn64-pow") {
                pow = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("x-fn64-client-id") {
                client_id = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("content-length") {
                content_length = val
                    .parse::<usize>()
                    .map_err(|_| WsError::Handshake("invalid Content-Length".to_owned()))?;
            }
        }
    }

    if path == "/health" {
        return Ok(IncomingServerRequest::Health);
    }
    if path == "/challenge" {
        if method != "GET" {
            return Ok(IncomingServerRequest::MethodNotAllowed);
        }
        return Ok(IncomingServerRequest::Challenge { forwarded_for });
    }
    if path == "/lobby" {
        if method != "GET" {
            return Ok(IncomingServerRequest::MethodNotAllowed);
        }
        return Ok(IncomingServerRequest::LobbyList {
            query: query.to_owned(),
            forwarded_for,
        });
    }
    if let Some(raw_code) = path.strip_prefix("/lobby/").filter(|c| !c.contains('/')) {
        return match method {
            "PUT" => {
                if content_length > crate::lobby::MAX_LOBBY_BODY_BYTES {
                    return Ok(IncomingServerRequest::PayloadTooLarge);
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    stream.read_exact(&mut body)?;
                }
                Ok(IncomingServerRequest::LobbyUpsert {
                    code: raw_code.to_owned(),
                    secret,
                    forwarded_for,
                    body,
                })
            }
            "DELETE" => Ok(IncomingServerRequest::LobbyDelete {
                code: raw_code.to_owned(),
                secret,
                forwarded_for,
            }),
            _ => Ok(IncomingServerRequest::MethodNotAllowed),
        };
    }

    if method != "GET" {
        return Err(WsError::Handshake(format!("unsupported method `{method}`")));
    }
    if !upgrade_ws {
        return Err(WsError::Handshake("missing Upgrade: websocket".to_owned()));
    }
    let client_key =
        client_key.ok_or_else(|| WsError::Handshake("missing Sec-WebSocket-Key".to_owned()))?;
    Ok(IncomingServerRequest::Upgrade(ServerUpgradeRequest {
        path_and_query,
        client_key,
        forwarded_for,
        secret,
        pow,
        client_id,
    }))
}

/// Read and parse an incoming HTTP Upgrade request from a client TCP stream.
pub fn read_server_upgrade(stream: &mut TcpStream) -> Result<ServerUpgradeRequest, WsError> {
    match read_server_request(stream)? {
        IncomingServerRequest::Upgrade(req) => Ok(req),
        _ => Err(WsError::Handshake("expected WebSocket upgrade".to_owned())),
    }
}

pub fn write_server_upgrade_accept(
    stream: &mut TcpStream,
    client_key: &str,
) -> Result<(), WsError> {
    let accept = websocket_accept_key(client_key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()?;
    Ok(())
}

pub fn write_http_error(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    write_http_error_with_header(stream, status, reason, body, None);
}

pub fn write_http_error_with_header(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
    extra_header: Option<(&str, &str)>,
) {
    let extra = extra_header.map_or_else(String::new, |(k, v)| format!("{k}: {v}\r\n"));
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/plain\r\n\
         Content-Length: {}\r\n\
         {extra}\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

pub fn write_http_json(stream: &mut TcpStream, status: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Write a single unfragmented WebSocket frame (`masked = true` for client->server per RFC 6455).
pub fn write_ws_frame(
    writer: &mut impl Write,
    opcode: u8,
    payload: &[u8],
    mask_key: Option<[u8; 4]>,
) -> io::Result<()> {
    let mut header = Vec::with_capacity(14);
    header.push(0x80 | (opcode & 0x0F));
    let mask_bit = if mask_key.is_some() { 0x80 } else { 0x00 };
    let len = payload.len();
    if len <= 125 {
        header.push(mask_bit | (len as u8));
    } else if len <= u16::MAX as usize {
        header.push(mask_bit | 126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(mask_bit | 127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }
    if let Some(mask) = mask_key {
        header.extend_from_slice(&mask);
        writer.write_all(&header)?;
        let mut masked = Vec::with_capacity(len);
        for (i, &b) in payload.iter().enumerate() {
            masked.push(b ^ mask[i & 3]);
        }
        writer.write_all(&masked)?;
    } else {
        writer.write_all(&header)?;
        writer.write_all(payload)?;
    }
    writer.flush()
}

/// Reassembles frames from a stream whose reads may time out partway through
/// one: the bytes already read stay buffered for the next call.
pub struct WsFrameReader<R> {
    inner: R,
    buffer: Vec<u8>,
    max_payload_bytes: usize,
}

impl<R: Read> WsFrameReader<R> {
    pub fn new(inner: R, max_payload_bytes: usize) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            max_payload_bytes,
        }
    }

    pub fn next_frame(&mut self) -> Result<(u8, Vec<u8>), WsError> {
        loop {
            if let Some(frame) = self.take_buffered()? {
                return Ok(frame);
            }
            let mut chunk = [0; 8192];
            let size = self.inner.read(&mut chunk)?;
            if size == 0 {
                return Err(WsError::Io(io::ErrorKind::UnexpectedEof.into()));
            }
            self.buffer.extend_from_slice(&chunk[..size]);
        }
    }

    fn take_buffered(&mut self) -> Result<Option<(u8, Vec<u8>)>, WsError> {
        let mut rest = self.buffer.as_slice();
        let Some([head, length]) = take(&mut rest) else {
            return Ok(None);
        };
        if head & 0xF0 != 0x80 {
            return Err(WsError::Fragmented);
        }
        let length: u64 = match length & 0x7F {
            126 => match take(&mut rest) {
                Some(bytes) => u16::from_be_bytes(bytes).into(),
                None => return Ok(None),
            },
            127 => match take(&mut rest) {
                Some(bytes) => u64::from_be_bytes(bytes),
                None => return Ok(None),
            },
            short => short.into(),
        };
        let len = usize::try_from(length).unwrap_or(usize::MAX);
        if len > self.max_payload_bytes {
            return Err(WsError::PayloadTooLarge {
                len,
                max: self.max_payload_bytes,
            });
        }
        let mask: [u8; 4] = if self.buffer[1] & 0x80 == 0 {
            [0; 4]
        } else {
            match take(&mut rest) {
                Some(mask) => mask,
                None => return Ok(None),
            }
        };
        let Some(body) = rest.get(..len) else {
            return Ok(None);
        };
        let payload = body
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index & 3])
            .collect();
        let used = self.buffer.len() - rest.len() + len;
        self.buffer.drain(..used);
        Ok(Some((head & 0x0F, payload)))
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk()?;
    *bytes = rest;
    Some(*head)
}

fn read_http_headers(stream: &mut impl Read) -> Result<Vec<u8>, WsError> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while buf.len() < 8192 {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(WsError::Handshake(
                "EOF before end of HTTP headers".to_owned(),
            ));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(buf);
        }
    }
    Err(WsError::Handshake("HTTP headers exceed 8 KiB cap".to_owned()))
}

// RFC 3174 SHA-1 used exclusively for RFC 6455 Sec-WebSocket-Accept derivation.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_accept_key_matches_spec_vector() {
        // RFC 6455 Section 1.3 canonical test vector.
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    /// Hands out one byte per read, with a timeout between every two.
    struct Trickle(Vec<u8>, bool);

    impl Read for Trickle {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if self.0.is_empty() {
                return Ok(0);
            }
            out[0] = self.0.remove(0);
            Ok(1)
        }
    }

    #[test]
    fn frames_survive_read_timeouts_at_every_byte() {
        let sent: Vec<Vec<u8>> = [0, 5, 125, 126, 300, 66_000]
            .map(|len| (0..len).map(|n| n as u8).collect())
            .into();
        let mut bytes = Vec::new();
        for (index, payload) in sent.iter().enumerate() {
            let mask = (index % 2 == 0).then_some([9, 8, 7, 6]);
            write_ws_frame(&mut bytes, OPCODE_BINARY, payload, mask).unwrap();
        }
        let mut reader = WsFrameReader::new(Trickle(bytes, false), 70_000);
        let mut received = Vec::new();
        while received.len() < sent.len() {
            match reader.next_frame() {
                Ok((opcode, payload)) => {
                    assert_eq!(opcode, OPCODE_BINARY);
                    received.push(payload);
                }
                Err(WsError::Io(error)) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
                Err(error) => panic!("{error}"),
            }
        }
        assert_eq!(received, sent);
    }

    #[test]
    fn oversized_and_fragmented_frames_are_refused_from_the_header() {
        let mut huge = Vec::new();
        write_ws_frame(&mut huge, OPCODE_BINARY, &[0; 2000], None).unwrap();
        huge.truncate(4);
        let mut reader = WsFrameReader::new(&huge[..], 1024);
        assert!(matches!(
            reader.next_frame(),
            Err(WsError::PayloadTooLarge { len: 2000, max: 1024 })
        ));
        let mut reader = WsFrameReader::new(&[0x02, 0x00][..], 1024);
        assert!(matches!(reader.next_frame(), Err(WsError::Fragmented)));
    }

    #[test]
    fn client_http_get_parses_content_length_and_chunked_bodies() {
        let fixed = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n{\"bits\":0}";
        let mut sink = Vec::new();
        let (status, body) =
            client_http_get(&mut &fixed[..], &mut sink, "127.0.0.1", "/challenge").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"bits\":0}");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"bit\r\n5\r\ns\":16\r\n1\r\n}\r\n0\r\n\r\n";
        let mut sink = Vec::new();
        let (status, body) =
            client_http_get(&mut &chunked[..], &mut sink, "127.0.0.1", "/challenge").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"bits\":16}");
    }
}
