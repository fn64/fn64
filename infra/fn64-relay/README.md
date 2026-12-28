# `fn64-relay` — Dedicated Game-Blind Lockstep Relay

Cloudflare Workers + Durable Objects WebSocket relay for `fn64` multiplayer sessions.
This service is strictly **game-blind** and separate from any title or web-game backend:
it never inspects ROM hashes, game state, or display lists, and only forwards opaque
binary frames between peers joined to the same room code.

## Wire Contract (Mirrored by `crates/fn64-relay-local`)

Room routes are WebSocket upgrades; `/health` and `/challenge` are plain HTTP `GET`.

| Request | Result |
|---|---|
| `GET /health` | Plain JSON `{"status":"ok","service":"fn64-relay"}` |
| `GET /challenge` | Plain JSON `{"bits":<N>,"challenge":"<32-hex>","expires_in_ms":<ms>}` for room-create proof-of-work (`bits: 0` when disabled) |
| `GET /room?role=host[&private=1]` | Creates a room. When `CREATE_POW_BITS > 0`, requires `X-Fn64-Pow: <challenge>:<nonce>` (`SHA-256` with at least `bits` leading zero bits). Issues the code, a host secret, and for a private room a join key |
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
| `403` | Missing or wrong host secret or join key, or invalid/expired/replayed `X-Fn64-Pow` |
| `404` | No such room, or its host is away |
| `409` | The room is full, or already has its host |
| `428` | Room creation requires proof-of-work (`X-Fn64-Pow-Bits` gives the required bit count; fetch `GET /challenge`) |
| `429` | Too many room creations, too many failed joins, or too many connections from this IP bucket |
| `503` | No room available |

## Scaling, Cost Protection & Abuse Caps

`RelayRoom` uses the **Cloudflare WebSocket Hibernation API** (`ctx.acceptWebSocket`,
`webSocketMessage`, `webSocketClose`, `webSocketError`, `ws.serializeAttachment`, and Durable
Object storage rehydration of `hostSecret`, `joinKey`, `lastGuestId`, `lastActivityMs`, and
`lastAlarmSetMs`) so idle lobbies hibernate at zero wall-clock duration cost and resume cleanly
without losing peer IDs, reconnect secrets, join keys, or per-IP counts. Alarm updates in
`touchActivity` are throttled to at most once per `60 s`, avoiding per-frame Durable Object
storage writes during active 240 msg/s gameplay while preserving 9–10 minute idle teardown and
full storage cleanup when rooms go idle or empty.

| Cap | Default | Notes |
|---|---|---|
| Max peers per room | `4` | Host (`0`) + up to 3 guests |
| Max frame payload | `140 KiB` (`143360 B`) | Covers match frames + one host save |
| Room idle TTL | `10 min` (`600000 ms`) | Enforced by Durable Object alarm (throttled to `60 s` refresh, 9–10 minute idle teardown) |
| Max concurrent conns / IP bucket | `16` | IPv6 addresses normalized to `/64` prefix |
| Max messages / second / peer | `240` | Fixed 1-second window |
| Failed joins / IP bucket | `20` in 10 min | `MAX_FAILED_JOINS`. Wrong codes and wrong secrets count. Then every join from the bucket gets `429`, right or wrong |
| Room creations / IP bucket | `30` in 10 min | `MAX_CREATES_PER_WINDOW`. Tracked separately from failed joins in `JoinLimiter` and evicted by alarm |
| PoW challenges / IP bucket | `60` in 10 min | `MAX_CHALLENGES_PER_WINDOW`. Meters `GET /challenge` per IP bucket (`429` when exceeded) so challenge issuance cannot spam storage or flush a neighbor's pending nonce |
| Room-create proof-of-work | `16` bits (`wrangler.toml`) / `0` (`fn64-relay-local`) | `CREATE_POW_BITS` (`0..=24`). Missing `X-Fn64-Pow` returns `428` at the edge without waking `JoinLimiter`; single-use IP-bound 120 s challenges stored in `JoinLimiter` (capped at `8` pending per IP bucket); solved silently by `WsRelayTransport` on `428` with zero CAPTCHA UI and zero manual Worker secrets |

The failed-join count, room-creation count, and pending PoW challenges live in one `JoinLimiter`
object per IP bucket. They are kept in storage so idle eviction cannot reset limits, and expired
keys are cleaned selectively by `JoinLimiter.alarm()`.

## Checking the Worker

```sh
npm install && npm test && npx wrangler dev --port 8787
FN64_RELAY_TEST_URL=ws://127.0.0.1:8787 \
  cargo test -p fn64-relay-local --test relay_access -- --ignored
```

The test holds a running Worker to the rules the Rust mirror is tested against.

## Deploying

Pass the target Cloudflare account ID via the environment rather than committing it to `wrangler.toml`:

```sh
CLOUDFLARE_ACCOUNT_ID=<account-id> npx wrangler deploy
```
