import { DurableObject } from "cloudflare:workers";
import type { Env } from "./index";
import { CHALLENGE_TTL_MS, MAX_POW_BITS } from "./pow";

/** Window duration for both failed-join and room-create caps per IP bucket. */
export const WINDOW_MS = 600_000;
/** Window duration for public lobby directory queries per IP bucket. */
export const LOBBY_QUERY_WINDOW_MS = 60_000;
/** Window duration for public lobby PUT/DELETE mutations per IP bucket. */
export const LOBBY_MUTATION_WINDOW_MS = 60_000;
/** Cap on outstanding PoW challenges per IP bucket to bound DO storage. */
export const MAX_PENDING_CHALLENGES = 8;

const KEY_FAILED = "failed";
const KEY_CREATES = "creates";
const KEY_CHALLENGES = "challenges";
const KEY_CHALLENGE_COUNT = "challenge_count";
const KEY_LOBBY_QUERIES = "lobby_queries";
const KEY_LOBBY_MUTATIONS = "lobby_mutations";

interface WindowCounter {
  count: number;
  sinceMs: number;
}

interface PendingChallenge {
  challenge: string;
  bits: number;
  expiresAtMs: number;
}

export type ChallengeIssueResult =
  | { status: "ok"; challenge: string; bits: number; expiresInMs: number }
  | { status: "rate_limited" };

export type BeginCreateResult = "ok" | "rate_limited" | "pow_required" | "pow_invalid";

function randomChallengeHex(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/**
 * One per client IP bucket. Counters and single-use PoW challenges live in
 * storage because an idle Durable Object loses its memory within seconds,
 * which would reset limits or drop pending challenges.
 */
export class JoinLimiter extends DurableObject<Env> {
  private failedLimit(): number {
    return Math.max(1, Number(this.env.MAX_FAILED_JOINS ?? "20"));
  }

  private createLimit(): number {
    return Math.max(1, Number(this.env.MAX_CREATES_PER_WINDOW ?? "30"));
  }

  private challengeLimit(): number {
    return Math.max(1, Number(this.env.MAX_CHALLENGES_PER_WINDOW ?? "60"));
  }

  private lobbyQueryLimit(): number {
    return Math.max(1, Number(this.env.MAX_LOBBY_QUERIES_PER_WINDOW ?? "120"));
  }

  private lobbyMutationLimit(): number {
    return Math.max(1, Number(this.env.MAX_LOBBY_MUTATIONS_PER_WINDOW ?? "30"));
  }

  private async currentCounter(
    key: string,
    now: number,
    windowMs = WINDOW_MS,
  ): Promise<WindowCounter> {
    const stored = await this.ctx.storage.get<WindowCounter>(key);
    return stored && now - stored.sinceMs < windowMs ? stored : { count: 0, sinceMs: now };
  }

  private async currentChallenges(now: number): Promise<PendingChallenge[]> {
    const stored = await this.ctx.storage.get<PendingChallenge[]>(KEY_CHALLENGES);
    if (!stored || stored.length === 0) return [];
    return stored.filter((entry) => now < entry.expiresAtMs);
  }

  private async ensureAlarmBy(expiresAtMs: number): Promise<void> {
    const existing = await this.ctx.storage.getAlarm();
    if (existing === null || expiresAtMs < existing) {
      await this.ctx.storage.setAlarm(expiresAtMs);
    }
  }

  /** Count one join attempt as failed. False when the bucket is already locked out. */
  async begin(): Promise<boolean> {
    const now = Date.now();
    const failed = await this.currentCounter(KEY_FAILED, now);
    if (failed.count >= this.failedLimit()) return false;
    await this.ctx.storage.put(KEY_FAILED, { ...failed, count: failed.count + 1 });
    await this.ensureAlarmBy(failed.sinceMs + WINDOW_MS);
    return true;
  }

  /** Undo one `begin` whose attempt was not a wrong guess. */
  async forgive(): Promise<void> {
    const now = Date.now();
    const failed = await this.currentCounter(KEY_FAILED, now);
    if (failed.count > 0) {
      await this.ctx.storage.put(KEY_FAILED, { ...failed, count: failed.count - 1 });
    }
  }

  /** Issue a short-lived single-use PoW challenge bound to this IP bucket. */
  async issueChallenge(rawBits: number): Promise<ChallengeIssueResult> {
    const now = Date.now();
    const creates = await this.currentCounter(KEY_CREATES, now);
    if (creates.count >= this.createLimit()) {
      return { status: "rate_limited" };
    }
    const issued = await this.currentCounter(KEY_CHALLENGE_COUNT, now);
    if (issued.count >= this.challengeLimit()) {
      return { status: "rate_limited" };
    }
    await this.ctx.storage.put(KEY_CHALLENGE_COUNT, { ...issued, count: issued.count + 1 });
    await this.ensureAlarmBy(issued.sinceMs + WINDOW_MS);

    const bits = Math.max(0, Math.min(MAX_POW_BITS, Math.floor(rawBits)));
    if (bits === 0) {
      return { status: "ok", challenge: "", bits: 0, expiresInMs: 0 };
    }
    const active = await this.currentChallenges(now);
    const challenge = randomChallengeHex();
    const expiresAtMs = now + CHALLENGE_TTL_MS;
    active.push({ challenge, bits, expiresAtMs });
    while (active.length > MAX_PENDING_CHALLENGES) {
      active.shift();
    }
    await this.ctx.storage.put(KEY_CHALLENGES, active);
    await this.ensureAlarmBy(active[0].expiresAtMs);
    return { status: "ok", challenge, bits, expiresInMs: CHALLENGE_TTL_MS };
  }

  /**
   * Atomically enforce the room-create window cap and, when `requiredBits > 0`,
   * verify and consume the caller's single-use challenge before counting the create.
   * The caller must already have verified the SHA-256 hash when `challenge !== null`.
   */
  async beginCreate(
    challenge: string | null,
    requiredBits: number,
  ): Promise<BeginCreateResult> {
    const now = Date.now();
    const creates = await this.currentCounter(KEY_CREATES, now);
    if (creates.count >= this.createLimit()) {
      return "rate_limited";
    }
    const bits = Math.max(0, Math.min(MAX_POW_BITS, Math.floor(requiredBits)));
    if (bits > 0) {
      if (challenge === null) {
        return "pow_required";
      }
      const active = await this.currentChallenges(now);
      const idx = active.findIndex(
        (entry) => entry.challenge === challenge && entry.bits >= bits,
      );
      if (idx < 0) {
        return "pow_invalid";
      }
      active.splice(idx, 1);
      if (active.length > 0) {
        await this.ctx.storage.put(KEY_CHALLENGES, active);
      } else {
        await this.ctx.storage.delete(KEY_CHALLENGES);
      }
    }

    await this.ctx.storage.put(KEY_CREATES, { ...creates, count: creates.count + 1 });
    await this.ensureAlarmBy(creates.sinceMs + WINDOW_MS);
    return "ok";
  }

  /** Undo one `beginCreate` if the room could not be allocated (e.g. 503). */
  async forgiveCreate(): Promise<void> {
    const now = Date.now();
    const creates = await this.currentCounter(KEY_CREATES, now);
    if (creates.count > 0) {
      await this.ctx.storage.put(KEY_CREATES, { ...creates, count: creates.count - 1 });
    }
  }

  /** Rate-limit `GET /lobby` queries per IP bucket before waking the directory DO. */
  async beginLobbyQuery(): Promise<boolean> {
    const now = Date.now();
    const queries = await this.currentCounter(KEY_LOBBY_QUERIES, now, LOBBY_QUERY_WINDOW_MS);
    if (queries.count >= this.lobbyQueryLimit()) {
      return false;
    }
    await this.ctx.storage.put(KEY_LOBBY_QUERIES, {
      ...queries,
      count: queries.count + 1,
    });
    await this.ensureAlarmBy(queries.sinceMs + LOBBY_QUERY_WINDOW_MS);
    return true;
  }

  /**
   * Rate-limit `PUT` / `DELETE /lobby/<CODE>` mutations per IP bucket BEFORE
   * waking `RelayRoom` or `PublicLobby`.
   */
  async beginLobbyMutation(): Promise<boolean> {
    const now = Date.now();
    const mutations = await this.currentCounter(
      KEY_LOBBY_MUTATIONS,
      now,
      LOBBY_MUTATION_WINDOW_MS,
    );
    if (mutations.count >= this.lobbyMutationLimit()) {
      return false;
    }
    await this.ctx.storage.put(KEY_LOBBY_MUTATIONS, {
      ...mutations,
      count: mutations.count + 1,
    });
    await this.ensureAlarmBy(mutations.sinceMs + LOBBY_MUTATION_WINDOW_MS);
    return true;
  }

  async alarm(): Promise<void> {
    const now = Date.now();
    let nextExpiry: number | null = null;
    const track = (expiry: number): void => {
      if (nextExpiry === null || expiry < nextExpiry) {
        nextExpiry = expiry;
      }
    };

    const failed = await this.ctx.storage.get<WindowCounter>(KEY_FAILED);
    if (failed) {
      const expiry = failed.sinceMs + WINDOW_MS;
      if (now >= expiry || failed.count === 0) {
        await this.ctx.storage.delete(KEY_FAILED);
      } else {
        track(expiry);
      }
    }

    const creates = await this.ctx.storage.get<WindowCounter>(KEY_CREATES);
    if (creates) {
      const expiry = creates.sinceMs + WINDOW_MS;
      if (now >= expiry || creates.count === 0) {
        await this.ctx.storage.delete(KEY_CREATES);
      } else {
        track(expiry);
      }
    }

    const challengeCount = await this.ctx.storage.get<WindowCounter>(KEY_CHALLENGE_COUNT);
    if (challengeCount) {
      const expiry = challengeCount.sinceMs + WINDOW_MS;
      if (now >= expiry || challengeCount.count === 0) {
        await this.ctx.storage.delete(KEY_CHALLENGE_COUNT);
      } else {
        track(expiry);
      }
    }

    const lobbyQueries = await this.ctx.storage.get<WindowCounter>(KEY_LOBBY_QUERIES);
    if (lobbyQueries) {
      const expiry = lobbyQueries.sinceMs + LOBBY_QUERY_WINDOW_MS;
      if (now >= expiry || lobbyQueries.count === 0) {
        await this.ctx.storage.delete(KEY_LOBBY_QUERIES);
      } else {
        track(expiry);
      }
    }

    const lobbyMutations = await this.ctx.storage.get<WindowCounter>(KEY_LOBBY_MUTATIONS);
    if (lobbyMutations) {
      const expiry = lobbyMutations.sinceMs + LOBBY_MUTATION_WINDOW_MS;
      if (now >= expiry || lobbyMutations.count === 0) {
        await this.ctx.storage.delete(KEY_LOBBY_MUTATIONS);
      } else {
        track(expiry);
      }
    }

    const challenges = await this.ctx.storage.get<PendingChallenge[]>(KEY_CHALLENGES);
    if (challenges) {
      const active = challenges.filter((entry) => now < entry.expiresAtMs);
      if (active.length === 0) {
        await this.ctx.storage.delete(KEY_CHALLENGES);
      } else {
        if (active.length !== challenges.length) {
          await this.ctx.storage.put(KEY_CHALLENGES, active);
        }
        for (const entry of active) {
          track(entry.expiresAtMs);
        }
      }
    }

    if (nextExpiry !== null) {
      await this.ctx.storage.setAlarm(nextExpiry);
    } else {
      await this.ctx.storage.deleteAlarm();
      await this.ctx.storage.deleteAll();
    }
  }
}
