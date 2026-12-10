/**
 * Minimal zero-dependency protobuf wire decoder/encoder for binary system push messages.
 *
 * Covers the exact group membership change subset required by Silian:
 *   PushMsgBody:
 *     2: ContentHead { 1: type (uint32), 6: timeStamp (uint32) }
 *     3: MessageBody { 2: msgContent (bytes) }
 *   GroupChange (when ContentHead.type === 33 or 34):
 *     1: groupId (uint32/uint64)
 *     2: flag (uint32)
 *     3: memberUid (string)
 *     4: decreaseType (uint32)
 *     5: operatorInfo (bytes -> GroupChangeInfo or ASCII uid)
 *     6: increaseType (uint32)
 *   GroupChangeInfo:
 *     1: GroupChangeOperator { 1: operatorUid (string) }
 */

export type GroupChangeKind = 'increase' | 'decrease';

export interface DecodedGroupChangeSysMsg {
  kind: GroupChangeKind;
  subType: string;
  groupCode: string;
  memberUid: string;
  operatorUid?: string;
  timestampSec?: number;
  rawType: 33 | 34;
  rawDecreaseType: number;
  rawIncreaseType: number;
}

interface WireField {
  fieldNumber: number;
  wireType: number;
  varint?: bigint;
  bytes?: Uint8Array;
}

class ProtoReader {
  private pos = 0;

  constructor(private readonly buf: Uint8Array) {}

  get eof(): boolean {
    return this.pos >= this.buf.length;
  }

  readVarint(): bigint {
    let result = 0n;
    let shift = 0n;
    for (let i = 0; i < 10; i++) {
      if (this.pos >= this.buf.length) {
        throw new Error('protobuf: truncated varint');
      }
      const byte = this.buf[this.pos++];
      if (byte === undefined) {
        throw new Error('protobuf: truncated varint');
      }
      result |= BigInt(byte & 0x7f) << shift;
      if ((byte & 0x80) === 0) {
        return result;
      }
      shift += 7n;
    }
    throw new Error('protobuf: varint overflow (>10 bytes)');
  }

  readFields(): WireField[] {
    const fields: WireField[] = [];
    while (!this.eof) {
      const tag = this.readVarint();
      const fieldNumber = Number(tag >> 3n);
      const wireType = Number(tag & 0x7n);
      if (fieldNumber <= 0) {
        throw new Error(`protobuf: invalid field number ${fieldNumber}`);
      }
      switch (wireType) {
        case 0: {
          const varint = this.readVarint();
          fields.push({ fieldNumber, wireType, varint });
          break;
        }
        case 1: {
          if (this.pos + 8 > this.buf.length) {
            throw new Error('protobuf: truncated 64-bit fixed field');
          }
          const bytes = this.buf.subarray(this.pos, this.pos + 8);
          this.pos += 8;
          fields.push({ fieldNumber, wireType, bytes });
          break;
        }
        case 2: {
          const lenBig = this.readVarint();
          const len = Number(lenBig);
          if (!Number.isSafeInteger(len) || len < 0 || this.pos + len > this.buf.length) {
            throw new Error(`protobuf: invalid length-delimited size ${lenBig.toString()}`);
          }
          const bytes = this.buf.subarray(this.pos, this.pos + len);
          this.pos += len;
          fields.push({ fieldNumber, wireType, bytes });
          break;
        }
        case 5: {
          if (this.pos + 4 > this.buf.length) {
            throw new Error('protobuf: truncated 32-bit fixed field');
          }
          const bytes = this.buf.subarray(this.pos, this.pos + 4);
          this.pos += 4;
          fields.push({ fieldNumber, wireType, bytes });
          break;
        }
        default:
          throw new Error(`protobuf: unsupported wire type ${wireType}`);
      }
    }
    return fields;
  }
}

const utf8Decoder = new TextDecoder('utf-8', { fatal: false });
const utf8Encoder = new TextEncoder();

function decodeAsciiUid(bytes: Uint8Array): string | undefined {
  const decoded = utf8Decoder.decode(bytes);
  if (!decoded) return undefined;
  for (let i = 0; i < decoded.length; i++) {
    const code = decoded.charCodeAt(i);
    if (code < 32 || code > 126) {
      return undefined;
    }
  }
  return decoded;
}

function decodeOperatorUidFromInfo(
  operatorInfo: Uint8Array,
  decreaseType: number,
): string | undefined {
  if (operatorInfo.length === 0) return undefined;

  const tryProto = decreaseType === 3 || operatorInfo[0] === 0x0a;
  if (tryProto) {
    try {
      const outer = new ProtoReader(operatorInfo).readFields();
      for (const f of outer) {
        if (f.fieldNumber === 1 && f.wireType === 2 && f.bytes) {
          const inner = new ProtoReader(f.bytes).readFields();
          for (const inf of inner) {
            if (inf.fieldNumber === 1 && inf.wireType === 2 && inf.bytes) {
              const uid = utf8Decoder.decode(inf.bytes);
              if (uid) return uid;
            }
          }
        }
      }
    } catch {
      // Fall back to ASCII string parsing below.
    }
  }

  return decodeAsciiUid(operatorInfo);
}

export function mapDecreaseSubType(decreaseType: number): string {
  switch (decreaseType) {
    case 130:
      return 'leave';
    case 131:
      return 'kick';
    case 3:
      return 'kick_me';
    case 129:
      return 'disband';
    default:
      return 'kick';
  }
}

export function mapIncreaseSubType(decreaseType: number, increaseType: number): string {
  if (decreaseType === 131 || increaseType === 131) {
    return 'invite';
  }
  return 'approve';
}

/**
 * Decode a binary system push payload (`PushMsgBody`).
 * Returns `null` if the payload is not a group increase/decrease system message (type 33/34)
 * or if required fields are missing/malformed.
 */
export function decodeSysMsgGroupChange(raw: Uint8Array): DecodedGroupChangeSysMsg | null {
  if (raw.length === 0) return null;

  let contentType: number | undefined;
  let timestampSec: number | undefined;
  let msgContent: Uint8Array | undefined;

  try {
    const topFields = new ProtoReader(raw).readFields();
    for (const f of topFields) {
      if (f.fieldNumber === 2 && f.wireType === 2 && f.bytes) {
        const chFields = new ProtoReader(f.bytes).readFields();
        for (const cf of chFields) {
          if (cf.fieldNumber === 1 && cf.wireType === 0 && cf.varint !== undefined) {
            contentType = Number(cf.varint);
          } else if (cf.fieldNumber === 6 && cf.wireType === 0 && cf.varint !== undefined) {
            timestampSec = Number(cf.varint);
          }
        }
      } else if (f.fieldNumber === 3 && f.wireType === 2 && f.bytes) {
        const bodyFields = new ProtoReader(f.bytes).readFields();
        for (const bf of bodyFields) {
          if (bf.fieldNumber === 2 && bf.wireType === 2 && bf.bytes) {
            msgContent = bf.bytes;
          }
        }
      }
    }
  } catch {
    return null;
  }

  if ((contentType !== 33 && contentType !== 34) || !msgContent) {
    return null;
  }

  let groupUin: bigint | undefined;
  let memberUid = '';
  let decreaseType = 0;
  let increaseType = 0;
  let operatorInfo: Uint8Array | undefined;

  try {
    const gcFields = new ProtoReader(msgContent).readFields();
    for (const gf of gcFields) {
      if (gf.fieldNumber === 1 && gf.wireType === 0 && gf.varint !== undefined) {
        groupUin = gf.varint;
      } else if (gf.fieldNumber === 3 && gf.wireType === 2 && gf.bytes) {
        memberUid = utf8Decoder.decode(gf.bytes);
      } else if (gf.fieldNumber === 4 && gf.wireType === 0 && gf.varint !== undefined) {
        decreaseType = Number(gf.varint);
      } else if (gf.fieldNumber === 5 && gf.wireType === 2 && gf.bytes) {
        operatorInfo = gf.bytes;
      } else if (gf.fieldNumber === 6 && gf.wireType === 0 && gf.varint !== undefined) {
        increaseType = Number(gf.varint);
      }
    }
  } catch {
    return null;
  }

  if (groupUin === undefined || groupUin <= 0n || !memberUid) {
    return null;
  }

  const kind: GroupChangeKind = contentType === 33 ? 'increase' : 'decrease';
  const operatorUid = operatorInfo
    ? kind === 'increase'
      ? decodeAsciiUid(operatorInfo)
      : decodeOperatorUidFromInfo(operatorInfo, decreaseType)
    : undefined;

  const subType =
    kind === 'increase'
      ? mapIncreaseSubType(decreaseType, increaseType)
      : mapDecreaseSubType(decreaseType);

  return {
    kind,
    subType,
    groupCode: groupUin.toString(),
    memberUid,
    operatorUid,
    timestampSec,
    rawType: contentType,
    rawDecreaseType: decreaseType,
    rawIncreaseType: increaseType,
  };
}

// ---- Minimal protobuf wire encoder (used for synthetic test fixtures & mock drivers) ----

function encodeVarint(value: number | bigint): Uint8Array {
  let v = typeof value === 'bigint' ? value : BigInt(value);
  if (v < 0n) throw new Error('varint must be non-negative');
  const out: number[] = [];
  do {
    let byte = Number(v & 0x7fn);
    v >>= 7n;
    if (v > 0n) byte |= 0x80;
    out.push(byte);
  } while (v > 0n);
  return Uint8Array.from(out);
}

function concatBytes(chunks: Uint8Array[]): Uint8Array {
  let total = 0;
  for (const c of chunks) total += c.length;
  const out = new Uint8Array(total);
  let offset = 0;
  for (const c of chunks) {
    out.set(c, offset);
    offset += c.length;
  }
  return out;
}

function encodeVarintField(fieldNumber: number, value: number | bigint): Uint8Array {
  const tag = encodeVarint((BigInt(fieldNumber) << 3n) | 0n);
  return concatBytes([tag, encodeVarint(value)]);
}

function encodeBytesField(fieldNumber: number, payload: Uint8Array): Uint8Array {
  const tag = encodeVarint((BigInt(fieldNumber) << 3n) | 2n);
  return concatBytes([tag, encodeVarint(payload.length), payload]);
}

function encodeStringField(fieldNumber: number, text: string): Uint8Array {
  return encodeBytesField(fieldNumber, utf8Encoder.encode(text));
}

export interface EncodeGroupChangeParams {
  type: 33 | 34;
  groupUin: number | bigint;
  memberUid: string;
  decreaseType?: number;
  increaseType?: number;
  operatorUid?: string;
  encodeOperatorAsProto?: boolean;
  timestampSec?: number;
}

export function encodeGroupChangeSysMsg(params: EncodeGroupChangeParams): Uint8Array {
  const gcParts: Uint8Array[] = [
    encodeVarintField(1, params.groupUin),
    encodeStringField(3, params.memberUid),
  ];
  if (params.decreaseType !== undefined) {
    gcParts.push(encodeVarintField(4, params.decreaseType));
  }
  if (params.operatorUid !== undefined) {
    const opBytes = params.encodeOperatorAsProto
      ? encodeBytesField(1, encodeStringField(1, params.operatorUid))
      : utf8Encoder.encode(params.operatorUid);
    gcParts.push(encodeBytesField(5, opBytes));
  }
  if (params.increaseType !== undefined) {
    gcParts.push(encodeVarintField(6, params.increaseType));
  }
  const msgContent = concatBytes(gcParts);

  const chParts: Uint8Array[] = [encodeVarintField(1, params.type)];
  if (params.timestampSec !== undefined) {
    chParts.push(encodeVarintField(6, params.timestampSec));
  }
  const contentHead = concatBytes(chParts);
  const body = encodeBytesField(2, msgContent);

  return concatBytes([encodeBytesField(2, contentHead), encodeBytesField(3, body)]);
}
