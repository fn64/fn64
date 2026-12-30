import type { Env } from "./index";
import {
  isValidSha256Hex,
  MAX_LOBBY_BODY_BYTES,
  sanitizeRegion,
  validateLobbyUpsertBody,
  type LobbyQueryFilter,
  type ValidatedLobbyInput,
} from "./lobby";
import { parsePowBits, parsePowHeader, verifyPowHash } from "./pow";

const ROOM_CODE_RE = /^[2-9A-HJ-NP-Z]{6}$/i;
const TOKEN_RE = /^[A-Za-z0-9_-]{1,64}$/;
const FILTER_KEYS = ["rom_sha256", "protocol_version", "room_protocol_version", "region"];

type EdgeEnv = Pick<
  Env,
  "CREATE_POW_BITS" | "RATE_LIMIT_CHALLENGE" | "RATE_LIMIT_LOBBY" | "RATE_LIMIT_ROOM"
>;

export type Route =
  | { group: "health" }
  | { group: "challenge" }
  | { group: "unknown" }
  | { group: "lobby" | "room"; code?: string };

export type Admission =
  | { kind: "challenge"; bits: number }
  | { kind: "list"; filter: LobbyQueryFilter }
  | { kind: "mutation"; code: string; secret: string; listing: ValidatedLobbyInput | null }
  | { kind: "create"; clientId: string; bits: number; challenge: string | null; private: "0" | "1" }
  | { kind: "enter"; clientId: string; code: string; role: "join" | "host"; secret: string };

export function matchRoute(path: string): Route {
  if (path === "/health") return { group: "health" };
  if (path === "/challenge") return { group: "challenge" };
  const match = /^\/(room|lobby)(?:\/([^/]+))?$/.exec(path);
  if (!match) return { group: "unknown" };
  return { group: match[1] === "room" ? "room" : "lobby", code: match[2] };
}

function invalid(message: string): Response {
  return new Response(message, { status: 400 });
}

function validQuery(params: URLSearchParams, allowed: string[]): boolean {
  const seen = new Set<string>();
  for (const key of params.keys()) {
    if (!allowed.includes(key) || seen.has(key)) return false;
    seen.add(key);
  }
  return true;
}

function lobbyFilter(params: URLSearchParams): Admission | Response {
  if (!validQuery(params, FILTER_KEYS)) return invalid("Invalid lobby query");
  const filter: LobbyQueryFilter = {};
  const sha = params.get("rom_sha256");
  if (sha !== null) {
    if (!isValidSha256Hex(sha)) return invalid("Invalid rom_sha256 filter (expected 64 hex chars)");
    filter.romSha256 = sha.toLowerCase();
  }
  for (const key of ["protocol_version", "room_protocol_version"]) {
    const raw = params.get(key);
    if (raw === null) continue;
    if (!/^\d{1,5}$/.test(raw) || Number(raw) > 65535) return invalid(`Invalid ${key} filter`);
    if (key === "protocol_version") filter.protocolVersion = Number(raw);
    else filter.roomProtocolVersion = Number(raw);
  }
  const region = params.get("region");
  if (region !== null) {
    if (!region || sanitizeRegion(region) !== region) return invalid("Invalid region filter");
    filter.region = region;
  }
  return { kind: "list", filter };
}

async function readBoundedBody(
  request: Request,
  maxBytes: number,
  declared: number | null,
): Promise<Uint8Array | Response> {
  const reader = request.body?.getReader();
  if (!reader) return invalid("Missing body");
  const bytes = new Uint8Array(maxBytes);
  let size = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (size + value.byteLength > bytes.length) {
        void reader.cancel().catch(() => {});
        return new Response("Payload too large", { status: 413 });
      }
      bytes.set(value, size);
      size += value.byteLength;
    }
  } catch {
    return invalid("Unreadable body");
  } finally {
    reader.releaseLock();
  }
  if (declared !== null && size !== declared) return invalid("Content-Length mismatch");

  return bytes.subarray(0, size);
}

async function readListing(
  request: Request,
  declared: number | null,
): Promise<ValidatedLobbyInput | Response> {
  const bytes = await readBoundedBody(request, MAX_LOBBY_BODY_BYTES, declared);
  if (bytes instanceof Response) return bytes;
  let parsed: unknown;
  try {
    const text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(bytes);
    parsed = JSON.parse(text);
  } catch {
    return invalid("Invalid UTF-8 JSON body");
  }
  const result = validateLobbyUpsertBody(parsed);
  return result.ok ? result.value : invalid(result.error);
}

export function powRequired(bits: number): Response {
  return new Response("Proof of work required", {
    status: 428,
    headers: { "x-fn64-pow-bits": String(bits) },
  });
}

export async function admit(
  request: Request,
  route: Route,
  params: URLSearchParams,
  ipBucket: string,
  env: EdgeEnv,
): Promise<Admission | Response> {
  if (route.group === "unknown") return new Response("Not Found", { status: 404 });
  const mutation = route.group === "lobby" && route.code !== undefined;
  const methods = mutation ? ["PUT", "DELETE"] : ["GET"];
  if (!methods.includes(request.method)) {
    return new Response("Method Not Allowed", { status: 405, headers: { allow: methods.join(", ") } });
  }

  const headers = request.headers;
  const rawLength = headers.get("content-length");
  if (rawLength !== null && !/^\d+$/.test(rawLength)) return invalid("Invalid Content-Length");
  const declared = rawLength === null ? null : Number(rawLength);
  const isPut = request.method === "PUT";
  if ((declared ?? 0) > (isPut ? MAX_LOBBY_BODY_BYTES : 0)) {
    return new Response("Payload too large", { status: 413 });
  }

  if (route.group === "room") {
    if (headers.get("upgrade")?.toLowerCase() !== "websocket") {
      return new Response("Expected WebSocket upgrade", { status: 426 });
    }
  } else if (headers.has("upgrade") || headers.has("x-fn64-pow") || headers.has("x-fn64-client-id")) {
    return invalid("Unexpected room headers");
  }
  if (route.group !== "room" && !mutation && headers.has("authorization")) {
    return invalid("Unexpected authorization");
  }

  if (route.group !== "health") {
    const binding = {
      challenge: env.RATE_LIMIT_CHALLENGE,
      room: env.RATE_LIMIT_ROOM,
      lobby: env.RATE_LIMIT_LOBBY,
    }[route.group];
    if (binding && !(await binding.limit({ key: ipBucket })).success) {
      return new Response("Too many requests", { status: 429 });
    }
  }

  // Workers can expose a zero-length DELETE as a non-null stream.
  if (!isPut && request.body) {
    const body = await readBoundedBody(request, 0, declared);
    if (body instanceof Response) return body;
  }
  if (route.group === "health" || route.group === "challenge") {
    if (!validQuery(params, [])) return invalid("Unexpected query");
    if (route.group === "challenge") {
      return { kind: "challenge", bits: parsePowBits(env.CREATE_POW_BITS) };
    }
    return new Response(JSON.stringify({ status: "ok", service: "fn64-relay" }), {
      headers: { "content-type": "application/json" },
    });
  }

  if (route.code !== undefined && !ROOM_CODE_RE.test(route.code)) {
    return invalid("Invalid room code (expected 6 chars in [2-9A-HJ-NP-Z])");
  }
  const code = route.code?.toUpperCase();
  const authorization = headers.get("authorization");
  const secret = authorization?.startsWith("Bearer ") ? authorization.slice(7) : "";
  if (authorization !== null && !TOKEN_RE.test(secret)) return invalid("Invalid secret");

  if (route.group === "lobby") {
    if (code === undefined) return lobbyFilter(params);
    if (!validQuery(params, [])) return invalid("Unexpected query");
    if (!secret) return new Response("Host secret required", { status: 403 });
    const listing = isPut ? await readListing(request, declared) : null;
    if (listing instanceof Response) return listing;
    return { kind: "mutation", code, secret, listing };
  }

  return admitRoom(headers, params, code, secret, parsePowBits(env.CREATE_POW_BITS));
}

async function admitRoom(
  headers: Headers,
  params: URLSearchParams,
  code: string | undefined,
  secret: string,
  bits: number,
): Promise<Admission | Response> {
  if (!validQuery(params, code === undefined ? ["role", "private"] : ["role"])) {
    return invalid("Invalid room query");
  }
  const role = params.get("role") ?? "join";
  if (role !== "host" && role !== "join") return invalid("Invalid role (expected host or join)");
  const clientId = headers.get("x-fn64-client-id");
  if (clientId !== null && !TOKEN_RE.test(clientId)) return invalid("Invalid client id");
  if (code !== undefined) {
    if (headers.has("x-fn64-pow")) return invalid("Unexpected proof of work");
    if (role === "host" && !secret) return new Response("Host secret required", { status: 403 });
    return { kind: "enter", code, role, secret, clientId: clientId ?? "" };
  }

  if (role !== "host" || secret) return invalid("Expected host creation without a secret");
  const privacy = params.get("private") ?? "0";
  if (privacy !== "0" && privacy !== "1") return invalid("Invalid private flag");
  const rawPow = headers.get("x-fn64-pow");
  let challenge: string | null = null;
  if (rawPow !== null) {
    const parsed = parsePowHeader(rawPow);
    if (!parsed || !(await verifyPowHash(parsed.challenge, parsed.nonce, bits))) {
      return new Response("Invalid proof of work", { status: 403 });
    }
    challenge = parsed.challenge;
  } else if (bits > 0) {
    return powRequired(bits);
  }
  return { kind: "create", clientId: clientId ?? "", bits, challenge, private: privacy };
}
