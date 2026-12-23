//! Room links: `fn64://room/ABC234?key=<join key>&relay=<relay URL>`.

use fn64_relay_local::is_valid_room_code;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub code: String,
    /// Present for rooms that a code alone does not open.
    pub join_key: Option<String>,
    /// Relay the room is on; the reader's own when absent.
    pub relay_url: Option<String>,
}

const PREFIX: &str = "fn64://room/";

impl Invite {
    /// Accepts a room link or a bare room code.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (code, query) = match text.strip_prefix(PREFIX) {
            Some(rest) => rest.split_once('?').unwrap_or((rest, "")),
            None => (text, ""),
        };
        let code = code.to_ascii_uppercase();
        if !is_valid_room_code(&code) {
            return None;
        }
        // The relay URL is last and unescaped, so it may hold any character.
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
        link
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_round_trip_and_bare_codes_are_enough() {
        for (join_key, relay_url) in [
            (None, None),
            (Some("a1b2"), None),
            (None, Some("ws://127.0.0.1:8787")),
            (Some("a1b2"), Some("wss://relay.example.com/v1")),
        ] {
            let invite = Invite {
                code: "ABC234".into(),
                join_key: join_key.map(str::to_owned),
                relay_url: relay_url.map(str::to_owned),
            };
            assert_eq!(Invite::parse(&invite.link()), Some(invite));
        }
        assert_eq!(Invite::parse(" abc234 ").unwrap().code, "ABC234");
        for text in ["", "ABC23", "ABC10O", "https://room/ABC234"] {
            assert_eq!(Invite::parse(text), None, "{text}");
        }
    }
}
