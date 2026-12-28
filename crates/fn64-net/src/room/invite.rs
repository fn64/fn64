//! Room links: `fn64://room/ABC234?key=<join key>&relay=<relay URL>#key=<64-hex E2EE PSK>`.
//!
//! The `#key=` fragment carries an optional 256-bit client-side pre-shared key
//! that is never transmitted to the relay and authenticates the X25519 room
//! handshake against an active relay MITM.

use fn64_relay_local::is_valid_room_code;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub code: String,
    /// Present for rooms that a code alone does not open.
    pub join_key: Option<String>,
    /// Relay the room is on; the reader's own when absent.
    pub relay_url: Option<String>,
    /// Optional 256-bit client-side E2EE secret from the `#key=<64-hex>` fragment.
    /// Never sent to the relay.
    pub e2ee_secret: Option<[u8; 32]>,
}

const PREFIX: &str = "fn64://room/";

impl Invite {
    /// Accepts a room link or a bare room code.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (before_fragment, fragment) = match text.split_once('#') {
            Some((head, frag)) => (head, Some(frag)),
            None => (text, None),
        };
        let e2ee_secret = match fragment {
            None => None,
            Some(frag) => {
                let hex = frag.strip_prefix("key=")?;
                Some(crate::parse_hex::<32>(hex)?)
            }
        };
        let (code, query) = match before_fragment.strip_prefix(PREFIX) {
            Some(rest) => rest.split_once('?').unwrap_or((rest, "")),
            None => (before_fragment, ""),
        };
        let code = code.to_ascii_uppercase();
        if !is_valid_room_code(&code) {
            return None;
        }
        // The relay URL is last and unescaped, so it may hold any character
        // other than `#` (the client-side E2EE fragment was already split off).
        let (options, relay_url) = match query.split_once("relay=") {
            Some((options, url)) => (options, Some(url.to_owned())),
            None => (query, None),
        };
        let join_key = options
            .split('&')
            .find_map(|option| option.strip_prefix("key="))
            .map(str::to_owned);
        Some(Self {
            code,
            join_key,
            relay_url,
            e2ee_secret,
        })
    }

    pub fn link(&self) -> String {
        let mut link = format!("{PREFIX}{}", self.code);
        let key = self.join_key.as_ref().map(|key| format!("key={key}"));
        let relay = self.relay_url.as_ref().map(|url| format!("relay={url}"));
        for (option, separator) in key.into_iter().chain(relay).zip(['?', '&']) {
            link.push(separator);
            link.push_str(&option);
        }
        if let Some(secret) = &self.e2ee_secret {
            link.push_str("#key=");
            link.push_str(&crate::hex(secret));
        }
        link
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            let rendered = invite.link();
            assert_eq!(Invite::parse(&rendered), Some(invite));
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
}
