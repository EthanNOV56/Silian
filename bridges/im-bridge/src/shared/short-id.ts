import crypto from 'node:crypto';

/**
 * Deterministic 31-bit non-negative short message ID mapper for OneBot v11
 * `message_id` compatibility across IM drivers with arbitrary string message IDs.
 *
 * Algorithm:
 *   key = `${msgId}|${chatType}|${peerUid}`
 *   digest = md5(utf8(key))
 *   digest[0] &= 0x7f
 *   shortId = digest.readInt32BE(0)
 */
export function createShortMsgId(msgId: string, chatType: number, peerUid: string): number {
  const key = `${msgId}|${chatType}|${peerUid}`;
  const digest = crypto.createHash('md5').update(key, 'utf8').digest();
  digest[0] = (digest[0] ?? 0) & 0x7f;
  return digest.readInt32BE(0);
}

/**
 * Validate a canonical positive decimal integer ID (e.g. OneBot user_id / group_id).
 * Rejects leading zeros, signs, whitespace, non-digits, zero, or > u64::MAX.
 */
export function isPositiveDecimalId(value: unknown): value is string {
  if (typeof value !== 'string') return false;
  if (!/^[1-9][0-9]*$/.test(value)) return false;
  try {
    const n = BigInt(value);
    return n > 0n && n <= 18446744073709551615n;
  } catch {
    return false;
  }
}

/**
 * Normalize a JSON positive ID (number or canonical decimal string) into string form.
 */
export function normalizePositiveId(value: unknown): string | null {
  if (typeof value === 'number') {
    if (!Number.isSafeInteger(value) || value <= 0) return null;
    return String(value);
  }
  if (typeof value === 'string') {
    return isPositiveDecimalId(value) ? value : null;
  }
  return null;
}

/**
 * Convert a validated positive decimal ID string to a JS safe integer when
 * within IEEE-754 safe range, otherwise keep the canonical string.
 */
export function toOneBotId(id: string): number | string {
  const n = Number(id);
  if (Number.isSafeInteger(n) && String(n) === id) {
    return n;
  }
  return id;
}
