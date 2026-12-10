/**
 * Versioned UDS NDJSON IPC protocol between a pluggable IM backend driver
 * (`src/driver/`) and the standalone OneBot v11 reverse-WS adapter (`src/adapter/`).
 */

export const IPC_PROTOCOL_VERSION = 1 as const;
export const IPC_MAX_LINE_BYTES = 256 * 1024; // 256 KiB per-frame ceiling

export const CHAT_TYPE_PRIVATE = 1 as const;
export const CHAT_TYPE_GROUP = 2 as const;

export type ChatType = typeof CHAT_TYPE_PRIVATE | typeof CHAT_TYPE_GROUP;

export type DriverOfflineReason = 'kicked' | 'self_offline' | 'closing';

export type ImMessageElement =
  | { type: 'text'; text: string }
  | { type: 'at'; userId: string } // positive decimal user ID string or 'all'
  | { type: 'reply'; msgId?: string; msgSeq?: string }
  | {
      type: 'image';
      file?: string;
      md5?: string;
      url?: string;
      mediaRef?: string;
      width?: number;
      height?: number;
      fileSize?: number;
      subType?: number;
    }
  | {
      type: 'card';
      title: string;
      desc?: string;
      url?: string;
      app?: string;
    }
  | { type: 'unsupported'; kind: string };

export type OutboundMessageElement =
  | { type: 'text'; text: string }
  | { type: 'at'; userId: string; uid?: string }
  | { type: 'reply'; msgId: string; msgSeq?: string }
  | { type: 'image'; stagedName: string; mime?: string };

export interface ImGroupSummary {
  groupCode: string;
  groupName: string;
  memberCount?: number;
  maxMember?: number;
}

export interface ImGroupMember {
  userId: string;
  uid: string;
  nick: string;
  card: string;
  role: string;
}

// ---- Handshake & keepalive frames ----

export interface IpcHello {
  op: 'hello';
  v: typeof IPC_PROTOCOL_VERSION;
  token: string;
}

export interface IpcPing {
  op: 'ping';
  ts: number;
}

export interface IpcPong {
  op: 'pong';
  ts: number;
}

export type IpcHelloAck =
  | {
      op: 'hello_ack';
      loggedIn: false;
    }
  | {
      op: 'hello_ack';
      loggedIn: true;
      sessionId: string;
      selfId: string;
      selfUid: string;
      nick: string;
      loggedInAtMs?: number;
    };

// ---- Driver -> Adapter lifecycle & IM events ----

export interface IpcSessionReady {
  op: 'session_ready';
  sessionId: string;
  selfId: string;
  selfUid: string;
  nick: string;
  loggedInAtMs: number;
}

export interface IpcSessionOffline {
  op: 'session_offline';
  sessionId: string;
  reason: DriverOfflineReason;
  detail?: string;
}

export interface IpcInboundMessage {
  op: 'im_msg';
  sessionId: string;
  chatType: number;
  peerUid: string;
  peerId: string;
  senderUid: string;
  senderId: string;
  msgId: string;
  msgSeq: string;
  msgTimeSec: number;
  elements: ImMessageElement[];
}

export interface IpcMessageRecall {
  op: 'im_recall';
  sessionId: string;
  chatType: number;
  peerUid: string;
  peerId: string;
  operatorId: string;
  senderId: string;
  msgId: string;
  recallTimeSec: number;
}

export interface IpcSystemMessage {
  op: 'im_sys_msg';
  sessionId: string;
  rawBase64: string;
  receivedAtMs: number;
}

export interface IpcGroupMemberDelta {
  op: 'im_group_member_delta';
  sessionId: string;
  groupCode: string;
  kind: 'increase' | 'decrease';
  subType?: string;
  userId: string;
  operatorId?: string;
  occurredSec: number;
}

export interface IpcInputStatus {
  op: 'im_input_status';
  sessionId: string;
  chatType: number;
  peerUid: string;
  userId: string;
  eventType: number;
  statusText: string;
  occurredMs: number;
}

export type DriverEvent =
  | IpcSessionReady
  | IpcSessionOffline
  | IpcInboundMessage
  | IpcMessageRecall
  | IpcSystemMessage
  | IpcGroupMemberDelta
  | IpcInputStatus;

// ---- Adapter -> Driver requests ----

export interface IpcGetLoginInfoReq {
  op: 'get_login_info';
  reqId: string;
  sessionId: string;
}

export interface IpcGetGroupMemberListReq {
  op: 'get_group_member_list';
  reqId: string;
  sessionId: string;
  groupCode: string;
  forceRefresh: boolean;
}

export interface IpcSendMsgReq {
  op: 'send_msg';
  reqId: string;
  sessionId: string;
  peer: {
    chatType: ChatType;
    peerUid: string;
  };
  text?: string;
  elements?: OutboundMessageElement[];
  timeoutMs: number;
}

export interface IpcResolveUidReq {
  op: 'resolve_uid';
  reqId: string;
  sessionId: string;
  userId: string;
}

export interface IpcResolveUserIdReq {
  op: 'resolve_user_id';
  reqId: string;
  sessionId: string;
  uid: string;
}

export interface IpcFetchMediaReq {
  op: 'fetch_media';
  reqId: string;
  sessionId: string;
  mediaRef?: string;
  md5?: string;
  file?: string;
  maxBytes?: number;
  timeoutMs: number;
}

export interface IpcSetGroupBanReq {
  op: 'set_group_ban';
  reqId: string;
  sessionId: string;
  groupCode: string;
  memberUid: string;
  durationSec: number;
}

export interface IpcSetGroupWholeBanReq {
  op: 'set_group_whole_ban';
  reqId: string;
  sessionId: string;
  groupCode: string;
  enable: boolean;
}

export interface IpcSetGroupKickReq {
  op: 'set_group_kick';
  reqId: string;
  sessionId: string;
  groupCode: string;
  memberUid: string;
  rejectAddRequest: boolean;
}

export interface IpcDeleteMsgReq {
  op: 'delete_msg';
  reqId: string;
  sessionId: string;
  peer: {
    chatType: ChatType;
    peerUid: string;
  };
  msgId: string;
}

export interface IpcSetGroupCardReq {
  op: 'set_group_card';
  reqId: string;
  sessionId: string;
  groupCode: string;
  memberUid: string;
  card: string;
}

export interface IpcGetGroupListReq {
  op: 'get_group_list';
  reqId: string;
  sessionId: string;
}

export type AdapterToDriverRequest =
  | IpcGetLoginInfoReq
  | IpcGetGroupMemberListReq
  | IpcSendMsgReq
  | IpcResolveUidReq
  | IpcResolveUserIdReq
  | IpcFetchMediaReq
  | IpcSetGroupBanReq
  | IpcSetGroupWholeBanReq
  | IpcSetGroupKickReq
  | IpcDeleteMsgReq
  | IpcSetGroupCardReq
  | IpcGetGroupListReq;

export type AdapterToDriverMessage = IpcHello | IpcPing | IpcPong | AdapterToDriverRequest;

// ---- Driver -> Adapter responses ----

export interface IpcLoginInfoResp {
  op: 'response';
  reqId: string;
  action: 'get_login_info';
  ok: boolean;
  selfId?: string;
  nick?: string;
  errCode?: number;
  detail?: string;
}

export interface IpcGroupMemberListResp {
  op: 'response';
  reqId: string;
  action: 'get_group_member_list';
  ok: boolean;
  members?: ImGroupMember[];
  errCode?: number;
  detail?: string;
}

export interface IpcSendMsgResp {
  op: 'response';
  reqId: string;
  action: 'send_msg';
  ok: boolean;
  status: 'confirmed' | 'not_executed' | 'unknown';
  msgId?: string;
  errCode?: number;
  detail?: string;
}

export interface IpcResolveUidResp {
  op: 'response';
  reqId: string;
  action: 'resolve_uid';
  ok: boolean;
  uid?: string;
  errCode?: number;
  detail?: string;
}

export interface IpcResolveUserIdResp {
  op: 'response';
  reqId: string;
  action: 'resolve_user_id';
  ok: boolean;
  userId?: string;
  errCode?: number;
  detail?: string;
}

export interface IpcFetchMediaResp {
  op: 'response';
  reqId: string;
  action: 'fetch_media';
  ok: boolean;
  stagedName?: string;
  inlineBase64?: string;
  md5?: string;
  mime?: string;
  byteSize?: number;
  width?: number;
  height?: number;
  errCode?: number;
  detail?: string;
}

export interface IpcSimpleActionResp {
  op: 'response';
  reqId: string;
  action:
    | 'set_group_ban'
    | 'set_group_whole_ban'
    | 'set_group_kick'
    | 'delete_msg'
    | 'set_group_card';
  ok: boolean;
  errCode?: number;
  detail?: string;
}

export interface IpcGetGroupListResp {
  op: 'response';
  reqId: string;
  action: 'get_group_list';
  ok: boolean;
  groups?: ImGroupSummary[];
  errCode?: number;
  detail?: string;
}

export type DriverResponse =
  | IpcLoginInfoResp
  | IpcGroupMemberListResp
  | IpcSendMsgResp
  | IpcResolveUidResp
  | IpcResolveUserIdResp
  | IpcFetchMediaResp
  | IpcSimpleActionResp
  | IpcGetGroupListResp;

export type DriverToAdapterMessage =
  | IpcHelloAck
  | IpcPing
  | IpcPong
  | DriverEvent
  | DriverResponse;

export function encodeNdjsonLine(msg: AdapterToDriverMessage | DriverToAdapterMessage): string {
  const line = JSON.stringify(msg);
  if (Buffer.byteLength(line, 'utf8') > IPC_MAX_LINE_BYTES) {
    throw new Error(`IPC frame exceeds max line size (${IPC_MAX_LINE_BYTES} bytes)`);
  }
  return line + '\n';
}

/**
 * Incremental UTF-8 NDJSON frame splitter with strict per-line byte ceiling.
 */
export class NdjsonLineSplitter {
  private chunks: Buffer[] = [];
  private bufferedBytes = 0;

  constructor(private readonly maxLineBytes: number = IPC_MAX_LINE_BYTES) {}

  push(chunk: Buffer): { lines: string[]; overflowed: boolean } {
    const lines: string[] = [];
    let start = 0;
    while (start < chunk.length) {
      const nlIdx = chunk.indexOf(0x0a, start);
      if (nlIdx === -1) {
        const tail = chunk.subarray(start);
        this.bufferedBytes += tail.length;
        if (this.bufferedBytes > this.maxLineBytes) {
          this.reset();
          return { lines, overflowed: true };
        }
        this.chunks.push(tail);
        break;
      }

      const part = chunk.subarray(start, nlIdx);
      const totalLen = this.bufferedBytes + part.length;
      if (totalLen > this.maxLineBytes) {
        this.reset();
        return { lines, overflowed: true };
      }

      const fullBuf =
        this.chunks.length === 0 ? part : Buffer.concat([...this.chunks, part], totalLen);
      this.reset();
      const trimmed =
        fullBuf.length > 0 && fullBuf[fullBuf.length - 1] === 0x0d
          ? fullBuf.subarray(0, fullBuf.length - 1)
          : fullBuf;
      if (trimmed.length > 0) {
        lines.push(trimmed.toString('utf8'));
      }
      start = nlIdx + 1;
    }
    return { lines, overflowed: false };
  }

  reset(): void {
    this.chunks = [];
    this.bufferedBytes = 0;
  }
}
