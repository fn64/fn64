import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { afterEach, describe, it } from "node:test";

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "cloudflare:workers") {
      return {
        shortCircuit: true,
        url: "data:text/javascript,export class DurableObject{constructor(ctx,env){this.ctx=ctx;this.env=env;}}",
      };
    }
    if (
      (specifier.startsWith("./") || specifier.startsWith("../")) &&
      !specifier.endsWith(".ts") &&
      !specifier.endsWith(".js") &&
      !specifier.endsWith(".mjs")
    ) {
      return nextResolve(`${specifier}.ts`, context);
    }
    return nextResolve(specifier, context);
  },
});

const { default: worker, JoinLimiter, RelayRoom } = await import("../src/index.ts");
const {
  ALARM_THROTTLE_MS,
  CTRL_BAN_PEER,
  CTRL_KICK_PEER,
  CTRL_REMOVED,
  REMOVAL_BANNED,
  REMOVAL_KICKED,
  WS_CLOSE_BANNED,
  WS_CLOSE_KICKED,
} = await import("../src/room.ts");
const { MAX_PENDING_CHALLENGES, WINDOW_MS } = await import("../src/limiter.ts");
const { CHALLENGE_TTL_MS, countLeadingZeroBits, parsePowHeader, solvePow, verifyPowHash } =
  await import("../src/pow.ts");

class MockWebSocket {
  sent: Uint8Array[] = [];
  closed: { code: number; reason: string } | null = null;
  /** Mirrors Cloudflare Hibernation runtime: server close leaves socket CLOSING until handshake finishes. */
  readyState: "OPEN" | "CLOSING" | "CLOSED" = "OPEN";
  private attachment: unknown = null;

  send(data: Uint8Array | ArrayBuffer | string): void {
    if (this.readyState !== "OPEN") throw new Error("socket not open");
    if (data instanceof Uint8Array) {
      this.sent.push(new Uint8Array(data));
    } else if (data instanceof ArrayBuffer) {
      this.sent.push(new Uint8Array(data));
    } else {
      this.sent.push(new TextEncoder().encode(data));
    }
  }

  close(code = 1000, reason = ""): void {
    if (!this.closed) {
      this.closed = { code, reason };
      if (this.readyState === "OPEN") {
        this.readyState = "CLOSING";
      }
    }
  }

  finishClose(): void {
    this.readyState = "CLOSED";
  }

  serializeAttachment(value: unknown): void {
    this.attachment = structuredClone(value);
  }

  deserializeAttachment(): unknown {
    return this.attachment === null ? null : structuredClone(this.attachment);
  }
}

class MockStorage {
  private map = new Map<string, unknown>();
  alarmAt: number | null = null;
  setAlarmCalls = 0;
  putCalls = 0;
  deleteAllCalls = 0;
  deleteAlarmCalls = 0;

  async get<T>(key: string): Promise<T | undefined> {
    const val = this.map.get(key);
    return val === undefined ? undefined : (structuredClone(val) as T);
  }

  async put(key: string, value: unknown): Promise<void> {
    this.putCalls += 1;
    this.map.set(key, structuredClone(value));
  }

  async delete(key: string): Promise<boolean> {
    return this.map.delete(key);
  }

  async deleteAll(): Promise<void> {
    this.deleteAllCalls += 1;
    this.map.clear();
  }

  async getAlarm(): Promise<number | null> {
    return this.alarmAt;
  }

  async setAlarm(scheduledTime: number | Date): Promise<void> {
    this.setAlarmCalls += 1;
    this.alarmAt = scheduledTime instanceof Date ? scheduledTime.getTime() : scheduledTime;
  }

  async deleteAlarm(): Promise<void> {
    this.deleteAlarmCalls += 1;
    this.alarmAt = null;
  }

  keys(): string[] {
    return Array.from(this.map.keys());
  }
}

class MockDurableObjectState {
  storage = new MockStorage();
  private sockets: MockWebSocket[] = [];
  private initPromise: Promise<unknown> = Promise.resolve();

  blockConcurrencyWhile<T>(callback: () => Promise<T>): Promise<T> {
    const p = this.initPromise.then(() => callback());
    this.initPromise = p.catch(() => {});
    return p;
  }

  async ready(): Promise<void> {
    await this.initPromise;
  }

  acceptWebSocket(ws: MockWebSocket): void {
    this.sockets.push(ws);
  }

  getWebSockets(): MockWebSocket[] {
    // Cloudflare Hibernation retains CLOSING sockets in getWebSockets() until CLOSED.
    return this.sockets.filter((ws) => ws.readyState !== "CLOSED");
  }

  openWebSockets(): MockWebSocket[] {
    return this.sockets.filter((ws) => ws.readyState === "OPEN");
  }
}

class MockWebSocketPair {
  0: MockWebSocket;
  1: MockWebSocket;
  constructor() {
    this[0] = new MockWebSocket();
    this[1] = new MockWebSocket();
  }
}

const originalDateNow = Date.now;
const originalWebSocketPair = (globalThis as Record<string, unknown>).WebSocketPair;
const originalResponse = globalThis.Response;

class WorkerResponse extends originalResponse {
  readonly webSocket?: MockWebSocket;
  constructor(
    body?: BodyInit | null,
    init?: ResponseInit & { webSocket?: MockWebSocket },
  ) {
    // Node's native Response rejects status 101; map to 200 internally and preserve status getter.
    const rawStatus = init?.status ?? 200;
    super(rawStatus === 101 ? null : body, {
      ...init,
      status: rawStatus === 101 ? 200 : rawStatus,
    });
    Object.defineProperty(this, "status", { value: rawStatus, enumerable: true });
    this.webSocket = init?.webSocket;
  }
}

let mockNowMs = 1_700_000_000_000;

function installMocks(): void {
  mockNowMs = 1_700_000_000_000;
  Date.now = () => mockNowMs;
  (globalThis as Record<string, unknown>).WebSocketPair = MockWebSocketPair;
  (globalThis as Record<string, unknown>).Response = WorkerResponse;
}

afterEach(() => {
  Date.now = originalDateNow;
  if (originalWebSocketPair === undefined) {
    delete (globalThis as Record<string, unknown>).WebSocketPair;
  } else {
    (globalThis as Record<string, unknown>).WebSocketPair = originalWebSocketPair;
  }
  (globalThis as Record<string, unknown>).Response = originalResponse;
});

function parseRoomCreated(ws: MockWebSocket): {
  code: string;
  hostSecret: string;
  joinKey: string;
} {
  const created = ws.sent.find((frame) => frame[0] === 0xf6 && frame[1] === 0x04);
  assert.ok(created, "expected CTRL_ROOM_CREATED frame");
  const dec = new TextDecoder();
  const code = dec.decode(created.subarray(2, 8));
  const hostLen = created[8];
  const hostSecret = dec.decode(created.subarray(9, 9 + hostLen));
  const keyLen = created[9 + hostLen];
  const joinKey = dec.decode(created.subarray(10 + hostLen, 10 + hostLen + keyLen));
  return { code, hostSecret, joinKey };
}

function makeRoomRequest(headers: Record<string, string>, url = "https://relay.fn64.app/room"): Request {
  return new Request(url, {
    method: "GET",
    headers: { upgrade: "websocket", ...headers },
  });
}

function makeHarnessEnv(overrides: Record<string, string> = {}) {
  const rooms = new Map<string, { ctx: MockDurableObjectState; obj: InstanceType<typeof RelayRoom> }>();
  const limiters = new Map<
    string,
    { ctx: MockDurableObjectState; obj: InstanceType<typeof JoinLimiter> }
  >();

  const env: Record<string, unknown> = {
    MAX_PEERS_PER_ROOM: "4",
    MAX_PAYLOAD_BYTES: "143360",
    ROOM_IDLE_TTL_MS: "600000",
    MAX_CONNS_PER_IP: "16",
    MAX_MSGS_PER_SEC: "240",
    MAX_FAILED_JOINS: "20",
    MAX_CREATES_PER_WINDOW: "30",
    CREATE_POW_BITS: "16",
    ...overrides,
  };

  env.ROOMS = {
    idFromName: (name: string) => ({ name }),
    get: (id: { name: string }) => {
      let entry = rooms.get(id.name);
      if (!entry) {
        const ctx = new MockDurableObjectState();
        const obj = new RelayRoom(ctx as never, env as never);
        entry = { ctx, obj };
        rooms.set(id.name, entry);
      }
      return {
        fetch: async (req: Request) => {
          await entry.ctx.ready();
          return entry.obj.fetch(req);
        },
      };
    },
  };

  env.JOIN_LIMITS = {
    idFromName: (name: string) => ({ name }),
    get: (id: { name: string }) => {
      let entry = limiters.get(id.name);
      if (!entry) {
        const ctx = new MockDurableObjectState();
        const obj = new JoinLimiter(ctx as never, env as never);
        entry = { ctx, obj };
        limiters.set(id.name, entry);
      }
      return entry.obj;
    },
  };

  return { env, rooms, limiters };
}

describe("pow helpers", () => {
  it("counts leading zero bits accurately and verifies solved challenges", async () => {
    assert.equal(countLeadingZeroBits(new Uint8Array([0x00, 0x00, 0x80])), 16);
    assert.equal(countLeadingZeroBits(new Uint8Array([0x00, 0x0f, 0xff])), 12);
    assert.equal(countLeadingZeroBits(new Uint8Array([0x01, 0xff])), 7);

    const challenge = "0123456789abcdef0123456789abcdef";
    const token = await solvePow(challenge, 12);
    const parsed = parsePowHeader(token);
    assert.ok(parsed);
    assert.equal(parsed.challenge, challenge);
    assert.equal(await verifyPowHash(parsed.challenge, parsed.nonce, 12), true);
    assert.equal(parsePowHeader("bad-header"), null);
    assert.equal(parsePowHeader(`${challenge}:not_hex!`), null);
  });
});

describe("RelayRoom alarm throttling and WebSocket hibernation", () => {
  it("throttles ctx.storage.setAlarm to at most once per 60s during high-rate traffic", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = {
      ROOM_IDLE_TTL_MS: "600000",
      MAX_MSGS_PER_SEC: "240",
    } as never;
    const room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    const resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "ABC234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    assert.equal(resp.status, 101);
    assert.equal(ctx.storage.setAlarmCalls, 1);
    const initialAlarm = ctx.storage.alarmAt;
    assert.equal(initialAlarm, mockNowMs + 600_000);

    const hostWs = ctx.getWebSockets()[0];
    const frame = new Uint8Array([0xf7, 0xff, 1, 2, 3, 4]).buffer;

    // Simulate 59 seconds at 100 msgs/sec = 5,900 messages: ZERO extra setAlarm or storage puts!
    const putsAfterCreate = ctx.storage.putCalls;
    for (let sec = 0; sec < 59; sec++) {
      for (let i = 0; i < 100; i++) {
        await room.webSocketMessage(hostWs as never, frame);
      }
      mockNowMs += 1000;
    }
    assert.equal(ctx.storage.setAlarmCalls, 1);
    assert.equal(ctx.storage.putCalls, putsAfterCreate);

    // Cross the 60s throttle boundary: exactly ONE new setAlarm call.
    mockNowMs += 1000;
    await room.webSocketMessage(hostWs as never, frame);
    assert.equal(ctx.storage.setAlarmCalls, 2);
    assert.equal(ctx.storage.alarmAt, mockNowMs + 600_000);

    // Another 200 messages right after do not schedule additional alarms.
    for (let i = 0; i < 200; i++) {
      await room.webSocketMessage(hostWs as never, frame);
    }
    assert.equal(ctx.storage.setAlarmCalls, 2);
  });

  it("recovers full room state, secrets, guest IDs, IP counts, and messaging across hibernation", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = {
      ROOM_IDLE_TTL_MS: "600000",
      MAX_CONNS_PER_IP: "2",
      MAX_PEERS_PER_ROOM: "4",
      MAX_MSGS_PER_SEC: "50",
    } as never;

    let room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Host creates a private room.
    const createResp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "K7M8N9",
        "x-fn64-private": "1",
        "x-fn64-ip-bucket": "2001:0db8:0000:0001::/64",
      }),
    );
    assert.equal(createResp.status, 101);
    const hostWs = ctx.getWebSockets()[0];
    const { hostSecret, joinKey } = parseRoomCreated(hostWs);
    assert.ok(hostSecret.length === 32);
    assert.ok(joinKey.length === 32);

    // Guest 1 joins from same IPv6 /64 (now at MAX_CONNS_PER_IP = 2).
    const g1Resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-secret": joinKey,
        "x-fn64-ip-bucket": "2001:0db8:0000:0001::/64",
      }),
    );
    assert.equal(g1Resp.status, 101);
    const guest1Ws = ctx.getWebSockets()[1];

    // Simulate DO hibernation: drop in-memory RelayRoom and construct a brand-new one on same ctx.
    mockNowMs += 30_000;
    room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Per-IP cap (2) must STILL block a 3rd connection from the same IPv6 /64!
    const ipCapped = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-secret": joinKey,
        "x-fn64-ip-bucket": "2001:0db8:0000:0001::/64",
      }),
    );
    assert.equal(ipCapped.status, 429);

    // Wrong join key must STILL be rejected with 403 after hibernation.
    const badKey = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-secret": "wrong",
        "x-fn64-ip-bucket": "198.51.100.2",
      }),
    );
    assert.equal(badKey.status, 403);

    // Guest 2 joins from another IP -> gets ID 2 (not 1).
    const g2Resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-secret": joinKey,
        "x-fn64-ip-bucket": "198.51.100.2",
      }),
    );
    assert.equal(g2Resp.status, 101);
    const guest2Ws = ctx.getWebSockets()[2];
    assert.deepEqual(guest2Ws.sent[0], new Uint8Array([0xf6, 0x01, 2]));

    // Messages from guest 2 are forwarded with src=2 to host after hibernation.
    const hostSentBefore = hostWs.sent.length;
    await room.webSocketMessage(guest2Ws as never, new Uint8Array([0xf7, 0, 0xaa, 0xbb]).buffer);
    assert.deepEqual(hostWs.sent[hostSentBefore], new Uint8Array([0xf7, 2, 0xaa, 0xbb]));

    // Host disconnects while guests remain, then DO hibernates AGAIN!
    await room.webSocketClose(hostWs as never, 1000, "bye", true);
    mockNowMs += 15_000;
    room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Wrong host secret gets 403; right host secret reclaims seat 0.
    const badHost = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "host",
        "x-fn64-secret": "wrong",
        "x-fn64-ip-bucket": "2001:0db8:0000:0001::/64",
      }),
    );
    assert.equal(badHost.status, 403);
    const reclaimed = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "host",
        "x-fn64-secret": hostSecret,
        "x-fn64-ip-bucket": "2001:0db8:0000:0001::/64",
      }),
    );
    assert.equal(reclaimed.status, 101);

    // Guest 1 leaves; next guest must get ID 3 (lastGuestId persisted across hibernation).
    await room.webSocketClose(guest1Ws as never, 1000, "done", true);
    const g3Resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-secret": joinKey,
        "x-fn64-ip-bucket": "198.51.100.3",
      }),
    );
    assert.equal(g3Resp.status, 101);
    const guest3Ws = ctx.getWebSockets().find((ws) => ws.sent[0]?.[2] === 3);
    assert.ok(guest3Ws, "expected guest ID 3 without reusing ID 1");

    // Rate limit still enforced after hibernation (>50 msgs/sec kicks guest 3).
    for (let i = 0; i < 51; i++) {
      await room.webSocketMessage(guest3Ws as never, new Uint8Array([0xf7, 0, 1]).buffer);
    }
    assert.equal(guest3Ws.closed?.code, 1008);

    // Alarm fires early while room had recent activity: must reschedule, NOT kick peers.
    const alarmCallsBefore = ctx.storage.setAlarmCalls;
    await room.alarm();
    assert.equal(ctx.openWebSockets().length, 2);
    assert.equal(ctx.storage.setAlarmCalls, alarmCallsBefore + 1);

    // Advance past idle TTL and fire alarm: all remaining sockets closed & storage deleted.
    mockNowMs += 600_001;
    await room.alarm();
    assert.equal(ctx.openWebSockets().length, 0);
    assert.equal(ctx.storage.keys().length, 0);
    assert.equal(ctx.storage.alarmAt, null);
  });

  it("tombstones kicked CLOSING sockets so late frames are dropped and hydrate never resurrects them", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = {
      ROOM_IDLE_TTL_MS: "600000",
      MAX_CONNS_PER_IP: "2",
      MAX_PEERS_PER_ROOM: "4",
      MAX_MSGS_PER_SEC: "10",
    } as never;

    let room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Host creates room from IP A.
    const createResp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "TMB234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    assert.equal(createResp.status, 101);
    const host1Ws = ctx.openWebSockets()[0];
    const { hostSecret } = parseRoomCreated(host1Ws);

    // Guest 1 joins from IP B.
    const g1Resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.2",
      }),
    );
    assert.equal(g1Resp.status, 101);
    const guest1Ws = ctx.openWebSockets()[1];

    // (a) Rate-limit kick guest 1 (11 msgs > 10/sec): socket stays CLOSING in getWebSockets().
    for (let i = 0; i < 11; i++) {
      await room.webSocketMessage(guest1Ws as never, new Uint8Array([0xf7, 0, i]).buffer);
    }
    assert.equal(guest1Ws.readyState, "CLOSING");
    assert.equal(guest1Ws.closed?.code, 1008);
    assert.ok(ctx.getWebSockets().includes(guest1Ws));

    // Advance past 60s throttle so any resurrection + touchActivity would trigger a storage write.
    mockNowMs += ALARM_THROTTLE_MS + 5_000;
    const hostSentBefore = host1Ws.sent.length;
    const putsBefore = ctx.storage.putCalls;
    const alarmsBefore = ctx.storage.setAlarmCalls;

    // Malicious client ignores 1008 close and keeps sending frames on the CLOSING socket.
    await room.webSocketMessage(guest1Ws as never, new Uint8Array([0xf7, 0, 0xde, 0xad]).buffer);
    await room.webSocketMessage(guest1Ws as never, new Uint8Array([0xf7, 0xff, 0xbe, 0xef]).buffer);
    assert.equal(host1Ws.sent.length, hostSentBefore, "tombstoned CLOSING socket must not forward frames");
    assert.equal(ctx.storage.putCalls, putsBefore, "tombstoned CLOSING socket must not write storage");
    assert.equal(ctx.storage.setAlarmCalls, alarmsBefore, "tombstoned CLOSING socket must not touch alarm");

    // (b) Kick host 1 (stays CLOSING in getWebSockets()!), join guest 2 first so room stays alive.
    const g2Resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.3",
      }),
    );
    assert.equal(g2Resp.status, 101);
    const guest2Ws = ctx.openWebSockets().find((ws) => ws !== host1Ws)!;

    // Trigger non-binary kick on host 1 so it stays CLOSING in getWebSockets().
    await room.webSocketMessage(host1Ws as never, "text-frame-kicks-host");
    assert.equal(host1Ws.readyState, "CLOSING");
    assert.ok(ctx.getWebSockets().includes(host1Ws));

    // Host 2 reconnects with hostSecret from the same IP A.
    const host2Resp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "host",
        "x-fn64-secret": hostSecret,
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    assert.equal(host2Resp.status, 101);
    const host2Ws = ctx.openWebSockets().find((ws) => ws !== guest2Ws)!;

    // Simulate hibernation WHILE tombstoned CLOSING host1Ws & guest1Ws are still in getWebSockets().
    room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Message from guest 2 to peer 0 must go to host2Ws, NOT overwritten by tombstoned host1Ws!
    const host2SentBefore = host2Ws.sent.length;
    await room.webSocketMessage(guest2Ws as never, new Uint8Array([0xf7, 0, 0x42]).buffer);
    assert.deepEqual(host2Ws.sent[host2SentBefore], new Uint8Array([0xf7, 2, 0x42]));

    // Late frame from tombstoned host1Ws after hibernation is dropped without touching guest 2.
    const g2SentBefore = guest2Ws.sent.length;
    await room.webSocketMessage(host1Ws as never, new Uint8Array([0xf7, 2, 0x99]).buffer);
    assert.equal(guest2Ws.sent.length, g2SentBefore);

    // IP A count must be 1 (only host2Ws), NOT 2 (tombstoned host1Ws skipped), so 2nd conn from IP A succeeds.
    const secondFromIpA = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    assert.equal(secondFromIpA.status, 101);
  });

  it("re-armed alarm does not throttle subsequent post-wake traffic into premature idle close", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = { ROOM_IDLE_TTL_MS: "600000" } as never;
    let room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Create at t = 0 (alarm scheduled at t = 600s).
    const t0 = mockNowMs;
    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "ARM234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "127.0.0.1",
      }),
    );
    const hostWs = ctx.openWebSockets()[0];
    assert.equal(ctx.storage.alarmAt, t0 + 600_000);

    // Activity at t = 50s is within the 60s throttle: lastActivityMs advances in memory, alarm stays at t0 + 600s.
    mockNowMs = t0 + 50_000;
    await room.webSocketMessage(hostWs as never, new Uint8Array([0xf7, 0xff, 1]).buffer);
    assert.equal(ctx.storage.alarmAt, t0 + 600_000);

    // Alarm fires at t = 600s: re-arms to t0 + 650s without stamping lastAlarmSetMs = 600s.
    mockNowMs = t0 + 600_000;
    await room.alarm();
    assert.equal(ctx.storage.alarmAt, t0 + 650_000);

    // Traffic arrives 10s later (t = 610s): must immediately refresh alarm to t0 + 1210s and persist!
    mockNowMs = t0 + 610_000;
    await room.webSocketMessage(hostWs as never, new Uint8Array([0xf7, 0xff, 2]).buffer);
    assert.equal(ctx.storage.alarmAt, t0 + 1_210_000);

    // Hibernate and wake at the old t0 + 650s deadline: room MUST stay alive.
    room = new RelayRoom(ctx as never, env);
    await ctx.ready();
    mockNowMs = t0 + 650_000;
    await room.alarm();
    assert.equal(ctx.openWebSockets().length, 1);
  });

  it("cleans up DO storage and alarm when the last peer disconnects", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const room = new RelayRoom(ctx as never, { ROOM_IDLE_TTL_MS: "600000" } as never);
    await ctx.ready();

    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "XYZ234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "127.0.0.1",
      }),
    );
    assert.ok(ctx.storage.keys().includes("room"));
    const hostWs = ctx.getWebSockets()[0];
    await room.webSocketClose(hostWs as never, 1000, "bye", true);
    assert.equal(ctx.storage.keys().length, 0);
    assert.equal(ctx.storage.alarmAt, null);
  });
});

describe("JoinLimiter create rate limit and PoW challenges", () => {
  it("enforces MAX_CREATES_PER_WINDOW independently from MAX_FAILED_JOINS and cleans up selectively", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const limiter = new JoinLimiter(
      ctx as never,
      { MAX_FAILED_JOINS: "2", MAX_CREATES_PER_WINDOW: "3" } as never,
    );

    // Exhaust failed joins (2): creates must still be allowed.
    assert.equal(await limiter.begin(), true);
    assert.equal(await limiter.begin(), true);
    assert.equal(await limiter.begin(), false);

    mockNowMs += 100_000;
    assert.equal(await limiter.beginCreate(null, 0), "ok");
    assert.equal(await limiter.beginCreate(null, 0), "ok");
    assert.equal(await limiter.beginCreate(null, 0), "ok");
    assert.equal(await limiter.beginCreate(null, 0), "rate_limited");

    // Advance past failed-join window expiry (600s from t=0), while creates are still active (500s old).
    mockNowMs += 500_000;
    await limiter.alarm();
    assert.equal(ctx.storage.keys().includes("failed"), false);
    assert.equal(ctx.storage.keys().includes("creates"), true);
    assert.equal(await limiter.beginCreate(null, 0), "rate_limited");
    assert.equal(await limiter.begin(), true); // failed joins reset!

    // Advance past create window expiry too.
    mockNowMs += 600_000;
    await limiter.alarm();
    assert.equal(ctx.storage.keys().length, 0);
    assert.equal(await limiter.beginCreate(null, 0), "ok");
  });

  it("caps pending PoW challenges per IP bucket and enforces single-use, metering, and expiry", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const limiter = new JoinLimiter(
      ctx as never,
      { MAX_CREATES_PER_WINDOW: "30", MAX_CHALLENGES_PER_WINDOW: "12" } as never,
    );

    const issued: string[] = [];
    for (let i = 0; i < MAX_PENDING_CHALLENGES + 3; i++) {
      const res = await limiter.issueChallenge(12);
      assert.equal(res.status, "ok");
      issued.push(res.challenge);
    }

    // 12th challenge succeeds; 13th hits MAX_CHALLENGES_PER_WINDOW = 12 -> rate_limited.
    assert.equal((await limiter.issueChallenge(12)).status, "ok");
    assert.equal((await limiter.issueChallenge(12)).status, "rate_limited");

    // Oldest 4 were evicted to keep storage bounded.
    assert.equal(await limiter.beginCreate(issued[0], 12), "pow_invalid");
    // Latest from `issued` works exactly once; replay is rejected.
    const newest = issued[issued.length - 1];
    assert.equal(await limiter.beginCreate(newest, 12), "ok");
    assert.equal(await limiter.beginCreate(newest, 12), "pow_invalid");

    // Remaining challenge expires after CHALLENGE_TTL_MS.
    const previous = issued[issued.length - 2];
    mockNowMs += CHALLENGE_TTL_MS + 1;
    assert.equal(await limiter.beginCreate(previous, 12), "pow_invalid");
    await limiter.alarm();
    assert.equal(ctx.storage.keys().includes("challenges"), false);
    assert.equal(ctx.storage.keys().includes("challenge_count"), true);

    // After full 10-min window, challenge_count resets cleanly.
    mockNowMs += WINDOW_MS;
    await limiter.alarm();
    assert.equal(ctx.storage.keys().length, 0);
    assert.equal((await limiter.issueChallenge(12)).status, "ok");
  });
});

describe("Worker fetch integration (create cap + PoW + IPv6 /64)", () => {
  it("rejects missing/bad PoW at the edge without waking JoinLimiter, and enforces replay/cross-IP/create cap", async () => {
    installMocks();
    const { env, limiters } = makeHarnessEnv({
      CREATE_POW_BITS: "12",
      MAX_CREATES_PER_WINDOW: "2",
      MAX_CHALLENGES_PER_WINDOW: "10",
    });

    const ipA = "2001:db8:abcd:0012::1";
    const ipASame64 = "2001:db8:abcd:0012::ffff";
    const ipB = "2001:db8:abcd:0013::1";

    // Missing PoW -> 428 at the Worker edge WITHOUT touching JoinLimiter DO!
    const missing = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: { upgrade: "websocket", "cf-connecting-ip": ipA },
      }),
      env as never,
    );
    assert.equal(missing.status, 428);
    assert.equal(missing.headers.get("x-fn64-pow-bits"), "12");
    assert.equal(limiters.size, 0, "428 must not wake JoinLimiter DO");

    // Malformed PoW -> 403 at the Worker edge WITHOUT touching JoinLimiter DO!
    const malformed = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: {
          upgrade: "websocket",
          "cf-connecting-ip": ipA,
          "x-fn64-pow": "not-valid",
        },
      }),
      env as never,
    );
    assert.equal(malformed.status, 403);
    assert.equal(limiters.size, 0, "malformed 403 must not wake JoinLimiter DO");

    // Fetch challenge for IP A.
    const chalResp = await worker.fetch(
      new Request("https://relay.fn64.app/challenge", {
        headers: { "cf-connecting-ip": ipA },
      }),
      env as never,
    );
    assert.equal(chalResp.status, 200);
    const chal = (await chalResp.json()) as {
      bits: number;
      challenge: string;
      expires_in_ms: number;
    };
    assert.equal(chal.bits, 12);
    assert.equal(chal.challenge.length, 32);
    assert.equal(chal.expires_in_ms, CHALLENGE_TTL_MS);

    // Solve PoW; cross-IP submission from IP B must be rejected with 403.
    const solved = await solvePow(chal.challenge, chal.bits);
    const wrongIp = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: {
          upgrade: "websocket",
          "cf-connecting-ip": ipB,
          "x-fn64-pow": solved,
        },
      }),
      env as never,
    );
    assert.equal(wrongIp.status, 403);

    // Valid submission from IP A succeeds (create #1).
    const ok1 = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: {
          upgrade: "websocket",
          "cf-connecting-ip": ipA,
          "x-fn64-pow": solved,
        },
      }),
      env as never,
    );
    assert.equal(ok1.status, 101);

    // Replay of the exact same solved token is rejected with 403.
    const replay = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: {
          upgrade: "websocket",
          "cf-connecting-ip": ipA,
          "x-fn64-pow": solved,
        },
      }),
      env as never,
    );
    assert.equal(replay.status, 403);

    // Second create from another host in the SAME IPv6 /64 succeeds (create #2).
    const chal2Resp = await worker.fetch(
      new Request("https://relay.fn64.app/challenge", {
        headers: { "cf-connecting-ip": ipASame64 },
      }),
      env as never,
    );
    const chal2 = (await chal2Resp.json()) as { bits: number; challenge: string };
    const solved2 = await solvePow(chal2.challenge, chal2.bits);
    const ok2 = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: {
          upgrade: "websocket",
          "cf-connecting-ip": ipASame64,
          "x-fn64-pow": solved2,
        },
      }),
      env as never,
    );
    assert.equal(ok2.status, 101);

    // 3rd attempt in same /64 hits MAX_CREATES_PER_WINDOW=2:
    // - GET /challenge returns 429
    // - GET /room?role=host with valid-hash X-Fn64-Pow returns 429
    // - GET /room?role=host without X-Fn64-Pow returns 428 at edge (no DO wakeup)
    const cappedChal = await worker.fetch(
      new Request("https://relay.fn64.app/challenge", {
        headers: { "cf-connecting-ip": ipA },
      }),
      env as never,
    );
    assert.equal(cappedChal.status, 429);
    const cappedWithPow = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: {
          upgrade: "websocket",
          "cf-connecting-ip": ipA,
          "x-fn64-pow": solved2,
        },
      }),
      env as never,
    );
    assert.equal(cappedWithPow.status, 429);
    const cappedNoPow = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: { upgrade: "websocket", "cf-connecting-ip": ipA },
      }),
      env as never,
    );
    assert.equal(cappedNoPow.status, 428);

    // Window passes -> IP A can create again.
    mockNowMs += WINDOW_MS + 1;
    const afterWindow = await worker.fetch(
      new Request("https://relay.fn64.app/challenge", {
        headers: { "cf-connecting-ip": ipA },
      }),
      env as never,
    );
    assert.equal(afterWindow.status, 200);
  });

  it("allows room creation without PoW when CREATE_POW_BITS is 0", async () => {
    installMocks();
    const { env } = makeHarnessEnv({ CREATE_POW_BITS: "0" });

    const chalResp = await worker.fetch(
      new Request("https://relay.fn64.app/challenge", {
        headers: { "cf-connecting-ip": "127.0.0.1" },
      }),
      env as never,
    );
    assert.equal(chalResp.status, 200);
    assert.deepEqual(await chalResp.json(), { bits: 0, challenge: "", expires_in_ms: 0 });

    const created = await worker.fetch(
      new Request("https://relay.fn64.app/room?role=host", {
        headers: { upgrade: "websocket", "cf-connecting-ip": "127.0.0.1" },
      }),
      env as never,
    );
    assert.equal(created.status, 101);
  });
});

function makeModerationFrame(opcode: number, targetPeerId: number, hostSecret: string): ArrayBuffer {
  const secretBytes = new TextEncoder().encode(hostSecret);
  const frame = new Uint8Array(4 + secretBytes.length);
  frame[0] = 0xf6;
  frame[1] = opcode;
  frame[2] = targetPeerId;
  frame[3] = secretBytes.length;
  frame.set(secretBytes, 4);
  return frame.buffer;
}

describe("RelayRoom host moderation (kick, ban across hibernation, fail-closed guest)", () => {
  it("kicks a guest with kicked_by_host, tombstones its CLOSING socket, notifies peers, and allows rejoin", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = {
      ROOM_IDLE_TTL_MS: "600000",
      MAX_CONNS_PER_IP: "2",
      MAX_PEERS_PER_ROOM: "4",
    } as never;
    const room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "MOD234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    const hostWs = ctx.openWebSockets()[0];
    const { hostSecret } = parseRoomCreated(hostWs);

    // Guest 1 and Guest 2 join.
    assert.equal(
      (
        await room.fetch(
          makeRoomRequest({
            "x-fn64-action": "join",
            "x-fn64-ip-bucket": "198.51.100.2",
            "x-fn64-client-id": "guest-one-id",
          }),
        )
      ).status,
      101,
    );
    const guest1Ws = ctx.openWebSockets()[1];
    assert.equal(
      (
        await room.fetch(
          makeRoomRequest({
            "x-fn64-action": "join",
            "x-fn64-ip-bucket": "198.51.100.3",
            "x-fn64-client-id": "guest-two-id",
          }),
        )
      ).status,
      101,
    );
    const guest2Ws = ctx.openWebSockets()[2];

    const hostSentBefore = hostWs.sent.length;
    const guest2SentBefore = guest2Ws.sent.length;
    await room.webSocketMessage(
      hostWs as never,
      makeModerationFrame(CTRL_KICK_PEER, 1, hostSecret),
    );

    // Guest 1 receives CTRL_REMOVED(REMOVAL_KICKED), WS close 4001 kicked_by_host, and is CLOSING.
    assert.deepEqual(
      guest1Ws.sent[guest1Ws.sent.length - 1],
      new Uint8Array([0xf6, CTRL_REMOVED, REMOVAL_KICKED]),
    );
    assert.deepEqual(guest1Ws.closed, { code: WS_CLOSE_KICKED, reason: "kicked_by_host" });
    assert.equal(guest1Ws.readyState, "CLOSING");

    // Host and Guest 2 both receive CTRL_PEER_LEFT(1).
    assert.deepEqual(hostWs.sent[hostSentBefore], new Uint8Array([0xf6, 0x03, 1]));
    assert.deepEqual(guest2Ws.sent[guest2SentBefore], new Uint8Array([0xf6, 0x03, 1]));

    // Tombstoned kicked socket cannot inject post-kick frames or touch storage/alarm.
    mockNowMs += ALARM_THROTTLE_MS + 5_000;
    const putsBefore = ctx.storage.putCalls;
    const alarmsBefore = ctx.storage.setAlarmCalls;
    const g2CountBefore = guest2Ws.sent.length;
    await room.webSocketMessage(guest1Ws as never, new Uint8Array([0xf7, 0xff, 0xaa, 0xbb]).buffer);
    await room.webSocketMessage(guest1Ws as never, new Uint8Array([0xf7, 0, 0xcc]).buffer);
    assert.equal(guest2Ws.sent.length, g2CountBefore);
    assert.equal(ctx.storage.putCalls, putsBefore);
    assert.equal(ctx.storage.setAlarmCalls, alarmsBefore);

    // Kicked guest is allowed to rejoin cleanly and receives a fresh guest ID (3).
    const rejoin = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.2",
        "x-fn64-client-id": "guest-one-id",
      }),
    );
    assert.equal(rejoin.status, 101);
    const rejoinedWs = ctx.openWebSockets().find((ws) => ws !== hostWs && ws !== guest2Ws)!;
    assert.deepEqual(rejoinedWs.sent[0], new Uint8Array([0xf6, 0x01, 3]));
  });

  it("bans a guest across DO hibernation by IP bucket and client ID, rejecting rejoin with 403 banned_from_room until room closes", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = {
      ROOM_IDLE_TTL_MS: "600000",
      MAX_PEERS_PER_ROOM: "4",
    } as never;
    let room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "BAN234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    const hostWs = ctx.openWebSockets()[0];
    const { hostSecret } = parseRoomCreated(hostWs);

    assert.equal(
      (
        await room.fetch(
          makeRoomRequest({
            "x-fn64-action": "join",
            "x-fn64-ip-bucket": "2001:0db8:0000:0009::/64",
            "x-fn64-client-id": "bad-actor-client",
          }),
        )
      ).status,
      101,
    );
    const bannedWs = ctx.openWebSockets()[1];

    // Host bans Guest 1.
    await room.webSocketMessage(
      hostWs as never,
      makeModerationFrame(CTRL_BAN_PEER, 1, hostSecret),
    );
    assert.deepEqual(
      bannedWs.sent[bannedWs.sent.length - 1],
      new Uint8Array([0xf6, CTRL_REMOVED, REMOVAL_BANNED]),
    );
    assert.deepEqual(bannedWs.closed, { code: WS_CLOSE_BANNED, reason: "banned_from_room" });
    assert.equal(bannedWs.readyState, "CLOSING");

    // Simulate DO hibernation while banned socket is still CLOSING in getWebSockets().
    mockNowMs += 20_000;
    room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    // Post-hibernation late frame from tombstoned banned socket is dropped.
    const hostSentBefore = hostWs.sent.length;
    await room.webSocketMessage(bannedWs as never, new Uint8Array([0xf7, 0, 0xde, 0xad]).buffer);
    assert.equal(hostWs.sent.length, hostSentBefore);

    // Rejoin from same IPv6 /64 (even with a new client ID) is rejected with 403 banned_from_room.
    const sameIp = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "2001:0db8:0000:0009::/64",
        "x-fn64-client-id": "fresh-client-id",
      }),
    );
    assert.equal(sameIp.status, 403);
    assert.equal(await sameIp.text(), "banned_from_room");

    // Rejoin from a different IP with the banned client ID is ALSO rejected with 403 banned_from_room.
    const sameClient = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.77",
        "x-fn64-client-id": "bad-actor-client",
      }),
    );
    assert.equal(sameClient.status, 403);
    assert.equal(await sameClient.text(), "banned_from_room");

    // An unbanned guest from another IP + client ID can still join cleanly.
    const cleanGuest = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.88",
        "x-fn64-client-id": "good-client",
      }),
    );
    assert.equal(cleanGuest.status, 101);

    // Close the room completely: ban list is room-scoped and cleared when room ends.
    for (const ws of ctx.openWebSockets()) {
      await room.webSocketClose(ws as never, 1000, "done", true);
      ws.finishClose();
    }
    bannedWs.finishClose();
    assert.equal(ctx.storage.keys().length, 0);

    // A brand-new room on the same code admits the previously banned IP/client.
    assert.equal(
      (
        await room.fetch(
          makeRoomRequest({
            "x-fn64-action": "create",
            "x-fn64-room-code": "BAN234",
            "x-fn64-private": "0",
            "x-fn64-ip-bucket": "198.51.100.1",
          }),
        )
      ).status,
      101,
    );
    const newRoomJoin = await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "2001:0db8:0000:0009::/64",
        "x-fn64-client-id": "bad-actor-client",
      }),
    );
    assert.equal(newRoomJoin.status, 101);
  });

  it("rejects guest kick/ban attempts and wrong-secret moderation fail-closed", async () => {
    installMocks();
    const ctx = new MockDurableObjectState();
    const env = { ROOM_IDLE_TTL_MS: "600000", MAX_PEERS_PER_ROOM: "4" } as never;
    const room = new RelayRoom(ctx as never, env);
    await ctx.ready();

    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "create",
        "x-fn64-room-code": "SEC234",
        "x-fn64-private": "0",
        "x-fn64-ip-bucket": "198.51.100.1",
      }),
    );
    const hostWs = ctx.openWebSockets()[0];
    const { hostSecret } = parseRoomCreated(hostWs);

    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.2",
      }),
    );
    await room.fetch(
      makeRoomRequest({
        "x-fn64-action": "join",
        "x-fn64-ip-bucket": "198.51.100.3",
      }),
    );
    const guest1Ws = ctx.openWebSockets()[1];
    const guest2Ws = ctx.openWebSockets()[2];

    // Guest 1 tries to kick Guest 2 (even with a stolen hostSecret): rejected fail-closed!
    await room.webSocketMessage(
      guest1Ws as never,
      makeModerationFrame(CTRL_KICK_PEER, 2, hostSecret),
    );
    assert.equal(guest1Ws.closed?.code, 1008);
    assert.equal(guest1Ws.readyState, "CLOSING");
    assert.equal(guest2Ws.readyState, "OPEN");
    assert.equal(hostWs.readyState, "OPEN");

    // Guest 2 tries to ban Host with an empty secret: rejected fail-closed!
    await room.webSocketMessage(guest2Ws as never, makeModerationFrame(CTRL_BAN_PEER, 0, ""));
    assert.equal(guest2Ws.closed?.code, 1008);
    assert.equal(guest2Ws.readyState, "CLOSING");
    assert.equal(hostWs.readyState, "OPEN");

    // Host itself sending a wrong hostSecret is rejected fail-closed too.
    await room.webSocketMessage(
      hostWs as never,
      makeModerationFrame(CTRL_KICK_PEER, 2, "wrong-secret"),
    );
    assert.equal(hostWs.closed?.code, 1008);
  });
});
