import { DurableObject } from "cloudflare:workers";
import type { Env } from "./index";

const CTRL_MAGIC = 0xf6;
const DATA_MAGIC = 0xf7;
const CTRL_ASSIGN_ID = 0x01;
const CTRL_PEER_JOINED = 0x02;
const CTRL_PEER_LEFT = 0x03;
const CTRL_ROOM_CREATED = 0x04;
const BROADCAST_PEER = 0xff;

const ROOM_META_KEY = "room";
/** Minimum interval between DO alarm updates during active message traffic. */
export const ALARM_THROTTLE_MS = 60_000;

interface PeerAttachment {
  peerId: number;
  ipBucket: string;
  removed?: boolean;
}

interface PeerState {
  peerId: number;
  ipBucket: string;
  ws: WebSocket;
  windowStartMs: number;
  windowCount: number;
}

interface RoomMeta {
  hostSecret: string;
  joinKey: string;
  lastGuestId: number;
  lastActivityMs: number;
  lastAlarmSetMs: number;
}

function randomSecret(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** Compares without revealing how many leading characters matched. */
function secretsMatch(expected: string, offered: string): boolean {
  if (expected.length !== offered.length) return false;
  let diff = 0;
  for (let i = 0; i < expected.length; i++) {
    diff |= expected.charCodeAt(i) ^ offered.charCodeAt(i);
  }
  return diff === 0;
}

/** A refusal that counts toward the caller's failed-join limit. */
function failedJoin(message: string, status: number): Response {
  return new Response(message, { status, headers: { "x-fn64-failed-join": "1" } });
}

function roomCreatedFrame(code: string, hostSecret: string, joinKey: string): Uint8Array {
  const text = new TextEncoder();
  const parts = [text.encode(code)];
  for (const secret of [hostSecret, joinKey]) {
    parts.push(new Uint8Array([secret.length]), text.encode(secret));
  }
  return new Uint8Array([CTRL_MAGIC, CTRL_ROOM_CREATED, ...parts.flatMap((part) => [...part])]);
}

function isPeerAttachment(value: unknown): value is PeerAttachment {
  if (typeof value !== "object" || value === null) return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.peerId === "number" &&
    typeof candidate.ipBucket === "string" &&
    (candidate.removed === undefined || typeof candidate.removed === "boolean")
  );
}

function isTombstoned(ws: WebSocket): boolean {
  const attachment = ws.deserializeAttachment();
  return isPeerAttachment(attachment) && attachment.removed === true;
}

function tombstoneSocket(ws: WebSocket, fallback?: { peerId: number; ipBucket: string }): void {
  const attachment = ws.deserializeAttachment();
  const base = isPeerAttachment(attachment) ? attachment : fallback;
  if (!base || (isPeerAttachment(attachment) && attachment.removed === true)) return;
  try {
    ws.serializeAttachment({
      peerId: base.peerId,
      ipBucket: base.ipBucket,
      removed: true,
    } satisfies PeerAttachment);
  } catch {
    // Socket may already be fully closed.
  }
}

function safeSend(ws: WebSocket, payload: Uint8Array): void {
  try {
    ws.send(payload);
  } catch {
    // Peer socket may already be closing; disconnect cleanup runs via close/error.
  }
}

function safeClose(ws: WebSocket, code: number, reason: string): void {
  const validCode =
    code >= 1000 && code <= 4999 && code !== 1005 && code !== 1006 && code !== 1015
      ? code
      : 1000;
  try {
    ws.close(validCode, reason);
  } catch {
    // Socket may already be closed.
  }
}

export class RelayRoom extends DurableObject<Env> {
  private peers = new Map<number, PeerState>();
  private wsToPeer = new Map<WebSocket, PeerState>();
  private ipCounts = new Map<string, number>();
  /** Null until a host creates the room, and again once everyone has left. */
  private hostSecret: string | null = null;
  /** Empty when the room code alone admits a guest. */
  private joinKey = "";
  private lastGuestId = 0;
  private lastActivityMs = Date.now();
  private lastAlarmSetMs = 0;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.ctx.blockConcurrencyWhile(async () => {
      await this.hydrate();
    });
  }

  private maxPeers(): number {
    return Math.max(2, Math.min(4, Number(this.env.MAX_PEERS_PER_ROOM ?? "4")));
  }

  private maxPayloadBytes(): number {
    return Math.max(1024, Math.min(143360, Number(this.env.MAX_PAYLOAD_BYTES ?? "143360")));
  }

  private idleTtlMs(): number {
    return Math.max(10_000, Number(this.env.ROOM_IDLE_TTL_MS ?? "600000"));
  }

  private maxConnsPerIp(): number {
    return Math.max(1, Number(this.env.MAX_CONNS_PER_IP ?? "16"));
  }

  private maxMsgsPerSec(): number {
    return Math.max(10, Number(this.env.MAX_MSGS_PER_SEC ?? "240"));
  }

  private activeSockets(): WebSocket[] {
    return this.ctx.getWebSockets().filter((ws) => {
      const attachment = ws.deserializeAttachment();
      return isPeerAttachment(attachment) && attachment.removed !== true;
    });
  }

  private async hydrate(): Promise<void> {
    this.peers.clear();
    this.wsToPeer.clear();
    this.ipCounts.clear();

    const sockets = this.activeSockets();
    const meta = await this.ctx.storage.get<RoomMeta>(ROOM_META_KEY);
    const now = Date.now();

    if (sockets.length === 0) {
      this.hostSecret = null;
      this.joinKey = "";
      this.lastGuestId = 0;
      this.lastActivityMs = now;
      this.lastAlarmSetMs = 0;
      if (meta !== undefined) {
        await this.ctx.storage.deleteAlarm();
        await this.ctx.storage.deleteAll();
      }
      return;
    }

    if (meta) {
      this.hostSecret = meta.hostSecret;
      this.joinKey = meta.joinKey;
      this.lastGuestId = meta.lastGuestId;
      this.lastActivityMs = meta.lastActivityMs;
      this.lastAlarmSetMs = meta.lastAlarmSetMs;
    }

    for (const ws of sockets) {
      const attachment = ws.deserializeAttachment();
      if (!isPeerAttachment(attachment) || attachment.removed === true) continue;
      const peer: PeerState = {
        peerId: attachment.peerId,
        ipBucket: attachment.ipBucket,
        ws,
        windowStartMs: now,
        windowCount: 0,
      };
      this.peers.set(peer.peerId, peer);
      this.wsToPeer.set(ws, peer);
      this.ipCounts.set(peer.ipBucket, (this.ipCounts.get(peer.ipBucket) ?? 0) + 1);
    }
  }

  private async saveMeta(): Promise<void> {
    if (this.hostSecret === null) return;
    const meta: RoomMeta = {
      hostSecret: this.hostSecret,
      joinKey: this.joinKey,
      lastGuestId: this.lastGuestId,
      lastActivityMs: this.lastActivityMs,
      lastAlarmSetMs: this.lastAlarmSetMs,
    };
    await this.ctx.storage.put(ROOM_META_KEY, meta);
  }

  private async clearRoomStorage(): Promise<void> {
    this.hostSecret = null;
    this.joinKey = "";
    this.lastGuestId = 0;
    this.lastAlarmSetMs = 0;
    await this.ctx.storage.deleteAlarm();
    await this.ctx.storage.deleteAll();
  }

  async fetch(request: Request): Promise<Response> {
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426 });
    }

    const action = request.headers.get("x-fn64-action");
    const secret = request.headers.get("x-fn64-secret") ?? "";
    const ipBucket = request.headers.get("x-fn64-ip-bucket") ?? "unknown";

    const currentIpCount = this.ipCounts.get(ipBucket) ?? 0;
    if (currentIpCount >= this.maxConnsPerIp()) {
      return new Response("Per-IP connection cap exceeded", { status: 429 });
    }

    let peerId: number;
    let created: Uint8Array | null = null;
    let metaChanged = false;
    if (action === "create") {
      if (this.hostSecret !== null) {
        return new Response("Room code in use", { status: 409 });
      }
      peerId = 0;
      this.hostSecret = randomSecret();
      this.joinKey = request.headers.get("x-fn64-private") === "1" ? randomSecret() : "";
      this.lastGuestId = 0;
      const code = request.headers.get("x-fn64-room-code") ?? "";
      created = roomCreatedFrame(code, this.hostSecret, this.joinKey);
      metaChanged = true;
    } else if (this.hostSecret === null) {
      return failedJoin("Room not found", 404);
    } else if (action === "host") {
      if (!secretsMatch(this.hostSecret, secret)) {
        return failedJoin("Host secret required", 403);
      }
      if (this.peers.has(0)) {
        return new Response("Room already has a host", { status: 409 });
      }
      peerId = 0;
    } else {
      if (this.joinKey !== "" && !secretsMatch(this.joinKey, secret)) {
        return failedJoin("Join key required", 403);
      }
      if (!this.peers.has(0)) {
        return new Response("Room has no active host", { status: 404 });
      }
      peerId = this.allocateGuestId();
      if (peerId < 0) {
        return new Response("Room is full", { status: 409 });
      }
      metaChanged = true;
    }

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    this.ctx.acceptWebSocket(server);
    const attachment: PeerAttachment = { peerId, ipBucket };
    server.serializeAttachment(attachment);

    const now = Date.now();
    const peer: PeerState = {
      peerId,
      ipBucket,
      ws: server,
      windowStartMs: now,
      windowCount: 0,
    };

    // Notify existing peers of the joiner and tell the joiner its assigned ID + existing peers.
    const existingIds = Array.from(this.peers.keys());
    this.peers.set(peerId, peer);
    this.wsToPeer.set(server, peer);
    this.ipCounts.set(ipBucket, currentIpCount + 1);

    const alarmUpdated = await this.touchActivityAsync(now);
    if (metaChanged && !alarmUpdated) {
      await this.saveMeta();
    }

    safeSend(server, new Uint8Array([CTRL_MAGIC, CTRL_ASSIGN_ID, peerId]));
    if (created) safeSend(server, created);
    for (const existingId of existingIds) {
      safeSend(server, new Uint8Array([CTRL_MAGIC, CTRL_PEER_JOINED, existingId]));
      const existing = this.peers.get(existingId);
      if (existing) {
        safeSend(existing.ws, new Uint8Array([CTRL_MAGIC, CTRL_PEER_JOINED, peerId]));
      }
    }

    return new Response(null, { status: 101, webSocket: client });
  }

  /**
   * Frames already on their way to a peer who left must not reach a newcomer,
   * so an ID returns only after all the others had their turn.
   */
  private allocateGuestId(): number {
    if (this.peers.size >= this.maxPeers()) return -1;
    let id = this.lastGuestId;
    do {
      id = (id % (BROADCAST_PEER - 1)) + 1;
    } while (this.peers.has(id));
    this.lastGuestId = id;
    return id;
  }

  private resolvePeer(ws: WebSocket): PeerState | null {
    const cached = this.wsToPeer.get(ws);
    if (cached) return cached;
    const attachment = ws.deserializeAttachment();
    if (!isPeerAttachment(attachment) || attachment.removed === true) return null;
    const peer: PeerState = {
      peerId: attachment.peerId,
      ipBucket: attachment.ipBucket,
      ws,
      windowStartMs: Date.now(),
      windowCount: 0,
    };
    this.peers.set(peer.peerId, peer);
    this.wsToPeer.set(ws, peer);
    this.ipCounts.set(peer.ipBucket, (this.ipCounts.get(peer.ipBucket) ?? 0) + 1);
    return peer;
  }

  async webSocketMessage(ws: WebSocket, raw: string | ArrayBuffer): Promise<void> {
    const sender = this.resolvePeer(ws);
    if (!sender) {
      // Tombstoned CLOSING socket: drop immediately with zero forwarding or storage work.
      if (!isTombstoned(ws)) {
        safeClose(ws, 1011, "missing peer attachment");
      }
      return;
    }

    const now = Date.now();
    if (now - sender.windowStartMs >= 1000) {
      sender.windowStartMs = now;
      sender.windowCount = 0;
    }
    sender.windowCount += 1;
    if (sender.windowCount > this.maxMsgsPerSec()) {
      safeClose(ws, 1008, "message rate limit exceeded");
      await this.removePeer(ws);
      return;
    }

    if (!(raw instanceof ArrayBuffer)) {
      safeClose(ws, 1003, "binary frames only");
      await this.removePeer(ws);
      return;
    }
    if (raw.byteLength < 2 || raw.byteLength > this.maxPayloadBytes()) {
      safeClose(ws, 1009, "frame payload size out of bounds");
      await this.removePeer(ws);
      return;
    }

    const view = new Uint8Array(raw);
    if (view[0] !== DATA_MAGIC) {
      safeClose(ws, 1008, "invalid relay frame header");
      await this.removePeer(ws);
      return;
    }

    this.touchActivity(now);
    const dest = view[1];
    const forwarded = new Uint8Array(view.byteLength);
    forwarded[0] = DATA_MAGIC;
    forwarded[1] = sender.peerId;
    forwarded.set(view.subarray(2), 2);

    if (dest === BROADCAST_PEER) {
      for (const [id, peer] of this.peers) {
        if (id !== sender.peerId) {
          safeSend(peer.ws, forwarded);
        }
      }
    } else {
      const target = this.peers.get(dest);
      if (target && target.peerId !== sender.peerId) {
        safeSend(target.ws, forwarded);
      }
    }
  }

  async webSocketClose(
    ws: WebSocket,
    code: number,
    reason: string,
    _wasClean: boolean,
  ): Promise<void> {
    safeClose(ws, code, reason);
    await this.removePeer(ws);
  }

  async webSocketError(ws: WebSocket, _error: unknown): Promise<void> {
    safeClose(ws, 1011, "socket error");
    await this.removePeer(ws);
  }

  private async removePeer(ws: WebSocket): Promise<void> {
    const peer = this.wsToPeer.get(ws);
    if (!peer) {
      tombstoneSocket(ws);
      return;
    }
    // Tombstone before removing from in-memory maps so a CLOSING socket can
    // never be resurrected by resolvePeer() or hydrate().
    tombstoneSocket(ws, peer);
    this.wsToPeer.delete(ws);
    if (this.peers.get(peer.peerId)?.ws === ws) {
      this.peers.delete(peer.peerId);
    }
    const count = (this.ipCounts.get(peer.ipBucket) ?? 1) - 1;
    if (count <= 0) {
      this.ipCounts.delete(peer.ipBucket);
    } else {
      this.ipCounts.set(peer.ipBucket, count);
    }
    for (const remaining of this.peers.values()) {
      safeSend(remaining.ws, new Uint8Array([CTRL_MAGIC, CTRL_PEER_LEFT, peer.peerId]));
    }
    if (this.peers.size === 0) {
      await this.clearRoomStorage();
    }
  }

  private shouldUpdateAlarm(now: number, ttl: number): boolean {
    const throttleMs = Math.min(ALARM_THROTTLE_MS, Math.floor(ttl / 2));
    return this.lastAlarmSetMs === 0 || now - this.lastAlarmSetMs >= throttleMs;
  }

  private touchActivity(now: number): void {
    this.lastActivityMs = now;
    const ttl = this.idleTtlMs();
    if (this.shouldUpdateAlarm(now, ttl)) {
      this.lastAlarmSetMs = now;
      void this.ctx.storage.setAlarm(now + ttl);
      void this.saveMeta();
    }
  }

  private async touchActivityAsync(now: number): Promise<boolean> {
    this.lastActivityMs = now;
    const ttl = this.idleTtlMs();
    if (this.shouldUpdateAlarm(now, ttl)) {
      this.lastAlarmSetMs = now;
      await this.ctx.storage.setAlarm(now + ttl);
      await this.saveMeta();
      return true;
    }
    return false;
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    const ttl = this.idleTtlMs();
    const active = this.activeSockets();
    if (active.length > 0 && now - this.lastActivityMs < ttl) {
      // Keep lastAlarmSetMs anchored to lastActivityMs (never `now`) so traffic
      // arriving after wake refreshes the re-armed deadline instead of being
      // throttled into a stale idle eviction.
      this.lastAlarmSetMs = this.lastActivityMs;
      await this.ctx.storage.setAlarm(this.lastActivityMs + ttl);
      await this.saveMeta();
      return;
    }
    for (const ws of this.ctx.getWebSockets()) {
      tombstoneSocket(ws);
      safeClose(ws, 1001, "room idle timeout");
    }
    this.peers.clear();
    this.wsToPeer.clear();
    this.ipCounts.clear();
    await this.clearRoomStorage();
  }
}
