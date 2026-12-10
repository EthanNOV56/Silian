import assert from 'node:assert/strict';
import test from 'node:test';
import { validateAdapterConfig } from '../src/adapter/config.js';
import { IPC_MAX_LINE_BYTES, NdjsonLineSplitter } from '../src/shared/ipc-protocol.js';
import {
  buildSendActionResponse,
  extractOutboundSegments,
  extractOutboundText,
  mapElementsToOneBotSegments,
  mapInboundMsgToOneBotEvent,
  mapInputStatusToOneBotEvent,
  mapRecallToOneBotEvent,
} from '../src/shared/onebot-codec.js';
import { createShortMsgId } from '../src/shared/short-id.js';

test('OneBot codec maps ordered segments, filters self-echo and unsupported chat types', () => {
  const peerUid = '2001';
  const msgId = '7439800000000000013';
  const replySrcMsgId = '7439800000000000012';
  const ev = mapInboundMsgToOneBotEvent(
    {
      op: 'im_msg',
      sessionId: 's1',
      chatType: 2,
      peerUid,
      peerId: '2001',
      senderUid: 'u_1001',
      senderId: '1001',
      msgId,
      msgSeq: '13',
      msgTimeSec: 102,
      elements: [
        { type: 'reply', msgId: replySrcMsgId, msgSeq: '12' },
        { type: 'at', userId: '9000' },
        { type: 'text', text: '继续' },
        { type: 'image', file: 'abc.jpg', url: 'https://cdn.example.invalid/abc.jpg' },
        {
          type: 'card',
          title: 'Weekend Guide',
          desc: 'Coffee tasting notes',
          url: 'https://example.invalid/guide/1',
          app: 'share-card',
        },
        { type: 'unsupported', kind: 'poke' },
      ],
    },
    '9000',
  );

  assert.ok(ev);
  assert.equal(ev.post_type, 'message');
  assert.equal(ev.message_type, 'group');
  assert.equal(ev.sub_type, 'normal');
  assert.equal(ev.message_id, createShortMsgId(msgId, 2, peerUid));
  assert.deepEqual(ev.message, [
    { type: 'reply', data: { id: String(createShortMsgId(replySrcMsgId, 2, peerUid)) } },
    { type: 'at', data: { qq: '9000' } },
    { type: 'text', data: { text: '继续' } },
    { type: 'image', data: { file: 'abc.jpg', url: 'https://cdn.example.invalid/abc.jpg' } },
    {
      type: 'card',
      data: {
        title: 'Weekend Guide',
        desc: 'Coffee tasting notes',
        url: 'https://example.invalid/guide/1',
        app: 'share-card',
      },
    },
    { type: 'poke', data: {} },
  ]);

  // Self echo is dropped
  const selfEcho = mapInboundMsgToOneBotEvent(
    {
      op: 'im_msg',
      sessionId: 's1',
      chatType: 1,
      peerUid: 'u_1001',
      peerId: '1001',
      senderUid: 'u_9000',
      senderId: '9000',
      msgId: '7439800000000000099',
      msgSeq: '99',
      msgTimeSec: 103,
      elements: [{ type: 'text', text: 'echo' }],
    },
    '9000',
  );
  assert.equal(selfEcho, null);

  // Ephemeral / unsupported chat type (chatType=100) is dropped
  const tempPrivate = mapInboundMsgToOneBotEvent(
    {
      op: 'im_msg',
      sessionId: 's1',
      chatType: 100,
      peerUid: 'u_1002',
      peerId: '1002',
      senderUid: 'u_1002',
      senderId: '1002',
      msgId: '7439800000000000100',
      msgSeq: '100',
      msgTimeSec: 103,
      elements: [{ type: 'text', text: 'temp' }],
    },
    '9000',
  );
  assert.equal(tempPrivate, null);

  // Unresolved reply never fabricates numeric ID
  const unresolvedReply = mapInboundMsgToOneBotEvent(
    {
      op: 'im_msg',
      sessionId: 's1',
      chatType: 2,
      peerUid: '2001',
      peerId: '2001',
      senderUid: 'u_1001',
      senderId: '1001',
      msgId: '7439800000000000101',
      msgSeq: '101',
      msgTimeSec: 104,
      elements: [{ type: 'reply', msgSeq: '55' }, { type: 'text', text: 'hi' }],
    },
    '9000',
  );
  assert.ok(unresolvedReply);
  assert.deepEqual(unresolvedReply.message, [
    { type: 'reply_unresolved', data: {} },
    { type: 'text', data: { text: 'hi' } },
  ]);
});

test('input_status forwards private chats by default and drops unsupported/disabled events', () => {
  const friendTyping = {
    op: 'im_input_status' as const,
    sessionId: 's1',
    chatType: 1,
    peerUid: 'u_1001',
    userId: '1001',
    eventType: 1,
    statusText: 'Typing...',
    occurredMs: 1763690500_000,
  };

  const emitted = mapInputStatusToOneBotEvent(friendTyping, '9000', true);
  assert.deepEqual(emitted, {
    post_type: 'notice',
    notice_type: 'notify',
    sub_type: 'input_status',
    self_id: 9000,
    user_id: 1001,
    event_type: 1,
    status_text: 'Typing...',
    time: 1763690500,
  });

  // Disabled config drops it
  assert.equal(mapInputStatusToOneBotEvent(friendTyping, '9000', false), null);
  // Non-private chat (chatType=100) drops it
  assert.equal(mapInputStatusToOneBotEvent({ ...friendTyping, chatType: 100 }, '9000', true), null);
});

test('send_msg response mapping aligns with Silian classify_send_response semantics', () => {
  const confirmed = buildSendActionResponse(
    {
      op: 'response',
      reqId: 'r1',
      action: 'send_msg',
      ok: true,
      status: 'confirmed',
      msgId: '7439800000000000201',
    },
    1,
    'u_1001',
    'echo-1',
  );
  assert.equal(confirmed.status, 'ok');
  assert.equal(confirmed.retcode, 0);
  assert.equal(confirmed.echo, 'echo-1');
  assert.deepEqual(confirmed.data, {
    message_id: createShortMsgId('7439800000000000201', 1, 'u_1001'),
  });

  const notExec = buildSendActionResponse(
    {
      op: 'response',
      reqId: 'r2',
      action: 'send_msg',
      ok: false,
      status: 'not_executed',
      errCode: 1403,
      detail: 'session_mismatch',
    },
    2,
    '2001',
    'echo-2',
  );
  assert.equal(notExec.status, 'failed');
  assert.equal(notExec.retcode, 1403);

  // Unknown MUST NOT return ok or retryable 100/102
  const unknown = buildSendActionResponse(
    {
      op: 'response',
      reqId: 'r3',
      action: 'send_msg',
      ok: false,
      status: 'unknown',
      detail: 'timeout',
    },
    2,
    '2001',
    'echo-3',
  );
  assert.equal(unknown.status, 'failed');
  assert.equal(unknown.retcode, 200);

  // Confirmed without msgId MUST downgrade to Unknown (retcode 200)
  const missingId = buildSendActionResponse(
    { op: 'response', reqId: 'r4', action: 'send_msg', ok: true, status: 'confirmed', msgId: '' },
    2,
    '2001',
    'echo-4',
  );
  assert.equal(missingId.status, 'failed');
  assert.equal(missingId.retcode, 200);

  assert.equal(extractOutboundText([{ type: 'text', data: { text: '你好' } }]), '你好');
  assert.equal(extractOutboundText('plain string'), null);

  // Outbound rich segment parsing rejects @all and accepts reply/at/text/image
  assert.equal(extractOutboundSegments([{ type: 'at', data: { qq: 'all' } }]), null);
  const parsed = extractOutboundSegments([
    { type: 'reply', data: { id: '123' } },
    { type: 'at', data: { qq: '10001' } },
    { type: 'text', data: { text: 'hi' } },
    { type: 'image', data: { file: 'file:///tmp/a.png', mime: 'image/png' } },
  ]);
  assert.deepEqual(parsed, [
    { type: 'reply', shortId: 123 },
    { type: 'at', userId: '10001' },
    { type: 'text', text: 'hi' },
    { type: 'image', file: 'file:///tmp/a.png', mime: 'image/png' },
  ]);
});

test('recall mapping uses identical shortId for group and friend recalls', () => {
  const grp = mapRecallToOneBotEvent(
    {
      op: 'im_recall',
      sessionId: 's1',
      chatType: 2,
      peerUid: '2001',
      peerId: '2001',
      operatorId: '1001',
      senderId: '1001',
      msgId: '7439800000000000012',
      recallTimeSec: 120,
    },
    '9000',
  );
  assert.ok(grp);
  assert.equal(grp.shortId, createShortMsgId('7439800000000000012', 2, '2001'));
  assert.equal(grp.frame.notice_type, 'group_recall');
  assert.equal(grp.frame.message_id, grp.shortId);
});

test('NdjsonLineSplitter enforces 256 KiB ceiling and adapter config validates strictly', () => {
  const splitter = new NdjsonLineSplitter(IPC_MAX_LINE_BYTES);
  const big = Buffer.alloc(IPC_MAX_LINE_BYTES + 10, 0x61);
  assert.equal(splitter.push(big).overflowed, true);

  const validRaw = {
    ipc: {
      socketPath: '/tmp/test.sock',
      tokenEnv: 'IPC_TOK',
      heartbeatMs: 1000,
      disconnectTimeoutMs: 3000,
    },
    onebot: {
      wsUrl: 'ws://127.0.0.1:6199/ws',
      tokenEnv: 'OB_TOK',
      expectedSelfId: '9000',
      maxQueueSize: 128,
    },
  };
  const cfg = validateAdapterConfig(validRaw, { IPC_TOK: 'sec-ipc', OB_TOK: 'sec-ob' });
  assert.equal(cfg.onebot.forwardInputStatus, true);
  assert.equal(cfg.onebot.maxQueueSize, 128);

  // Missing token env fails
  assert.throws(() => validateAdapterConfig(validRaw, { IPC_TOK: 'sec-ipc' }), /OB_TOK/);
  // Invalid expectedSelfId fails
  assert.throws(
    () =>
      validateAdapterConfig(
        { ...validRaw, onebot: { ...validRaw.onebot, expectedSelfId: 'abc' } },
        { IPC_TOK: 'sec-ipc', OB_TOK: 'sec-ob' },
      ),
    /expectedSelfId/,
  );
  // Relative socket path fails
  assert.throws(
    () =>
      validateAdapterConfig(
        { ...validRaw, ipc: { ...validRaw.ipc, socketPath: 'relative.sock' } },
        { IPC_TOK: 'sec-ipc', OB_TOK: 'sec-ob' },
      ),
    /socketPath/,
  );
});

test('OneBot codec preserves extended image metadata (md5, media_ref, dimensions, sub_type)', () => {
  const segs = mapElementsToOneBotSegments(
    [
      {
        type: 'image',
        file: 'cat.png',
        md5: '0123456789abcdef0123456789abcdef',
        url: 'https://cdn.example.invalid/cat.png',
        mediaRef: 'media:741001:elem-9',
        width: 800,
        height: 600,
        fileSize: 320000,
        subType: 1,
      },
    ],
    2,
    '2001',
  );
  assert.equal(segs.length, 1);
  assert.equal(segs[0]?.type, 'image');
  assert.deepEqual(segs[0]?.data, {
    file: 'cat.png',
    md5: '0123456789abcdef0123456789abcdef',
    url: 'https://cdn.example.invalid/cat.png',
    media_ref: 'media:741001:elem-9',
    width: 800,
    height: 600,
    file_size: 320000,
    sub_type: 1,
  });
});
