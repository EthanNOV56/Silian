import assert from 'node:assert/strict';
import { type ChildProcess, spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { type RawData, WebSocket, WebSocketServer } from 'ws';
import { AdapterBridge } from '../src/adapter/bridge.js';
import { validateAdapterConfig } from '../src/adapter/config.js';
import { OneBotWsClient } from '../src/adapter/ws-client.js';
import { attachImBackendDriver, DriverIpcServer } from '../src/driver/ipc-server.js';
import { MockImDriver } from '../src/driver/mock-driver.js';
import { encodeGroupChangeSysMsg } from '../src/shared/protobuf.js';
import { createShortMsgId } from '../src/shared/short-id.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const bridgeRoot = path.resolve(__dirname, '..');

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

async function waitUntil(
  pred: () => boolean | Promise<boolean>,
  timeoutMs = 5000,
  label = 'condition',
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await pred()) return;
    await sleep(25);
  }
  throw new Error(`timed out after ${timeoutMs}ms waiting for ${label}`);
}

interface MockOneBotServer {
  port: number;
  wsUrl: string;
  token: string;
  events: Array<Record<string, unknown>>;
  lastHeaders: http.IncomingHttpHeaders | null;
  sendAction: (
    action: string,
    params?: Record<string, unknown>,
    echo?: string,
  ) => Promise<Record<string, unknown>>;
  closeActiveClient: (code?: number, reason?: string) => void;
  close: () => Promise<void>;
}

async function startMockOneBotWsServer(opts: {
  token: string;
  expectedSelfId?: string;
}): Promise<MockOneBotServer> {
  const server = http.createServer();
  const wss = new WebSocketServer({ noServer: true });

  let activeSocket: WebSocket | null = null;
  let lastHeaders: http.IncomingHttpHeaders | null = null;
  const events: Array<Record<string, unknown>> = [];
  const pendingEchoes = new Map<string, (resp: Record<string, unknown>) => void>();

  server.on('upgrade', (req, socket, head) => {
    lastHeaders = req.headers;
    const auth = req.headers.authorization;
    const selfId = req.headers['x-self-id'];
    if (auth !== `Bearer ${opts.token}`) {
      socket.write('HTTP/1.1 401 Unauthorized\r\n\r\n');
      socket.destroy();
      return;
    }
    if (opts.expectedSelfId && selfId !== opts.expectedSelfId) {
      socket.write('HTTP/1.1 403 Forbidden\r\n\r\n');
      socket.destroy();
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      wss.emit('connection', ws, req);
    });
  });

  wss.on('connection', (ws) => {
    activeSocket = ws;
    ws.on('message', (raw: RawData) => {
      const text = typeof raw === 'string' ? raw : raw.toString('utf8');
      const frame = JSON.parse(text) as Record<string, unknown>;
      if (typeof frame.echo === 'string' && pendingEchoes.has(frame.echo)) {
        const resolver = pendingEchoes.get(frame.echo);
        pendingEchoes.delete(frame.echo);
        resolver?.(frame);
        return;
      }
      events.push(frame);
    });
    ws.on('close', () => {
      if (activeSocket === ws) {
        activeSocket = null;
      }
    });
  });

  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', () => resolve()));
  const addr = server.address();
  if (!addr || typeof addr === 'string') {
    throw new Error('failed to bind mock OneBot WS port');
  }

  let nextEcho = 1;
  return {
    port: addr.port,
    wsUrl: `ws://127.0.0.1:${addr.port}/ws`,
    token: opts.token,
    events,
    get lastHeaders() {
      return lastHeaders;
    },
    async sendAction(action: string, params: Record<string, unknown> = {}, echo?: string) {
      if (!activeSocket || activeSocket.readyState !== WebSocket.OPEN) {
        throw new Error('no active OneBot WS client');
      }
      const key = echo ?? `echo-${nextEcho++}`;
      const respPromise = new Promise<Record<string, unknown>>((resolve, reject) => {
        const timer = setTimeout(() => {
          pendingEchoes.delete(key);
          reject(new Error(`timed out waiting for OneBot action response (${action}, echo=${key})`));
        }, 4000);
        pendingEchoes.set(key, (frame) => {
          clearTimeout(timer);
          resolve(frame);
        });
      });
      activeSocket.send(JSON.stringify({ action, params, echo: key }));
      return respPromise;
    },
    closeActiveClient(code = 1012, reason = 'server_restart') {
      activeSocket?.close(code, reason);
    },
    async close() {
      for (const client of wss.clients) {
        client.terminate();
      }
      await new Promise<void>((resolve) => wss.close(() => resolve()));
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

test('DriverIpcServer enforces 0600 mode, constant-time token auth, and graceful closing flush', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'silian-ipc-auth-'));
  const socketPath = path.join(dir, 'bridge.sock');
  const srv = new DriverIpcServer({
    socketPath,
    token: 'super-secret-ipc-token',
    getHelloSnapshot: () => ({
      op: 'hello_ack',
      loggedIn: true,
      sessionId: 'sess-auth',
      selfId: '9000',
      selfUid: 'u_9000',
      nick: 'AuthBot',
    }),
    onRequest: async (req) => ({
      op: 'response',
      reqId: req.reqId,
      action: req.op as 'get_login_info',
      ok: true,
      selfId: '9000',
      nick: 'AuthBot',
    }),
  });

  try {
    await srv.start();
    const mode = fs.statSync(socketPath).mode & 0o777;
    assert.equal(mode, 0o600, `expected UDS mode 0600, got ${mode.toString(8)}`);

    // 1. Bad token is rejected immediately with zero data.
    const badTokenClosed = await new Promise<boolean>((resolve) => {
      const c = net.createConnection(socketPath);
      let gotData = false;
      c.on('connect', () => {
        c.write(JSON.stringify({ op: 'hello', v: 1, token: 'wrong-token' }) + '\n');
      });
      c.on('data', () => {
        gotData = true;
      });
      c.on('close', () => resolve(!gotData));
    });
    assert.equal(badTokenClosed, true, 'bad IPC token must close with zero hello_ack');

    // 2. Wrong protocol version is rejected immediately with zero data.
    const badVersionClosed = await new Promise<boolean>((resolve) => {
      const c = net.createConnection(socketPath);
      let gotData = false;
      c.on('connect', () => {
        c.write(JSON.stringify({ op: 'hello', v: 99, token: 'super-secret-ipc-token' }) + '\n');
      });
      c.on('data', () => {
        gotData = true;
      });
      c.on('close', () => resolve(!gotData));
    });
    assert.equal(badVersionClosed, true, 'unsupported IPC version must close with zero hello_ack');

    // 3. Valid hello receives hello_ack, ping/pong works, and close() flushes session_offline(closing).
    const receivedLines: string[] = [];
    const clientClosed = new Promise<void>((resolve, reject) => {
      const c = net.createConnection(socketPath);
      let buf = '';
      c.on('connect', () => {
        c.write(JSON.stringify({ op: 'hello', v: 1, token: 'super-secret-ipc-token' }) + '\n');
      });
      c.on('data', (chunk) => {
        buf += chunk.toString('utf8');
        let idx: number;
        while ((idx = buf.indexOf('\n')) !== -1) {
          receivedLines.push(buf.slice(0, idx));
          buf = buf.slice(idx + 1);
          if (receivedLines.length === 1) {
            c.write(JSON.stringify({ op: 'ping', ts: 42 }) + '\n');
          } else if (receivedLines.length === 2) {
            srv.emit({ op: 'session_offline', sessionId: 'sess-auth', reason: 'closing' });
            void srv.close();
          }
        }
      });
      c.on('close', () => resolve());
      c.on('error', reject);
    });

    await clientClosed;
    const frames = receivedLines.map((l) => JSON.parse(l) as Record<string, unknown>);
    assert.equal(frames[0]?.op, 'hello_ack');
    assert.equal(frames[0]?.loggedIn, true);
    assert.deepEqual(frames[1], { op: 'pong', ts: 42 });
    assert.ok(
      frames.some(
        (f) => f.op === 'session_offline' && f.sessionId === 'sess-auth' && f.reason === 'closing',
      ),
    );
  } finally {
    await srv.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('Full E2E: MockImDriver -> DriverIpcServer -> AdapterBridge -> Mock OneBot WS', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'silian-mock-e2e-'));
  const ipcDir = path.join(dir, 'ipc');
  const allowedDir = path.join(dir, 'allowed');
  const outsideDir = path.join(dir, 'outside');
  fs.mkdirSync(ipcDir, { recursive: true });
  fs.mkdirSync(allowedDir, { recursive: true });
  fs.mkdirSync(outsideDir, { recursive: true });

  const pngBytes = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13]);
  const goodImg = path.join(allowedDir, 'sample.png');
  const outsideImg = path.join(outsideDir, 'secret.png');
  fs.writeFileSync(goodImg, pngBytes);
  fs.writeFileSync(outsideImg, pngBytes);

  const socketPath = path.join(ipcDir, 'bridge.sock');
  const ipcToken = 'mock-ipc-secret-e2e';
  const obToken = 'mock-onebot-secret-e2e';

  const driver = new MockImDriver({
    selfId: '9000',
    nick: 'SilianMock',
    outboundStagingDir: path.join(ipcDir, 'outbound-staging'),
    groups: [
      {
        summary: { groupCode: '2001', groupName: 'Dev Chat', memberCount: 3, maxMember: 200 },
        members: [
          { userId: '1001', uid: 'u_1001', nick: 'Alice', card: 'A', role: 'owner' },
          { userId: '1002', uid: 'u_1002', nick: 'Bob', card: 'B', role: 'member' },
          { userId: '9000', uid: 'u_9000', nick: 'SilianMock', card: '', role: 'member' },
        ],
      },
    ],
  });
  driver.registerMedia('media:img-1', {
    inlineBase64: pngBytes.toString('base64'),
    md5: '0123456789abcdef0123456789abcdef',
    mime: 'image/png',
    byteSize: pngBytes.length,
    width: 64,
    height: 64,
  });

  const attached = attachImBackendDriver(driver, {
    socketPath,
    token: ipcToken,
    heartbeatMs: 300,
  });
  const wsServer = await startMockOneBotWsServer({ token: obToken, expectedSelfId: '9000' });

  const cfg = validateAdapterConfig(
    {
      ipc: {
        socketPath,
        tokenEnv: 'TEST_IPC_TOK',
        heartbeatMs: 300,
        disconnectTimeoutMs: 1200,
        reconnectBaseMs: 50,
        reconnectMaxMs: 200,
        allowedOutboundRoots: [allowedDir],
      },
      onebot: {
        wsUrl: wsServer.wsUrl,
        tokenEnv: 'TEST_OB_TOK',
        expectedSelfId: '9000',
        reconnectBaseMs: 50,
        reconnectMaxMs: 200,
        heartbeatMs: 200,
        forwardInputStatus: true,
        actionTimeoutMs: 1500,
      },
    },
    { TEST_IPC_TOK: ipcToken, TEST_OB_TOK: obToken },
  );

  const bridge = new AdapterBridge(cfg);

  try {
    await attached.start();
    bridge.start();

    await waitUntil(() => bridge.getState() === 'Ready', 4000, 'AdapterBridge Ready');
    await waitUntil(
      () =>
        wsServer.events.some(
          (e) =>
            e.post_type === 'meta_event' &&
            e.meta_event_type === 'lifecycle' &&
            e.sub_type === 'connect' &&
            e.self_id === 9000,
        ),
      3000,
      'lifecycle connect meta_event',
    );

    // Verify WS upgrade headers carry Bearer auth and live X-Self-ID
    assert.equal(wsServer.lastHeaders?.authorization, `Bearer ${obToken}`);
    assert.equal(wsServer.lastHeaders?.['x-self-id'], '9000');
    assert.equal(wsServer.lastHeaders?.['x-client-role'], 'Universal');

    // Verify heartbeat meta_event fires automatically
    await waitUntil(
      () =>
        wsServer.events.some(
          (e) => e.post_type === 'meta_event' && e.meta_event_type === 'heartbeat',
        ),
      2000,
      'OneBot WS heartbeat meta_event',
    );

    // 1. Metadata queries: get_login_info, get_group_list, get_group_member_list
    const loginResp = await wsServer.sendAction('get_login_info');
    assert.equal(loginResp.status, 'ok');
    assert.deepEqual(loginResp.data, { user_id: 9000, nickname: 'SilianMock' });

    const groupListResp = await wsServer.sendAction('get_group_list');
    assert.equal(groupListResp.status, 'ok');
    assert.deepEqual(groupListResp.data, [
      { group_id: 2001, group_name: 'Dev Chat', member_count: 3, max_member_count: 200 },
    ]);

    const memberListResp = await wsServer.sendAction('get_group_member_list', { group_id: 2001 });
    assert.equal(memberListResp.status, 'ok');
    assert.equal(Array.isArray(memberListResp.data), true);
    assert.equal((memberListResp.data as unknown[]).length, 3);

    // 2. Inbound private message + self-echo filtering
    const privMsgId = driver.simulateInboundPrivateMessage({
      senderId: '1001',
      text: 'Hello from Alice',
      msgTimeSec: 1763690100,
    });
    // Self echo must be dropped
    driver.simulateInboundPrivateMessage({
      senderId: '9000',
      text: 'Self echo should be ignored',
    });

    await waitUntil(
      () =>
        wsServer.events.some(
          (e) => e.post_type === 'message' && e.message_type === 'private' && e.user_id === 1001,
        ),
      3000,
      'inbound private message',
    );
    const privEv = wsServer.events.find(
      (e) => e.post_type === 'message' && e.message_type === 'private',
    );
    assert.ok(privEv);
    assert.equal(privEv.message_id, createShortMsgId(privMsgId, 1, 'u_1001'));
    assert.deepEqual(privEv.message, [{ type: 'text', data: { text: 'Hello from Alice' } }]);
    assert.equal(
      wsServer.events.filter((e) => e.post_type === 'message' && e.user_id === 9000).length,
      0,
    );

    // 3. Inbound group message with mention + image + card
    const grpMsgId = driver.simulateInboundGroupMessage({
      groupCode: '2001',
      senderId: '1002',
      elements: [
        { type: 'at', userId: '9000' },
        { type: 'text', text: ' check this out' },
        { type: 'image', file: 'sample.png', mediaRef: 'media:img-1', width: 64, height: 64 },
        { type: 'card', title: 'Release Notes', url: 'https://example.invalid/releases' },
      ],
    });
    const grpShortId = createShortMsgId(grpMsgId, 2, '2001');
    await waitUntil(
      () =>
        wsServer.events.some(
          (e) =>
            e.post_type === 'message' &&
            e.message_type === 'group' &&
            e.message_id === grpShortId,
        ),
      3000,
      'inbound group message',
    );

    // 4. get_image action against registered mock media
    const imgResp = await wsServer.sendAction('get_image', { media_ref: 'media:img-1' });
    assert.equal(imgResp.status, 'ok');
    assert.equal((imgResp.data as Record<string, unknown>).base64, pngBytes.toString('base64'));
    assert.equal((imgResp.data as Record<string, unknown>).mime, 'image/png');

    // 5. Outbound send_private_msg (plain text) & send_group_msg (reply + at + text + staged image)
    const sendPrivResp = await wsServer.sendAction('send_private_msg', {
      user_id: 1001,
      message: [{ type: 'text', data: { text: 'Hi Alice' } }],
    });
    assert.equal(sendPrivResp.status, 'ok');
    assert.equal(sendPrivResp.retcode, 0);
    const outPrivShortId = (sendPrivResp.data as { message_id: number }).message_id;
    assert.equal(Number.isInteger(outPrivShortId), true);

    const sendGrpResp = await wsServer.sendAction('send_group_msg', {
      group_id: 2001,
      message: [
        { type: 'reply', data: { id: String(grpShortId) } },
        { type: 'at', data: { qq: '1002' } },
        { type: 'text', data: { text: ' got it' } },
        { type: 'image', data: { file: goodImg, mime: 'image/png' } },
      ],
    });
    assert.equal(sendGrpResp.status, 'ok');
    assert.equal(sendGrpResp.retcode, 0);
    assert.equal(driver.getSentMessages().length, 2);
    // Staged outbound image must be cleaned up by driver after send
    const stagingDir = path.join(ipcDir, 'outbound-staging');
    assert.equal(fs.readdirSync(stagingDir).length, 0);

    // 6. Outbound image path escape outside allowedOutboundRoots rolls back staged files cleanly
    const escapeResp = await wsServer.sendAction('send_group_msg', {
      group_id: 2001,
      message: [
        { type: 'image', data: { file: goodImg } },
        { type: 'image', data: { file: outsideImg } },
      ],
    });
    assert.equal(escapeResp.status, 'failed');
    assert.equal(escapeResp.retcode, 1403);
    assert.equal(escapeResp.wording, 'outbound_image_path_escape');
    assert.equal(fs.readdirSync(stagingDir).length, 0, 'failed multi-image send must roll back');

    // 7. Outbound delete_msg (recall previously sent private msg) + inbound im_recall dedup
    const delResp = await wsServer.sendAction('delete_msg', { message_id: outPrivShortId });
    assert.equal(delResp.status, 'ok');
    assert.equal(driver.getRecalledMsgIds().size, 1);

    driver.simulateRecall({
      chatType: 2,
      peerUid: '2001',
      peerId: '2001',
      senderId: '1002',
      operatorId: '1001',
      msgId: grpMsgId,
    });
    // Duplicate recall must be deduplicated
    driver.simulateRecall({
      chatType: 2,
      peerUid: '2001',
      peerId: '2001',
      senderId: '1002',
      operatorId: '1001',
      msgId: grpMsgId,
    });
    await waitUntil(
      () =>
        wsServer.events.some(
          (e) => e.post_type === 'notice' && e.notice_type === 'group_recall',
        ),
      3000,
      'group_recall notice',
    );
    await sleep(100);
    assert.equal(
      wsServer.events.filter((e) => e.post_type === 'notice' && e.notice_type === 'group_recall')
        .length,
      1,
    );

    // 8. Protobuf system message (group_increase) + duplicate im_group_member_delta dedup
    const pbJoin = encodeGroupChangeSysMsg({
      type: 33,
      groupUin: 2001,
      memberUid: 'u_1003',
      operatorUid: 'u_1001',
      decreaseType: 131,
      timestampSec: 1763690200,
    });
    driver.simulateSystemMessage(pbJoin);
    await waitUntil(
      () =>
        wsServer.events.some(
          (e) =>
            e.post_type === 'notice' &&
            e.notice_type === 'group_increase' &&
            e.user_id === 1003,
        ),
      3000,
      'group_increase from protobuf sys_msg',
    );
    driver.simulateGroupMemberDelta({
      groupCode: '2001',
      kind: 'increase',
      userId: '1003',
      occurredSec: 1763690200,
    });
    await sleep(100);
    assert.equal(
      wsServer.events.filter(
        (e) => e.post_type === 'notice' && e.notice_type === 'group_increase' && e.user_id === 1003,
      ).length,
      1,
    );

    // 9. Input status forwarding
    driver.simulateInputStatus({
      chatType: 1,
      peerUid: 'u_1001',
      userId: '1001',
      eventType: 1,
      statusText: 'Typing...',
    });
    await waitUntil(
      () =>
        wsServer.events.some(
          (e) =>
            e.post_type === 'notice' &&
            e.notice_type === 'notify' &&
            e.sub_type === 'input_status' &&
            e.user_id === 1001,
        ),
      3000,
      'input_status notice',
    );

    // 10. Group moderation actions & unsupported action (1404)
    const banResp = await wsServer.sendAction('set_group_ban', {
      group_id: 2001,
      user_id: 1002,
      duration: 120,
    });
    assert.equal(banResp.status, 'ok');
    assert.equal(driver.getGroupBans().get('2001:u_1002'), 120);

    const wholeBanResp = await wsServer.sendAction('set_group_whole_ban', {
      group_id: 2001,
      enable: true,
    });
    assert.equal(wholeBanResp.status, 'ok');
    assert.equal(driver.getWholeBans().get('2001'), true);

    const cardResp = await wsServer.sendAction('set_group_card', {
      group_id: 2001,
      user_id: 1002,
      card: 'Senior Dev',
    });
    assert.equal(cardResp.status, 'ok');
    assert.equal(driver.getGroupCards().get('2001:u_1002'), 'Senior Dev');

    const kickResp = await wsServer.sendAction('set_group_kick', {
      group_id: 2001,
      user_id: 1002,
      reject_add_request: false,
    });
    assert.equal(kickResp.status, 'ok');
    assert.equal(driver.getKickedUsers().length, 1);

    const unsupportedResp = await wsServer.sendAction('unknown_custom_action', {});
    assert.equal(unsupportedResp.status, 'failed');
    assert.equal(unsupportedResp.retcode, 1404);
  } finally {
    bridge.stop();
    await attached.close();
    await wsServer.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('Fate-sharing teardown, expectedSelfId guard, and WS 403 rejection', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'silian-mock-fate-'));
  const socketPath = path.join(dir, 'bridge.sock');
  const ipcToken = 'fate-ipc-token';
  const obToken = 'fate-ob-token';

  const driver = new MockImDriver({ selfId: '9000', nick: 'Bot9000' });
  const attached = attachImBackendDriver(driver, {
    socketPath,
    token: ipcToken,
    heartbeatMs: 300,
  });
  const wsServer = await startMockOneBotWsServer({ token: obToken, expectedSelfId: '9000' });

  const cfgGuarded = validateAdapterConfig(
    {
      ipc: {
        socketPath,
        tokenEnv: 'IPC_T',
        heartbeatMs: 300,
        disconnectTimeoutMs: 1200,
        reconnectBaseMs: 50,
        reconnectMaxMs: 200,
      },
      onebot: {
        wsUrl: wsServer.wsUrl,
        tokenEnv: 'OB_T',
        expectedSelfId: '9000',
        reconnectBaseMs: 50,
        reconnectMaxMs: 200,
        heartbeatMs: 5000,
        actionTimeoutMs: 1000,
      },
    },
    { IPC_T: ipcToken, OB_T: obToken },
  );

  const bridge1 = new AdapterBridge(cfgGuarded);
  let bridge2: AdapterBridge | null = null;

  try {
    await attached.start();
    bridge1.start();
    await waitUntil(() => bridge1.getState() === 'Ready', 4000, 'bridge1 Ready');

    // Driver goes offline -> immediate fate-sharing transition to IpcConnectedWaitingLogin
    driver.logout('kicked', 'session_revoked');
    await waitUntil(
      () => bridge1.getState() === 'IpcConnectedWaitingLogin',
      3000,
      'bridge1 waiting login after session_offline',
    );

    // Driver switches to mismatched selfId 9001 -> local expectedSelfId guard refuses WS connect
    driver.login({ selfId: '9001', nick: 'OtherBot' });
    await sleep(200);
    assert.equal(bridge1.getState(), 'IpcConnectedWaitingLogin');
    bridge1.stop();

    // Without local expectedSelfId, adapter sends live X-Self-ID: 9001 and server rejects HTTP 403
    const rejectCodes: number[] = [];
    const cfgUnguarded = validateAdapterConfig(
      {
        ipc: {
          socketPath,
          tokenEnv: 'IPC_T',
          heartbeatMs: 300,
          disconnectTimeoutMs: 1200,
          reconnectBaseMs: 50,
          reconnectMaxMs: 200,
        },
        onebot: {
          wsUrl: wsServer.wsUrl,
          tokenEnv: 'OB_T',
          reconnectBaseMs: 100,
          reconnectMaxMs: 300,
          heartbeatMs: 5000,
          actionTimeoutMs: 1000,
        },
      },
      { IPC_T: ipcToken, OB_T: obToken },
    );
    bridge2 = new AdapterBridge(cfgUnguarded, {
      onWsHandshakeReject: (code) => rejectCodes.push(code),
    });
    bridge2.start();
    await waitUntil(() => rejectCodes.includes(403), 4000, 'HTTP 403 rejection on X-Self-ID 9001');
  } finally {
    bridge1.stop();
    bridge2?.stop();
    await attached.close();
    await wsServer.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test('OneBotWsClient enforces bounded queue and clears queue on disconnect', () => {
  const client = new OneBotWsClient({
    wsUrl: 'ws://127.0.0.1:1/ws',
    token: 'tok',
    reconnectBaseMs: 60_000,
    reconnectMaxMs: 60_000,
    heartbeatMs: 60_000,
    maxQueueSize: 3,
    onOpen: () => {},
    onMessage: () => {},
    onClose: () => {},
  });

  // Connect arms selfId while socket is still connecting (or unreachable port).
  client.connect('9000');
  for (let i = 0; i < 5; i++) {
    assert.equal(client.sendJson({ seq: i }, { queueIfConnecting: true }), true);
  }
  assert.equal(client.getQueueLength(), 3, 'bounded queue must cap at maxQueueSize');

  client.disconnect();
  assert.equal(client.getQueueLength(), 0, 'disconnect must wipe queued frames');
});

test('Bundled dist/adapter.mjs and dist/mock-driver.mjs obey startup & shutdown invariants', async () => {
  const distDir = path.join(bridgeRoot, 'dist');
  const adapterBundle = path.join(distDir, 'adapter.mjs');
  const driverBundle = path.join(distDir, 'mock-driver.mjs');

  assert.ok(fs.existsSync(adapterBundle), 'dist/adapter.mjs must exist (run pnpm run build first)');
  assert.ok(
    fs.existsSync(driverBundle),
    'dist/mock-driver.mjs must exist (run pnpm run build first)',
  );

  // Verify mock-driver bundle has zero third-party npm dependencies
  const driverSrc = fs.readFileSync(driverBundle, 'utf8');
  assert.equal(driverSrc.includes('node_modules'), false);

  // Verify adapter.mjs exits non-zero when required token env var is missing
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'silian-dist-smoke-'));
  const socketPath = path.join(dir, 'bridge.sock');
  const cfgPath = path.join(dir, 'adapter.json');
  fs.writeFileSync(
    cfgPath,
    JSON.stringify({
      ipc: { socketPath, tokenEnv: 'IM_BRIDGE_IPC_TOKEN' },
      onebot: { wsUrl: 'ws://127.0.0.1:6199/ws', tokenEnv: 'SILIAN_ONEBOT_TOKEN' },
    }),
    'utf8',
  );

  let driverProc: ChildProcess | null = null;
  try {
    const exitCode = await new Promise<number | null>((resolve) => {
      const p = spawn(process.execPath, [adapterBundle, '--config', cfgPath], {
        env: { PATH: process.env.PATH },
        stdio: 'ignore',
      });
      p.once('exit', (code) => resolve(code));
    });
    assert.notEqual(exitCode, 0, 'adapter.mjs must fail fast when token env is missing');

    // Start bundled mock-driver.mjs and verify 0600 socket creation + clean SIGTERM shutdown
    driverProc = spawn(
      process.execPath,
      [driverBundle, '--socket', socketPath, '--no-interactive'],
      {
        env: {
          ...process.env,
          IM_BRIDGE_IPC_TOKEN: 'smoke-ipc-token',
          IM_BRIDGE_MOCK_SELF_ID: '9000',
        },
        stdio: ['ignore', 'pipe', 'pipe'],
      },
    );

    await waitUntil(() => fs.existsSync(socketPath), 4000, 'mock-driver UDS socket created');
    assert.equal(fs.statSync(socketPath).mode & 0o777, 0o600);

    driverProc.kill('SIGTERM');
    const driverExit = await new Promise<number | null>((resolve) => {
      driverProc?.once('exit', (code) => resolve(code));
    });
    driverProc = null;
    assert.equal(driverExit, 0, 'mock-driver.mjs must exit 0 cleanly on SIGTERM');
  } finally {
    if (driverProc && driverProc.exitCode === null) {
      driverProc.kill('SIGKILL');
    }
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
