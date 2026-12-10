import assert from 'node:assert/strict';
import test from 'node:test';
import { decodeSysMsgGroupChange, encodeGroupChangeSysMsg } from '../src/shared/protobuf.js';

test('decodeSysMsgGroupChange decodes PushMsgBody type 33 (group_increase)', () => {
  const raw = encodeGroupChangeSysMsg({
    type: 33,
    groupUin: 2001,
    memberUid: 'u_member_1003',
    operatorUid: 'u_admin_1001',
    decreaseType: 131, // invite
    timestampSec: 1763690000,
  });

  const decoded = decodeSysMsgGroupChange(raw);
  assert.ok(decoded);
  assert.equal(decoded.kind, 'increase');
  assert.equal(decoded.subType, 'invite');
  assert.equal(decoded.groupCode, '2001');
  assert.equal(decoded.memberUid, 'u_member_1003');
  assert.equal(decoded.operatorUid, 'u_admin_1001');
  assert.equal(decoded.timestampSec, 1763690000);
});

test('decodeSysMsgGroupChange decodes PushMsgBody type 34 (group_decrease) with protobuf and ASCII operatorInfo', () => {
  // 1. Self kicked (decreaseType=3) with nested GroupChangeInfo protobuf operatorUid
  const rawKickMe = encodeGroupChangeSysMsg({
    type: 34,
    groupUin: 1130403803,
    memberUid: 'u_self_9000',
    decreaseType: 3,
    operatorUid: 'u_owner_1001',
    encodeOperatorAsProto: true,
    timestampSec: 1763690100,
  });

  const decKickMe = decodeSysMsgGroupChange(rawKickMe);
  assert.ok(decKickMe);
  assert.equal(decKickMe.kind, 'decrease');
  assert.equal(decKickMe.subType, 'kick_me');
  assert.equal(decKickMe.groupCode, '1130403803');
  assert.equal(decKickMe.memberUid, 'u_self_9000');
  assert.equal(decKickMe.operatorUid, 'u_owner_1001');

  // 2. Normal leave (decreaseType=130) with ASCII operatorUid
  const rawLeave = encodeGroupChangeSysMsg({
    type: 34,
    groupUin: 2001,
    memberUid: 'u_member_1002',
    decreaseType: 130,
    operatorUid: 'u_member_1002',
    encodeOperatorAsProto: false,
  });

  const decLeave = decodeSysMsgGroupChange(rawLeave);
  assert.ok(decLeave);
  assert.equal(decLeave.kind, 'decrease');
  assert.equal(decLeave.subType, 'leave');
  assert.equal(decLeave.groupCode, '2001');
  assert.equal(decLeave.memberUid, 'u_member_1002');
  assert.equal(decLeave.operatorUid, 'u_member_1002');
});

test('decodeSysMsgGroupChange ignores non-33/34 system messages and handles corrupt bytes safely', () => {
  // Empty and truncated bytes must return null without throwing
  assert.equal(decodeSysMsgGroupChange(new Uint8Array()), null);
  assert.equal(decodeSysMsgGroupChange(new Uint8Array([0xff, 0xff, 0xff])), null);
  assert.equal(decodeSysMsgGroupChange(new Uint8Array([0x12, 0x7f, 0x08, 0x21])), null);

  // ContentHead.type = 44 (group admin change, not 33/34)
  // Field 2 (contentHead) -> field 1 = 44 (0x2c)
  const type44 = new Uint8Array([0x12, 0x02, 0x08, 0x2c]);
  assert.equal(decodeSysMsgGroupChange(type44), null);
});
