import type { Env } from "./index";

const CTRL_MAGIC = 0xf6;
const DATA_MAGIC = 0xf7;
const CTRL_ASSIGN_ID = 0x01;
const CTRL_PEER_JOINED = 0x02;
const CTRL_PEER_LEFT = 0x03;
const BROADCAST_PEER = 0xff;

interface PeerState {
  peerId: number;
  ipBucket: string;
  ws: WebSocket;
  windowStartMs: number;
  windowCount: number;
}

export class RelayRoom implements DurableObject {
  private readonly state: DurableObjectState;
  private readonly env: Env;
  private peers = new Map<number, PeerState>();
  private ipCounts = new Map<string, number>();
  private roomToken: string | null = null;
  private lastActivityMs = Date.now();

  constructor(state: DurableObjectState, env: Env) {
    this.state = state;
    this.env = env;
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
    return Math.max(1, Number(this.env.MAX_CONNS_PER_IP ?? "6"));
  }

  private maxMsgsPerSec(): number {
    return Math.max(10, Number(this.env.MAX_MSGS_PER_SEC ?? "240"));
  }

  async fetch(request: Request): Promise<Response> {
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426 });
    }

    const role = request.headers.get("x-fn64-role") ?? "join";
    const token = request.headers.get("x-fn64-token") ?? "";
    const ipBucket = request.headers.get("x-fn64-ip-bucket") ?? "unknown";

    const currentIpCount = this.ipCounts.get(ipBucket) ?? 0;
    if (currentIpCount >= this.maxConnsPerIp()) {
      return new Response("Per-IP connection cap exceeded", { status: 429 });
    }

    if (this.peers.size >= this.maxPeers()) {
      return new Response("Room is full", { status: 409 });
    }

    let peerId: number;
    if (role === "host") {
      if (this.peers.has(0)) {
        return new Response("Room already has a host", { status: 409 });
      }
      peerId = 0;
      this.roomToken = token;
    } else {
      if (!this.peers.has(0)) {
        return new Response("Room has no active host", { status: 404 });
      }
      if ((this.roomToken ?? "") !== token) {
        return new Response("Room token mismatch", { status: 403 });
      }
      peerId = this.allocateGuestId();
      if (peerId < 0) {
        return new Response("Room is full", { status: 409 });
      }
    }

    const pair = new WebSocketPair();
    const client = pair[0];
    const server = pair[1];
    server.accept();

    const peer: PeerState = {
      peerId,
      ipBucket,
      ws: server,
      windowStartMs: Date.now(),
      windowCount: 0,
    };

    // Notify existing peers of the joiner and tell the joiner its assigned ID + existing peers.
    const existingIds = Array.from(this.peers.keys());
    this.peers.set(peerId, peer);
    this.ipCounts.set(ipBucket, currentIpCount + 1);
    this.touchActivity();

    server.send(new Uint8Array([CTRL_MAGIC, CTRL_ASSIGN_ID, peerId]));
    for (const existingId of existingIds) {
      server.send(new Uint8Array([CTRL_MAGIC, CTRL_PEER_JOINED, existingId]));
      const existing = this.peers.get(existingId);
      existing?.ws.send(new Uint8Array([CTRL_MAGIC, CTRL_PEER_JOINED, peerId]));
    }

    server.addEventListener("message", (event) => {
      this.onMessage(peer, event.data);
    });
    server.addEventListener("close", () => {
      this.removePeer(peer);
    });
    server.addEventListener("error", () => {
      this.removePeer(peer);
    });

    return new Response(null, { status: 101, webSocket: client });
  }

  private allocateGuestId(): number {
    const cap = this.maxPeers();
    for (let id = 1; id < cap; id++) {
      if (!this.peers.has(id)) return id;
    }
    return -1;
  }

  private onMessage(sender: PeerState, raw: string | ArrayBuffer): void {
    const now = Date.now();
    if (now - sender.windowStartMs >= 1000) {
      sender.windowStartMs = now;
      sender.windowCount = 0;
    }
    sender.windowCount += 1;
    if (sender.windowCount > this.maxMsgsPerSec()) {
      sender.ws.close(1008, "message rate limit exceeded");
      this.removePeer(sender);
      return;
    }

    if (!(raw instanceof ArrayBuffer)) {
      sender.ws.close(1003, "binary frames only");
      this.removePeer(sender);
      return;
    }
    if (raw.byteLength < 2 || raw.byteLength > this.maxPayloadBytes()) {
      sender.ws.close(1009, "frame payload size out of bounds");
      this.removePeer(sender);
      return;
    }

    const view = new Uint8Array(raw);
    if (view[0] !== DATA_MAGIC) {
      sender.ws.close(1008, "invalid relay frame header");
      this.removePeer(sender);
      return;
    }

    this.touchActivity();
    const dest = view[1];
    const forwarded = new Uint8Array(view.byteLength);
    forwarded[0] = DATA_MAGIC;
    forwarded[1] = sender.peerId;
    forwarded.set(view.subarray(2), 2);

    if (dest === BROADCAST_PEER) {
      for (const [id, peer] of this.peers) {
        if (id !== sender.peerId) {
          peer.ws.send(forwarded);
        }
      }
    } else {
      const target = this.peers.get(dest);
      if (target && target.peerId !== sender.peerId) {
        target.ws.send(forwarded);
      }
    }
  }

  private removePeer(peer: PeerState): void {
    if (!this.peers.delete(peer.peerId)) return;
    const count = (this.ipCounts.get(peer.ipBucket) ?? 1) - 1;
    if (count <= 0) {
      this.ipCounts.delete(peer.ipBucket);
    } else {
      this.ipCounts.set(peer.ipBucket, count);
    }
    for (const remaining of this.peers.values()) {
      remaining.ws.send(new Uint8Array([CTRL_MAGIC, CTRL_PEER_LEFT, peer.peerId]));
    }
    if (this.peers.size === 0) {
      this.roomToken = null;
    }
  }

  private touchActivity(): void {
    this.lastActivityMs = Date.now();
    void this.state.storage.setAlarm(this.lastActivityMs + this.idleTtlMs());
  }

  async alarm(): Promise<void> {
    if (Date.now() - this.lastActivityMs < this.idleTtlMs()) {
      return;
    }
    for (const peer of Array.from(this.peers.values())) {
      peer.ws.close(1001, "room idle timeout");
      this.removePeer(peer);
    }
    this.roomToken = null;
  }
}
