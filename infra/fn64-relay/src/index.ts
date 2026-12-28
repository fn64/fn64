import { JoinLimiter } from "./limiter";
import { parsePowBits, parsePowHeader, verifyPowHash } from "./pow";
import { RelayRoom } from "./room";

export { JoinLimiter, RelayRoom };

export interface Env {
  ROOMS: DurableObjectNamespace<RelayRoom>;
  JOIN_LIMITS: DurableObjectNamespace<JoinLimiter>;
  MAX_PEERS_PER_ROOM?: string;
  MAX_PAYLOAD_BYTES?: string;
  ROOM_IDLE_TTL_MS?: string;
  MAX_CONNS_PER_IP?: string;
  MAX_MSGS_PER_SEC?: string;
  MAX_FAILED_JOINS?: string;
  MAX_CREATES_PER_WINDOW?: string;
  MAX_CHALLENGES_PER_WINDOW?: string;
  CREATE_POW_BITS?: string;
}

const ROOM_CODE_RE = /^[2-9A-HJ-NP-Z]{6}$/;
const SECRET_RE = /^[A-Za-z0-9_-]{0,64}$/;
const ROOM_CODE_ALPHABET = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const CREATE_ATTEMPTS = 5;

function randomRoomCode(): string {
  // 256 is a multiple of 32, so the remainder is unbiased.
  const bytes = crypto.getRandomValues(new Uint8Array(6));
  return Array.from(bytes, (byte) => ROOM_CODE_ALPHABET[byte % 32]).join("");
}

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

    const ipBucket = normalizeIpBucket(request.headers.get("cf-connecting-ip") ?? "127.0.0.1");
    const getLimiter = () => env.JOIN_LIMITS.get(env.JOIN_LIMITS.idFromName(ipBucket));

    if (url.pathname === "/challenge") {
      if (request.method !== "GET") {
        return new Response("Method Not Allowed", { status: 405 });
      }
      const powBits = parsePowBits(env.CREATE_POW_BITS);
      const issued = await getLimiter().issueChallenge(powBits);
      if (issued.status === "rate_limited") {
        return new Response("Too many requests", { status: 429 });
      }
      return new Response(
        JSON.stringify({
          bits: issued.bits,
          challenge: issued.challenge,
          expires_in_ms: issued.expiresInMs,
        }),
        {
          status: 200,
          headers: {
            "content-type": "application/json",
            "cache-control": "no-store",
          },
        },
      );
    }

    const match = /^\/room(?:\/([^/]+))?$/.exec(url.pathname);
    if (!match) {
      return new Response("Not Found", { status: 404 });
    }
    const role = url.searchParams.get("role") ?? "join";
    if (role !== "host" && role !== "join") {
      return new Response("Invalid role (expected host or join)", { status: 400 });
    }
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426 });
    }

    const clientId = request.headers.get("x-fn64-client-id")?.trim() ?? "";
    if (!SECRET_RE.test(clientId)) {
      return new Response("Invalid client id", { status: 400 });
    }

    const enter = (roomCode: string, headers: Record<string, string>): Promise<Response> => {
      const forwarded = new Headers({
        upgrade: "websocket",
        "x-fn64-ip-bucket": ipBucket,
        ...(clientId !== "" ? { "x-fn64-client-id": clientId } : {}),
        ...headers,
      });
      const stub = env.ROOMS.get(env.ROOMS.idFromName(roomCode));
      return stub.fetch(new Request(request.url, { method: "GET", headers: forwarded }));
    };

    if (match[1] === undefined) {
      if (role !== "host") {
        return new Response("Only a host can create a room", { status: 400 });
      }
      const powBits = parsePowBits(env.CREATE_POW_BITS);
      const powHeader = request.headers.get("x-fn64-pow")?.trim() ?? "";
      let powChallenge: string | null = null;
      if (powBits > 0) {
        if (powHeader === "") {
          // Reject unauthenticated create probes at the edge with zero DO wakeups.
          return new Response("Proof of work required", {
            status: 428,
            headers: { "x-fn64-pow-bits": String(powBits) },
          });
        }
        const parsed = parsePowHeader(powHeader);
        if (!parsed || !(await verifyPowHash(parsed.challenge, parsed.nonce, powBits))) {
          return new Response("Invalid proof of work", { status: 403 });
        }
        powChallenge = parsed.challenge;
      }

      const limiter = getLimiter();
      const decision = await limiter.beginCreate(powChallenge, powBits);
      if (decision === "rate_limited") {
        return new Response("Too many rooms created", { status: 429 });
      }
      if (decision === "pow_required") {
        return new Response("Proof of work required", {
          status: 428,
          headers: { "x-fn64-pow-bits": String(powBits) },
        });
      }
      if (decision === "pow_invalid") {
        return new Response("Invalid or expired proof of work", { status: 403 });
      }

      const isPrivate = url.searchParams.get("private") === "1" ? "1" : "0";
      for (let attempt = 0; attempt < CREATE_ATTEMPTS; attempt++) {
        const roomCode = randomRoomCode();
        const response = await enter(roomCode, {
          "x-fn64-action": "create",
          "x-fn64-room-code": roomCode,
          "x-fn64-private": isPrivate,
        });
        // 409 here means only that this code is in use.
        if (response.status !== 409) return response;
      }
      await limiter.forgiveCreate();
      return new Response("No room code available", { status: 503 });
    }

    const roomCode = match[1].toUpperCase();
    if (!ROOM_CODE_RE.test(roomCode)) {
      return new Response("Invalid room code (expected 6 chars in [2-9A-HJ-NP-Z])", {
        status: 400,
      });
    }
    // Secrets travel in a header, never the URL, so they stay out of logs.
    const authorization = request.headers.get("authorization") ?? "";
    const secret = authorization.startsWith("Bearer ") ? authorization.slice(7).trim() : "";
    if (!SECRET_RE.test(secret)) {
      return new Response("Invalid secret", { status: 400 });
    }

    // Count the attempt before trying it, so parallel guesses cannot all pass
    // the check first; take the count back unless the attempt was a wrong guess.
    const limiter = getLimiter();
    if (!(await limiter.begin())) {
      return new Response("Too many failed joins", { status: 429 });
    }
    const response = await enter(roomCode, { "x-fn64-action": role, "x-fn64-secret": secret });
    if (response.headers.get("x-fn64-failed-join") !== "1") {
      await limiter.forgive();
    }
    return response;
  },
};
