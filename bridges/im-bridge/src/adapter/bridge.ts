import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {
  CHAT_TYPE_GROUP,
  CHAT_TYPE_PRIVATE,
  type ChatType,
  type DriverEvent,
  type IpcFetchMediaResp,
  type IpcGetGroupListResp,
  type IpcGroupMemberListResp,
  type IpcHelloAck,
  type IpcLoginInfoResp,
  type IpcResolveUidResp,
  type IpcResolveUserIdResp,
  type IpcSendMsgResp,
  type IpcSimpleActionResp,
  type IpcSystemMessage,
  type OutboundMessageElement,
} from '../shared/ipc-protocol.js';
import {
  buildFailedActionResponse,
  buildGroupMemberChangeEvent,
  buildGroupMemberListResponse,
  buildLoginInfoResponse,
  buildOkActionResponse,
  buildSendActionResponse,
  extractOutboundSegments,
  mapInboundMsgToOneBotEvent,
  mapInputStatusToOneBotEvent,
  mapRecallToOneBotEvent,
  parseOneBotActionRequest,
  type ParsedOutboundSegment,
} from '../shared/onebot-codec.js';
import { decodeSysMsgGroupChange } from '../shared/protobuf.js';
import {
  createShortMsgId,
  isPositiveDecimalId,
  normalizePositiveId,
  toOneBotId,
} from '../shared/short-id.js';
import type { ValidatedAdapterConfig } from './config.js';
import { IpcClient, IpcDisconnectedError, IpcTimeoutError } from './ipc-client.js';
import { OneBotWsClient } from './ws-client.js';

export type AdapterFsmState =
  | 'Disconnected'
  | 'IpcConnectedWaitingLogin'
  | 'WsConnecting'
  | 'Ready';

export interface ActiveSession {
  sessionId: string;
  selfId: string;
  selfUid: string;
  nick: string;
}

interface InFlightSend {
  reqId: string;
  echo?: string | number;
  sessionId: string;
  chatType: ChatType;
  peerUid: string;
}

const MAX_ID_CACHE = 10_000;
const MAX_RECALL_LRU = 2_000;
const MAX_SHORT_MSG_CACHE = 10_000;
const GROUP_DELTA_DEDUP_MS = 5_000;
const MAX_OUTBOUND_IMAGE_BYTES = 10 * 1024 * 1024;
const OUTBOUND_STAGING_TTL_MS = 10 * 60 * 1000;
const OUTBOUND_STAGING_MAX_FILES = 64;
const OUTBOUND_STAGING_MAX_TOTAL_BYTES = 128 * 1024 * 1024;

interface ShortMsgMeta {
  chatType: ChatType;
  peerUid: string;
  msgId: string;
  msgSeq?: string;
}

export interface AdapterBridgeCallbacks {
  onStateChange?: (state: AdapterFsmState) => void;
  onWsHandshakeReject?: (statusCode: number) => void;
  log?: (level: 'info' | 'warn' | 'error', msg: string) => void;
}

export class AdapterBridge {
  private state: AdapterFsmState = 'Disconnected';
  private activeSession: ActiveSession | null = null;
  private uidToUserId = new Map<string, string>();
  private userIdToUid = new Map<string, string>();
  private shortIdToMsgMeta = new Map<number, ShortMsgMeta>();
  private inFlightSends = new Map<string, InFlightSend>();
  private recallLru = new Map<number, number>();
  private groupDeltaDedup = new Map<string, number>();

  private readonly ipc: IpcClient;
  private readonly ws: OneBotWsClient;

  constructor(
    private readonly config: ValidatedAdapterConfig,
    private readonly callbacks: AdapterBridgeCallbacks = {},
  ) {
    this.ipc = new IpcClient({
      socketPath: config.ipc.socketPath,
      token: config.ipc.token,
      heartbeatMs: config.ipc.heartbeatMs,
      disconnectTimeoutMs: config.ipc.disconnectTimeoutMs,
      reconnectBaseMs: config.ipc.reconnectBaseMs,
      reconnectMaxMs: config.ipc.reconnectMaxMs,
      onHelloAck: (ack) => this.handleHelloAck(ack),
      onEvent: (ev) => {
        void this.handleDriverEvent(ev);
      },
      onDisconnect: (reason) => this.handleIpcDisconnect(reason),
      log: callbacks.log,
    });

    this.ws = new OneBotWsClient({
      wsUrl: config.onebot.wsUrl,
      token: config.onebot.token,
      reconnectBaseMs: config.onebot.reconnectBaseMs,
      reconnectMaxMs: config.onebot.reconnectMaxMs,
      heartbeatMs: config.onebot.heartbeatMs,
      maxQueueSize: config.onebot.maxQueueSize,
      onOpen: (selfId) => {
        if (this.activeSession && this.activeSession.selfId === selfId) {
          this.setState('Ready');
          this.log(
            'info',
            `Silian reverse WS ready (selfId=${selfId}, sessionId=${this.activeSession.sessionId})`,
          );
        }
      },
      onMessage: (rawText) => {
        void this.handleOneBotAction(rawText);
      },
      onClose: (code, reason) => {
        if (this.activeSession) {
          this.log(
            'warn',
            `Silian WS closed (code=${code}, reason=${reason}); will retry while driver session stays live`,
          );
          this.setState('WsConnecting');
        }
      },
      onHandshakeReject: (statusCode) => {
        this.callbacks.onWsHandshakeReject?.(statusCode);
      },
      log: callbacks.log,
    });
  }

  getState(): AdapterFsmState {
    return this.state;
  }

  getActiveSession(): Readonly<ActiveSession> | null {
    return this.activeSession;
  }

  start(): void {
    this.log(
      'info',
      `starting adapter (socket=${this.config.ipc.socketPath}, ws=${this.config.onebot.wsUrl})`,
    );
    this.ipc.start();
  }

  stop(): void {
    this.log('info', 'stopping adapter gracefully (closing Silian WS first, then UDS IPC)');
    // Close Silian WS first, then close UDS client; backend driver session stays logged in.
    this.teardownSession('adapter_stopping', 'Disconnected');
    this.ipc.stop();
  }

  private setState(next: AdapterFsmState): void {
    if (this.state === next) return;
    this.state = next;
    this.callbacks.onStateChange?.(next);
  }

  private log(level: 'info' | 'warn' | 'error', msg: string): void {
    this.callbacks.log?.(level, `[adapter] ${msg}`);
  }

  private cacheIdentity(uid?: string, userId?: string): void {
    if (!uid || !userId || !isPositiveDecimalId(userId)) return;
    if (this.uidToUserId.size >= MAX_ID_CACHE) {
      const oldest = this.uidToUserId.keys().next().value;
      if (oldest !== undefined) this.uidToUserId.delete(oldest);
    }
    if (this.userIdToUid.size >= MAX_ID_CACHE) {
      const oldest = this.userIdToUid.keys().next().value;
      if (oldest !== undefined) this.userIdToUid.delete(oldest);
    }
    this.uidToUserId.set(uid, userId);
    this.userIdToUid.set(userId, uid);
  }

  private handleHelloAck(ack: IpcHelloAck): void {
    if (!ack.loggedIn) {
      this.teardownSession('driver_not_logged_in', 'IpcConnectedWaitingLogin');
      this.log('info', 'IPC connected; waiting for driver session_ready');
      return;
    }
    this.activateSession({
      sessionId: ack.sessionId,
      selfId: ack.selfId,
      selfUid: ack.selfUid,
      nick: ack.nick,
    });
  }

  private activateSession(next: ActiveSession): void {
    if (!next.sessionId || !isPositiveDecimalId(next.selfId)) {
      this.log('error', `refusing invalid driver session identity: selfId=${next.selfId}`);
      this.teardownSession('invalid_session_identity', 'IpcConnectedWaitingLogin');
      return;
    }

    // Any sessionId change triggers full fate-sharing teardown first.
    if (this.activeSession && this.activeSession.sessionId !== next.sessionId) {
      this.log(
        'warn',
        `sessionId changed (${this.activeSession.sessionId} -> ${next.sessionId}); tearing down WS`,
      );
      this.teardownSession('session_changed', 'IpcConnectedWaitingLogin');
    }

    // Defensive check against expectedSelfId: never spoof or overwrite selfId.
    if (this.config.onebot.expectedSelfId && next.selfId !== this.config.onebot.expectedSelfId) {
      this.log(
        'error',
        `driver selfId (${next.selfId}) does not match expectedSelfId (${this.config.onebot.expectedSelfId}); refusing Silian WS connection`,
      );
      this.teardownSession('self_id_mismatch', 'IpcConnectedWaitingLogin');
      return;
    }

    this.activeSession = next;
    this.cacheIdentity(next.selfUid, next.selfId);
    this.setState('WsConnecting');
    this.ws.connect(next.selfId);
  }

  /**
   * Core fate-sharing invariant:
   * 1. Abandon all in-flight sends (never return ok or retryable 102)
   * 2. Immediately close Silian WS so Silian logs connection_gaps and invalidates group proofs
   * 3. Clear per-session uid<->userId and shortId caches
   * 4. Reset session state
   */
  private teardownSession(
    reason: string,
    targetState: 'Disconnected' | 'IpcConnectedWaitingLogin',
  ): void {
    if (this.inFlightSends.size > 0) {
      this.log(
        'warn',
        `abandoning ${this.inFlightSends.size} in-flight send(s) as unknown due to ${reason}`,
      );
      this.inFlightSends.clear();
    }
    this.ws.disconnect();
    this.uidToUserId.clear();
    this.userIdToUid.clear();
    this.shortIdToMsgMeta.clear();
    this.activeSession = null;
    this.setState(targetState);
  }

  private rememberShortMsgMeta(shortId: number, meta: ShortMsgMeta): void {
    if (this.shortIdToMsgMeta.size >= MAX_SHORT_MSG_CACHE) {
      const oldest = this.shortIdToMsgMeta.keys().next().value;
      if (oldest !== undefined) this.shortIdToMsgMeta.delete(oldest);
    }
    this.shortIdToMsgMeta.set(shortId, meta);
  }

  private handleIpcDisconnect(reason: string): void {
    if (this.state === 'Disconnected' && !this.activeSession && this.inFlightSends.size === 0) {
      return;
    }
    this.log('warn', `IPC disconnected (${reason}); tearing down Silian WS immediately`);
    this.teardownSession(`ipc_disconnect:${reason}`, 'Disconnected');
  }

  private async handleDriverEvent(ev: DriverEvent): Promise<void> {
    if (ev.op === 'session_ready') {
      this.activateSession({
        sessionId: ev.sessionId,
        selfId: ev.selfId,
        selfUid: ev.selfUid,
        nick: ev.nick,
      });
      return;
    }

    if (ev.op === 'session_offline') {
      const detailPart = ev.detail ? `, detail=${ev.detail}` : '';
      this.log(
        'warn',
        `driver reported session_offline (sessionId=${ev.sessionId}, reason=${ev.reason}${detailPart})`,
      );
      this.teardownSession(`session_offline:${ev.reason}`, 'IpcConnectedWaitingLogin');
      return;
    }

    const session = this.activeSession;
    if (!session || ev.sessionId !== session.sessionId) {
      return;
    }

    switch (ev.op) {
      case 'im_msg': {
        this.cacheIdentity(ev.senderUid, ev.senderId);
        if (ev.chatType === CHAT_TYPE_PRIVATE) {
          this.cacheIdentity(ev.peerUid, ev.peerId);
        }
        if (
          (ev.chatType === CHAT_TYPE_PRIVATE || ev.chatType === CHAT_TYPE_GROUP) &&
          ev.msgId &&
          ev.peerUid
        ) {
          const sid = createShortMsgId(ev.msgId, ev.chatType, ev.peerUid);
          this.rememberShortMsgMeta(sid, {
            chatType: ev.chatType,
            peerUid: ev.peerUid,
            msgId: ev.msgId,
            msgSeq: ev.msgSeq,
          });
        }
        const frame = mapInboundMsgToOneBotEvent(ev, session.selfId);
        if (frame) {
          this.ws.sendJson(frame, { queueIfConnecting: true });
        }
        break;
      }
      case 'im_recall': {
        const mapped = mapRecallToOneBotEvent(ev, session.selfId);
        if (!mapped) return;
        if (this.isDuplicateRecall(mapped.shortId)) return;
        this.ws.sendJson(mapped.frame, { queueIfConnecting: true });
        break;
      }
      case 'im_sys_msg': {
        await this.handleSysMsg(ev, session);
        break;
      }
      case 'im_group_member_delta': {
        this.emitDedupedGroupDelta(session.selfId, {
          groupCode: ev.groupCode,
          kind: ev.kind,
          subType: ev.subType ?? (ev.kind === 'increase' ? 'approve' : 'leave'),
          userId: ev.userId,
          operatorId: ev.operatorId,
          occurredSec: ev.occurredSec,
        });
        break;
      }
      case 'im_input_status': {
        this.cacheIdentity(ev.peerUid, ev.userId);
        const frame = mapInputStatusToOneBotEvent(
          ev,
          session.selfId,
          this.config.onebot.forwardInputStatus,
        );
        if (frame) {
          this.ws.sendJson(frame, { queueIfConnecting: true });
        }
        break;
      }
    }
  }

  private async handleSysMsg(ev: IpcSystemMessage, session: ActiveSession): Promise<void> {
    let raw: Buffer;
    try {
      raw = Buffer.from(ev.rawBase64, 'base64');
    } catch {
      return;
    }
    const decoded = decodeSysMsgGroupChange(raw);
    if (!decoded) return;

    const userId = await this.resolveUserId(decoded.memberUid, session.sessionId);
    if (!userId) {
      this.log('warn', `unable to resolve userId for group change memberUid=${decoded.memberUid}`);
      return;
    }

    let operatorId: string | undefined;
    if (decoded.operatorUid) {
      operatorId = (await this.resolveUserId(decoded.operatorUid, session.sessionId)) ?? undefined;
    }

    // Re-check session has not changed while awaiting uid->userId resolution.
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) {
      return;
    }

    this.emitDedupedGroupDelta(session.selfId, {
      groupCode: decoded.groupCode,
      kind: decoded.kind,
      subType: decoded.subType,
      userId,
      operatorId,
      occurredSec: decoded.timestampSec ?? Math.floor(ev.receivedAtMs / 1000),
    });
  }

  private emitDedupedGroupDelta(
    selfId: string,
    params: {
      groupCode: string;
      kind: 'increase' | 'decrease';
      subType: string;
      userId: string;
      operatorId?: string;
      occurredSec: number;
    },
  ): void {
    const now = Date.now();
    // Prune expired dedup entries lazily.
    for (const [k, ts] of this.groupDeltaDedup.entries()) {
      if (now - ts > GROUP_DELTA_DEDUP_MS) {
        this.groupDeltaDedup.delete(k);
      }
    }
    const dedupKey = `${params.groupCode}|${params.userId}|${params.kind}`;
    const prev = this.groupDeltaDedup.get(dedupKey);
    if (prev !== undefined && now - prev <= GROUP_DELTA_DEDUP_MS) {
      return;
    }
    this.groupDeltaDedup.set(dedupKey, now);

    const frame = buildGroupMemberChangeEvent({
      selfId,
      ...params,
    });
    if (frame) {
      this.ws.sendJson(frame, { queueIfConnecting: true });
    }
  }

  private isDuplicateRecall(shortId: number): boolean {
    if (this.recallLru.has(shortId)) {
      return true;
    }
    if (this.recallLru.size >= MAX_RECALL_LRU) {
      const oldest = this.recallLru.keys().next().value;
      if (oldest !== undefined) this.recallLru.delete(oldest);
    }
    this.recallLru.set(shortId, Date.now());
    return false;
  }

  private async resolveUserId(uid: string, sessionId: string): Promise<string | null> {
    if (isPositiveDecimalId(uid)) return uid;
    const cached = this.uidToUserId.get(uid);
    if (cached) return cached;
    try {
      const resp = await this.ipc.request<IpcResolveUserIdResp>(
        {
          op: 'resolve_user_id',
          reqId: crypto.randomUUID(),
          sessionId,
          uid,
        },
        Math.min(5000, this.config.onebot.actionTimeoutMs),
      );
      if (resp.ok && resp.userId && isPositiveDecimalId(resp.userId)) {
        this.cacheIdentity(uid, resp.userId);
        return resp.userId;
      }
      return null;
    } catch {
      return null;
    }
  }

  private async resolveUid(userId: string, sessionId: string): Promise<string | null> {
    const cached = this.userIdToUid.get(userId);
    if (cached) return cached;
    try {
      const resp = await this.ipc.request<IpcResolveUidResp>(
        {
          op: 'resolve_uid',
          reqId: crypto.randomUUID(),
          sessionId,
          userId,
        },
        Math.min(5000, this.config.onebot.actionTimeoutMs),
      );
      if (resp.ok && resp.uid && resp.uid.length > 0) {
        this.cacheIdentity(resp.uid, userId);
        return resp.uid;
      }
      return null;
    } catch {
      return null;
    }
  }

  private async handleOneBotAction(rawText: string): Promise<void> {
    const req = parseOneBotActionRequest(rawText);
    if (!req) return;

    const session = this.activeSession;
    if (!session || !this.ipc.isConnected()) {
      this.ws.sendJson(buildFailedActionResponse(1403, 'driver_session_unavailable', req.echo));
      return;
    }

    switch (req.action) {
      case 'get_login_info':
        await this.handleGetLoginInfo(session, req.echo);
        break;
      case 'get_group_member_list':
        await this.handleGetGroupMemberList(session, req.params, req.echo);
        break;
      case 'send_private_msg':
        await this.handleSendPrivateMsg(session, req.params, req.echo);
        break;
      case 'send_group_msg':
        await this.handleSendGroupMsg(session, req.params, req.echo);
        break;
      case 'get_image':
        await this.handleGetImage(session, req.params, req.echo);
        break;
      case 'set_group_ban':
        await this.handleSetGroupBan(session, req.params, req.echo);
        break;
      case 'set_group_whole_ban':
        await this.handleSetGroupWholeBan(session, req.params, req.echo);
        break;
      case 'set_group_kick':
        await this.handleSetGroupKick(session, req.params, req.echo);
        break;
      case 'delete_msg':
        await this.handleDeleteMsg(session, req.params, req.echo);
        break;
      case 'set_group_card':
        await this.handleSetGroupCard(session, req.params, req.echo);
        break;
      case 'get_group_list':
        await this.handleGetGroupList(session, req.echo);
        break;
      default:
        this.ws.sendJson(
          buildFailedActionResponse(1404, `unsupported_action:${req.action}`, req.echo),
        );
        break;
    }
  }

  private async handleGetImage(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const file =
      typeof params.file === 'string' && params.file.trim() ? params.file.trim() : undefined;
    const mediaRef =
      typeof params.media_ref === 'string' && params.media_ref.trim()
        ? params.media_ref.trim()
        : undefined;
    const md5 = typeof params.md5 === 'string' && params.md5.trim() ? params.md5.trim() : undefined;
    if (!file && !mediaRef && !md5) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'missing_image_identifier', echo));
      return;
    }

    try {
      const resp = await this.ipc.request<IpcFetchMediaResp>(
        {
          op: 'fetch_media',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          ...(file ? { file } : {}),
          ...(mediaRef ? { mediaRef } : {}),
          ...(md5 ? { md5 } : {}),
          timeoutMs: this.config.onebot.actionTimeoutMs,
        },
        this.config.onebot.actionTimeoutMs + 1500,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      if (!resp.ok) {
        this.ws.sendJson(
          buildFailedActionResponse(resp.errCode ?? 200, resp.detail ?? 'fetch_media_failed', echo),
        );
        return;
      }

      let hostPath: string | undefined;
      if (resp.stagedName) {
        // Strict basename check preventing path traversal (`..`, `/`, `\`).
        if (!/^[a-zA-Z0-9._-]{1,128}$/.test(resp.stagedName) || resp.stagedName.includes('..')) {
          this.ws.sendJson(buildFailedActionResponse(200, 'invalid_staged_name', echo));
          return;
        }
        hostPath = path.join(
          path.dirname(this.config.ipc.socketPath),
          'media-staging',
          resp.stagedName,
        );
      }

      if (!hostPath && !resp.inlineBase64) {
        this.ws.sendJson(buildFailedActionResponse(200, 'empty_media_response', echo));
        return;
      }

      this.ws.sendJson({
        status: 'ok',
        retcode: 0,
        data: {
          ...(hostPath ? { file: hostPath } : {}),
          ...(resp.inlineBase64 ? { base64: resp.inlineBase64 } : {}),
          ...(resp.md5 ? { md5: resp.md5 } : {}),
          ...(resp.mime ? { mime: resp.mime } : {}),
          ...(resp.byteSize !== undefined ? { file_size: resp.byteSize } : {}),
          ...(resp.width !== undefined ? { width: resp.width } : {}),
          ...(resp.height !== undefined ? { height: resp.height } : {}),
        },
        ...(echo !== undefined ? { echo } : {}),
      });
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(
          buildFailedActionResponse(
            200,
            err instanceof IpcTimeoutError ? 'get_image_timeout' : (err as Error).message,
            echo,
          ),
        );
      }
    }
  }

  private async handleGetLoginInfo(
    session: ActiveSession,
    echo?: string | number,
  ): Promise<void> {
    try {
      const resp = await this.ipc.request<IpcLoginInfoResp>(
        {
          op: 'get_login_info',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      if (!resp.ok || !resp.selfId || !isPositiveDecimalId(resp.selfId)) {
        this.ws.sendJson(
          buildFailedActionResponse(resp.errCode ?? 1403, resp.detail ?? 'login_info_failed', echo),
        );
        return;
      }
      // Guard: if live selfId diverges from active session, tear down instead of spoofing.
      if (resp.selfId !== session.selfId) {
        this.log(
          'error',
          `live get_login_info selfId (${resp.selfId}) diverged from session (${session.selfId})`,
        );
        this.teardownSession('live_self_id_diverged', 'IpcConnectedWaitingLogin');
        return;
      }
      this.ws.sendJson(buildLoginInfoResponse(resp.selfId, resp.nick ?? session.nick, echo));
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private async handleGetGroupMemberList(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const groupCode = normalizePositiveId(params.group_id);
    if (!groupCode) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_group_id', echo));
      return;
    }
    try {
      const resp = await this.ipc.request<IpcGroupMemberListResp>(
        {
          op: 'get_group_member_list',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          groupCode,
          forceRefresh: true,
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      if (!resp.ok || !Array.isArray(resp.members)) {
        this.ws.sendJson(
          buildFailedActionResponse(
            resp.errCode ?? 200,
            resp.detail ?? 'get_group_member_list_failed',
            echo,
          ),
        );
        return;
      }
      for (const m of resp.members) {
        this.cacheIdentity(m.uid, m.userId);
      }
      this.ws.sendJson(buildGroupMemberListResponse(groupCode, resp.members, echo));
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (err instanceof IpcTimeoutError) {
        if (this.ws.isOpen()) {
          this.ws.sendJson(buildFailedActionResponse(200, 'get_group_member_list_timeout', echo));
        }
        return;
      }
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private pruneOutboundStagingDir(stagingDir: string): void {
    try {
      const now = Date.now();
      const entries = fs
        .readdirSync(stagingDir)
        .map((name) => {
          const full = path.join(stagingDir, name);
          try {
            const st = fs.statSync(full);
            if (!st.isFile()) return null;
            return { full, size: st.size, mtimeMs: st.mtimeMs };
          } catch {
            return null;
          }
        })
        .filter((x): x is NonNullable<typeof x> => x !== null)
        .sort((a, b) => a.mtimeMs - b.mtimeMs);

      let totalBytes = 0;
      const kept: typeof entries = [];
      for (const item of entries) {
        if (now - item.mtimeMs > OUTBOUND_STAGING_TTL_MS) {
          try {
            fs.unlinkSync(item.full);
          } catch {
            // ignore
          }
        } else {
          totalBytes += item.size;
          kept.push(item);
        }
      }
      while (
        kept.length >= OUTBOUND_STAGING_MAX_FILES ||
        totalBytes >= OUTBOUND_STAGING_MAX_TOTAL_BYTES
      ) {
        const oldest = kept.shift();
        if (!oldest) break;
        totalBytes -= oldest.size;
        try {
          fs.unlinkSync(oldest.full);
        } catch {
          // ignore
        }
      }
    } catch {
      // ignore GC errors
    }
  }

  private stageOutboundImage(
    rawFile: string,
  ): { stagedName: string; stagedPath: string } | { errCode: number; detail: string } {
    const cleaned = rawFile.startsWith('file://') ? rawFile.slice('file://'.length) : rawFile;
    if (!cleaned || !path.isAbsolute(cleaned) || cleaned.includes('\0')) {
      return { errCode: 1400, detail: 'invalid_outbound_image_path' };
    }
    const stagingDir = path.join(path.dirname(this.config.ipc.socketPath), 'outbound-staging');
    let realSrc: string;
    let buf: Buffer;
    try {
      realSrc = fs.realpathSync(cleaned);
      const allowedRoots = this.config.ipc.allowedOutboundRoots;
      if (allowedRoots.length > 0) {
        let allowed = false;
        for (const root of allowedRoots) {
          try {
            const realRoot = fs.realpathSync(root);
            const rel = path.relative(realRoot, realSrc);
            if (rel && !rel.startsWith('..') && !path.isAbsolute(rel)) {
              allowed = true;
              break;
            }
          } catch {
            // ignore unresolvable root
          }
        }
        if (!allowed) {
          return { errCode: 1403, detail: 'outbound_image_path_escape' };
        }
      }
      const st = fs.statSync(realSrc);
      if (!st.isFile() || st.size <= 0 || st.size > MAX_OUTBOUND_IMAGE_BYTES) {
        return { errCode: 1400, detail: 'outbound_image_size_invalid' };
      }
      buf = fs.readFileSync(realSrc);
    } catch {
      return { errCode: 1400, detail: 'outbound_image_unreadable' };
    }
    let ext = 'bin';
    if (
      buf.length >= 8 &&
      buf[0] === 0x89 &&
      buf[1] === 0x50 &&
      buf[2] === 0x4e &&
      buf[3] === 0x47
    ) {
      ext = 'png';
    } else if (buf.length >= 3 && buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff) {
      ext = 'jpg';
    } else if (
      buf.length >= 6 &&
      (buf.subarray(0, 6).toString('ascii') === 'GIF87a' ||
        buf.subarray(0, 6).toString('ascii') === 'GIF89a')
    ) {
      ext = 'gif';
    } else if (
      buf.length >= 12 &&
      buf.subarray(0, 4).toString('ascii') === 'RIFF' &&
      buf.subarray(8, 12).toString('ascii') === 'WEBP'
    ) {
      ext = 'webp';
    } else if (buf.length >= 2 && buf[0] === 0x42 && buf[1] === 0x4d) {
      ext = 'bmp';
    } else {
      return { errCode: 1400, detail: 'unsupported_outbound_image_magic' };
    }
    try {
      fs.mkdirSync(stagingDir, { recursive: true, mode: 0o700 });
      this.pruneOutboundStagingDir(stagingDir);
      const stagedName = `out-${crypto.randomUUID().replace(/-/g, '')}.${ext}`;
      const tmpPath = path.join(stagingDir, `.${stagedName}.tmp.${process.pid}`);
      const finalPath = path.join(stagingDir, stagedName);
      fs.writeFileSync(tmpPath, buf, { mode: 0o600 });
      fs.renameSync(tmpPath, finalPath);
      return { stagedName, stagedPath: finalPath };
    } catch (err) {
      return { errCode: 102, detail: `outbound_staging_write_failed:${(err as Error).message}` };
    }
  }

  private async prepareOutboundElements(
    session: ActiveSession,
    segments: ParsedOutboundSegment[],
  ): Promise<
    { elements: OutboundMessageElement[]; plainText?: string } | { errCode: number; detail: string }
  > {
    const out: OutboundMessageElement[] = [];
    const stagedPaths: string[] = [];
    const rollbackStaged = (): void => {
      for (const f of stagedPaths) {
        try {
          fs.unlinkSync(f);
        } catch {
          // ignore
        }
      }
    };
    for (const seg of segments) {
      if (seg.type === 'text') {
        out.push({ type: 'text', text: seg.text });
      } else if (seg.type === 'at') {
        const uid = (await this.resolveUid(seg.userId, session.sessionId)) ?? undefined;
        out.push({ type: 'at', userId: seg.userId, ...(uid ? { uid } : {}) });
      } else if (seg.type === 'reply') {
        const meta = this.shortIdToMsgMeta.get(seg.shortId);
        if (!meta) {
          rollbackStaged();
          return { errCode: 1400, detail: 'reply_target_not_found' };
        }
        out.push({
          type: 'reply',
          msgId: meta.msgId,
          ...(meta.msgSeq ? { msgSeq: meta.msgSeq } : {}),
        });
      } else if (seg.type === 'image') {
        const staged = this.stageOutboundImage(seg.file);
        if ('errCode' in staged) {
          rollbackStaged();
          return staged;
        }
        stagedPaths.push(staged.stagedPath);
        out.push({
          type: 'image',
          stagedName: staged.stagedName,
          ...(seg.mime ? { mime: seg.mime } : {}),
        });
      }
    }
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) {
      rollbackStaged();
      return { errCode: 1403, detail: 'session_mismatch' };
    }
    const allText = out.every((e) => e.type === 'text');
    const plainText = allText
      ? out.map((e) => (e.type === 'text' ? e.text : '')).join('')
      : undefined;
    return { elements: out, ...(plainText !== undefined ? { plainText } : {}) };
  }

  private async handleSendPrivateMsg(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const userId = normalizePositiveId(params.user_id);
    if (!userId) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_user_id', echo));
      return;
    }
    const segments = extractOutboundSegments(params.message);
    if (!segments) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_message_segments', echo));
      return;
    }

    const peerUid = await this.resolveUid(userId, session.sessionId);
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) {
      return;
    }
    if (!peerUid) {
      // Proven NotExecuted before invoking backend driver send_msg.
      this.ws.sendJson(buildFailedActionResponse(1400, 'peer_uid_not_found', echo));
      return;
    }

    const prepared = await this.prepareOutboundElements(session, segments);
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
    if ('errCode' in prepared) {
      this.ws.sendJson(buildFailedActionResponse(prepared.errCode, prepared.detail, echo));
      return;
    }

    await this.dispatchSend(
      session,
      CHAT_TYPE_PRIVATE,
      peerUid,
      prepared.elements,
      prepared.plainText,
      echo,
    );
  }

  private async handleSendGroupMsg(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const groupId = normalizePositiveId(params.group_id);
    if (!groupId) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_group_id', echo));
      return;
    }
    const segments = extractOutboundSegments(params.message);
    if (!segments) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_message_segments', echo));
      return;
    }

    const prepared = await this.prepareOutboundElements(session, segments);
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
    if ('errCode' in prepared) {
      this.ws.sendJson(buildFailedActionResponse(prepared.errCode, prepared.detail, echo));
      return;
    }

    await this.dispatchSend(
      session,
      CHAT_TYPE_GROUP,
      groupId,
      prepared.elements,
      prepared.plainText,
      echo,
    );
  }

  private async dispatchSend(
    session: ActiveSession,
    chatType: ChatType,
    peerUid: string,
    elements: OutboundMessageElement[],
    plainText: string | undefined,
    echo?: string | number,
  ): Promise<void> {
    const reqId = crypto.randomUUID();
    this.inFlightSends.set(reqId, {
      reqId,
      echo,
      sessionId: session.sessionId,
      chatType,
      peerUid,
    });

    try {
      const resp = await this.ipc.request<IpcSendMsgResp>(
        {
          op: 'send_msg',
          reqId,
          sessionId: session.sessionId,
          peer: { chatType, peerUid },
          ...(plainText !== undefined ? { text: plainText } : {}),
          elements,
          timeoutMs: this.config.onebot.actionTimeoutMs,
        },
        this.config.onebot.actionTimeoutMs + 1500,
      );

      const tracked = this.inFlightSends.get(reqId);
      this.inFlightSends.delete(reqId);
      if (!tracked || !this.activeSession || this.activeSession.sessionId !== session.sessionId) {
        return;
      }

      if (resp.ok && resp.status === 'confirmed' && resp.msgId && resp.msgId !== '0') {
        const shortId = createShortMsgId(resp.msgId, chatType, peerUid);
        this.rememberShortMsgMeta(shortId, { chatType, peerUid, msgId: resp.msgId });
      }

      const obResp = buildSendActionResponse(resp, chatType, peerUid, tracked.echo);
      if (this.ws.isOpen()) {
        this.ws.sendJson(obResp);
      }
    } catch (err) {
      const tracked = this.inFlightSends.get(reqId);
      this.inFlightSends.delete(reqId);
      if (err instanceof IpcDisconnectedError) {
        // Fate-sharing teardown already closed WS; Silian marks in-flight action as unknown.
        return;
      }
      if (tracked && this.activeSession?.sessionId === session.sessionId && this.ws.isOpen()) {
        // Timeout or unexpected IPC failure AFTER send_msg dispatch: report Unknown (retcode 200).
        this.ws.sendJson(
          buildFailedActionResponse(
            200,
            err instanceof IpcTimeoutError ? 'send_timeout_unknown' : 'send_error_unknown',
            tracked.echo,
          ),
        );
      }
    }
  }

  private async handleSetGroupBan(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const groupCode = normalizePositiveId(params.group_id);
    const userId = normalizePositiveId(params.user_id);
    const durationRaw =
      typeof params.duration === 'number' ? params.duration : Number(params.duration ?? 60);
    if (
      !groupCode ||
      !userId ||
      !Number.isFinite(durationRaw) ||
      durationRaw < 0 ||
      durationRaw > 2_592_000
    ) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_group_ban_params', echo));
      return;
    }
    if (userId === session.selfId) {
      this.ws.sendJson(buildFailedActionResponse(1403, 'cannot_ban_self', echo));
      return;
    }
    const memberUid = await this.resolveUid(userId, session.sessionId);
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
    if (!memberUid) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'member_uid_not_found', echo));
      return;
    }
    try {
      const resp = await this.ipc.request<IpcSimpleActionResp>(
        {
          op: 'set_group_ban',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          groupCode,
          memberUid,
          durationSec: Math.floor(durationRaw),
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      this.ws.sendJson(
        resp.ok
          ? buildOkActionResponse(null, echo)
          : buildFailedActionResponse(
              resp.errCode ?? 200,
              resp.detail ?? 'set_group_ban_failed',
              echo,
            ),
      );
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private async handleSetGroupWholeBan(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const groupCode = normalizePositiveId(params.group_id);
    if (!groupCode || typeof params.enable !== 'boolean') {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_whole_ban_params', echo));
      return;
    }
    try {
      const resp = await this.ipc.request<IpcSimpleActionResp>(
        {
          op: 'set_group_whole_ban',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          groupCode,
          enable: params.enable,
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      this.ws.sendJson(
        resp.ok
          ? buildOkActionResponse(null, echo)
          : buildFailedActionResponse(
              resp.errCode ?? 200,
              resp.detail ?? 'set_group_whole_ban_failed',
              echo,
            ),
      );
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private async handleSetGroupKick(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const groupCode = normalizePositiveId(params.group_id);
    const userId = normalizePositiveId(params.user_id);
    if (!groupCode || !userId) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_group_kick_params', echo));
      return;
    }
    if (userId === session.selfId) {
      this.ws.sendJson(buildFailedActionResponse(1403, 'cannot_kick_self', echo));
      return;
    }
    const memberUid = await this.resolveUid(userId, session.sessionId);
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
    if (!memberUid) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'member_uid_not_found', echo));
      return;
    }
    try {
      const resp = await this.ipc.request<IpcSimpleActionResp>(
        {
          op: 'set_group_kick',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          groupCode,
          memberUid,
          rejectAddRequest: Boolean(params.reject_add_request),
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      this.ws.sendJson(
        resp.ok
          ? buildOkActionResponse(null, echo)
          : buildFailedActionResponse(
              resp.errCode ?? 200,
              resp.detail ?? 'set_group_kick_failed',
              echo,
            ),
      );
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private async handleDeleteMsg(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const rawId = params.message_id;
    const shortId =
      typeof rawId === 'number' && Number.isSafeInteger(rawId)
        ? rawId
        : typeof rawId === 'string' && /^-?\d+$/.test(rawId.trim())
          ? Number.parseInt(rawId.trim(), 10)
          : NaN;
    if (!Number.isSafeInteger(shortId)) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_message_id', echo));
      return;
    }
    const meta = this.shortIdToMsgMeta.get(shortId);
    if (!meta) {
      this.ws.sendJson(buildFailedActionResponse(1404, 'message_not_found_in_session', echo));
      return;
    }
    try {
      const resp = await this.ipc.request<IpcSimpleActionResp>(
        {
          op: 'delete_msg',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          peer: { chatType: meta.chatType, peerUid: meta.peerUid },
          msgId: meta.msgId,
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      this.ws.sendJson(
        resp.ok
          ? buildOkActionResponse(null, echo)
          : buildFailedActionResponse(
              resp.errCode ?? 200,
              resp.detail ?? 'delete_msg_failed',
              echo,
            ),
      );
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private async handleSetGroupCard(
    session: ActiveSession,
    params: Record<string, unknown>,
    echo?: string | number,
  ): Promise<void> {
    const groupCode = normalizePositiveId(params.group_id);
    const userId = normalizePositiveId(params.user_id);
    const card = typeof params.card === 'string' ? params.card.slice(0, 60) : '';
    if (!groupCode || !userId) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'invalid_group_card_params', echo));
      return;
    }
    const memberUid = await this.resolveUid(userId, session.sessionId);
    if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
    if (!memberUid) {
      this.ws.sendJson(buildFailedActionResponse(1400, 'member_uid_not_found', echo));
      return;
    }
    try {
      const resp = await this.ipc.request<IpcSimpleActionResp>(
        {
          op: 'set_group_card',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
          groupCode,
          memberUid,
          card,
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      this.ws.sendJson(
        resp.ok
          ? buildOkActionResponse(null, echo)
          : buildFailedActionResponse(
              resp.errCode ?? 200,
              resp.detail ?? 'set_group_card_failed',
              echo,
            ),
      );
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }

  private async handleGetGroupList(
    session: ActiveSession,
    echo?: string | number,
  ): Promise<void> {
    try {
      const resp = await this.ipc.request<IpcGetGroupListResp>(
        {
          op: 'get_group_list',
          reqId: crypto.randomUUID(),
          sessionId: session.sessionId,
        },
        this.config.onebot.actionTimeoutMs,
      );
      if (!this.activeSession || this.activeSession.sessionId !== session.sessionId) return;
      if (!resp.ok || !Array.isArray(resp.groups)) {
        this.ws.sendJson(
          buildFailedActionResponse(
            resp.errCode ?? 200,
            resp.detail ?? 'get_group_list_failed',
            echo,
          ),
        );
        return;
      }
      const data = resp.groups.map((g) => ({
        group_id: toOneBotId(g.groupCode),
        group_name: g.groupName,
        member_count: g.memberCount ?? 0,
        max_member_count: g.maxMember ?? 0,
      }));
      this.ws.sendJson(buildOkActionResponse(data, echo));
    } catch (err) {
      if (err instanceof IpcDisconnectedError) return;
      if (this.ws.isOpen()) {
        this.ws.sendJson(buildFailedActionResponse(200, (err as Error).message, echo));
      }
    }
  }
}
