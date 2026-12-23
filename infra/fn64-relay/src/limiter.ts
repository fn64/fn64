import { DurableObject } from "cloudflare:workers";
import type { Env } from "./index";

/** How long failed joins count against an IP bucket, from the first one. */
const WINDOW_MS = 600_000;

interface FailedJoins {
  count: number;
  sinceMs: number;
}

/**
 * One per client IP bucket. The count lives in storage because an idle Durable
 * Object loses its memory within seconds, which would reset the limit.
 */
export class JoinLimiter extends DurableObject<Env> {
  private limit(): number {
    return Math.max(1, Number(this.env.MAX_FAILED_JOINS ?? "20"));
  }

  private async current(): Promise<FailedJoins> {
    const stored = await this.ctx.storage.get<FailedJoins>("failed");
    const now = Date.now();
    return stored && now - stored.sinceMs < WINDOW_MS ? stored : { count: 0, sinceMs: now };
  }

  /** Count one attempt as failed. False when the bucket is already locked out. */
  async begin(): Promise<boolean> {
    const failed = await this.current();
    if (failed.count >= this.limit()) return false;
    await this.ctx.storage.put("failed", { ...failed, count: failed.count + 1 });
    if ((await this.ctx.storage.getAlarm()) === null) {
      await this.ctx.storage.setAlarm(failed.sinceMs + WINDOW_MS);
    }
    return true;
  }

  /** Undo one `begin` whose attempt was not a wrong guess. */
  async forgive(): Promise<void> {
    const failed = await this.current();
    if (failed.count > 0) {
      await this.ctx.storage.put("failed", { ...failed, count: failed.count - 1 });
    }
  }

  async alarm(): Promise<void> {
    await this.ctx.storage.deleteAll();
  }
}
