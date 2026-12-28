# `fn64-relay` — Dedicated Game-Blind Lockstep Relay

Cloudflare Workers + Durable Objects WebSocket relay for `fn64` multiplayer sessions.
This service is strictly **game-blind** and separate from any title or web-game backend:
it never inspects ROM hashes, game state, or display lists, and only forwards opaque
binary frames between peers joined to the same room code.

## Wire Contract (Mirrored by `crates/fn64-relay-local`)

Every request is a WebSocket upgrade.

| Request | Result |
|---|---|
| `GET /room?role=host[&private=1]` | Creates a room. The relay issues its code, a host secret, and for a private room a join key |
| `GET /room/<CODE>?role=join` | Joins as a guest. A private room needs the join key |
| `GET /room/<CODE>?role=host` | Takes the host seat back. Needs the host secret |

Secrets travel in `Authorization: Bearer <secret>`, never in the URL, so request logs do not
hold them.

- `CODE`: 6 characters from `[2-9A-HJ-NP-Z]` (no ambiguous `0/O/1/I`).
- Control frames (binary, prefixed with magic `0xF6`):
  - `0xF6 0x01 <peer_id>` — server assigns peer ID (`0` = host, `1..=254` = guest). Guest
    IDs are handed out in turn, so frames on their way to a peer who left never reach a newcomer.
  - `0xF6 0x02 <peer_id>` — server announces peer joined.
  - `0xF6 0x03 <peer_id>` — server announces peer disconnected.
  - `0xF6 0x04 <code (6 bytes)> <len (u8)> <host secret> <len (u8)> <join key>` — sent once, to the
    creator, right after its `0x01`. An empty join key means the code alone admits a guest.
- Data frames (binary, prefixed with `0xF7`):
  - Client sends: `0xF7 <dest_peer_id_or_0xFF_broadcast> <opaque_payload...>`
  - Server forwards: `0xF7 <src_peer_id> <opaque_payload...>`

| Refusal | Meaning |
|---|---|
| `403` | Missing or wrong host secret or join key |
| `404` | No such room, or its host is away |
| `409` | The room is full, or already has its host |
| `429` | Too many failed joins, or too many connections, from this IP bucket |
| `503` | No room available |

## Abuse & Resource Caps

| Cap | Default | Notes |
|---|---|---|
| Max peers per room | `4` | Host (`0`) + up to 3 guests |
| Max frame payload | `140 KiB` (`143360 B`) | Covers match frames + one host save |
| Room idle TTL | `10 min` (`600000 ms`) | Enforced by Durable Object alarm |
| Max concurrent conns / IP bucket | `16` | IPv6 addresses normalized to `/64` prefix |
| Max messages / second / peer | `240` | Fixed 1-second window |
| Failed joins / IP bucket | `20` in 10 min | `MAX_FAILED_JOINS`. Wrong codes and wrong secrets count. Then every join from the bucket gets `429`, right or wrong |

The failed-join count is one `JoinLimiter` object per IP bucket. It is kept in storage, because
an idle Durable Object loses its memory within seconds. Attempts are counted before they are
tried, so parallel guesses cannot slip past the limit.

## Checking the Worker

```sh
npm install && npm run typecheck && npx wrangler dev --port 8787
FN64_RELAY_TEST_URL=ws://127.0.0.1:8787 \
  cargo test -p fn64-relay-local --test relay_access -- --ignored
```

The test holds a running Worker to the rules the Rust mirror is tested against.

## Deploying

Pass the target Cloudflare account ID via the environment rather than committing it to `wrangler.toml`:

```sh
CLOUDFLARE_ACCOUNT_ID=<account-id> npx wrangler deploy
```
