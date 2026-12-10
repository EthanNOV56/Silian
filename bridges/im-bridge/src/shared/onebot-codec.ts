import {
  CHAT_TYPE_GROUP,
  CHAT_TYPE_PRIVATE,
  type ChatType,
  type ImGroupMember,
  type ImMessageElement,
  type IpcInboundMessage,
  type IpcInputStatus,
  type IpcMessageRecall,
  type IpcSendMsgResp,
} from './ipc-protocol.js';
import { createShortMsgId, normalizePositiveId, toOneBotId } from './short-id.js';

export interface OneBotSegment {
  type: string;
  data: Record<string, unknown>;
}

export interface OneBotActionRequest {
  action: string;
  params: Record<string, unknown>;
  echo?: string | number;
}

export interface OneBotActionResponse {
  status: 'ok' | 'failed';
  retcode: number;
  data: unknown;
  wording?: string;
  message?: string;
  echo?: string | number;
}

const RESERVED_SEGMENT_TYPES = new Set(['text', 'at', 'reply', 'image', 'card']);

export type ParsedOutboundSegment =
  | { type: 'text'; text: string }
  | { type: 'at'; userId: string }
  | { type: 'reply'; shortId: number }
  | { type: 'image'; file: string; mime?: string };

export function buildLifecycleConnectEvent(
  selfId: string,
  nowSec: number,
): Record<string, unknown> {
  return {
    post_type: 'meta_event',
    meta_event_type: 'lifecycle',
    sub_type: 'connect',
    self_id: toOneBotId(selfId),
    time: nowSec,
  };
}

export function buildHeartbeatEvent(
  selfId: string,
  intervalMs: number,
  nowSec: number,
): Record<string, unknown> {
  return {
    post_type: 'meta_event',
    meta_event_type: 'heartbeat',
    status: { online: true, good: true },
    interval: intervalMs,
    self_id: toOneBotId(selfId),
    time: nowSec,
  };
}

/**
 * Convert ordered driver message elements to strict OneBot v11 array segments.
 */
export function mapElementsToOneBotSegments(
  elements: ImMessageElement[],
  chatType: number,
  peerUid: string,
): OneBotSegment[] {
  const out: OneBotSegment[] = [];
  for (const el of elements) {
    switch (el.type) {
      case 'text':
        out.push({ type: 'text', data: { text: el.text } });
        break;
      case 'at': {
        if (el.userId === 'all') {
          out.push({ type: 'at', data: { qq: 'all' } });
        } else {
          const targetId = normalizePositiveId(el.userId);
          if (targetId) {
            out.push({ type: 'at', data: { qq: targetId } });
          } else {
            out.push({ type: 'unsupported_at', data: {} });
          }
        }
        break;
      }
      case 'reply': {
        if (el.msgId && el.msgId.length > 0 && el.msgId !== '0') {
          const shortId = createShortMsgId(el.msgId, chatType, peerUid);
          out.push({ type: 'reply', data: { id: String(shortId) } });
        } else {
          // Never fabricate a reply ID when source msgId cannot be resolved.
          out.push({ type: 'reply_unresolved', data: {} });
        }
        break;
      }
      case 'image': {
        const ref = el.file || el.md5 || el.url || 'opaque';
        const data: Record<string, unknown> = { file: ref };
        if (el.md5) data.md5 = el.md5;
        if (el.url) data.url = el.url;
        if (el.mediaRef) data.media_ref = el.mediaRef;
        if (el.width !== undefined && el.width > 0) data.width = el.width;
        if (el.height !== undefined && el.height > 0) data.height = el.height;
        if (el.fileSize !== undefined && el.fileSize > 0) data.file_size = el.fileSize;
        if (el.subType !== undefined) data.sub_type = el.subType;
        out.push({ type: 'image', data });
        break;
      }
      case 'card': {
        const data: Record<string, unknown> = { title: el.title };
        if (el.desc) data.desc = el.desc;
        if (el.url) data.url = el.url;
        if (el.app) data.app = el.app;
        out.push({ type: 'card', data });
        break;
      }
      case 'unsupported': {
        const kind = el.kind && !RESERVED_SEGMENT_TYPES.has(el.kind) ? el.kind : 'unknown';
        out.push({ type: kind, data: {} });
        break;
      }
    }
  }
  return out;
}

/**
 * Map an `im_msg` IPC event into a strict OneBot v11 message event (array format).
 * Returns `null` for self-echo, unsupported chat types, or invalid IDs.
 */
export function mapInboundMsgToOneBotEvent(
  msg: IpcInboundMessage,
  selfId: string,
): Record<string, unknown> | null {
  const senderId = normalizePositiveId(msg.senderId);
  if (!senderId) return null;
  // Filter self echo; Silian must never turn self-sent messages into user turns.
  if (senderId === selfId) return null;
  if (!msg.msgId || !msg.peerUid) return null;

  const shortId = createShortMsgId(msg.msgId, msg.chatType, msg.peerUid);
  const segments = mapElementsToOneBotSegments(msg.elements, msg.chatType, msg.peerUid);
  const timeSec = Number.isFinite(msg.msgTimeSec)
    ? Math.floor(msg.msgTimeSec)
    : Math.floor(Date.now() / 1000);

  if (msg.chatType === CHAT_TYPE_PRIVATE) {
    return {
      post_type: 'message',
      message_type: 'private',
      sub_type: 'friend',
      self_id: toOneBotId(selfId),
      user_id: toOneBotId(senderId),
      message_id: shortId,
      message: segments,
      time: timeSec,
    };
  }

  if (msg.chatType === CHAT_TYPE_GROUP) {
    const groupId = normalizePositiveId(msg.peerId) ?? normalizePositiveId(msg.peerUid);
    if (!groupId) return null;
    return {
      post_type: 'message',
      message_type: 'group',
      sub_type: 'normal',
      self_id: toOneBotId(selfId),
      group_id: toOneBotId(groupId),
      user_id: toOneBotId(senderId),
      message_id: shortId,
      message: segments,
      time: timeSec,
    };
  }

  // Filter unsupported or ephemeral chat types.
  return null;
}

/**
 * Map an `im_recall` IPC event into OneBot `group_recall` or `friend_recall`.
 */
export function mapRecallToOneBotEvent(
  recall: IpcMessageRecall,
  selfId: string,
): { shortId: number; frame: Record<string, unknown> } | null {
  if (!recall.msgId || !recall.peerUid) return null;
  const shortId = createShortMsgId(recall.msgId, recall.chatType, recall.peerUid);
  const timeSec = Number.isFinite(recall.recallTimeSec)
    ? Math.floor(recall.recallTimeSec)
    : Math.floor(Date.now() / 1000);

  if (recall.chatType === CHAT_TYPE_GROUP) {
    const groupId = normalizePositiveId(recall.peerId) ?? normalizePositiveId(recall.peerUid);
    if (!groupId) return null;
    const userId = normalizePositiveId(recall.senderId) ?? normalizePositiveId(recall.operatorId);
    const operatorId = normalizePositiveId(recall.operatorId) ?? userId;
    return {
      shortId,
      frame: {
        post_type: 'notice',
        notice_type: 'group_recall',
        self_id: toOneBotId(selfId),
        group_id: toOneBotId(groupId),
        ...(userId ? { user_id: toOneBotId(userId) } : {}),
        ...(operatorId ? { operator_id: toOneBotId(operatorId) } : {}),
        message_id: shortId,
        time: timeSec,
      },
    };
  }

  if (recall.chatType === CHAT_TYPE_PRIVATE) {
    const userId = normalizePositiveId(recall.peerId) ?? normalizePositiveId(recall.senderId);
    if (!userId) return null;
    return {
      shortId,
      frame: {
        post_type: 'notice',
        notice_type: 'friend_recall',
        self_id: toOneBotId(selfId),
        user_id: toOneBotId(userId),
        message_id: shortId,
        time: timeSec,
      },
    };
  }

  return null;
}

export function buildGroupMemberChangeEvent(params: {
  selfId: string;
  kind: 'increase' | 'decrease';
  subType: string;
  groupCode: string;
  userId: string;
  operatorId?: string;
  occurredSec: number;
}): Record<string, unknown> | null {
  const groupId = normalizePositiveId(params.groupCode);
  const userId = normalizePositiveId(params.userId);
  if (!groupId || !userId) return null;
  const operatorId = params.operatorId ? normalizePositiveId(params.operatorId) : null;
  return {
    post_type: 'notice',
    notice_type: params.kind === 'increase' ? 'group_increase' : 'group_decrease',
    sub_type: params.subType,
    self_id: toOneBotId(params.selfId),
    group_id: toOneBotId(groupId),
    user_id: toOneBotId(userId),
    operator_id: operatorId ? toOneBotId(operatorId) : 0,
    time: Math.floor(params.occurredSec),
  };
}

/**
 * Map `im_input_status` to OneBot v11 `notice/notify/input_status`.
 * Only private chats (`chatType === 1`) are forwarded, and only when enabled.
 */
export function mapInputStatusToOneBotEvent(
  ev: IpcInputStatus,
  selfId: string,
  forwardInputStatus: boolean,
): Record<string, unknown> | null {
  if (!forwardInputStatus) return null;
  if (ev.chatType !== CHAT_TYPE_PRIVATE) return null;
  const userId = normalizePositiveId(ev.userId);
  if (!userId || userId === selfId) return null;
  return {
    post_type: 'notice',
    notice_type: 'notify',
    sub_type: 'input_status',
    self_id: toOneBotId(selfId),
    user_id: toOneBotId(userId),
    event_type: ev.eventType,
    status_text: ev.statusText,
    time: Math.floor(ev.occurredMs / 1000),
  };
}

/**
 * Extract plain text from a OneBot `send_*_msg` `params.message` payload.
 * Silian emits `[ { type: "text", data: { text: "..." } } ]`.
 */
export function extractOutboundText(message: unknown): string | null {
  const segs = extractOutboundSegments(message);
  if (!segs || !segs.every((s) => s.type === 'text')) {
    return null;
  }
  return segs.map((s) => (s.type === 'text' ? s.text : '')).join('');
}

/**
 * Extract ordered rich outbound segments (`text`, `at`, `reply`, `image`) from OneBot `params.message`.
 * Rejects `@all`, malformed segments, or empty arrays.
 */
export function extractOutboundSegments(message: unknown): ParsedOutboundSegment[] | null {
  if (!Array.isArray(message) || message.length === 0) {
    return null;
  }
  const out: ParsedOutboundSegment[] = [];
  for (const seg of message) {
    if (!seg || typeof seg !== 'object') return null;
    const obj = seg as Record<string, unknown>;
    const data = obj.data;
    if (!data || typeof data !== 'object' || Array.isArray(data)) return null;
    const rec = data as Record<string, unknown>;

    switch (obj.type) {
      case 'text': {
        if (typeof rec.text !== 'string') return null;
        out.push({ type: 'text', text: rec.text });
        break;
      }
      case 'at': {
        const userId = normalizePositiveId(rec.qq ?? rec.user_id);
        if (!userId) return null; // Rejects 'all' and invalid IDs
        out.push({ type: 'at', userId });
        break;
      }
      case 'reply': {
        const rawId = rec.id;
        let parsed: number;
        if (typeof rawId === 'number' && Number.isSafeInteger(rawId)) {
          parsed = rawId;
        } else if (typeof rawId === 'string' && /^-?\d+$/.test(rawId.trim())) {
          parsed = Number.parseInt(rawId.trim(), 10);
        } else {
          return null;
        }
        if (!Number.isSafeInteger(parsed)) return null;
        out.push({ type: 'reply', shortId: parsed });
        break;
      }
      case 'image': {
        const file = typeof rec.file === 'string' ? rec.file.trim() : '';
        if (!file) return null;
        const mime = typeof rec.mime === 'string' && rec.mime.trim() ? rec.mime.trim() : undefined;
        out.push({ type: 'image', file, ...(mime ? { mime } : {}) });
        break;
      }
      default:
        return null;
    }
  }
  return out;
}

export function buildOkActionResponse(
  data: unknown,
  echo?: string | number,
): OneBotActionResponse {
  return {
    status: 'ok',
    retcode: 0,
    data,
    ...(echo !== undefined ? { echo } : {}),
  };
}

export function parseOneBotActionRequest(raw: string): OneBotActionRequest | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return null;
  const obj = parsed as Record<string, unknown>;
  if (typeof obj.action !== 'string' || obj.action.length === 0) return null;
  const params =
    obj.params && typeof obj.params === 'object' && !Array.isArray(obj.params)
      ? (obj.params as Record<string, unknown>)
      : {};
  const echo =
    typeof obj.echo === 'string' || typeof obj.echo === 'number' ? obj.echo : undefined;
  return { action: obj.action, params, echo };
}

export function buildLoginInfoResponse(
  selfId: string,
  nick: string,
  echo?: string | number,
): OneBotActionResponse {
  return {
    status: 'ok',
    retcode: 0,
    data: {
      user_id: toOneBotId(selfId),
      nickname: nick,
    },
    ...(echo !== undefined ? { echo } : {}),
  };
}

export function buildGroupMemberListResponse(
  groupCode: string,
  members: ImGroupMember[],
  echo?: string | number,
): OneBotActionResponse {
  const gid = toOneBotId(groupCode);
  const data = members
    .map((m) => {
      const uid = normalizePositiveId(m.userId);
      if (!uid) return null;
      return {
        group_id: gid,
        user_id: toOneBotId(uid),
        nickname: m.nick,
        card: m.card,
        role: m.role,
      };
    })
    .filter((item): item is NonNullable<typeof item> => item !== null);
  return {
    status: 'ok',
    retcode: 0,
    data,
    ...(echo !== undefined ? { echo } : {}),
  };
}

export function buildFailedActionResponse(
  retcode: number,
  wording: string,
  echo?: string | number,
): OneBotActionResponse {
  return {
    status: 'failed',
    retcode,
    data: null,
    wording,
    message: wording,
    ...(echo !== undefined ? { echo } : {}),
  };
}

/**
 * Map a driver `send_msg` IPC response to a strict OneBot v11 action response
 * aligned with `crates/onebot/src/codec.rs::classify_send_response`:
 * - confirmed + msgId -> status='ok', retcode=0, data={message_id: shortId}
 * - not_executed -> status='failed', retcode=1400/1403/102 (Silian NotExecuted)
 * - unknown -> status='failed', retcode=200 (Silian Unknown, NEVER retried)
 */
export function buildSendActionResponse(
  resp: IpcSendMsgResp,
  chatType: ChatType,
  peerUid: string,
  echo?: string | number,
): OneBotActionResponse {
  if (
    resp.ok &&
    resp.status === 'confirmed' &&
    resp.msgId &&
    resp.msgId.length > 0 &&
    resp.msgId !== '0'
  ) {
    const shortId = createShortMsgId(resp.msgId, chatType, peerUid);
    return {
      status: 'ok',
      retcode: 0,
      data: { message_id: shortId },
      ...(echo !== undefined ? { echo } : {}),
    };
  }

  if (resp.status === 'not_executed') {
    const retcode =
      resp.errCode === 1400 || resp.errCode === 1403 || resp.errCode === 102
        ? resp.errCode
        : 1400;
    return buildFailedActionResponse(retcode, resp.detail || 'not_executed', echo);
  }

  // Unknown outcome: MUST NOT return ok or retryable 100/102.
  return buildFailedActionResponse(200, resp.detail || 'send_outcome_unknown', echo);
}
