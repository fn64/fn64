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
| `GET /lobby[?rom_sha256=<64-hex>&protocol_version=<u16>&room_protocol_version=<u16>&region=<ascii>]` | Rate-limited plain JSON `{"rooms":[...],"total":<N>,"ttl_ms":90000}` listing active public rooms. Strictly **hash-only** (`rom_sha256`, protocol versions, sanitized `region` <= 16 ASCII chars and `host_name` <= 24 printable chars with control + `\p{Cf}` chars stripped, seat counts, `cold_aot_ready`, `voice_enabled`, optional `cheats_enabled` & `in_match`, timestamps) -- zero game titles, box art, or ROM bytes ever touch the relay, and host secrets and internal IP rate-limit buckets are never returned |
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
| `400` | Invalid code, query, token, length, UTF-8 or JSON, or unexpected room headers |
| `403` | Missing or wrong host secret or join key, `banned_from_room`, `private_room_cannot_be_listed`, or invalid/expired/replayed `X-Fn64-Pow` |
| `404` | Unknown path, no such room, or its host is away |
| `405` | Wrong method for this path (see `Allow`) |
| `409` | The room is full, or already has its host |
| `413` | More than 2048 bytes on a lobby PUT or any body bytes on other routes |
| `426` | Missing or incorrect `Upgrade: websocket` on a room GET |
| `428` | Room creation requires proof-of-work (`X-Fn64-Pow-Bits` gives the required bit count; fetch `GET /challenge`) |
| `429` | Edge burst limit, too many room creations, too many failed joins, too many connections, too many public lobby listings (`per_ip_lobby_cap_exceeded`), or too many `GET /lobby` queries from this IP bucket |
| `503` | No room available or public lobby capacity reached (`lobby_capacity_reached`) |

## Worker admission

Only the paths and methods above are accepted. A room code is case-insensitive.
On a coded room the default role is `join`. Only creation accepts `private` (`0` or
`1`) and `X-Fn64-Pow`. Send one copy of each applicable query parameter. Omit
unused filters. A region filter must already be trimmed printable ASCII of
length 1 to 16. Bearer secrets and optional client IDs use 1 to 64 characters
from `[A-Za-z0-9_-]`. Public reads take no authorization. Only room GETs upgrade.

The Worker checks the method, declared size and upgrade before the optional
[Workers Rate Limiting bindings](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/).
The binding key is the same client bucket as `JOIN_LIMITS` (IPv4 or IPv6 /64).
A denial returns `429` before body reads or hashing. The limits are approximate
and local to each Cloudflare location. An omitted binding skips only that burst
check. Verify the namespace IDs are unused elsewhere in the account before rollout.

| Binding | Namespace | Requests per bucket per 10 s |
|---|---|---:|
| `RATE_LIMIT_CHALLENGE` | `64001` | 8 |
| `RATE_LIMIT_LOBBY` (reads and mutations combined) | `64002` | 30 |
| `RATE_LIMIT_ROOM` (including initial PoW probes and retries) | `64003` | 20 |

Before any Durable Object lookup the Worker also checks the code, query,
credentials, PoW format and difficulty, and lobby JSON schema. It bounds actual
stream bytes even without a declared length and rejects length mismatches.
`GET /health` stays entirely local. Only admitted requests reach `JoinLimiter`,
which enforces the stored windows and consumes IP-bound challenges once.
The room checks live credentials, bans and capacity. Established WebSocket
frames stay under the room's own message and bandwidth limits.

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
| Max bytes / second / peer | `1 MiB` (`1048576 B`) | `MAX_BYTES_PER_SEC`, fixed 1-second window |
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

These are operator settings for the zone serving `relay.fn64.app`. They are
separate from the Worker configuration and have not been applied by this change.

### Zone WAF rules

In [WAF rate limiting](https://developers.cloudflare.com/waf/rate-limiting-rules/),
create one rule per row. Count all matching requests by IP (`ip.src`) over
10 seconds with no method or response filter. Block with HTTP `429` for 10
seconds when the threshold is exceeded. The host filter needs a plan supporting
Host and enough rule slots. Avoid applying path-only rules to a shared zone.

| Rule | Filter expression | Requests per 10 s |
|---|---|---:|
| fn64 challenge | `(http.host eq "relay.fn64.app" and http.request.uri.path eq "/challenge")` | 12 |
| fn64 lobby | `(http.host eq "relay.fn64.app" and (http.request.uri.path eq "/lobby" or starts_with(http.request.uri.path, "/lobby/")))` | 40 |
| fn64 room | `(http.host eq "relay.fn64.app" and (http.request.uri.path eq "/room" or starts_with(http.request.uri.path, "/room/")))` | 30 |

### Usage alerts and triage

Set warning and urgent thresholds on billing-cycle totals. Use
[Billable Usage notifications](https://developers.cloudflare.com/billing/understand/usage-based-billing/)
where available and monitor missing metrics through account analytics.
These are recommended alerts, not spending caps. Check the account's
[Durable Objects billing units](https://developers.cloudflare.com/durable-objects/platform/pricing/)
when changing plans.

| Metric | Warning | Urgent |
|---|---:|---:|
| Workers requests | 5,000,000 | 8,000,000 |
| Durable Objects requests | 500,000 | 800,000 |
| Durable Objects duration (GB-s) | 200,000 | 320,000 |
| Durable Objects SQLite rows written | 25,000,000 | 40,000,000 |

In [Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/),
filter on `event = relay_edge` and sum `edge_reject` and `do_wakes` by
`route` and `status` in five-minute intervals. Logs sample 10% of invocations
with invocation logs off and query strings redacted. The event excludes raw
IPs, URLs, codes, headers and payloads. Successful health checks emit no event.
`do_wakes` counts Worker stub acquisitions including collision retries, not
physical cold starts or billed requests. A `429` with `edge_reject = 1` was
shed by the binding. Rising wake counts warrant checking the corresponding
WAF rule and durable limits. For rising duration or writes, check active rooms,
hibernation and alarm activity before changing admission thresholds.
