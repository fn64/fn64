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

/// Client-side RFC 6455 HTTP Upgrade handshake on an already-connected `TcpStream`.
pub fn client_handshake(
    stream: &mut TcpStream,
    host_header: &str,
    path_and_query: &str,
    nonce: u64,
) -> Result<(), WsError> {
    let mut key_bytes = [0u8; 16];
    key_bytes[..8].copy_from_slice(&nonce.to_le_bytes());
    key_bytes[8..].copy_from_slice(&nonce.rotate_left(17).to_be_bytes());
    let key_b64 = base64_encode(&key_bytes);
    let expected_accept = websocket_accept_key(&key_b64);

    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key_b64}\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let headers_raw = read_http_headers(stream)?;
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
        return Err(WsError::HttpRejected {
            status: status_code,
            body: headers_str.into_owned(),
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

/// Parsed incoming HTTP Upgrade request on the server side.
#[derive(Debug, Clone)]
pub struct ServerUpgradeRequest {
    pub path_and_query: String,
    pub client_key: String,
    pub forwarded_for: Option<String>,
}

/// Read and parse an incoming HTTP Upgrade request from a client TCP stream.
pub fn read_server_upgrade(stream: &mut TcpStream) -> Result<ServerUpgradeRequest, WsError> {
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
    if method != "GET" {
        return Err(WsError::Handshake(format!("unsupported method `{method}`")));
    }

    let mut upgrade_ws = false;
    let mut client_key = None;
    let mut forwarded_for = None;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim();
            let val = val.trim();
            if key.eq_ignore_ascii_case("upgrade") && val.eq_ignore_ascii_case("websocket") {
                upgrade_ws = true;
            } else if key.eq_ignore_ascii_case("sec-websocket-key") {
                client_key = Some(val.to_owned());
            } else if key.eq_ignore_ascii_case("x-forwarded-for") {
                forwarded_for = Some(val.split(',').next().unwrap_or(val).trim().to_owned());
            }
        }
    }
    if !upgrade_ws {
        return Err(WsError::Handshake("missing Upgrade: websocket".to_owned()));
    }
    let client_key =
        client_key.ok_or_else(|| WsError::Handshake("missing Sec-WebSocket-Key".to_owned()))?;
    Ok(ServerUpgradeRequest {
        path_and_query,
        client_key,
        forwarded_for,
    })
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
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/plain\r\n\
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

/// Read one complete WebSocket frame, enforcing `max_payload_bytes`.
pub fn read_ws_frame(
    reader: &mut impl Read,
    max_payload_bytes: usize,
) -> Result<(u8, Vec<u8>), WsError> {
    let mut head = [0u8; 2];
    reader.read_exact(&mut head)?;
    let opcode = head[0] & 0x0F;
    let masked = (head[1] & 0x80) != 0;
    let len_code = head[1] & 0x7F;

    let payload_len: usize = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            reader.read_exact(&mut ext)?;
            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext)?;
            let raw = u64::from_be_bytes(ext);
            usize::try_from(raw).map_err(|_| WsError::PayloadTooLarge {
                len: usize::MAX,
                max: max_payload_bytes,
            })?
        }
        _ => unreachable!(),
    };

    if payload_len > max_payload_bytes {
        return Err(WsError::PayloadTooLarge {
            len: payload_len,
            max: max_payload_bytes,
        });
    }

    let mask = if masked {
        let mut m = [0u8; 4];
        reader.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload)?;
    }
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i & 3];
        }
    }

    Ok((opcode, payload))
}

fn read_http_headers(stream: &mut TcpStream) -> Result<Vec<u8>, WsError> {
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
}
