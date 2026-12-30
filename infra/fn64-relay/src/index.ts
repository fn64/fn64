import { admit, matchRoute, powRequired, type Admission } from "./edge";
import { JoinLimiter } from "./limiter";
import { PublicLobby } from "./lobby";
import { RelayRoom } from "./room";

export { JoinLimiter, PublicLobby, RelayRoom };

export interface Env {
  ROOMS: DurableObjectNamespace<RelayRoom>;
  JOIN_LIMITS: DurableObjectNamespace<JoinLimiter>;
  LOBBY: DurableObjectNamespace<PublicLobby>;
  RATE_LIMIT_CHALLENGE?: RateLimit;
  RATE_LIMIT_LOBBY?: RateLimit;
  RATE_LIMIT_ROOM?: RateLimit;
  MAX_PEERS_PER_ROOM?: string;
  MAX_PAYLOAD_BYTES?: string;
  ROOM_IDLE_TTL_MS?: string;
  MAX_CONNS_PER_IP?: string;
  MAX_MSGS_PER_SEC?: string;
  MAX_BYTES_PER_SEC?: string;
  MAX_FAILED_JOINS?: string;
  MAX_CREATES_PER_WINDOW?: string;
  MAX_CHALLENGES_PER_WINDOW?: string;
  CREATE_POW_BITS?: string;
  MAX_LOBBY_ENTRIES?: string;
  MAX_LOBBY_LISTINGS_PER_IP?: string;
  LOBBY_LISTING_TTL_MS?: string;
  MAX_LOBBY_QUERIES_PER_WINDOW?: string;
  MAX_LOBBY_MUTATIONS_PER_WINDOW?: string;
}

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
    const route = matchRoute(url.pathname);
    const ipBucket = normalizeIpBucket(request.headers.get("cf-connecting-ip") ?? "127.0.0.1");
    const admission = await admit(request, route, url.searchParams, ipBucket, env);
    const counters = { do_wakes: 0 };
    const response = admission instanceof Response
      ? admission
      : await dispatch(admission, request.url, ipBucket, env, counters);
    if (route.group !== "health" || response.status !== 200) {
      console.log({
        event: "relay_edge",
        route: route.group,
        status: response.status,
        edge_reject: Number(admission instanceof Response),
        do_wakes: counters.do_wakes,
      });
    }
    return response;
  },
};

function json(value: unknown): Response {
  return new Response(JSON.stringify(value), {
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

async function dispatch(
  admission: Admission,
  url: string,
  ipBucket: string,
  env: Env,
  counters: { do_wakes: number },
): Promise<Response> {
  // Count Worker-initiated stub acquisitions, including room code collision retries.
  function wake<T extends JoinLimiter | RelayRoom | PublicLobby>(
    namespace: DurableObjectNamespace<T>,
    name: string,
  ) {
    counters.do_wakes++;
    return namespace.get(namespace.idFromName(name));
  }

  const limiter = wake(env.JOIN_LIMITS, ipBucket);
  if (admission.kind === "challenge") {
    const issued = await limiter.issueChallenge(admission.bits);
    if (issued.status === "rate_limited") {
      return new Response("Too many requests", { status: 429 });
    }
    return json({ bits: issued.bits, challenge: issued.challenge, expires_in_ms: issued.expiresInMs });
  }

  if (admission.kind === "list") {
    if (!(await limiter.beginLobbyQuery())) {
      return new Response("Too many lobby queries", { status: 429 });
    }
    return json(await wake(env.LOBBY, "global").listRooms(admission.filter));
  }

  if (admission.kind === "mutation") {
    if (!(await limiter.beginLobbyMutation())) {
      return new Response("Too many lobby mutations", { status: 429 });
    }
    const { code, secret, listing } = admission;
    const room = wake(env.ROOMS, code);
    const auth = await room.verifyHostAuthority(secret);
    if (!auth.ok) return new Response(auth.message, { status: auth.status });
    if (listing === null) {
      await wake(env.LOBBY, "global").removeRoom(code);
      await room.setLobbyListed(false);
      return json({ unlisted: true });
    }
    if (auth.isPrivate) {
      return new Response("private_room_cannot_be_listed", { status: 403 });
    }
    const result = await wake(env.LOBBY, "global").upsertRoom(code, ipBucket, listing);
    if (result.status === "per_ip_cap") {
      return new Response("per_ip_lobby_cap_exceeded", { status: 429 });
    }
    if (result.status === "capacity_reached") {
      return new Response("lobby_capacity_reached", { status: 503 });
    }
    await room.setLobbyListed(true);
    return json(result.listing);
  }

  const { clientId } = admission;
  const enter = (code: string, headers: Record<string, string>): Promise<Response> => {
    const forwarded = new Headers({
      upgrade: "websocket",
      "x-fn64-ip-bucket": ipBucket,
      ...(clientId !== "" ? { "x-fn64-client-id": clientId } : {}),
      ...headers,
    });
    return wake(env.ROOMS, code).fetch(new Request(url, { method: "GET", headers: forwarded }));
  };

  if (admission.kind === "create") {
    const decision = await limiter.beginCreate(admission.challenge, admission.bits);
    if (decision === "rate_limited") {
      return new Response("Too many rooms created", { status: 429 });
    }
    if (decision === "pow_required") return powRequired(admission.bits);
    if (decision === "pow_invalid") {
      return new Response("Invalid or expired proof of work", { status: 403 });
    }
    for (let attempt = 0; attempt < CREATE_ATTEMPTS; attempt++) {
      const code = randomRoomCode();
      const response = await enter(code, {
        "x-fn64-action": "create",
        "x-fn64-room-code": code,
        "x-fn64-private": admission.private,
      });
      // 409 here means only that this code is in use.
      if (response.status !== 409) return response;
    }
    await limiter.forgiveCreate();
    return new Response("No room code available", { status: 503 });
  }

  // Reserve before trying so parallel guesses cannot all pass the check.
  if (!(await limiter.begin())) {
    return new Response("Too many failed joins", { status: 429 });
  }
  const response = await enter(admission.code, {
    "x-fn64-action": admission.role,
    "x-fn64-secret": admission.secret,
  });
  if (response.headers.get("x-fn64-failed-join") !== "1") await limiter.forgive();
  return response;
}
