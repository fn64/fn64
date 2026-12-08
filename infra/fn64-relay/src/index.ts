import { RelayRoom } from "./room";

export { RelayRoom };

export interface Env {
  ROOMS: DurableObjectNamespace;
  MAX_PEERS_PER_ROOM?: string;
  MAX_PAYLOAD_BYTES?: string;
  ROOM_IDLE_TTL_MS?: string;
  MAX_CONNS_PER_IP?: string;
  MAX_MSGS_PER_SEC?: string;
}

const ROOM_CODE_RE = /^[2-9A-HJ-NP-Z]{6}$/;
const TOKEN_RE = /^[A-Za-z0-9_-]{0,64}$/;

/**
 * Normalize client IPs so IPv6 clients are rate-limited by `/64` prefix
 * rather than trivial per-host address rotation.
 */
export function normalizeIpBucket(rawIp: string): string {
  const ip = rawIp.trim().toLowerCase();
  if (!ip.includes(":")) {
    return ip || "unknown";
  }
  const expanded = expandIpv6(ip);
  if (!expanded) {
    return "ipv6-invalid";
  }
  return `${expanded.slice(0, 4).join(":")}::/64`;
}

function expandIpv6(ip: string): string[] | null {
  const halves = ip.split("::");
  if (halves.length > 2) return null;
  const left = halves[0] ? halves[0].split(":") : [];
  const right = halves.length === 2 && halves[1] ? halves[1].split(":") : [];
  const missing = 8 - (left.length + right.length);
  if (missing < 0 || (halves.length === 1 && missing !== 0)) return null;
  const full = [...left, ...Array<string>(missing).fill("0"), ...right];
  if (full.length !== 8) return null;
  return full.map((g) => g.padStart(4, "0"));
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/health") {
      return new Response(JSON.stringify({ status: "ok", service: "fn64-relay" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      });
    }

    const match = /^\/room\/([^/]+)$/.exec(url.pathname);
    if (!match) {
      return new Response("Not Found", { status: 404 });
    }
    const roomCode = match[1].toUpperCase();
    if (!ROOM_CODE_RE.test(roomCode)) {
      return new Response("Invalid room code (expected 6 chars in [2-9A-HJ-NP-Z])", {
        status: 400,
      });
    }

    const role = url.searchParams.get("role") ?? "join";
    if (role !== "host" && role !== "join") {
      return new Response("Invalid role (expected host or join)", { status: 400 });
    }
    const token = url.searchParams.get("token") ?? "";
    if (!TOKEN_RE.test(token)) {
      return new Response("Invalid room token", { status: 400 });
    }

    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426 });
    }

    const ipBucket = normalizeIpBucket(request.headers.get("cf-connecting-ip") ?? "127.0.0.1");
    const forwardHeaders = new Headers(request.headers);
    forwardHeaders.set("x-fn64-ip-bucket", ipBucket);
    forwardHeaders.set("x-fn64-room-code", roomCode);
    forwardHeaders.set("x-fn64-role", role);
    forwardHeaders.set("x-fn64-token", token);

    const stub = env.ROOMS.get(env.ROOMS.idFromName(roomCode));
    return stub.fetch(new Request(request.url, { method: "GET", headers: forwardHeaders }));
  },
};
