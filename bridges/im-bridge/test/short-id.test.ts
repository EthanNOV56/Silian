import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import test from 'node:test';
import {
  createShortMsgId,
  isPositiveDecimalId,
  normalizePositiveId,
  toOneBotId,
} from '../src/shared/short-id.js';

function referenceShortMsgId(chatType: number, peerUid: string, msgId: string): number {
  const key = `${msgId}|${chatType}|${peerUid}`;
  const hash = crypto.createHash('md5').update(key).digest();
  const firstByte = hash[0];
  if (firstByte !== undefined) {
    hash[0] = firstByte & 0x7f;
  }
  return hash.readInt32BE(0);
}

test('createShortMsgId produces deterministic 31-bit non-negative IDs across private and group vectors', () => {
  const vectors: Array<{ msgId: string; chatType: number; peerUid: string }> = [
    { msgId: '7439812345678901234', chatType: 1, peerUid: 'u_friend_1001' },
    { msgId: '7439812345678901235', chatType: 2, peerUid: '2001' },
    { msgId: '7439812345678901236', chatType: 2, peerUid: '1130403803' },
    { msgId: '7439812345678901237', chatType: 1, peerUid: 'u_abcDEF_1234567890' },
    // Vector whose md5 first byte has MSB = 1 (verifies 0x7f masking)
    { msgId: '1', chatType: 1, peerUid: 'u_msb_test_0' },
    { msgId: '2', chatType: 2, peerUid: '999999999' },
  ];

  let sawMsbMasked = false;
  for (const v of vectors) {
    const rawDigest = crypto
      .createHash('md5')
      .update(`${v.msgId}|${v.chatType}|${v.peerUid}`)
      .digest();
    if (((rawDigest[0] ?? 0) & 0x80) !== 0) {
      sawMsbMasked = true;
    }
    const got = createShortMsgId(v.msgId, v.chatType, v.peerUid);
    const expected = referenceShortMsgId(v.chatType, v.peerUid, v.msgId);
    assert.equal(got, expected, `mismatch for ${JSON.stringify(v)}`);
    assert.ok(
      Number.isInteger(got) && got >= 0 && got <= 0x7fffffff,
      `shortId must be 31-bit non-negative int32, got ${got}`,
    );
  }
  assert.ok(sawMsbMasked, 'test vectors must include at least one digest with MSB=1');
});

test('createShortMsgId distinguishes chatType and peerUid for identical msgId', () => {
  const a = createShortMsgId('7439812345678901234', 1, 'u_1001');
  const b = createShortMsgId('7439812345678901234', 2, 'u_1001');
  const c = createShortMsgId('7439812345678901234', 1, 'u_1002');
  assert.notEqual(a, b);
  assert.notEqual(a, c);
});

test('positive ID validation rejects leading zeros, negatives, floats, and non-digits', () => {
  assert.equal(isPositiveDecimalId('9000'), true);
  assert.equal(isPositiveDecimalId('2000000001'), true);
  assert.equal(isPositiveDecimalId('0'), false);
  assert.equal(isPositiveDecimalId('09000'), false);
  assert.equal(isPositiveDecimalId('-1'), false);
  assert.equal(isPositiveDecimalId('9000.5'), false);
  assert.equal(isPositiveDecimalId('u_123'), false);
  assert.equal(normalizePositiveId(1001), '1001');
  assert.equal(normalizePositiveId(0), null);
  assert.equal(normalizePositiveId(-5), null);
  assert.equal(normalizePositiveId(1.5), null);
  assert.equal(toOneBotId('9000'), 9000);
  assert.equal(toOneBotId('18446744073709551615'), '18446744073709551615');
});
