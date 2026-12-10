import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import {
  CHAT_TYPE_GROUP,
  CHAT_TYPE_PRIVATE,
  type AdapterToDriverRequest,
  type DriverEvent,
  type DriverOfflineReason,
  type DriverResponse,
  type ImGroupMember,
  type ImGroupSummary,
  type ImMessageElement,
  type IpcHelloAck,
  type IpcSendMsgReq,
  type IpcSendMsgResp,
} from '../shared/ipc-protocol.js';
import { isPositiveDecimalId } from '../shared/short-id.js';
import type { DriverEventListener, ImBackendDriver } from './interface.js';

export interface MockGroupSeed {
  summary: ImGroupSummary;
  members: ImGroupMember[];
}

export interface MockMediaEntry {
  stagedName?: string;
  inlineBase64?: string;
  md5?: string;
  mime?: string;
  byteSize?: number;
  width?: number;
  height?: number;
}

export interface MockImDriverOptions {
  selfId?: string;
  selfUid?: string;
  nick?: string;
  initialLoggedIn?: boolean;
  groups?: MockGroupSeed[];
  outboundStagingDir?: string;
  autoResolveUnknownIds?: boolean;
  autoEcho?: boolean;
  onSend?: (req: IpcSendMsgReq) => Promise<IpcSendMsgResp>;
  log?: (level: 'info' | 'warn' | 'error', msg: string) => void;
}

/**
 * Zero-dependency in-memory `ImBackendDriver` implementation for local development,
 * interactive demos, and deterministic end-to-end integration tests.
 */
export class MockImDriver implements ImBackendDriver {
  readonly name = 'mock-driver';

  private sessionId: string | null = null;
  private selfId: string;
  private selfUid: string;
  private nick: string;
  private loggedIn = false;
  private loggedInAtMs = 0;

  private readonly initialLoggedIn: boolean;
  private readonly outboundStagingDir?: string;
  private readonly autoResolveUnknownIds: boolean;
  private readonly autoEcho: boolean;
  private readonly log?: (level: 'info' | 'warn' | 'error', msg: string) => void;
  private onSendOverride?: (req: IpcSendMsgReq) => Promise<IpcSendMsgResp>;

  private readonly listeners = new Set<DriverEventListener>();
  private readonly uidToUserId = new Map<string, string>();
  private readonly userIdToUid = new Map<string, string>();
  private readonly groups = new Map<string, { summary: ImGroupSummary; members: ImGroupMember[] }>();
  private readonly mediaStore = new Map<string, MockMediaEntry>();

  private readonly sentMessages: IpcSendMsgReq[] = [];
  private readonly knownMsgIds = new Set<string>();
  private readonly recalledMsgIds = new Set<string>();
  private readonly groupBans = new Map<string, number>();
  private readonly wholeBans = new Map<string, boolean>();
  private readonly kickedUsers: Array<{
    groupCode: string;
    memberUid: string;
    rejectAddRequest: boolean;
  }> = [];
  private readonly groupCards = new Map<string, string>();

  private nextMsgSeq = 1;

  constructor(opts: MockImDriverOptions = {}) {
    this.selfId = opts.selfId ?? '9000';
    this.selfUid = opts.selfUid ?? `u_${this.selfId}`;
    this.nick = opts.nick ?? 'SilianMockBot';
    this.initialLoggedIn = opts.initialLoggedIn ?? true;
    this.outboundStagingDir = opts.outboundStagingDir;
    this.autoResolveUnknownIds = opts.autoResolveUnknownIds ?? true;
    this.autoEcho = opts.autoEcho ?? false;
    this.onSendOverride = opts.onSend;
    this.log = opts.log;

    this.registerUser(this.selfId, this.selfUid);
    if (opts.groups) {
      for (const seed of opts.groups) {
        this.upsertGroup(seed.summary, seed.members);
      }
    }
  }

  async start(): Promise<void> {
    if (this.initialLoggedIn && !this.loggedIn) {
      this.login();
    }
  }

  async stop(): Promise<void> {
    if (this.loggedIn && this.sessionId) {
      this.logout('closing', 'driver_stopped');
    }
  }

  getHelloSnapshot(): IpcHelloAck {
    if (!this.loggedIn || !this.sessionId) {
      return { op: 'hello_ack', loggedIn: false };
    }
    return {
      op: 'hello_ack',
      loggedIn: true,
      sessionId: this.sessionId,
      selfId: this.selfId,
      selfUid: this.selfUid,
      nick: this.nick,
      loggedInAtMs: this.loggedInAtMs,
    };
  }

  onEvent(listener: DriverEventListener): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  setSendHandler(handler?: (req: IpcSendMsgReq) => Promise<IpcSendMsgResp>): void {
    this.onSendOverride = handler;
  }

  getSessionId(): string | null {
    return this.sessionId;
  }

  isLoggedIn(): boolean {
    return this.loggedIn;
  }

  login(identity?: { selfId?: string; selfUid?: string; nick?: string; sessionId?: string }): string {
    if (identity?.selfId) {
      this.selfId = identity.selfId;
      this.selfUid = identity.selfUid ?? `u_${identity.selfId}`;
    } else if (identity?.selfUid) {
      this.selfUid = identity.selfUid;
    }
    if (identity?.nick !== undefined) {
      this.nick = identity.nick;
    }
    this.registerUser(this.selfId, this.selfUid);
    this.sessionId = identity?.sessionId ?? crypto.randomUUID();
    this.loggedIn = true;
    this.loggedInAtMs = Date.now();

    this.emitEvent({
      op: 'session_ready',
      sessionId: this.sessionId,
      selfId: this.selfId,
      selfUid: this.selfUid,
      nick: this.nick,
      loggedInAtMs: this.loggedInAtMs,
    });
    this.log?.('info', `[mock-driver] session_ready (selfId=${this.selfId}, sessionId=${this.sessionId})`);
    return this.sessionId;
  }

  logout(reason: DriverOfflineReason = 'self_offline', detail?: string): void {
    if (!this.loggedIn || !this.sessionId) return;
    const prevSessionId = this.sessionId;
    this.loggedIn = false;
    this.sessionId = null;
    this.emitEvent({
      op: 'session_offline',
      sessionId: prevSessionId,
      reason,
      ...(detail ? { detail } : {}),
    });
    this.log?.('info', `[mock-driver] session_offline (reason=${reason}, sessionId=${prevSessionId})`);
  }

  registerUser(userId: string, uid: string): void {
    this.userIdToUid.set(userId, uid);
    this.uidToUserId.set(uid, userId);
  }

  upsertGroup(summary: ImGroupSummary, members: ImGroupMember[]): void {
    this.groups.set(summary.groupCode, {
      summary: { ...summary, memberCount: summary.memberCount ?? members.length },
      members: members.map((m) => ({ ...m })),
    });
    for (const m of members) {
      this.registerUser(m.userId, m.uid);
    }
  }

  registerMedia(key: string, entry: MockMediaEntry): void {
    this.mediaStore.set(key, { ...entry });
  }

  getSentMessages(): ReadonlyArray<IpcSendMsgReq> {
    return this.sentMessages;
  }

  getRecalledMsgIds(): ReadonlySet<string> {
    return this.recalledMsgIds;
  }

  getGroupBans(): ReadonlyMap<string, number> {
    return this.groupBans;
  }

  getWholeBans(): ReadonlyMap<string, boolean> {
    return this.wholeBans;
  }

  getKickedUsers(): ReadonlyArray<{
    groupCode: string;
    memberUid: string;
    rejectAddRequest: boolean;
  }> {
    return this.kickedUsers;
  }

  getGroupCards(): ReadonlyMap<string, string> {
    return this.groupCards;
  }

  simulateInboundPrivateMessage(params: {
    senderId: string;
    senderUid?: string;
    text?: string;
    elements?: ImMessageElement[];
    msgId?: string;
    msgSeq?: string;
    msgTimeSec?: number;
  }): string {
    const sid = this.requireActiveSessionId();
    const senderUid = params.senderUid ?? this.userIdToUid.get(params.senderId) ?? `u_${params.senderId}`;
    this.registerUser(params.senderId, senderUid);
    const seqNum = this.nextMsgSeq++;
    const msgId = params.msgId ?? `mock-msg-${seqNum}`;
    const elements: ImMessageElement[] =
      params.elements ?? [{ type: 'text', text: params.text ?? '' }];
    this.knownMsgIds.add(msgId);

    this.emitEvent({
      op: 'im_msg',
      sessionId: sid,
      chatType: CHAT_TYPE_PRIVATE,
      peerUid: senderUid,
      peerId: params.senderId,
      senderUid,
      senderId: params.senderId,
      msgId,
      msgSeq: params.msgSeq ?? String(seqNum),
      msgTimeSec: params.msgTimeSec ?? Math.floor(Date.now() / 1000),
      elements,
    });
    return msgId;
  }

  simulateInboundGroupMessage(params: {
    groupCode: string;
    senderId: string;
    senderUid?: string;
    text?: string;
    elements?: ImMessageElement[];
    msgId?: string;
    msgSeq?: string;
    msgTimeSec?: number;
  }): string {
    const sid = this.requireActiveSessionId();
    const senderUid = params.senderUid ?? this.userIdToUid.get(params.senderId) ?? `u_${params.senderId}`;
    this.registerUser(params.senderId, senderUid);
    const seqNum = this.nextMsgSeq++;
    const msgId = params.msgId ?? `mock-msg-${seqNum}`;
    const elements: ImMessageElement[] =
      params.elements ?? [{ type: 'text', text: params.text ?? '' }];
    this.knownMsgIds.add(msgId);

    this.emitEvent({
      op: 'im_msg',
      sessionId: sid,
      chatType: CHAT_TYPE_GROUP,
      peerUid: params.groupCode,
      peerId: params.groupCode,
      senderUid,
      senderId: params.senderId,
      msgId,
      msgSeq: params.msgSeq ?? String(seqNum),
      msgTimeSec: params.msgTimeSec ?? Math.floor(Date.now() / 1000),
      elements,
    });
    return msgId;
  }

  simulateRecall(params: {
    chatType: number;
    peerUid: string;
    peerId: string;
    senderId: string;
    operatorId?: string;
    msgId: string;
    recallTimeSec?: number;
  }): void {
    const sid = this.requireActiveSessionId();
    this.recalledMsgIds.add(params.msgId);
    this.emitEvent({
      op: 'im_recall',
      sessionId: sid,
      chatType: params.chatType,
      peerUid: params.peerUid,
      peerId: params.peerId,
      senderId: params.senderId,
      operatorId: params.operatorId ?? params.senderId,
      msgId: params.msgId,
      recallTimeSec: params.recallTimeSec ?? Math.floor(Date.now() / 1000),
    });
  }

  simulateSystemMessage(rawBytes: Uint8Array, receivedAtMs = Date.now()): void {
    const sid = this.requireActiveSessionId();
    this.emitEvent({
      op: 'im_sys_msg',
      sessionId: sid,
      rawBase64: Buffer.from(rawBytes).toString('base64'),
      receivedAtMs,
    });
  }

  simulateGroupMemberDelta(params: {
    groupCode: string;
    kind: 'increase' | 'decrease';
    subType?: string;
    userId: string;
    operatorId?: string;
    occurredSec?: number;
  }): void {
    const sid = this.requireActiveSessionId();
    this.emitEvent({
      op: 'im_group_member_delta',
      sessionId: sid,
      groupCode: params.groupCode,
      kind: params.kind,
      ...(params.subType ? { subType: params.subType } : {}),
      userId: params.userId,
      ...(params.operatorId ? { operatorId: params.operatorId } : {}),
      occurredSec: params.occurredSec ?? Math.floor(Date.now() / 1000),
    });
  }

  simulateInputStatus(params: {
    chatType: number;
    peerUid: string;
    userId: string;
    eventType: number;
    statusText: string;
    occurredMs?: number;
  }): void {
    const sid = this.requireActiveSessionId();
    this.emitEvent({
      op: 'im_input_status',
      sessionId: sid,
      chatType: params.chatType,
      peerUid: params.peerUid,
      userId: params.userId,
      eventType: params.eventType,
      statusText: params.statusText,
      occurredMs: params.occurredMs ?? Date.now(),
    });
  }

  async handleRequest(req: AdapterToDriverRequest): Promise<DriverResponse> {
    if (!this.loggedIn || !this.sessionId || req.sessionId !== this.sessionId) {
      if (req.op === 'send_msg') {
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'send_msg',
          ok: false,
          status: 'not_executed',
          errCode: 1403,
          detail: 'session_mismatch',
        };
      }
      return {
        op: 'response',
        reqId: req.reqId,
        action: req.op,
        ok: false,
        errCode: 1403,
        detail: 'session_mismatch',
      };
    }

    switch (req.op) {
      case 'get_login_info':
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'get_login_info',
          ok: true,
          selfId: this.selfId,
          nick: this.nick,
        };

      case 'get_group_list': {
        const groups = [...this.groups.values()].map((g) => ({ ...g.summary }));
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'get_group_list',
          ok: true,
          groups,
        };
      }

      case 'get_group_member_list': {
        const group = this.groups.get(req.groupCode);
        if (!group) {
          return {
            op: 'response',
            reqId: req.reqId,
            action: 'get_group_member_list',
            ok: false,
            errCode: 1404,
            detail: 'group_not_found',
          };
        }
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'get_group_member_list',
          ok: true,
          members: group.members.map((m) => ({ ...m })),
        };
      }

      case 'resolve_uid': {
        const known = this.userIdToUid.get(req.userId);
        if (known) {
          return { op: 'response', reqId: req.reqId, action: 'resolve_uid', ok: true, uid: known };
        }
        if (this.autoResolveUnknownIds && isPositiveDecimalId(req.userId)) {
          const synthetic = `u_${req.userId}`;
          this.registerUser(req.userId, synthetic);
          return { op: 'response', reqId: req.reqId, action: 'resolve_uid', ok: true, uid: synthetic };
        }
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'resolve_uid',
          ok: false,
          errCode: 1404,
          detail: 'uid_not_found',
        };
      }

      case 'resolve_user_id': {
        const known = this.uidToUserId.get(req.uid);
        if (known) {
          return {
            op: 'response',
            reqId: req.reqId,
            action: 'resolve_user_id',
            ok: true,
            userId: known,
          };
        }
        if (this.autoResolveUnknownIds && req.uid.startsWith('u_')) {
          const candidate = req.uid.slice(2);
          if (isPositiveDecimalId(candidate)) {
            this.registerUser(candidate, req.uid);
            return {
              op: 'response',
              reqId: req.reqId,
              action: 'resolve_user_id',
              ok: true,
              userId: candidate,
            };
          }
        }
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'resolve_user_id',
          ok: false,
          errCode: 1404,
          detail: 'user_id_not_found',
        };
      }

      case 'send_msg':
        return this.handleSendMsg(req);

      case 'fetch_media': {
        const key = req.mediaRef ?? req.md5 ?? req.file ?? '';
        const found = this.mediaStore.get(key);
        if (!found) {
          return {
            op: 'response',
            reqId: req.reqId,
            action: 'fetch_media',
            ok: false,
            errCode: 1404,
            detail: 'media_not_found',
          };
        }
        return {
          op: 'response',
          reqId: req.reqId,
          action: 'fetch_media',
          ok: true,
          ...found,
        };
      }

      case 'set_group_ban': {
        this.groupBans.set(`${req.groupCode}:${req.memberUid}`, req.durationSec);
        return { op: 'response', reqId: req.reqId, action: 'set_group_ban', ok: true };
      }

      case 'set_group_whole_ban': {
        this.wholeBans.set(req.groupCode, req.enable);
        return { op: 'response', reqId: req.reqId, action: 'set_group_whole_ban', ok: true };
      }

      case 'set_group_kick': {
        this.kickedUsers.push({
          groupCode: req.groupCode,
          memberUid: req.memberUid,
          rejectAddRequest: req.rejectAddRequest,
        });
        const group = this.groups.get(req.groupCode);
        if (group) {
          group.members = group.members.filter((m) => m.uid !== req.memberUid);
        }
        return { op: 'response', reqId: req.reqId, action: 'set_group_kick', ok: true };
      }

      case 'delete_msg': {
        this.recalledMsgIds.add(req.msgId);
        return { op: 'response', reqId: req.reqId, action: 'delete_msg', ok: true };
      }

      case 'set_group_card': {
        this.groupCards.set(`${req.groupCode}:${req.memberUid}`, req.card);
        const group = this.groups.get(req.groupCode);
        if (group) {
          const member = group.members.find((m) => m.uid === req.memberUid);
          if (member) {
            member.card = req.card;
          }
        }
        return { op: 'response', reqId: req.reqId, action: 'set_group_card', ok: true };
      }
    }
  }

  private async handleSendMsg(req: IpcSendMsgReq): Promise<IpcSendMsgResp> {
    // Validate and resolve any staged outbound image elements before dispatch.
    const stagedFilesToClean: string[] = [];
    if (req.elements) {
      for (const el of req.elements) {
        if (el.type === 'image') {
          if (!/^[a-zA-Z0-9._-]{1,128}$/.test(el.stagedName) || el.stagedName.includes('..')) {
            return {
              op: 'response',
              reqId: req.reqId,
              action: 'send_msg',
              ok: false,
              status: 'not_executed',
              errCode: 1400,
              detail: 'invalid_staged_name',
            };
          }
          if (this.outboundStagingDir) {
            const fullPath = path.join(this.outboundStagingDir, el.stagedName);
            const rel = path.relative(this.outboundStagingDir, fullPath);
            if (!rel || rel.startsWith('..') || path.isAbsolute(rel) || !fs.existsSync(fullPath)) {
              return {
                op: 'response',
                reqId: req.reqId,
                action: 'send_msg',
                ok: false,
                status: 'not_executed',
                errCode: 1400,
                detail: 'staged_image_not_found',
              };
            }
            stagedFilesToClean.push(fullPath);
          }
        }
      }
    }

    this.sentMessages.push(req);

    try {
      const resp = this.onSendOverride
        ? await this.onSendOverride(req)
        : this.buildDefaultSendResp(req);

      if (this.autoEcho && resp.ok && resp.status === 'confirmed') {
        const echoText = req.text ?? '[rich-message]';
        this.log?.(
          'info',
          `[mock-driver] outbound send confirmed (chatType=${req.peer.chatType}, peerUid=${req.peer.peerUid}, msgId=${resp.msgId ?? ''}): ${echoText}`,
        );
      }
      return resp;
    } finally {
      for (const filePath of stagedFilesToClean) {
        try {
          fs.unlinkSync(filePath);
        } catch {
          // ignore cleanup failure
        }
      }
    }
  }

  private buildDefaultSendResp(req: IpcSendMsgReq): IpcSendMsgResp {
    const seq = this.nextMsgSeq++;
    const msgId = `mock-out-${seq}`;
    this.knownMsgIds.add(msgId);
    return {
      op: 'response',
      reqId: req.reqId,
      action: 'send_msg',
      ok: true,
      status: 'confirmed',
      msgId,
    };
  }

  private requireActiveSessionId(): string {
    if (!this.loggedIn || !this.sessionId) {
      throw new Error('MockImDriver is not logged in');
    }
    return this.sessionId;
  }

  private emitEvent(event: DriverEvent): void {
    for (const listener of this.listeners) {
      listener(event);
    }
  }
}
