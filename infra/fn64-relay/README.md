# `fn64-relay` — Dedicated Game-Blind Lockstep Relay

Cloudflare Workers + Durable Objects WebSocket relay for `fn64` multiplayer sessions.
This service is strictly **game-blind** and separate from any title or web-game backend:
it never inspects ROM hashes, game state, or display lists, and only forwards opaque
binary frames between peers joined to the same room code.

## Wire Contract (Mirrored by `crates/fn64-relay-local`)

Room routes are WebSocket upgrades; `/health`, `/challenge`, and `/lobby` are plain HTTP endpoints.

| Request | Result |
|---|---|
| `GET /health` | Plain JSON `{"status":"ok","service":"fn64-relay"}` |
| `GET /challenge` | Plain JSON `{"bits":<N>,"challenge":"<32-hex>","expires_in_ms":<ms>}` for room-create proof-of-work (`bits: 0` when disabled) |
| `GET /lobby[?rom_sha256=<64-hex>&protocol_version=<u16>&room_protocol_version=<u16>&region=<ascii>]` | Rate-limited plain JSON `{"rooms":[...],"total":<N>,"ttl_ms":90000}` listing active public rooms. Strictly **hash-only** (`rom_sha256`, protocol versions, sanitized `region` <= 16 ASCII chars and `host_name` <= 24 printable chars with control + `\p{Cf}` chars stripped, seat counts, `cold_aot_ready`, `voice_enabled`, timestamps) — zero game titles, box art, or ROM bytes ever touch the relay, and host secrets and internal IP rate-limit buckets are never returned |
| `PUT /lobby/<CODE>` | **Host-only** (`Authorization: Bearer <host_secret>`, rate-limited per IP bucket before waking `RelayRoom`, then constant-time verified). Registers, heartbeats (unchanged heartbeats within `10 s` return `200` without rewriting storage), or updates a public room's hash-only listing in `LOBBY`. Rejects private rooms (`403 private_room_cannot_be_listed`), guests/bad secrets (`403`), unknown fields or unpaired UTF-16 surrogates (`400`), mutation/per-IP caps (`429`), and directory capacity (`503`) |
| `DELETE /lobby/<CODE>` | **Host-only** (`Authorization: Bearer <host_secret>`, rate-limited per IP bucket before waking `RelayRoom`, then constant-time verified). Unlists a public room immediately (e.g. on match start or manual unlist). `RelayRoom` also auto-unlists on host disconnect, room close, or idle TTL |
| `GET /room?role=host[&private=1]` | Creates a room. When `CREATE_POW_BITS > 0`, requires `X-Fn64-Pow: <challenge>:<nonce>` (`SHA-256` with at least `bits` leading zero bits). Issues the code, a host secret, and for a private room a join key |
| `GET /room/<CODE>?role=join` | Joins as a guest. A private room needs the join key |
| `GET /room/<CODE>?role=host` | Takes the host seat back. Needs the host secret |

Secrets travel in `Authorization: Bearer <secret>`, never in the URL, so request logs do not
hold them. Clients may also send an optional room-scoped identity token in `X-Fn64-Client-Id`
(up to 64 chars in `[A-Za-z0-9_-]`) so host bans match both IP bucket and client identity.

- `CODE`: 6 characters from `[2-9A-HJ-NP-Z]` (no ambiguous `0/O/1/I`).
- Control frames (binary, prefixed with magic `0xF6`):
  - `0xF6 0x01 <peer_id>` — server assigns peer ID (`0` = host, `1..=254` = guest). Guest
    IDs are handed out in turn, so frames on their way to a peer who left never reach a newcomer.
  - `0xF6 0x02 <peer_id>` — server announces peer joined.
  - `0xF6 0x03 <peer_id>` — server announces peer disconnected.
  - `0xF6 0x04 <code (6 bytes)> <len (u8)> <host secret> <len (u8)> <join key>` — sent once, to the
    creator, right after its `0x01`. An empty join key means the code alone admits a guest.
  - `0xF6 0x05 <target_peer_id> <len (u8)> <host secret>` — **host-only** kick request. Relay
    verifies `sender == 0` and constant-time matches `hostSecret` (guests or bad secrets are
    closed fail-closed with WS `1008`). Sends `0xF6 0x07 0x01`, closes target with WS `4001`
    (`kicked_by_host`), immediately tombstones the socket so late frames are dropped, broadcasts
    `0xF6 0x03` to remaining peers, and permits future rejoin.
  - `0xF6 0x06 <target_peer_id> <len (u8)> <host secret>` — **host-only** ban request. Same
    fail-closed authority check and immediate tombstoning; persists target's normalized IP bucket
    and optional `X-Fn64-Client-Id` in Durable Object `RoomMeta` storage across hibernation (capped
    at `64` entries per room, cleared when the room closes), sends `0xF6 0x07 0x02`, closes target
    with WS `4003` (`banned_from_room`), and rejects subsequent joins from that IP bucket or client
    ID with HTTP `403` (`banned_from_room`).
  - `0xF6 0x07 <reason>` — server notice to the moderated peer right before closing (`0x01` =
    `kicked_by_host`, `0x02` = `banned_from_room`).
- Data frames (binary, prefixed with `0xF7`):
  - Client sends: `0xF7 <dest_peer_id_or_0xFF_broadcast> <opaque_payload...>`
  - Server forwards: `0xF7 <src_peer_id> <opaque_payload...>`
  - Room clients wrap every `RoomMessage` in ChaCha20-Poly1305 AEAD (`FN6E\x01`). Private invite
    rooms carry a 256-bit client-side PSK in the invite URL fragment (`#key=<64-hex>`, never sent
    to the relay) that authenticates the X25519 handshake against active relay MITM; code-only
    public rooms use unauthenticated ephemeral X25519 over TLS for forward-secret protection
    against passive or logging relays.

| Refusal | Meaning |
|---|---|
| `403` | Missing or wrong host secret or join key, `banned_from_room`, `private_room_cannot_be_listed`, or invalid/expired/replayed `X-Fn64-Pow` |
| `404` | No such room, or its host is away |
| `409` | The room is full, or already has its host |
| `413` | `PUT /lobby/<CODE>` JSON body exceeds 2048 bytes |
| `428` | Room creation requires proof-of-work (`X-Fn64-Pow-Bits` gives the required bit count; fetch `GET /challenge`) |
| `429` | Too many room creations, too many failed joins, too many connections, too many public lobby listings (`per_ip_lobby_cap_exceeded`), or too many `GET /lobby` queries from this IP bucket |
| `503` | No room available or public lobby capacity reached (`lobby_capacity_reached`) |

## Scaling, Cost Protection & Abuse Caps

`RelayRoom` uses the **Cloudflare WebSocket Hibernation API** (`ctx.acceptWebSocket`,
`webSocketMessage`, `webSocketClose`, `webSocketError`, `ws.serializeAttachment`, and Durable
Object storage rehydration of `hostSecret`, `joinKey`, `lastGuestId`, `lastActivityMs`,
`lastAlarmSetMs`, `bannedIpBuckets`, and `bannedClientIds`) so idle lobbies hibernate at zero
wall-clock duration cost and resume cleanly without losing peer IDs, reconnect secrets, join keys,
room-scoped bans, or per-IP counts. Removed or kicked sockets are tombstoned (`removed: true`)
before map removal so `CLOSING` sockets can never inject late frames or resurrect across
hibernation. Alarm updates in `touchActivity` are throttled to at most once per `60 s`, avoiding
per-frame Durable Object storage writes during active 240 msg/s gameplay while preserving 9–10
minute idle teardown and full storage cleanup when rooms go idle or empty.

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
| Public lobby active entries | `256` | `MAX_LOBBY_ENTRIES`. Stored in the `LOBBY` (`PublicLobby`) SQLite Durable Object; exceeding returns `503` (`lobby_capacity_reached`) |
| Public lobby listings / IP bucket | `2` | `MAX_LOBBY_LISTINGS_PER_IP`. IPv6 normalized to `/64`; heartbeats on existing rooms remain allowed while at cap; exceeding returns `429` (`per_ip_lobby_cap_exceeded`) |
| Public lobby heartbeat TTL | `90 s` (`90000 ms`) | `LOBBY_LISTING_TTL_MS`. Enforced lazily on reads/writes and by throttled `PublicLobby.alarm()` cleanup (minimum `15 s` re-arm interval; full `deleteAll()` when empty). `RelayRoom` also auto-unlists on host disconnect, room close, or idle TTL |
| Public lobby queries / IP bucket | `120` in 60 s | `MAX_LOBBY_QUERIES_PER_WINDOW`. Metered in per-IP `JoinLimiter` before waking `LOBBY`; exceeding returns `429` |
| Public lobby mutations / IP bucket | `30` in 60 s | `MAX_LOBBY_MUTATIONS_PER_WINDOW`. Meters `PUT`/`DELETE /lobby/<CODE>` in per-IP `JoinLimiter` **before** waking `RelayRoom` or `LOBBY` (`429` when exceeded); identical unchanged heartbeats within `10 s` skip redundant storage rewrites |

The failed-join count, room-creation count, pending PoW challenges, and `GET`/`PUT`/`DELETE /lobby`
rate counters live in one `JoinLimiter` object per IP bucket. They are kept in storage so idle
eviction cannot reset limits, and expired keys are cleaned selectively by `JoinLimiter.alarm()`.
The hash-only public directory lives in `PublicLobby` (`LOBBY` binding): zero game titles, box art,
or ROM bytes ever touch the relay, and host secrets and internal IP rate-limit buckets are never
returned in directory responses.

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

## Operations Runbook (WAF Rate Limiting & Billing Alerts)

Keep `wrangler.toml` free of account IDs and configure edge protection + spend alerts in the
Cloudflare dashboard for the `relay.fn64.app` zone:

### 1. Cloudflare WAF Rate-Limiting Rule (`relay.fn64.app/room*`)

Configure a zone-level WAF Rate Limiting rule (Security -> WAF -> Rate limiting rules) so flood
traffic is blocked at the edge before invoking Workers or waking Durable Objects:

- **Rule name:** `fn64-relay room upgrade rate limit`
- **Filter expression:**
  ```text
  (http.host eq "relay.fn64.app" and starts_with(http.request.uri.path, "/room"))
  ```
- **Characteristics:** IP (`ip.src` / `/64` prefix on Enterprise; standard IP on Free/Pro)
- **Threshold:** `60` requests per `10 seconds` (covers legitimate 4-player joins + reconnects
  while halting room-create/join floods ahead of `JoinLimiter`)
- **Action:** `Block` (HTTP `429`) for `60 seconds` mitigation timeout (adjust to `10s` on Free
  plan where the period and timeout are fixed at 10 s)
- **Companion rule for `/challenge`:** optional second rule on
  `(http.host eq "relay.fn64.app" and http.request.uri.path eq "/challenge")` capped at `30`
  requests per `10 seconds` -> `Block` (`429`) so PoW challenge probes cannot churn `JoinLimiter`.

### 2. Billing & Usage-Based Alerts

Configure Cloudflare Notifications (Notifications -> Add -> **Usage Based Billing** / **Workers**):

1. **Workers Requests alert:** notify when monthly Workers requests cross `50%` and `80%` of the
   target budget (e.g., `5M` and `8M` requests on Workers Paid) so an unblocked spike triggers an
   alert well before bill shock.
2. **Durable Objects Requests & Duration alerts:** set usage thresholds on **Durable Objects
   Requests** (e.g., `1M` / `5M` per month) and **Durable Objects Duration (GB-s)** (e.g., `200k`
   GB-s); because `RelayRoom` hibernates idle sockets and throttles alarms to 60 s, rising GB-s
   duration is an early indicator of a hibernation regression or runaway active traffic.
3. **Durable Objects Storage writes alert:** notify on unexpected spikes in DO storage writes (normal
   gameplay emits at most ~1 metadata write per room per 60 s plus ban mutations).
4. **Incident triage:** if an alert fires, inspect Workers Analytics by status code (`428`/`429`/`403`
   vs `101`), tighten the WAF rule threshold on `relay.fn64.app/room*`, or raise `CREATE_POW_BITS`
   (up to `24`) via `wrangler secret`/env var without code changes.
