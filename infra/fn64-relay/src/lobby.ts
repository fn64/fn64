import { DurableObject } from "cloudflare:workers";
import type { Env } from "./index";

export const DEFAULT_MAX_LOBBY_ENTRIES = 256;
export const DEFAULT_MAX_LOBBY_LISTINGS_PER_IP = 2;
export const DEFAULT_LOBBY_LISTING_TTL_MS = 90_000;
export const MAX_LOBBY_BODY_BYTES = 2048;
export const MAX_HOST_NAME_CHARS = 24;
export const MAX_REGION_CHARS = 16;
export const LOBBY_ALARM_MIN_INTERVAL_MS = 15_000;
/** Skip redundant DO storage rewrites for identical heartbeats within this interval. */
export const MIN_UNCHANGED_HEARTBEAT_REWRITE_MS = 10_000;

const LOBBY_STORAGE_KEY = "listings";
const SHA256_HEX_RE = /^[0-9a-fA-F]{64}$/;
const ALLOWED_UPSERT_KEYS = new Set([
  "rom_sha256",
  "protocol_version",
  "room_protocol_version",
  "region",
  "seats_filled",
  "seats_max",
  "cold_aot_ready",
  "voice_enabled",
  "cheats_enabled",
  "in_match",
  "host_name",
]);

/**
 * Public room directory record returned to clients.
 * Strictly hash-only: zero game titles, box art, ROM bytes, or IP addresses.
 */
export interface PublicLobbyListing {
  room_code: string;
  rom_sha256: string;
  protocol_version: number;
  room_protocol_version: number;
  region: string;
  seats_filled: number;
  seats_max: number;
  cold_aot_ready: boolean;
  voice_enabled: boolean;
  cheats_enabled: boolean;
  in_match: boolean;
  host_name: string;
  created_at_ms: number;
  updated_at_ms: number;
}

export interface ValidatedLobbyInput {
  rom_sha256: string;
  protocol_version: number;
  room_protocol_version: number;
  region: string;
  seats_filled: number;
  seats_max: number;
  cold_aot_ready: boolean;
  voice_enabled: boolean;
  cheats_enabled: boolean;
  in_match: boolean;
  host_name: string;
}

export interface LobbyQueryFilter {
  romSha256?: string;
  protocolVersion?: number;
  roomProtocolVersion?: number;
  region?: string;
}

export interface LobbyListResponse {
  rooms: PublicLobbyListing[];
  total: number;
  ttl_ms: number;
}

export type LobbyUpsertResult =
  | { status: "ok"; listing: PublicLobbyListing }
  | { status: "per_ip_cap" }
  | { status: "capacity_reached" };

interface StoredLobbyEntry {
  listing: PublicLobbyListing;
  /** Internal only for per-IP listing cap; never returned in GET /lobby. */
  ipBucket: string;
}

/**
 * Return false if `raw` contains any unpaired UTF-16 surrogate code unit
 * (e.g. lone `\\ud800`..`\\udfff`), which would produce invalid UTF-8 JSON.
 */
export function isWellFormedUnicode(raw: string): boolean {
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i);
    if (code >= 0xd800 && code <= 0xdbff) {
      if (i + 1 >= raw.length) return false;
      const next = raw.charCodeAt(i + 1);
      if (next < 0xdc00 || next > 0xdfff) return false;
      i += 1;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      return false;
    }
  }
  return true;
}

/**
 * Strip ASCII/C1 control characters, Unicode line/paragraph separators, and
 * all Unicode Format (`\\p{Cf}`) characters (bidi overrides/isolates, zero-width
 * joiners/spaces, BOM, tag chars), then cap to `MAX_HOST_NAME_CHARS` code points.
 */
export function sanitizeHostName(raw: string): string {
  const cleaned = raw
    .replace(/[\u0000-\u001F\u007F-\u009F\u2028\u2029]/g, "")
    .replace(/\p{Cf}/gu, "")
    .trim();
  const sliced = Array.from(cleaned).slice(0, MAX_HOST_NAME_CHARS).join("").trimEnd();
  return sliced === "" ? "Host" : sliced;
}

/**
 * Keep printable ASCII characters only (`0x20..=0x7E`), trimmed and capped to
 * `MAX_REGION_CHARS` characters.
 */
export function sanitizeRegion(raw: string): string {
  let out = "";
  for (const ch of raw) {
    const code = ch.charCodeAt(0);
    if (code >= 0x20 && code <= 0x7e) {
      out += ch;
    }
  }
  return out.trim().slice(0, MAX_REGION_CHARS).trimEnd();
}

export function isValidSha256Hex(raw: string): boolean {
  return SHA256_HEX_RE.test(raw);
}

function isIntegerInRange(value: unknown, min: number, max: number): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= min && value <= max;
}

export function validateLobbyUpsertBody(
  raw: unknown,
): { ok: true; value: ValidatedLobbyInput } | { ok: false; error: string } {
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
    return { ok: false, error: "expected JSON object" };
  }
  const obj = raw as Record<string, unknown>;
  for (const key of Object.keys(obj)) {
    if (!ALLOWED_UPSERT_KEYS.has(key)) {
      return { ok: false, error: `unknown field: ${key}` };
    }
  }

  if (typeof obj.rom_sha256 !== "string" || !isValidSha256Hex(obj.rom_sha256)) {
    return { ok: false, error: "rom_sha256 must be 64 hex characters" };
  }
  if (!isIntegerInRange(obj.protocol_version, 1, 65535)) {
    return { ok: false, error: "protocol_version must be an integer in 1..=65535" };
  }
  if (!isIntegerInRange(obj.room_protocol_version, 1, 65535)) {
    return { ok: false, error: "room_protocol_version must be an integer in 1..=65535" };
  }
  if (!isIntegerInRange(obj.seats_max, 2, 4)) {
    return { ok: false, error: "seats_max must be an integer in 2..=4" };
  }
  if (!isIntegerInRange(obj.seats_filled, 1, obj.seats_max)) {
    return { ok: false, error: "seats_filled must be an integer in 1..=seats_max" };
  }
  if (typeof obj.cold_aot_ready !== "boolean") {
    return { ok: false, error: "cold_aot_ready must be a boolean" };
  }
  if (typeof obj.voice_enabled !== "boolean") {
    return { ok: false, error: "voice_enabled must be a boolean" };
  }
  if (obj.cheats_enabled !== undefined && typeof obj.cheats_enabled !== "boolean") {
    return { ok: false, error: "cheats_enabled must be a boolean" };
  }
  if (obj.in_match !== undefined && typeof obj.in_match !== "boolean") {
    return { ok: false, error: "in_match must be a boolean" };
  }
  if (obj.region !== undefined) {
    if (typeof obj.region !== "string") {
      return { ok: false, error: "region must be a string" };
    }
    if (!isWellFormedUnicode(obj.region)) {
      return { ok: false, error: "region contains unpaired UTF-16 surrogate" };
    }
  }
  if (obj.host_name !== undefined) {
    if (typeof obj.host_name !== "string") {
      return { ok: false, error: "host_name must be a string" };
    }
    if (!isWellFormedUnicode(obj.host_name)) {
      return { ok: false, error: "host_name contains unpaired UTF-16 surrogate" };
    }
  }

  return {
    ok: true,
    value: {
      rom_sha256: obj.rom_sha256.toLowerCase(),
      protocol_version: obj.protocol_version,
      room_protocol_version: obj.room_protocol_version,
      region: sanitizeRegion(obj.region ?? ""),
      seats_filled: obj.seats_filled,
      seats_max: obj.seats_max,
      cold_aot_ready: obj.cold_aot_ready,
      voice_enabled: obj.voice_enabled,
      cheats_enabled: obj.cheats_enabled ?? false,
      in_match: obj.in_match ?? false,
      host_name: sanitizeHostName(obj.host_name ?? ""),
    },
  };
}

/** Explicit field copy so internal fields such as `ipBucket` can never leak. */
function toPublicListing(entry: PublicLobbyListing): PublicLobbyListing {
  return {
    room_code: entry.room_code,
    rom_sha256: entry.rom_sha256,
    protocol_version: entry.protocol_version,
    room_protocol_version: entry.room_protocol_version,
    region: entry.region,
    seats_filled: entry.seats_filled,
    seats_max: entry.seats_max,
    cold_aot_ready: entry.cold_aot_ready,
    voice_enabled: entry.voice_enabled,
    cheats_enabled: Boolean(entry.cheats_enabled),
    in_match: Boolean(entry.in_match),
    host_name: entry.host_name,
    created_at_ms: entry.created_at_ms,
    updated_at_ms: entry.updated_at_ms,
  };
}

function samePublicFields(existing: PublicLobbyListing, input: ValidatedLobbyInput): boolean {
  return (
    existing.rom_sha256 === input.rom_sha256 &&
    existing.protocol_version === input.protocol_version &&
    existing.room_protocol_version === input.room_protocol_version &&
    existing.region === input.region &&
    existing.seats_filled === input.seats_filled &&
    existing.seats_max === input.seats_max &&
    existing.cold_aot_ready === input.cold_aot_ready &&
    existing.voice_enabled === input.voice_enabled &&
    Boolean(existing.cheats_enabled) === input.cheats_enabled &&
    Boolean(existing.in_match) === input.in_match &&
    existing.host_name === input.host_name
  );
}

/**
 * Bounded, hash-only public room directory Durable Object.
 *
 * Hosts opt into public listing via authenticated `PUT /lobby/<CODE>` requests
 * verified against `RelayRoom` host secrets. Entries expire automatically via
 * heartbeat TTL and throttled alarm cleanup, and `RelayRoom` removes listings
 * on host disconnect or room close.
 */
export class PublicLobby extends DurableObject<Env> {
  private entries = new Map<string, StoredLobbyEntry>();

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.ctx.blockConcurrencyWhile(async () => {
      await this.hydrate();
    });
  }

  private maxEntries(): number {
    return Math.max(
      1,
      Math.min(256, Number(this.env.MAX_LOBBY_ENTRIES ?? String(DEFAULT_MAX_LOBBY_ENTRIES))),
    );
  }

  private maxListingsPerIp(): number {
    return Math.max(
      1,
      Number(this.env.MAX_LOBBY_LISTINGS_PER_IP ?? String(DEFAULT_MAX_LOBBY_LISTINGS_PER_IP)),
    );
  }

  private ttlMs(): number {
    return Math.max(
      5_000,
      Number(this.env.LOBBY_LISTING_TTL_MS ?? String(DEFAULT_LOBBY_LISTING_TTL_MS)),
    );
  }

  private async hydrate(): Promise<void> {
    this.entries.clear();
    const stored = await this.ctx.storage.get<StoredLobbyEntry[]>(LOBBY_STORAGE_KEY);
    if (!stored || !Array.isArray(stored)) return;
    const now = Date.now();
    const ttl = this.ttlMs();
    for (const item of stored) {
      if (item && item.listing && now - item.listing.updated_at_ms < ttl) {
        this.entries.set(item.listing.room_code, {
          ipBucket: item.ipBucket,
          listing: toPublicListing(item.listing),
        });
      }
    }
  }

  private pruneExpired(now: number): boolean {
    const ttl = this.ttlMs();
    let removed = false;
    for (const [code, entry] of this.entries) {
      if (now - entry.listing.updated_at_ms >= ttl) {
        this.entries.delete(code);
        removed = true;
      }
    }
    return removed;
  }

  private earliestExpiryMs(): number | null {
    if (this.entries.size === 0) return null;
    const ttl = this.ttlMs();
    let earliest: number | null = null;
    for (const entry of this.entries.values()) {
      const expiry = entry.listing.updated_at_ms + ttl;
      if (earliest === null || expiry < earliest) {
        earliest = expiry;
      }
    }
    return earliest;
  }

  private async persist(): Promise<void> {
    if (this.entries.size === 0) {
      await this.ctx.storage.deleteAlarm();
      await this.ctx.storage.deleteAll();
      return;
    }
    await this.ctx.storage.put(LOBBY_STORAGE_KEY, Array.from(this.entries.values()));
  }

  private async ensureAlarmForUpsert(): Promise<void> {
    const earliest = this.earliestExpiryMs();
    if (earliest === null) {
      await this.ctx.storage.deleteAlarm();
      return;
    }
    const existing = await this.ctx.storage.getAlarm();
    // Avoid rewriting the alarm on heartbeats or subsequent listings when an
    // earlier cleanup wakeup is already scheduled.
    if (existing === null || earliest < existing) {
      await this.ctx.storage.setAlarm(earliest);
    }
  }

  async upsertRoom(
    roomCode: string,
    ipBucket: string,
    input: ValidatedLobbyInput,
  ): Promise<LobbyUpsertResult> {
    const now = Date.now();
    this.pruneExpired(now);

    const existing = this.entries.get(roomCode);
    if (
      existing &&
      existing.ipBucket === ipBucket &&
      samePublicFields(existing.listing, input) &&
      now - existing.listing.updated_at_ms < MIN_UNCHANGED_HEARTBEAT_REWRITE_MS
    ) {
      return { status: "ok", listing: toPublicListing(existing.listing) };
    }
    if (!existing) {
      let ipCount = 0;
      for (const entry of this.entries.values()) {
        if (entry.ipBucket === ipBucket) {
          ipCount += 1;
        }
      }
      if (ipCount >= this.maxListingsPerIp()) {
        return { status: "per_ip_cap" };
      }
      if (this.entries.size >= this.maxEntries()) {
        return { status: "capacity_reached" };
      }
    } else if (existing.ipBucket !== ipBucket) {
      let ipCount = 0;
      for (const entry of this.entries.values()) {
        if (entry.ipBucket === ipBucket) {
          ipCount += 1;
        }
      }
      if (ipCount >= this.maxListingsPerIp()) {
        return { status: "per_ip_cap" };
      }
    }

    const listing: PublicLobbyListing = {
      room_code: roomCode,
      rom_sha256: input.rom_sha256,
      protocol_version: input.protocol_version,
      room_protocol_version: input.room_protocol_version,
      region: input.region,
      seats_filled: input.seats_filled,
      seats_max: input.seats_max,
      cold_aot_ready: input.cold_aot_ready,
      voice_enabled: input.voice_enabled,
      cheats_enabled: input.cheats_enabled,
      in_match: input.in_match,
      host_name: input.host_name,
      created_at_ms: existing ? existing.listing.created_at_ms : now,
      updated_at_ms: now,
    };
    this.entries.set(roomCode, { listing, ipBucket });
    await this.persist();
    await this.ensureAlarmForUpsert();
    return { status: "ok", listing: toPublicListing(listing) };
  }

  async removeRoom(roomCode: string): Promise<boolean> {
    const now = Date.now();
    const pruned = this.pruneExpired(now);
    const deleted = this.entries.delete(roomCode);
    if (deleted || pruned) {
      await this.persist();
    }
    return deleted;
  }

  async listRooms(filter: LobbyQueryFilter = {}): Promise<LobbyListResponse> {
    const now = Date.now();
    if (this.pruneExpired(now)) {
      await this.persist();
    }
    const wantSha = filter.romSha256?.toLowerCase();
    const wantRegion = filter.region?.toLowerCase();
    const rooms: PublicLobbyListing[] = [];
    for (const entry of this.entries.values()) {
      const l = entry.listing;
      if (wantSha !== undefined && l.rom_sha256 !== wantSha) continue;
      if (filter.protocolVersion !== undefined && l.protocol_version !== filter.protocolVersion) {
        continue;
      }
      if (
        filter.roomProtocolVersion !== undefined &&
        l.room_protocol_version !== filter.roomProtocolVersion
      ) {
        continue;
      }
      if (wantRegion !== undefined && l.region.toLowerCase() !== wantRegion) continue;
      rooms.push(toPublicListing(l));
    }
    rooms.sort((a, b) => {
      if (b.updated_at_ms !== a.updated_at_ms) {
        return b.updated_at_ms - a.updated_at_ms;
      }
      return a.room_code.localeCompare(b.room_code);
    });
    return {
      rooms,
      total: rooms.length,
      ttl_ms: this.ttlMs(),
    };
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    this.pruneExpired(now);
    if (this.entries.size === 0) {
      await this.ctx.storage.deleteAlarm();
      await this.ctx.storage.deleteAll();
      return;
    }
    await this.persist();
    const earliest = this.earliestExpiryMs();
    if (earliest !== null) {
      const minNext = now + Math.min(LOBBY_ALARM_MIN_INTERVAL_MS, this.ttlMs());
      await this.ctx.storage.setAlarm(Math.max(earliest, minNext));
    }
  }
}
