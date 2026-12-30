import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { afterEach, beforeEach, describe, it } from "node:test";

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

const { default: worker, JoinLimiter, PublicLobby, RelayRoom } = await import("../src/index.ts");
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
const {
  LOBBY_MUTATION_WINDOW_MS,
  LOBBY_QUERY_WINDOW_MS,
  MAX_PENDING_CHALLENGES,
  WINDOW_MS,
} = await import("../src/limiter.ts");
const {
  DEFAULT_LOBBY_LISTING_TTL_MS,
  isWellFormedUnicode,
  LOBBY_ALARM_MIN_INTERVAL_MS,
  MIN_UNCHANGED_HEARTBEAT_REWRITE_MS,
  sanitizeHostName,
  sanitizeRegion,
  validateLobbyUpsertBody,
} = await import("../src/lobby.ts");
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

const edgeEvents: unknown[][] = [];
beforeEach((t) => {
  edgeEvents.length = 0;
  t.mock.method(console, "log", (...args: unknown[]) => { edgeEvents.push(args); });
});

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
  const lobbies = new Map<
    string,
    { ctx: MockDurableObjectState; obj: InstanceType<typeof PublicLobby> }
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
    MAX_LOBBY_ENTRIES: "256",
    MAX_LOBBY_LISTINGS_PER_IP: "2",
    LOBBY_LISTING_TTL_MS: "90000",
    MAX_LOBBY_QUERIES_PER_WINDOW: "120",
    MAX_LOBBY_MUTATIONS_PER_WINDOW: "30",
    ...overrides,
  };

  const calls: string[] = [];
  const idSpy = (namespace: string) => (name: string) => {
    calls.push(namespace + ".idFromName");
    return { name };
  };

  env.ROOMS = {
    idFromName: idSpy("ROOMS"),
    get: (id: { name: string }) => {
      calls.push("ROOMS.get");
      let entry = rooms.get(id.name);
      if (!entry) {
        const ctx = new MockDurableObjectState();
        const obj = new RelayRoom(ctx as never, env as never);
        entry = { ctx, obj };
        rooms.set(id.name, entry);
      }
      return {
        fetch: async (req: Request) => {
          calls.push("ROOMS.fetch");
          await entry.ctx.ready();
          return entry.obj.fetch(req);
        },
        verifyHostAuthority: async (offeredSecret: string) => {
          await entry.ctx.ready();
          return entry.obj.verifyHostAuthority(offeredSecret);
        },
        setLobbyListed: async (listed: boolean) => {
          await entry.ctx.ready();
          return entry.obj.setLobbyListed(listed);
        },
      };
    },
  };

  env.JOIN_LIMITS = {
    idFromName: idSpy("JOIN_LIMITS"),
    get: (id: { name: string }) => {
      calls.push("JOIN_LIMITS.get");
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

  env.LOBBY = {
    idFromName: idSpy("LOBBY"),
    get: (id: { name: string }) => {
      calls.push("LOBBY.get");
      let entry = lobbies.get(id.name);
      if (!entry) {
        const ctx = new MockDurableObjectState();
        const obj = new PublicLobby(ctx as never, env as never);
        entry = { ctx, obj };
        lobbies.set(id.name, entry);
      }
      return {
        upsertRoom: async (...args: Parameters<InstanceType<typeof PublicLobby>["upsertRoom"]>) => {
          await entry.ctx.ready();
          return entry.obj.upsertRoom(...args);
        },
        removeRoom: async (code: string) => {
          await entry.ctx.ready();
          return entry.obj.removeRoom(code);
        },
        listRooms: async (filter?: Parameters<InstanceType<typeof PublicLobby>["listRooms"]>[0]) => {
          await entry.ctx.ready();
          return entry.obj.listRooms(filter);
        },
      };
    },
  };

  return { env, rooms, limiters, lobbies, calls };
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

describe("RelayRoom per-socket bandwidth", () => {
  async function fourPeers(env: Record<string, string> = {}) {
    installMocks();
    const ctx = new MockDurableObjectState();
    const room = new RelayRoom(ctx as never, env as never);
    await ctx.ready();
    for (const action of ["create", "join", "join", "join"]) {
      const response = await room.fetch(
        makeRoomRequest({ "x-fn64-action": action, "x-fn64-room-code": "ABC234" }),
      );
      assert.equal(response.status, 101);
    }
    const peers = ctx.openWebSockets();
    for (const ws of peers) ws.sent.length = 0;
    return { room, peers };
  }

  function dataFrame(bytes: number, destination = 0xff) {
    const frame = new Uint8Array(bytes);
    frame.set([0xf7, destination]);
    return frame.buffer;
  }

  it("refuses a fifth peer and enforces 140 KiB and 240 messages per second", async () => {
    const { room, peers: [host, sender, other] } = await fourPeers();
    const full = await room.fetch(makeRoomRequest({ "x-fn64-action": "join" }));
    assert.equal(full.status, 409);
    await room.webSocketMessage(sender as never, dataFrame(143360));
    assert.equal(host.sent[0].byteLength, 143360);
    await room.webSocketMessage(sender as never, dataFrame(143361));
    assert.deepEqual(sender.closed, { code: 1009, reason: "frame payload size out of bounds" });
    const frame = dataFrame(3);
    for (let i = 0; i < 240; i++) await room.webSocketMessage(other as never, frame);
    assert.equal(other.closed, null);
    await room.webSocketMessage(other as never, frame);
    assert.deepEqual(other.closed, { code: 1008, reason: "message rate limit exceeded" });
    assert.equal(host.closed, null);
  });

  it("forwards four-player match-start saves and 50 voice frames in one window", async () => {
    const { room, peers: [host, ...guests] } = await fourPeers();
    for (const id of [1, 2, 3]) {
      await room.webSocketMessage(host as never, dataFrame(131072, id));
      await room.webSocketMessage(host as never, dataFrame(32768, id));
    }
    const voice = dataFrame(256);
    for (let i = 0; i < 50; i++) await room.webSocketMessage(host as never, voice);
    assert.equal(host.closed, null);
    for (const peer of guests) {
      assert.equal(peer.closed, null);
      assert.deepEqual(peer.sent.map((f) => f.byteLength), [131072, 32768, ...Array(50).fill(256)]);
    }
  });

  for (const limit of [undefined, "0", "-1"]) {
    it(`allows exactly 1 MiB then blocks broadcast and closes only the sender (limit ${limit})`, async () => {
      const env = limit === undefined ? {} : { MAX_BYTES_PER_SEC: limit };
      const { room, peers: [host, sender, second, third] } = await fourPeers(env);
      const frame = dataFrame(131072);
      for (let i = 0; i < 8; i++) await room.webSocketMessage(sender as never, frame);
      assert.equal(sender.closed, null);
      await room.webSocketMessage(sender as never, dataFrame(4));
      assert.deepEqual(sender.closed, { code: 1008, reason: "bandwidth rate limit exceeded" });
      await room.webSocketMessage(sender as never, dataFrame(3));
      for (const peer of [host, second, third]) {
        assert.equal(peer.closed, null);
        assert.deepEqual(peer.sent.map((f) => f.byteLength), [...Array(8).fill(131072), 3]);
        assert.deepEqual([...peer.sent[8]], [0xf6, 0x03, 1]);
      }
    });
  }

  it("forwards four simultaneous bursts and resets both counters after one second", async () => {
    const { room, peers } = await fourPeers();
    const frame = dataFrame(2048);
    for (let second = 0; second < 2; second++) {
      for (let i = 0; i < 190; i++) {
        for (const peer of peers) await room.webSocketMessage(peer as never, frame);
      }
      mockNowMs += 1000;
    }
    for (const peer of peers) {
      assert.equal(peer.closed, null);
      assert.equal(peer.sent.length, 2 * 190 * 3);
      assert.ok(peer.sent.every((f) => f.byteLength === frame.byteLength));
    }
  });

  it("allows the configured byte ceiling and counts UTF-8 before rejecting text", async () => {
    const { room, peers: [host, sender] } = await fourPeers({ MAX_BYTES_PER_SEC: "10" });
    await room.webSocketMessage(sender as never, dataFrame(10));
    assert.equal(sender.closed, null);
    assert.equal(host.sent.length, 1);
    mockNowMs += 1000;
    await room.webSocketMessage(sender as never, dataFrame(8));
    mockNowMs += 999;
    await room.webSocketMessage(sender as never, "€");
    assert.deepEqual(sender.closed, { code: 1008, reason: "bandwidth rate limit exceeded" });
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

async function createRoomViaWorker(
  env: Record<string, unknown>,
  rooms: Map<string, { ctx: MockDurableObjectState; obj: InstanceType<typeof RelayRoom> }>,
  ip: string,
  isPrivate: boolean,
): Promise<{
  code: string;
  hostSecret: string;
  joinKey: string;
  hostWs: MockWebSocket;
  roomEntry: { ctx: MockDurableObjectState; obj: InstanceType<typeof RelayRoom> };
}> {
  const beforeCodes = new Set(rooms.keys());
  const res = await worker.fetch(
    new Request(`https://relay.fn64.app/room?role=host&private=${isPrivate ? "1" : "0"}`, {
      method: "GET",
      headers: { upgrade: "websocket", "cf-connecting-ip": ip },
    }),
    env as never,
  );
  assert.equal(res.status, 101);
  // Find the newly created room entry added by this create call.
  for (const [code, entry] of rooms) {
    if (beforeCodes.has(code)) continue;
    const sockets = entry.ctx.openWebSockets();
    if (sockets.length === 1) {
      const created = parseRoomCreated(sockets[0]);
      assert.equal(created.code, code);
      return { ...created, hostWs: sockets[0], roomEntry: entry };
    }
  }
  throw new Error("created room not found in harness");
}

describe("PublicLobby hash-only directory, auth, sanitization, and DoS caps", () => {
  const ROM_A = "a".repeat(64);
  const ROM_B = "b".repeat(64);

  function samplePayload(overrides: Record<string, unknown> = {}): Record<string, unknown> {
    return {
      rom_sha256: ROM_A,
      protocol_version: 32,
      room_protocol_version: 3,
      region: "US-EAST",
      seats_filled: 1,
      seats_max: 4,
      cold_aot_ready: true,
      voice_enabled: false,
      host_name: "PlayerOne",
      ...overrides,
    };
  }

  it("sanitizes host_name (including all \\p{Cf} format chars) and region, rejects lone surrogates and unknown fields", () => {
    assert.equal(
      sanitizeHostName("  \x00Alice\x07\r\n\u061C\u200B\u200D\u202E\u2060\uFEFF\u{E0041}Bob\x7F  "),
      "AliceBob",
    );
    assert.equal(sanitizeHostName("ABCDEFGHIJKLMNOPQRSTUVWXYZ12345"), "ABCDEFGHIJKLMNOPQRSTUVWX");
    assert.equal(sanitizeHostName("\x00\x01\t\n\u200B\uFEFF   "), "Host");

    assert.equal(sanitizeRegion("  US-EAST\x00\n\u2603-LONG-REGION-TAG  "), "US-EAST-LONG-REG");
    assert.equal(sanitizeRegion("\x00\x07"), "");

    assert.equal(isWellFormedUnicode("Alice \u{1F3AE}"), true);
    assert.equal(isWellFormedUnicode("\ud800"), false);
    assert.equal(isWellFormedUnicode("\udfff"), false);
    assert.equal(isWellFormedUnicode("a\ud800b"), false);

    // Lone UTF-16 surrogates in host_name or region are rejected fail-closed.
    assert.equal(validateLobbyUpsertBody(samplePayload({ host_name: "\ud800" })).ok, false);
    assert.equal(validateLobbyUpsertBody(samplePayload({ region: "US\udc00" })).ok, false);

    // Unknown fields such as game_title, box_art, or rom_bytes are refused fail-closed.
    for (const badField of ["game_title", "title", "box_art", "rom_bytes", "ip"]) {
      const checked = validateLobbyUpsertBody({
        ...samplePayload(),
        [badField]: "forbidden",
      });
      assert.equal(checked.ok, false, `expected ${badField} to be rejected`);
    }

    // Invalid SHA-256 or seats out of bounds are rejected.
    assert.equal(validateLobbyUpsertBody(samplePayload({ rom_sha256: "not-hex" })).ok, false);
    assert.equal(validateLobbyUpsertBody(samplePayload({ seats_filled: 5, seats_max: 4 })).ok, false);
    assert.equal(validateLobbyUpsertBody(samplePayload({ seats_max: 1 })).ok, false);
    assert.equal(validateLobbyUpsertBody(samplePayload({ rom_sha256: "A".repeat(64) })).ok, true);

    // Optional cheats_enabled and in_match default to false and reject non-booleans.
    const omitted = validateLobbyUpsertBody(samplePayload());
    assert.equal(omitted.ok, true);
    if (omitted.ok) {
      assert.equal(omitted.value.cheats_enabled, false);
      assert.equal(omitted.value.in_match, false);
    }
    const explicit = validateLobbyUpsertBody(
      samplePayload({ cheats_enabled: true, in_match: true }),
    );
    assert.equal(explicit.ok, true);
    if (explicit.ok) {
      assert.equal(explicit.value.cheats_enabled, true);
      assert.equal(explicit.value.in_match, true);
    }
    assert.equal(validateLobbyUpsertBody(samplePayload({ cheats_enabled: "yes" })).ok, false);
    assert.equal(validateLobbyUpsertBody(samplePayload({ in_match: 1 })).ok, false);
  });

  it("supports public CRUD, enforces constant-time host auth, blocks private rooms, and leaks zero IPs", async () => {
    installMocks();
    const { env, rooms } = makeHarnessEnv({ CREATE_POW_BITS: "0" });
    const hostIp = "2001:db8:42:7::99";

    // Default private room cannot be listed in LOBBY.
    const priv = await createRoomViaWorker(env, rooms, hostIp, true);
    const privAttempt = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${priv.code}`, {
        method: "PUT",
        headers: {
          "cf-connecting-ip": hostIp,
          authorization: `Bearer ${priv.hostSecret}`,
          "content-type": "application/json",
        },
        body: JSON.stringify(samplePayload()),
      }),
      env as never,
    );
    assert.equal(privAttempt.status, 403);
    assert.equal(await privAttempt.text(), "private_room_cannot_be_listed");

    // Public room registers with valid host_secret.
    const pub = await createRoomViaWorker(env, rooms, hostIp, false);
    const createdAt = mockNowMs;

    // Guest / missing / wrong host_secret rejected fail-closed with 403.
    const noAuth = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "PUT",
        headers: { "cf-connecting-ip": "198.51.100.5", "content-type": "application/json" },
        body: JSON.stringify(samplePayload()),
      }),
      env as never,
    );
    assert.equal(noAuth.status, 403);

    const wrongAuth = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "PUT",
        headers: {
          "cf-connecting-ip": "198.51.100.5",
          authorization: "Bearer wrong-guest-secret",
          "content-type": "application/json",
        },
        body: JSON.stringify(samplePayload()),
      }),
      env as never,
    );
    assert.equal(wrongAuth.status, 403);

    // Non-existent room rejected with 404.
    const missingRoom = await worker.fetch(
      new Request("https://relay.fn64.app/lobby/ZZZ999", {
        method: "PUT",
        headers: {
          "cf-connecting-ip": hostIp,
          authorization: `Bearer ${pub.hostSecret}`,
          "content-type": "application/json",
        },
        body: JSON.stringify(samplePayload()),
      }),
      env as never,
    );
    assert.equal(missingRoom.status, 404);

    // Authenticated host registers with dirty host_name & region -> sanitized cleanly.
    const put1 = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "PUT",
        headers: {
          "cf-connecting-ip": hostIp,
          authorization: `Bearer ${pub.hostSecret}`,
          "content-type": "application/json",
        },
        body: JSON.stringify(
          samplePayload({
            rom_sha256: ROM_A.toUpperCase(),
            host_name: "\x00Host\x07\r\nName\u202E12345678901234567890",
            region: "US-EAST\x00\u2603",
          }),
        ),
      }),
      env as never,
    );
    assert.equal(put1.status, 200);
    const listed1 = (await put1.json()) as Record<string, unknown>;
    assert.equal(listed1.room_code, pub.code);
    assert.equal(listed1.rom_sha256, ROM_A);
    assert.equal(listed1.host_name, "HostName1234567890123456");
    assert.equal(listed1.region, "US-EAST");
    assert.equal(listed1.cheats_enabled, false);
    assert.equal(listed1.in_match, false);
    assert.equal(listed1.created_at_ms, createdAt);
    assert.equal(listed1.updated_at_ms, createdAt);

    // Heartbeat / update preserves created_at_ms and updates seats, cheats_enabled, in_match, and updated_at_ms.
    mockNowMs += 30_000;
    const put2 = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "PUT",
        headers: {
          "cf-connecting-ip": hostIp,
          authorization: `Bearer ${pub.hostSecret}`,
          "content-type": "application/json",
        },
        body: JSON.stringify(
          samplePayload({
            seats_filled: 2,
            voice_enabled: true,
            cheats_enabled: true,
            in_match: true,
          }),
        ),
      }),
      env as never,
    );
    assert.equal(put2.status, 200);
    const listed2 = (await put2.json()) as Record<string, unknown>;
    assert.equal(listed2.created_at_ms, createdAt);
    assert.equal(listed2.updated_at_ms, createdAt + 30_000);
    assert.equal(listed2.seats_filled, 2);
    assert.equal(listed2.voice_enabled, true);
    assert.equal(listed2.cheats_enabled, true);
    assert.equal(listed2.in_match, true);

    // GET /lobby filters by rom_sha256 and protocol_version and leaks ZERO IP addresses.
    const getAll = await worker.fetch(
      new Request("https://relay.fn64.app/lobby", {
        headers: { "cf-connecting-ip": "198.51.100.77" },
      }),
      env as never,
    );
    assert.equal(getAll.status, 200);
    const rawJson = await getAll.text();
    assert.ok(!rawJson.includes("2001"), "IPv6 prefix must never appear in GET /lobby");
    assert.ok(!rawJson.includes("ipBucket"), "internal ipBucket key must never leak");
    assert.ok(!rawJson.includes(pub.hostSecret), "host secret must never leak");
    const bodyAll = JSON.parse(rawJson) as { rooms: Record<string, unknown>[]; total: number };
    assert.equal(bodyAll.total, 1);
    assert.equal(bodyAll.rooms[0].room_code, pub.code);

    const getMatch = await worker.fetch(
      new Request(
        `https://relay.fn64.app/lobby?rom_sha256=${ROM_A}&protocol_version=32&room_protocol_version=3`,
        { headers: { "cf-connecting-ip": "198.51.100.77" } },
      ),
      env as never,
    );
    assert.equal(((await getMatch.json()) as { total: number }).total, 1);

    const getWrongRom = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby?rom_sha256=${ROM_B}`, {
        headers: { "cf-connecting-ip": "198.51.100.77" },
      }),
      env as never,
    );
    assert.equal(((await getWrongRom.json()) as { total: number }).total, 0);

    const getWrongProto = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby?rom_sha256=${ROM_A}&protocol_version=31`, {
        headers: { "cf-connecting-ip": "198.51.100.77" },
      }),
      env as never,
    );
    assert.equal(((await getWrongProto.json()) as { total: number }).total, 0);

    // Invalid filter rejected with 400.
    const badFilter = await worker.fetch(
      new Request("https://relay.fn64.app/lobby?rom_sha256=deadbeef", {
        headers: { "cf-connecting-ip": "198.51.100.77" },
      }),
      env as never,
    );
    assert.equal(badFilter.status, 400);

    // Guest DELETE with wrong secret fails closed (403); listing remains intact.
    const guestDelete = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "DELETE",
        headers: {
          "cf-connecting-ip": "198.51.100.77",
          authorization: "Bearer wrong-secret",
        },
      }),
      env as never,
    );
    assert.equal(guestDelete.status, 403);

    // Host DELETE succeeds and removes listing.
    const hostDelete = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "DELETE",
        headers: {
          "cf-connecting-ip": hostIp,
          authorization: `Bearer ${pub.hostSecret}`,
        },
      }),
      env as never,
    );
    assert.equal(hostDelete.status, 200);
    const afterDelete = (await (
      await worker.fetch(
        new Request("https://relay.fn64.app/lobby", {
          headers: { "cf-connecting-ip": "198.51.100.77" },
        }),
        env as never,
      )
    ).json()) as { total: number };
    assert.equal(afterDelete.total, 0);
  });

  it("enforces per-IP cap, max-entries cap, GET /lobby rate limit, TTL alarm eviction, and auto-unlist on room close", async () => {
    installMocks();
    const { env, rooms, lobbies } = makeHarnessEnv({
      CREATE_POW_BITS: "0",
      MAX_LOBBY_ENTRIES: "3",
      MAX_LOBBY_LISTINGS_PER_IP: "2",
      LOBBY_LISTING_TTL_MS: String(DEFAULT_LOBBY_LISTING_TTL_MS),
      MAX_LOBBY_QUERIES_PER_WINDOW: "3",
    });

    const ip1a = "2001:db8:aaaa:0001::1";
    const ip1b = "2001:db8:aaaa:0001::2"; // same /64 bucket as ip1a
    const ip2 = "198.51.100.20";
    const ip3 = "198.51.100.30";

    const r1 = await createRoomViaWorker(env, rooms, ip1a, false);
    const r2 = await createRoomViaWorker(env, rooms, ip1b, false);
    const r3 = await createRoomViaWorker(env, rooms, ip1b, false);
    const r4 = await createRoomViaWorker(env, rooms, ip2, false);
    const r5 = await createRoomViaWorker(env, rooms, ip3, false);

    const put = (code: string, secret: string, ip: string, rom = ROM_A) =>
      worker.fetch(
        new Request(`https://relay.fn64.app/lobby/${code}`, {
          method: "PUT",
          headers: {
            "cf-connecting-ip": ip,
            authorization: `Bearer ${secret}`,
            "content-type": "application/json",
          },
          body: JSON.stringify(samplePayload({ rom_sha256: rom })),
        }),
        env as never,
      );

    // 2 listings from same IPv6 /64 succeed; 3rd hits per-IP cap (429).
    assert.equal((await put(r1.code, r1.hostSecret, ip1a)).status, 200);
    assert.equal((await put(r2.code, r2.hostSecret, ip1b)).status, 200);
    assert.equal((await put(r3.code, r3.hostSecret, ip1b)).status, 429);

    // Heartbeat on existing listing still succeeds while at per-IP cap.
    assert.equal((await put(r1.code, r1.hostSecret, ip1a)).status, 200);

    // 3rd total listing from distinct IP fills MAX_LOBBY_ENTRIES=3; 4th hits 503.
    assert.equal((await put(r4.code, r4.hostSecret, ip2, ROM_B)).status, 200);
    assert.equal((await put(r5.code, r5.hostSecret, ip3, ROM_B)).status, 503);

    // Auto-unlist when host disconnects from r4 (even after DO hibernation).
    const r4Hibernated = new RelayRoom(r4.roomEntry.ctx as never, env as never);
    await r4.roomEntry.ctx.ready();
    await r4Hibernated.webSocketClose(r4.hostWs as never, 1000, "host closed", true);
    r4.hostWs.finishClose();

    // Now r5 can list cleanly because r4 auto-unlisted.
    assert.equal((await put(r5.code, r5.hostSecret, ip3, ROM_B)).status, 200);

    // GET /lobby rate limiting (3 queries allowed per 60s window, 4th returns 429).
    for (let i = 0; i < 3; i++) {
      const res = await worker.fetch(
        new Request("https://relay.fn64.app/lobby", {
          headers: { "cf-connecting-ip": "203.0.113.10" },
        }),
        env as never,
      );
      assert.equal(res.status, 200);
    }
    const rateLimited = await worker.fetch(
      new Request("https://relay.fn64.app/lobby", {
        headers: { "cf-connecting-ip": "203.0.113.10" },
      }),
      env as never,
    );
    assert.equal(rateLimited.status, 429);

    // Advance past query window -> query allowed again.
    mockNowMs += LOBBY_QUERY_WINDOW_MS;
    const afterWindow = await worker.fetch(
      new Request("https://relay.fn64.app/lobby", {
        headers: { "cf-connecting-ip": "203.0.113.10" },
      }),
      env as never,
    );
    assert.equal(afterWindow.status, 200);

    // Heartbeat r5 at +60s while r1 & r2 go silent; verify throttled alarm does not spam setAlarm.
    const lobbyState = lobbies.get("global")!;
    const alarmsBeforeHeartbeat = lobbyState.ctx.storage.setAlarmCalls;
    assert.equal((await put(r5.code, r5.hostSecret, ip3, ROM_B)).status, 200);
    assert.equal(
      lobbyState.ctx.storage.setAlarmCalls,
      alarmsBeforeHeartbeat,
      "heartbeat should not rewrite an already-earlier scheduled alarm",
    );

    // Advance past 90s TTL for r1 & r2 (still within r5's renewed TTL) and trigger alarm.
    mockNowMs += 31_000;
    await lobbyState.obj.alarm();
    const afterPartialExpiry = await lobbyState.obj.listRooms();
    assert.equal(afterPartialExpiry.total, 1);
    assert.equal(afterPartialExpiry.rooms[0].room_code, r5.code);
    assert.ok(
      lobbyState.ctx.storage.alarmAt !== null &&
        lobbyState.ctx.storage.alarmAt >= mockNowMs + LOBBY_ALARM_MIN_INTERVAL_MS,
      "next alarm should be scheduled with throttling",
    );

    // Advance past r5's TTL and trigger alarm -> storage and alarm cleaned up completely.
    mockNowMs += DEFAULT_LOBBY_LISTING_TTL_MS;
    await lobbyState.obj.alarm();
    assert.equal((await lobbyState.obj.listRooms()).total, 0);
    assert.equal(lobbyState.ctx.storage.keys().length, 0);
    assert.equal(lobbyState.ctx.storage.alarmAt, null);
  });

  it("rejects lone UTF-16 surrogate JSON with 400, rate-limits PUT/DELETE before waking RelayRoom, and skips redundant unchanged heartbeats within 10s", async () => {
    installMocks();
    const { env, rooms, lobbies } = makeHarnessEnv({
      CREATE_POW_BITS: "0",
      MAX_LOBBY_MUTATIONS_PER_WINDOW: "4",
    });

    const hostIp = "198.51.100.40";
    const pub = await createRoomViaWorker(env, rooms, hostIp, false);

    // 1. Raw JSON containing lone UTF-16 surrogate `"host_name": "\ud800"` is rejected with 400.
    const loneSurrogateBody = `{"rom_sha256":"${ROM_A}","protocol_version":32,"room_protocol_version":3,"region":"US-EAST","seats_filled":1,"seats_max":4,"cold_aot_ready":true,"voice_enabled":false,"host_name":"\\ud800"}`;
    const surrogateRes = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
        method: "PUT",
        headers: {
          "cf-connecting-ip": hostIp,
          authorization: `Bearer ${pub.hostSecret}`,
          "content-type": "application/json",
        },
        body: loneSurrogateBody,
      }),
      env as never,
    );
    assert.equal(surrogateRes.status, 400);

    // 2. Register room cleanly, then send an unchanged heartbeat within 10s -> 200 with ZERO storage writes!
    const validPut = (overrides: Record<string, unknown> = {}) =>
      worker.fetch(
        new Request(`https://relay.fn64.app/lobby/${pub.code}`, {
          method: "PUT",
          headers: {
            "cf-connecting-ip": hostIp,
            authorization: `Bearer ${pub.hostSecret}`,
            "content-type": "application/json",
          },
          body: JSON.stringify(samplePayload(overrides)),
        }),
        env as never,
      );

    const firstPut = await validPut();
    assert.equal(firstPut.status, 200);
    const firstListing = (await firstPut.json()) as { updated_at_ms: number };
    const lobbyState = lobbies.get("global")!;
    const putsAfterFirst = lobbyState.ctx.storage.putCalls;
    const alarmsAfterFirst = lobbyState.ctx.storage.setAlarmCalls;

    mockNowMs += MIN_UNCHANGED_HEARTBEAT_REWRITE_MS - 1_000;
    const rapidHeartbeat = await validPut();
    assert.equal(rapidHeartbeat.status, 200);
    const rapidListing = (await rapidHeartbeat.json()) as { updated_at_ms: number };
    assert.equal(rapidListing.updated_at_ms, firstListing.updated_at_ms);
    assert.equal(
      lobbyState.ctx.storage.putCalls,
      putsAfterFirst,
      "unchanged heartbeat within 10s must skip redundant DO storage writes",
    );
    assert.equal(
      lobbyState.ctx.storage.setAlarmCalls,
      alarmsAfterFirst,
      "unchanged heartbeat within 10s must skip redundant alarm writes",
    );

    // A changed field (seats_filled=2) DOES persist immediately even within 10s!
    const changedPut = await validPut({ seats_filled: 2 });
    assert.equal(changedPut.status, 200);
    assert.equal(lobbyState.ctx.storage.putCalls, putsAfterFirst + 1);

    // 3. Mutation rate limit (4/60s) rejects excess PUT & DELETE with 429 BEFORE waking RelayRoom!
    const floodIp = "203.0.113.55";
    const neverWokenCode = "QWE234";
    assert.equal(rooms.has(neverWokenCode), false);
    for (let i = 0; i < 4; i++) {
      const probe = await worker.fetch(
        new Request(`https://relay.fn64.app/lobby/ZZZ99${i + 2}`, {
          method: "DELETE",
          headers: {
            "cf-connecting-ip": floodIp,
            authorization: "Bearer bogus-secret",
          },
        }),
        env as never,
      );
      assert.equal(probe.status, 404);
    }
    const cappedPut = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${neverWokenCode}`, {
        method: "PUT",
        headers: {
          "cf-connecting-ip": floodIp,
          authorization: "Bearer bogus-secret",
          "content-type": "application/json",
        },
        body: JSON.stringify(samplePayload()),
      }),
      env as never,
    );
    assert.equal(cappedPut.status, 429);
    assert.equal(
      rooms.has(neverWokenCode),
      false,
      "rate-limited PUT must return 429 before waking RelayRoom",
    );

    const cappedDelete = await worker.fetch(
      new Request(`https://relay.fn64.app/lobby/${neverWokenCode}`, {
        method: "DELETE",
        headers: {
          "cf-connecting-ip": floodIp,
          authorization: "Bearer bogus-secret",
        },
      }),
      env as never,
    );
    assert.equal(cappedDelete.status, 429);
    assert.equal(
      rooms.has(neverWokenCode),
      false,
      "rate-limited DELETE must return 429 before waking RelayRoom",
    );

    // After mutation window elapses, requests resume cleanly.
    mockNowMs += LOBBY_MUTATION_WINDOW_MS;
    const afterWindow = await validPut();
    assert.equal(afterWindow.status, 200);
  });
});

describe("Worker edge admission", () => {
  const ws = { upgrade: "websocket" };
  const auth = { authorization: "Bearer host-token" };
  const put = { method: "PUT", headers: auth };
  const create = "/room?role=host";
  const room = "/room/ABC234";
  const listing = "/lobby/ABC234";
  const body = JSON.stringify({
    rom_sha256: "a".repeat(64), protocol_version: 32, room_protocol_version: 3,
    seats_filled: 1, seats_max: 4, cold_aot_ready: true, voice_enabled: false,
  });

  function edgeHarness() {
    installMocks();
    const { env, rooms, calls } = makeHarnessEnv();
    const send = (path: string, init?: RequestInit) =>
      worker.fetch(new Request("https://relay.fn64.app" + path, init), env as never);
    return { calls, env, rooms, send };
  }

  const denied: [string, RequestInit, number][] = [
    ["/health", { method: "POST" }, 405],
    ["/challenge", { method: "HEAD" }, 405],
    ["/lobby", { method: "PUT" }, 405],
    [listing, {}, 405],
    [create, { method: "POST", headers: ws }, 405],
    [room, { method: "DELETE", headers: ws }, 405],
    ["/challenge/", {}, 404],
    ["/room/", { headers: ws }, 404],
    [room + "/extra", { headers: ws }, 404],
    [listing + "/extra", put, 404],
    ["/rooms", { headers: ws }, 404],
    ["/room/AB23", { headers: ws }, 400],
    ["/room/ABC2345", { headers: ws }, 400],
    ["/room/ABC10I", { headers: ws }, 400],
    ["/room/ABC%2F4", { headers: ws }, 400],
    ["/lobby/ABC23O", { method: "DELETE", headers: auth }, 400],
    ["/health?key=abc", {}, 400],
    ["/challenge?bits=0", {}, 400],
    ["/challenge", { headers: ws }, 400],
    ["/challenge", { headers: auth }, 400],
    ["/challenge", { headers: { "x-fn64-pow": "bad" } }, 400],
    ["/lobby", { headers: { "x-fn64-client-id": "bad!" } }, 400],
    ["/lobby", { headers: ws }, 400],
    ["/lobby?rom_sha256=short", {}, 400],
    ["/lobby?protocol_version=65536", {}, 400],
    ["/lobby?room_protocol_version=-1", {}, 400],
    ["/lobby?region=US%00", {}, 400],
    ["/lobby?region=US&region=EU", {}, 400],
    ["/lobby?region=" + "a".repeat(17), {}, 400],
    ["/lobby?unknown=1", {}, 400],
    [listing + "?key=abc", { ...put, body }, 400],
    ["/room", { headers: ws }, 400],
    [create + "&private=true", { headers: ws }, 400],
    [room + "?role=guest", { headers: ws }, 400],
    [room + "?role=join&role=host", { headers: ws }, 400],
    [room + "?private=0", { headers: ws }, 400],
    [room + "?psk=abc", { headers: ws }, 400],
    [room, {}, 426],
    [create, { headers: { upgrade: "h2c" } }, 426],
    [room, { headers: { upgrade: "websocket, h2c" } }, 426],
    [room, { headers: { ...ws, "x-fn64-client-id": "a".repeat(65) } }, 400],
    [room, { headers: { ...ws, "x-fn64-pow": "bad" } }, 400],
    [room, { headers: { ...ws, authorization: "Basic abc" } }, 400],
    [room, { headers: { ...ws, authorization: "Bearer a/b" } }, 400],
    [room + "?role=host", { headers: ws }, 403],
    [listing, { method: "DELETE" }, 403],
    [listing, { method: "DELETE", headers: { authorization: "Bearer bad!" } }, 400],
    [create, { headers: ws }, 428],
    [create, { headers: { ...ws, "x-fn64-pow": "bad" } }, 403],
    [create, { headers: { ...ws, "x-fn64-pow": "0".repeat(32) + ":0" } }, 403],
    [room, { headers: { ...ws, "content-length": "1" } }, 413],
    ["/challenge", { headers: { "content-length": "1" } }, 413],
    [listing, { method: "DELETE", headers: auth, body: "x" }, 413],
    [listing, { ...put, body, headers: { ...auth, "content-length": "-1" } }, 400],
    [listing, { ...put, body, headers: { ...auth, "content-length": "2049" } }, 413],
    [listing, { ...put, body, headers: { ...auth, "content-length": "1" } }, 400],
    [listing, { ...put, body: "x".repeat(2049) }, 413],
    [listing, { ...put, body: new Uint8Array([255]) }, 400],
    [listing, { ...put, body: "{" }, 400],
    [listing, { ...put, body: "{}" }, 400],
    [listing, { ...put, body: JSON.stringify({ ...JSON.parse(body), extra: true }) }, 400],
  ];

  for (const [i, [path, init, status]] of denied.entries()) {
    it(`rejects case ${i} (${init.method ?? "GET"} ${path}) before any DO lookup`, async () => {
      const { send, calls } = edgeHarness();
      const res = await send(path, init);
      assert.deepEqual({ status: res.status, calls }, { status, calls: [] });
    });
  }

  it("cancels an oversized streamed PUT even if the declared length is small", async () => {
    const { send, calls } = edgeHarness();
    let cancelled = false;
    const stream = new ReadableStream({
      start(controller) {
        controller.enqueue(new Uint8Array(2048));
        controller.enqueue(new Uint8Array(1));
        controller.enqueue(new Uint8Array(1));
      },
      pull(controller) {
        controller.close();
      },
      cancel() { cancelled = true; },
    });
    const res = await send(listing, {
      ...put, body: stream, duplex: "half", headers: { ...auth, "content-length": "10" },
    });
    assert.equal(res.status, 413);
    assert.equal(cancelled, true);
    assert.deepEqual(calls, []);
  });

  it("accepts a zero-byte DELETE stream from the Workers runtime", async () => {
    const { send, calls } = edgeHarness();
    const response = await send(listing, { method: "DELETE", headers: auth, body: "" });
    assert.equal(response.status, 404);
    assert.deepEqual(calls, [
      "JOIN_LIMITS.idFromName", "JOIN_LIMITS.get", "ROOMS.idFromName", "ROOMS.get",
    ]);
  });

  it("passes valid private room upgrades through the binding and checks the key in the room", async () => {
    const { env, send, calls, rooms } = edgeHarness();
    env.CREATE_POW_BITS = "0";
    let checks = 0;
    env.RATE_LIMIT_ROOM = { async limit() { checks++; return { success: true }; } };
    const host = await createRoomViaWorker(env, rooms, "192.0.2.12", true);
    const path = "/room/" + host.code.toLowerCase();
    const missing = await send(path, { headers: ws });
    assert.equal(missing.status, 403);
    const joined = await send(path + "?role=join", {
      headers: {
        upgrade: "WebSocket",
        authorization: "Bearer " + host.joinKey,
        "x-fn64-client-id": "guest-1",
      },
    });
    assert.equal(joined.status, 101);
    assert.equal(checks, 3);
    assert.equal(calls.filter(c => c === "ROOMS.fetch").length, 3);
    assert.equal(rooms.size, 1);
    assert.equal(host.roomEntry.ctx.openWebSockets().length, 2);
  });

  it("sheds each route group by normalized bucket with zero DO calls", async () => {
    const { env, calls, send } = edgeHarness();
    const checked: string[] = [];
    for (const group of ["CHALLENGE", "LOBBY", "ROOM"]) {
      env["RATE_LIMIT_" + group] = {
        async limit({ key }: { key: string }) {
          checked.push(group + "/" + key);
          return { success: false };
        },
      };
    }
    env.CREATE_POW_BITS = "0";
    const health = await send("/health");
    assert.equal(health.status, 200);
    assert.deepEqual(await health.json(), { status: "ok", service: "fn64-relay" });
    assert.deepEqual(checked, []);
    const routes: [string, RequestInit, string][] = [
      ["/challenge", {}, "CHALLENGE"],
      ["/lobby", {}, "LOBBY"],
      [listing, { ...put, body }, "LOBBY"],
      [listing, { method: "DELETE", headers: auth }, "LOBBY"],
      [create, { headers: ws }, "ROOM"],
      [room, { headers: ws }, "ROOM"],
    ];
    for (const [path, init, group] of routes) {
      const headers = new Headers(init.headers);
      headers.set("cf-connecting-ip", "2001:db8:abcd:12::123");
      const res = await send(path, { ...init, headers });
      assert.equal(res.status, 429);
      assert.deepEqual(checked.splice(0), [group + "/2001:0db8:abcd:0012::/64"]);
      assert.deepEqual(calls, []);
    }
  });

  it("allows bounded requests and logs only aggregate fields across both gates", async () => {
    const { env, calls, send } = edgeHarness();
    const ip = "192.0.2.88";
    const headers = { ...auth, "cf-connecting-ip": ip };
    env.MAX_LOBBY_MUTATIONS_PER_WINDOW = "1";
    env.RATE_LIMIT_LOBBY = {
      async limit({ key }: { key: string }) {
        assert.equal(key, ip);
        return { success: true };
      },
    };
    assert.equal((await send(listing + "?key=value#psk=secret", { ...put, headers, body })).status, 400);
    assert.equal((await send(listing, { ...put, headers, body: body.padEnd(2048) })).status, 404);
    assert.equal((await send(listing, { ...put, headers, body })).status, 429);
    assert.deepEqual(calls, [
      "JOIN_LIMITS.idFromName", "JOIN_LIMITS.get", "ROOMS.idFromName", "ROOMS.get",
      "JOIN_LIMITS.idFromName", "JOIN_LIMITS.get",
    ]);
    assert.deepEqual(edgeEvents, [
      [{ event: "relay_edge", route: "lobby", status: 400, edge_reject: 1, do_wakes: 0 }],
      [{ event: "relay_edge", route: "lobby", status: 404, edge_reject: 0, do_wakes: 2 }],
      [{ event: "relay_edge", route: "lobby", status: 429, edge_reject: 0, do_wakes: 1 }],
    ]);
  });
});
