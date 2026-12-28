export const MAX_POW_BITS = 24;
export const CHALLENGE_TTL_MS = 120_000;

const CHALLENGE_HEX_RE = /^[0-9a-f]{32}$/;
const NONCE_HEX_RE = /^[0-9a-fA-F]{1,32}$/;

export interface ParsedPowHeader {
  challenge: string;
  nonce: string;
}

export function parsePowBits(raw?: string): number {
  if (raw === undefined || raw.trim() === "") return 0;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed) || parsed <= 0) return 0;
  return Math.min(MAX_POW_BITS, Math.floor(parsed));
}

export function parsePowHeader(raw: string): ParsedPowHeader | null {
  const trimmed = raw.trim();
  const sep = trimmed.indexOf(":");
  if (sep <= 0 || sep !== trimmed.lastIndexOf(":")) return null;
  const challenge = trimmed.slice(0, sep);
  const nonce = trimmed.slice(sep + 1);
  if (!CHALLENGE_HEX_RE.test(challenge) || !NONCE_HEX_RE.test(nonce)) {
    return null;
  }
  return { challenge, nonce };
}

export function countLeadingZeroBits(digest: Uint8Array): number {
  let total = 0;
  for (const byte of digest) {
    if (byte === 0) {
      total += 8;
    } else {
      total += Math.clz32(byte) - 24;
      break;
    }
  }
  return total;
}

export async function verifyPowHash(
  challenge: string,
  nonce: string,
  bits: number,
): Promise<boolean> {
  if (bits <= 0) return true;
  if (bits > MAX_POW_BITS) return false;
  if (!CHALLENGE_HEX_RE.test(challenge) || !NONCE_HEX_RE.test(nonce)) {
    return false;
  }
  const input = new TextEncoder().encode(`${challenge}:${nonce}`);
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", input));
  return countLeadingZeroBits(digest) >= bits;
}

export async function solvePow(challenge: string, bits: number): Promise<string> {
  if (bits <= 0) return `${challenge}:0`;
  const encoder = new TextEncoder();
  for (let nonce = 0; ; nonce++) {
    const token = `${challenge}:${nonce.toString(16)}`;
    const digest = new Uint8Array(
      await crypto.subtle.digest("SHA-256", encoder.encode(token)),
    );
    if (countLeadingZeroBits(digest) >= bits) {
      return token;
    }
  }
}
