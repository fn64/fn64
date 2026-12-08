# `fn64-relay` — Dedicated Game-Blind Lockstep Relay

Cloudflare Workers + Durable Objects WebSocket relay for `fn64` multiplayer sessions.
This service is strictly **game-blind** and separate from any title or web-game backend:
it never inspects ROM hashes, game state, or display lists, and only forwards opaque
binary frames between peers joined to the same room code.

## Wire Contract (Mirrored by `crates/fn64-relay-local`)

- Endpoint: `GET /room/<ROOM_CODE>?role=host|join[&token=<SECRET>]`
- `ROOM_CODE`: 6 uppercase characters from `[2-9A-HJ-NP-Z]` (no ambiguous `0/O/1/I`).
- Control frames (binary, prefixed with magic `0xF6`):
  - `0xF6 0x01 <peer_id>` — server assigns peer ID (`0` = host, `1..=3` = guest/spectator).
  - `0xF6 0x02 <peer_id>` — server announces peer joined.
  - `0xF6 0x03 <peer_id>` — server announces peer disconnected.
- Data frames (binary, prefixed with `0xF7`):
  - Client sends: `0xF7 <dest_peer_id_or_0xFF_broadcast> <opaque_payload...>`
  - Server forwards: `0xF7 <src_peer_id> <opaque_payload...>`

## Abuse & Resource Caps

| Cap | Default | Notes |
|---|---|---|
| Max peers per room | `4` | Host (`0`) + up to 3 peers (`1..=3`) |
| Max frame payload | `140 KiB` (`143360 B`) | Covers lockstep datagrams + host-pushed in-memory save sync |
| Room idle TTL | `10 min` (`600000 ms`) | Enforced by Durable Object alarm |
| Max concurrent conns / IP bucket | `6` | IPv6 addresses normalized to `/64` prefix |
| Max messages / second / peer | `240` | Fixed 1-second sliding window |
| Optional room token | `token` query param | Host sets on room creation; joiners must match |
