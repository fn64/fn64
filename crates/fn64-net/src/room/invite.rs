//! Hardened room invite links and bare room-code parser.
//!
//! Supported formats:
//! - Web shareable link: `https://fn64.app/join/<CODE>#key=<KEY>` (fragment-only secret)
//! - Native deep link: `fn64://join/<CODE>#key=<KEY>` (optional `&relay=<URL>` or `?relay=<URL>#key=<KEY>`)
//! - Legacy native deep link (read-only backward compatibility): `fn64://room/<CODE>?key=<KEY>&relay=<URL>`
//! - Bare 6-character room code (ONLY when the entire trimmed input is a valid code)
//!
//! Security invariants:
//! 1. Hard [`MAX_INVITE_BYTES`] (512-byte) cap applied before any parsing.
//! 2. Strict RFC 3986 percent-decoding rejecting invalid `%` escapes and invalid UTF-8.
//! 3. Join key validation (`^[A-Za-z0-9_-]{4,64}$`).
//! 4. Fragment-only secret privacy (`#key=` never `?key=` on web/join URLs or emitted links).
//! 5. Relay allowlist: `wss://` only, with `ws://` strictly limited to loopback
//!    (`127.0.0.1`, `[::1]`, `localhost`) and rejecting userinfo/credentials.
//! 6. Zero prose scraping of bare codes: pasted prose extracts only explicit
//!    `https://fn64.app/join/`, `fn64://join/`, or `fn64://room/` URLs.

use fn64_relay_local::is_valid_room_code;

/// Hard maximum accepted input length in bytes, enforced before any parsing.
pub const MAX_INVITE_BYTES: usize = 512;

/// Default production relay URL. Any other relay host is treated as a custom
/// relay requiring explicit user confirmation before connecting.
pub const DEFAULT_RELAY_URL: &str = "wss://relay.fn64.app";

const WEB_JOIN_PREFIX: &str = "https://fn64.app/join/";
const NATIVE_JOIN_PREFIX: &str = "fn64://join/";
const LEGACY_ROOM_PREFIX: &str = "fn64://room/";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub code: String,
    /// Present for rooms that a code alone does not open.
    pub join_key: Option<String>,
    /// Relay the room is on; the reader's own when absent.
    pub relay_url: Option<String>,
    /// Optional 256-bit client-side E2EE secret from the `psk` fragment parameter.
    /// Never sent to the relay.
    pub e2ee_secret: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkKind {
    WebJoin,
    NativeJoin,
    LegacyRoom,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedRelay {
    scheme_is_wss: bool,
    host_lower: String,
    port: Option<u16>,
    normalized_url: String,
}

impl ParsedRelay {
    fn effective_port(&self) -> u16 {
        self.port
            .unwrap_or(if self.scheme_is_wss { 443 } else { 80 })
    }

    fn display_host(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host_lower),
            None => self.host_lower.clone(),
        }
    }
}

impl Invite {
    /// Hard maximum accepted input length in bytes, enforced before any parsing.
    pub const fn parse_limit_bytes() -> usize {
        MAX_INVITE_BYTES
    }

    /// Parse a bare 6-character room code, an explicit invite URL, or pasted
    /// prose containing an explicit `https://fn64.app/join/`, `fn64://join/`,
    /// or legacy `fn64://room/` URL.
    pub fn parse(text: &str) -> Option<Self> {
        // 1. Hard byte cap applied BEFORE trimming or any parsing.
        if text.len() > MAX_INVITE_BYTES {
            return None;
        }
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }

        // 2. Bare 6-char room code ONLY when the entire trimmed input is a valid code.
        if trimmed.len() == 6 && trimmed.is_ascii() {
            let upper = trimmed.to_ascii_uppercase();
            if is_valid_room_code(&upper) {
                return Some(Self {
                    code: upper,
                    join_key: None,
                    relay_url: None,
                e2ee_secret: None,
                });
            }
        }

        // 3. Direct URL with no surrounding whitespace is parsed strictly as-is.
        if !trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
            if let Some((kind, rest)) = match_prefix(trimmed) {
                return parse_url_body(rest, kind);
            }
        }

        // 4. Pasted prose: extract ONLY explicit recognized URLs, never scrape bare words.
        let (kind, rest) = extract_prose_url(trimmed)?;
        parse_url_body(rest, kind)
    }

    /// Strict RFC 3986 percent-decoding rejecting malformed `%` escapes,
    /// invalid UTF-8 sequences, and ASCII control characters.
    pub fn percent_decode_strict(input: &str) -> Option<String> {
        percent_decode_strict(input)
    }

    /// Validate a room join key (`^[A-Za-z0-9_-]{4,64}$`, which includes 64-hex keys).
    pub fn is_valid_join_key(key: &str) -> bool {
        is_valid_join_key(key)
    }

    /// Validate a relay WebSocket URL against the allowlist:
    /// `wss://` on valid hosts, or `ws://` strictly on loopback
    /// (`127.0.0.1`, `[::1]`, `localhost`), always rejecting userinfo/credentials.
    pub fn validate_relay_url(raw: &str) -> Option<String> {
        parse_relay_url(raw).map(|parsed| parsed.normalized_url)
    }

    /// Return the validated relay host (with `:port` when explicitly specified).
    pub fn extract_relay_host(raw: &str) -> Option<String> {
        parse_relay_url(raw).map(|parsed| parsed.display_host())
    }

    /// Whether `raw` targets a relay host different from `default_relay_url`.
    pub fn is_custom_relay_url(raw: &str, default_relay_url: &str) -> bool {
        let Some(target) = parse_relay_url(raw) else {
            return true;
        };
        let Some(default) = parse_relay_url(default_relay_url) else {
            return true;
        };
        target.scheme_is_wss != default.scheme_is_wss
            || target.host_lower != default.host_lower
            || target.effective_port() != default.effective_port()
    }

    /// Displayable relay host for this invite, when an explicit relay URL is set.
    pub fn relay_host(&self) -> Option<String> {
        self.relay_url.as_deref().and_then(Self::extract_relay_host)
    }

    /// Whether this invite targets a non-default relay host (`!= wss://relay.fn64.app`).
    pub fn is_custom_relay(&self) -> bool {
        self.is_custom_relay_against(DEFAULT_RELAY_URL)
    }

    /// Whether this invite targets a relay different from `default_relay_url`.
    pub fn is_custom_relay_against(&self, default_relay_url: &str) -> bool {
        match self.relay_url.as_deref() {
            None => false,
            Some(url) => Self::is_custom_relay_url(url, default_relay_url),
        }
    }

    /// Shareable web invite URL (`https://fn64.app/join/<CODE>#key=<KEY>`).
    /// Secret keys are ALWAYS placed in the URL fragment, never in `?query`.
    pub fn web_link(&self) -> String {
        let mut link = format!("{WEB_JOIN_PREFIX}{}", self.code);
        let custom_relay = self
            .relay_url
            .as_deref()
            .filter(|_| self.is_custom_relay());
        append_fragment_params(&mut link, self.join_key.as_deref(), self.e2ee_secret.as_ref(), custom_relay);
        link
    }

    /// Native deep-link URL (`fn64://join/<CODE>#key=<KEY>`).
    /// Secret keys are ALWAYS placed in the URL fragment, never in `?query`.
    pub fn deep_link(&self) -> String {
        let mut link = format!("{NATIVE_JOIN_PREFIX}{}", self.code);
        append_fragment_params(&mut link, self.join_key.as_deref(), self.e2ee_secret.as_ref(), self.relay_url.as_deref());
        link
    }

    /// Canonical shareable invite link: uses `https://fn64.app/join/<CODE>#key=<KEY>`
    /// for the default relay and `fn64://join/<CODE>#key=<KEY>&relay=<URL>` for custom
    /// or local relays. Never emits `?key=`.
    pub fn link(&self) -> String {
        if self.is_custom_relay() {
            self.deep_link()
        } else {
            self.web_link()
        }
    }
}

fn append_fragment_params(out: &mut String, join_key: Option<&str>, secret: Option<&[u8; 32]>, relay_url: Option<&str>) {
    let mut first = true;
    if let Some(key) = join_key {
        out.push('#');
        out.push_str("key=");
        out.push_str(key);
        first = false;
    }
    if let Some(secret) = secret {
        out.push(if first { '#' } else { '&' });
        out.push_str("psk=");
        out.push_str(&crate::hex(secret));
        first = false;
    }
    if let Some(relay) = relay_url {
        out.push(if first { '#' } else { '&' });
        out.push_str("relay=");
        out.push_str(&percent_encode_component(relay));
    }
}

fn match_prefix(s: &str) -> Option<(LinkKind, &str)> {
    for (prefix, kind) in [
        (WEB_JOIN_PREFIX, LinkKind::WebJoin),
        (NATIVE_JOIN_PREFIX, LinkKind::NativeJoin),
        (LEGACY_ROOM_PREFIX, LinkKind::LegacyRoom),
    ] {
        if let Some(head) = s.get(..prefix.len()) {
            if head.eq_ignore_ascii_case(prefix) {
                return Some((kind, &s[prefix.len()..]));
            }
        }
    }
    None
}

fn extract_prose_url(text: &str) -> Option<(LinkKind, &str)> {
    const PREFIXES: [(&str, LinkKind); 3] = [
        (WEB_JOIN_PREFIX, LinkKind::WebJoin),
        (NATIVE_JOIN_PREFIX, LinkKind::NativeJoin),
        (LEGACY_ROOM_PREFIX, LinkKind::LegacyRoom),
    ];

    let bytes = text.as_bytes();
    for (idx, _) in text.char_indices() {
        // Require start-of-string or a clean boundary character before the URL.
        if idx > 0 {
            let prev = bytes[idx - 1];
            if !prev.is_ascii_whitespace()
                && !matches!(prev, b'<' | b'(' | b'[' | b'"' | b'\'' | b':')
            {
                continue;
            }
        }
        let slice = &text[idx..];
        for (prefix, kind) in PREFIXES {
            if let Some(head) = slice.get(..prefix.len()) {
                if head.eq_ignore_ascii_case(prefix) {
                    let end = slice
                        .find(|c: char| c.is_ascii_whitespace())
                        .unwrap_or(slice.len());
                    let mut token = &slice[..end];
                    // Strip trailing sentence/enclosing punctuation from prose tokens only.
                    token = token.trim_end_matches(|c: char| {
                        matches!(c, '.' | ',' | '!' | ';' | ')' | ']' | '>' | '"' | '\'')
                    });
                    if let Some(rest) = token.get(prefix.len()..) {
                        return Some((kind, rest));
                    }
                }
            }
        }
    }
    None
}

fn parse_url_body(rest: &str, kind: LinkKind) -> Option<Invite> {
    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7F)
    {
        return None;
    }

    let (before_frag, fragment) = match rest.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (rest, None),
    };
    // Reject extra unencoded `#` inside the fragment.
    if fragment.is_some_and(|frag| frag.contains('#')) {
        return None;
    }

    let (code_raw, query) = match before_frag.split_once('?') {
        Some((code_part, q)) => (code_part, Some(q)),
        None => (before_frag, None),
    };

    // No extra path segments after the room code.
    if code_raw.contains('/') {
        return None;
    }
    let decoded_code = percent_decode_strict(code_raw)?;
    if !decoded_code.is_ascii() {
        return None;
    }
    let code = decoded_code.to_ascii_uppercase();
    if !is_valid_room_code(&code) {
        return None;
    }

    let mut join_key: Option<String> = None;
    let mut relay_url: Option<String> = None;

    if let Some(q) = query {
        parse_params(
            q,
            kind == LinkKind::LegacyRoom,
            &mut join_key,
            &mut relay_url,
            None,
        )?;
    }

    let mut e2ee_secret = None;
    if let Some(frag) = fragment {
        if kind == LinkKind::LegacyRoom {
            // In legacy links the relay credential was in the query, and
            // #key was exclusively the client-side encryption secret.
            e2ee_secret = Some(crate::parse_hex::<32>(frag.strip_prefix("key=")?)?);
        } else {
            parse_params(frag, true, &mut join_key, &mut relay_url, Some(&mut e2ee_secret))?;
        }
    }

    Some(Invite {
        code,
        join_key,
        relay_url,
        e2ee_secret,
    })
}

fn parse_params(
    params: &str,
    allow_key: bool,
    join_key: &mut Option<String>,
    relay_url: &mut Option<String>,
    mut secret: Option<&mut Option<[u8; 32]>>,
) -> Option<()> {
    if params.is_empty() {
        return Some(());
    }
    for pair in params.split('&') {
        if pair.is_empty() {
            return None;
        }
        let (raw_name, raw_value) = pair.split_once('=')?;
        let name = percent_decode_strict(raw_name)?;
        let value = percent_decode_strict(raw_value)?;
        if name.eq_ignore_ascii_case("key") {
            if !allow_key {
                // Fragment-only privacy: reject `?key=` on web and `fn64://join/` URLs.
                return None;
            }
            if join_key.is_some() || !is_valid_join_key(&value) {
                return None;
            }
            *join_key = Some(value);
        } else if name.eq_ignore_ascii_case("psk") {
            *secret.take()? = Some(crate::parse_hex::<32>(&value)?);
        } else if name.eq_ignore_ascii_case("relay") {
            if relay_url.is_some() {
                return None;
            }
            let validated = Invite::validate_relay_url(&value)?;
            *relay_url = Some(validated);
        }
    }
    Some(())
}

fn is_valid_join_key(key: &str) -> bool {
    (4..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_strict(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x20 || b == 0x7F {
            return None;
        }
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            let decoded = (hi << 4) | lo;
            if decoded < 0x20 || decoded == 0x7F {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 0x0F) as usize]));
        }
    }
    out
}

fn parse_relay_url(raw: &str) -> Option<ParsedRelay> {
    if raw.is_empty()
        || raw.len() > MAX_INVITE_BYTES
        || raw
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7F || b == b'#' || b == b'\\')
    {
        return None;
    }

    let (scheme_is_wss, rest) = if let Some(prefix) = raw.get(..6) {
        if prefix.eq_ignore_ascii_case("wss://") {
            (true, &raw[6..])
        } else if raw
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
        {
            (false, &raw[5..])
        } else {
            return None;
        }
    } else if raw
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("ws://"))
    {
        (false, &raw[5..])
    } else {
        return None;
    };

    let auth_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let suffix = &rest[auth_end..];

    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let (host_lower, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let inner = &after_open[..close];
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return None;
        }
        let trailing = &after_open[close + 1..];
        let port = parse_optional_port(trailing)?;
        (format!("[{}]", inner.to_ascii_lowercase()), port)
    } else {
        let (host, port_part) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if !is_valid_hostname(host) {
            return None;
        }
        let port = match port_part {
            Some(p) => Some(parse_port(p)?),
            None => None,
        };
        (host.to_ascii_lowercase(), port)
    };

    if !scheme_is_wss && !is_loopback_host(&host_lower) {
        return None;
    }

    let scheme = if scheme_is_wss { "wss://" } else { "ws://" };
    let normalized_url = match port {
        Some(port) => format!("{scheme}{host_lower}:{port}{suffix}"),
        None => format!("{scheme}{host_lower}{suffix}"),
    };

    Some(ParsedRelay {
        scheme_is_wss,
        host_lower,
        port,
        normalized_url,
    })
}

fn parse_optional_port(trailing: &str) -> Option<Option<u16>> {
    if trailing.is_empty() {
        return Some(None);
    }
    let digits = trailing.strip_prefix(':')?;
    parse_port(digits).map(Some)
}

fn parse_port(digits: &str) -> Option<u16> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = digits.parse().ok()?;
    (port > 0).then_some(port)
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
    {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn is_loopback_host(host_lower: &str) -> bool {
    matches!(host_lower, "127.0.0.1" | "[::1]" | "localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_invites_keep_the_client_secret_separate_from_relay_credentials() {
        let secret = "ab".repeat(32);
        let legacy = format!("fn64://room/ABC234?key=join#key={secret}");
        let parsed = Invite::parse(&legacy).unwrap();
        assert_eq!(parsed.join_key.as_deref(), Some("join"));
        assert_eq!(parsed.e2ee_secret, Some([0xab; 32]));
        for link in [parsed.web_link(), parsed.deep_link()] {
            assert!(link.ends_with(&format!("#key=join&psk={secret}")));
            assert_eq!(Invite::parse(&link).as_ref(), Some(&parsed));
            assert!(Invite::parse(&format!("{link}&psk={secret}")).is_none());
        }
        assert!(Invite::parse(&format!("fn64://join/ABC234?psk={secret}")).is_none());
        assert!(Invite::parse("fn64://join/ABC234#key=join&psk=short").is_none());
    }

    #[test]
    fn links_round_trip_and_bare_codes_are_enough() {
        let psk = Some([0xAB; 32]);
        for (join_key, relay_url, e2ee_secret) in [
            (None, None, None),
            (Some("a1b2"), None, None),
            (None, Some("ws://127.0.0.1:8787"), None),
            (Some("a1b2"), Some("wss://relay.example.com/v1"), None),
            (Some("a1b2"), Some("wss://relay.example.com/v1"), psk),
            (None, None, psk),
        ] {
            let invite = Invite {
                code: "ABC234".into(),
                join_key: join_key.map(str::to_owned),
                relay_url: relay_url.map(str::to_owned),
                e2ee_secret,
            };
            let emitted = invite.link();
            assert!(!emitted.contains("?key="), "never emit ?key=: {emitted}");
            assert_eq!(Invite::parse(&emitted), Some(invite));
        }
        assert_eq!(Invite::parse(" abc234 ").unwrap().code, "ABC234");
        for text in [
            "",
            "ABC23",
            "ABC10O",
            "https://room/ABC234",
            "fn64://room/ABC234#key=short",
            "fn64://room/ABC234#other=00",
        ] {
            assert_eq!(Invite::parse(text), None, "{text}");
        }
    }

    #[test]
    fn cap_rejects_inputs_over_512_bytes_before_parsing() {
        let prefix = " ".repeat(506);
        let exact_512 = format!("{prefix}ABC234");
        assert_eq!(exact_512.len(), 512);
        assert_eq!(Invite::parse(&exact_512).unwrap().code, "ABC234");

        let over_512 = format!(" {exact_512}");
        assert_eq!(over_512.len(), 513);
        assert_eq!(Invite::parse(&over_512), None);

        let long_url = format!("https://fn64.app/join/ABC234#key={}", "a".repeat(500));
        assert!(long_url.len() > 512);
        assert_eq!(Invite::parse(&long_url), None);
    }

    #[test]
    fn strict_percent_decoding_rejects_malformed_escapes_and_invalid_utf8() {
        assert_eq!(
            Invite::parse("https://fn64.app/join/ABC234#key=a1%2Db2"),
            Some(Invite {
                code: "ABC234".into(),
                join_key: Some("a1-b2".into()),
                relay_url: None,
                e2ee_secret: None,
            })
        );
        for malformed in [
            "https://fn64.app/join/ABC234#key=abcd%2",
            "https://fn64.app/join/ABC234#key=abcd%ZZ",
            "https://fn64.app/join/ABC234#key=abcd%FF",
            "https://fn64.app/join/ABC234#key=abcd%00",
            "https://fn64.app/join/ABC234#key=abcd%0A",
            "fn64://join/ABC234#relay=wss%3A%2F%2Frelay.example.com%2F%ZZ",
            "fn64://join/ABC234#relay=wss%3A%2F%2Frelay.example.com%2F%C3%28",
        ] {
            assert_eq!(Invite::parse(malformed), None, "must reject {malformed}");
        }
    }

    #[test]
    fn key_charset_and_length_validation_enforces_4_to_64_safe_chars() {
        let hex_64 = "0123456789abcdef".repeat(4);
        assert_eq!(hex_64.len(), 64);
        let parsed = Invite::parse(&format!("https://fn64.app/join/K7M4P2#key={hex_64}")).unwrap();
        assert_eq!(parsed.join_key.as_deref(), Some(hex_64.as_str()));

        let valid_4 = Invite::parse("https://fn64.app/join/K7M4P2#key=9f_2").unwrap();
        assert_eq!(valid_4.join_key.as_deref(), Some("9f_2"));

        let too_long_65 = format!("https://fn64.app/join/K7M4P2#key={}", "a".repeat(65));
        for bad in [
            "https://fn64.app/join/K7M4P2#key=",
            "https://fn64.app/join/K7M4P2#key=abc",
            too_long_65.as_str(),
            "https://fn64.app/join/K7M4P2#key=bad/key",
            "https://fn64.app/join/K7M4P2#key=bad!key",
            "https://fn64.app/join/K7M4P2#key=bad%20key",
            "https://fn64.app/join/K7M4P2#key=good1&key=good2",
        ] {
            assert_eq!(Invite::parse(bad), None, "must reject {bad}");
        }
    }

    #[test]
    fn fragment_only_secret_privacy_rejects_query_keys_and_never_emits_them() {
        // Web and modern native join URLs strictly reject `?key=`.
        for rejected in [
            "https://fn64.app/join/K7M4P2?key=9f2a",
            "https://fn64.app/join/K7M4P2?KEY=9f2a",
            "https://fn64.app/join/K7M4P2?relay=wss://relay.fn64.app&key=9f2a",
            "fn64://join/K7M4P2?key=9f2a",
            "fn64://join/K7M4P2?key=9f2a#key=9f2a",
        ] {
            assert_eq!(Invite::parse(rejected), None, "must reject ?key=: {rejected}");
        }

        // Fragment `#key=` (with optional `?relay=` or `&relay=`) works cleanly.
        let web = Invite::parse("https://fn64.app/join/K7M4P2#key=9f2a").unwrap();
        assert_eq!(web.code, "K7M4P2");
        assert_eq!(web.join_key.as_deref(), Some("9f2a"));
        assert_eq!(web.link(), "https://fn64.app/join/K7M4P2#key=9f2a");

        let native = Invite::parse(
            "fn64://join/K7M4P2?relay=wss%3A%2F%2Frelay.example.com#key=9f2a",
        )
        .unwrap();
        assert_eq!(native.join_key.as_deref(), Some("9f2a"));
        assert_eq!(native.relay_url.as_deref(), Some("wss://relay.example.com"));
        assert!(native.link().starts_with("fn64://join/K7M4P2#key=9f2a"));
        assert!(!native.link().contains("?key="));

        // Legacy native `fn64://room/` read compatibility remains supported.
        let legacy = Invite::parse("fn64://room/ABC234?key=secret&relay=wss://relay.fn64.app")
            .unwrap();
        assert_eq!(legacy.code, "ABC234");
        assert_eq!(legacy.join_key.as_deref(), Some("secret"));
        assert!(!legacy.is_custom_relay());
        assert_eq!(legacy.link(), "https://fn64.app/join/ABC234#key=secret");
    }

    #[test]
    fn relay_allowlist_and_custom_relay_detection_are_strict() {
        // Allowed: wss:// and loopback ws://
        for (url, expected_custom, expected_host) in [
            ("wss://relay.fn64.app", false, "relay.fn64.app"),
            ("wss://relay.fn64.app:443", false, "relay.fn64.app:443"),
            ("wss://custom.example.com/v1", true, "custom.example.com"),
            ("ws://127.0.0.1:8787", true, "127.0.0.1:8787"),
            ("ws://localhost:8787", true, "localhost:8787"),
            ("ws://[::1]:8787", true, "[::1]:8787"),
        ] {
            let link = format!(
                "fn64://join/K7M4P2#key=9f2a&relay={}",
                percent_encode_component(url)
            );
            let parsed = Invite::parse(&link).unwrap_or_else(|| panic!("expected valid: {url}"));
            assert_eq!(parsed.is_custom_relay(), expected_custom, "{url}");
            assert_eq!(parsed.relay_host().as_deref(), Some(expected_host), "{url}");
        }

        // Rejected: non-loopback ws://, userinfo/credentials, http://, malformed hosts.
        for bad_relay in [
            "ws://relay.fn64.app",
            "ws://192.168.1.10:8787",
            "ws://127.0.0.1.evil.example:8787",
            "ws://localhost.evil.example:8787",
            "wss://user:pass@relay.fn64.app",
            "ws://user@127.0.0.1:8787",
            "http://127.0.0.1:8787",
            "https://relay.fn64.app",
            "javascript:alert(1)",
            "wss://relay.fn64.app:0",
            "wss://bad..host",
        ] {
            let link = format!(
                "fn64://join/K7M4P2#relay={}",
                percent_encode_component(bad_relay)
            );
            assert_eq!(
                Invite::parse(&link),
                None,
                "must reject unsafe relay {bad_relay}"
            );
        }
    }

    #[test]
    fn zero_prose_scraping_never_matches_ordinary_words_and_extracts_explicit_urls_only() {
        // Explicit non-match tests (including 6-letter words with punctuation or prose).
        for prose in [
            "thanks!",
            "Thanks for playing!",
            "Come play ABC234 with us",
            "Join room K7M4P2 right now",
            "http://fn64.app/join/K7M4P2",
            "https://evil.example/join/K7M4P2#key=9f2a",
        ] {
            assert_eq!(Invite::parse(prose), None, "must not scrape {prose:?}");
        }

        // Explicit recognized URLs inside chat prose ARE extracted cleanly.
        let from_chat = Invite::parse(
            "Hey everyone, hop in here: https://fn64.app/join/K7M4P2#key=9f2a! Ready in 2 min.",
        )
        .unwrap();
        assert_eq!(from_chat.code, "K7M4P2");
        assert_eq!(from_chat.join_key.as_deref(), Some("9f2a"));

        let wrapped = Invite::parse("Room link (<fn64://join/ABC234#key=deadbeef>)").unwrap();
        assert_eq!(wrapped.code, "ABC234");
        assert_eq!(wrapped.join_key.as_deref(), Some("deadbeef"));
    }
}
