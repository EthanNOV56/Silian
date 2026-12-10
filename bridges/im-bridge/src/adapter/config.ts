import fs from 'node:fs';
import { isPositiveDecimalId } from '../shared/short-id.js';

export const DEFAULT_CONFIG_ENV_VAR = 'IM_BRIDGE_CONFIG';

export interface ValidatedAdapterConfig {
  ipc: {
    socketPath: string;
    token: string;
    tokenEnv: string;
    heartbeatMs: number;
    disconnectTimeoutMs: number;
    reconnectBaseMs: number;
    reconnectMaxMs: number;
    allowedOutboundRoots: string[];
  };
  onebot: {
    wsUrl: string;
    token: string;
    tokenEnv: string;
    expectedSelfId?: string;
    reconnectBaseMs: number;
    reconnectMaxMs: number;
    heartbeatMs: number;
    forwardInputStatus: boolean;
    actionTimeoutMs: number;
    maxQueueSize: number;
  };
}

function asRecord(value: unknown, label: string): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(`config.${label} must be an object`);
  }
  return value as Record<string, unknown>;
}

function requireNonEmptyString(obj: Record<string, unknown>, key: string, label: string): string {
  const v = obj[key];
  if (typeof v !== 'string' || v.trim().length === 0) {
    throw new Error(`config.${label} must be a non-empty string`);
  }
  return v.trim();
}

function requirePositiveInt(
  obj: Record<string, unknown>,
  key: string,
  label: string,
  fallback?: number,
): number {
  const raw = obj[key];
  if (raw === undefined && fallback !== undefined) {
    return fallback;
  }
  if (typeof raw !== 'number' || !Number.isInteger(raw) || raw <= 0) {
    throw new Error(`config.${label} must be a positive integer`);
  }
  return raw;
}

export function validateAdapterConfig(
  raw: unknown,
  env: NodeJS.ProcessEnv = process.env,
): ValidatedAdapterConfig {
  const root = asRecord(raw, 'root');
  const ipcObj = asRecord(root.ipc, 'ipc');
  const obObj = asRecord(root.onebot, 'onebot');

  const socketPath = requireNonEmptyString(ipcObj, 'socketPath', 'ipc.socketPath');
  if (
    !socketPath.startsWith('/') ||
    socketPath.includes('\0') ||
    Buffer.byteLength(socketPath, 'utf8') > 107
  ) {
    throw new Error(`config.ipc.socketPath is invalid UNIX socket path: ${socketPath}`);
  }

  const ipcTokenEnv = requireNonEmptyString(ipcObj, 'tokenEnv', 'ipc.tokenEnv');
  const ipcToken = env[ipcTokenEnv];
  if (typeof ipcToken !== 'string' || ipcToken.trim().length === 0) {
    throw new Error(`missing or empty IPC token in environment variable ${ipcTokenEnv}`);
  }

  const ipcHeartbeatMs = requirePositiveInt(ipcObj, 'heartbeatMs', 'ipc.heartbeatMs', 5000);
  const ipcDisconnectTimeoutMs = requirePositiveInt(
    ipcObj,
    'disconnectTimeoutMs',
    'ipc.disconnectTimeoutMs',
    12000,
  );
  if (ipcDisconnectTimeoutMs <= ipcHeartbeatMs) {
    throw new Error('config.ipc.disconnectTimeoutMs must be greater than config.ipc.heartbeatMs');
  }

  const ipcReconnectBaseMs = requirePositiveInt(
    ipcObj,
    'reconnectBaseMs',
    'ipc.reconnectBaseMs',
    300,
  );
  const ipcReconnectMaxMs = requirePositiveInt(
    ipcObj,
    'reconnectMaxMs',
    'ipc.reconnectMaxMs',
    5000,
  );
  if (ipcReconnectMaxMs < ipcReconnectBaseMs) {
    throw new Error('config.ipc.reconnectMaxMs must be >= config.ipc.reconnectBaseMs');
  }

  const allowedOutboundRoots: string[] = [];
  if (ipcObj.allowedOutboundRoots !== undefined) {
    if (!Array.isArray(ipcObj.allowedOutboundRoots)) {
      throw new Error(
        'config.ipc.allowedOutboundRoots must be an array of absolute directory paths',
      );
    }
    for (const item of ipcObj.allowedOutboundRoots) {
      if (typeof item !== 'string' || !item.trim().startsWith('/') || item.includes('\0')) {
        throw new Error('config.ipc.allowedOutboundRoots entries must be valid absolute paths');
      }
      allowedOutboundRoots.push(item.trim());
    }
  }

  const wsUrl = requireNonEmptyString(obObj, 'wsUrl', 'onebot.wsUrl');
  let parsedUrl: URL;
  try {
    parsedUrl = new URL(wsUrl);
  } catch {
    throw new Error(`config.onebot.wsUrl is not a valid URL: ${wsUrl}`);
  }
  if (parsedUrl.protocol !== 'ws:' && parsedUrl.protocol !== 'wss:') {
    throw new Error('config.onebot.wsUrl must use ws:// or wss:// protocol');
  }

  const obTokenEnv = requireNonEmptyString(obObj, 'tokenEnv', 'onebot.tokenEnv');
  const obToken = env[obTokenEnv];
  if (typeof obToken !== 'string' || obToken.trim().length === 0) {
    throw new Error(`missing or empty OneBot token in environment variable ${obTokenEnv}`);
  }

  let expectedSelfId: string | undefined;
  if (obObj.expectedSelfId !== undefined) {
    if (typeof obObj.expectedSelfId !== 'string' || !isPositiveDecimalId(obObj.expectedSelfId)) {
      throw new Error('config.onebot.expectedSelfId must be a canonical positive integer string');
    }
    expectedSelfId = obObj.expectedSelfId;
  }

  const reconnectBaseMs = requirePositiveInt(
    obObj,
    'reconnectBaseMs',
    'onebot.reconnectBaseMs',
    1000,
  );
  const reconnectMaxMs = requirePositiveInt(
    obObj,
    'reconnectMaxMs',
    'onebot.reconnectMaxMs',
    30000,
  );
  if (reconnectMaxMs < reconnectBaseMs) {
    throw new Error('config.onebot.reconnectMaxMs must be >= config.onebot.reconnectBaseMs');
  }

  const obHeartbeatMs = requirePositiveInt(obObj, 'heartbeatMs', 'onebot.heartbeatMs', 30000);
  const actionTimeoutMs = requirePositiveInt(
    obObj,
    'actionTimeoutMs',
    'onebot.actionTimeoutMs',
    15000,
  );
  const maxQueueSize = requirePositiveInt(obObj, 'maxQueueSize', 'onebot.maxQueueSize', 256);

  let forwardInputStatus = true;
  if (obObj.forwardInputStatus !== undefined) {
    if (typeof obObj.forwardInputStatus !== 'boolean') {
      throw new Error('config.onebot.forwardInputStatus must be a boolean');
    }
    forwardInputStatus = obObj.forwardInputStatus;
  }

  return {
    ipc: {
      socketPath,
      token: ipcToken.trim(),
      tokenEnv: ipcTokenEnv,
      heartbeatMs: ipcHeartbeatMs,
      disconnectTimeoutMs: ipcDisconnectTimeoutMs,
      reconnectBaseMs: ipcReconnectBaseMs,
      reconnectMaxMs: ipcReconnectMaxMs,
      allowedOutboundRoots,
    },
    onebot: {
      wsUrl,
      token: obToken.trim(),
      tokenEnv: obTokenEnv,
      expectedSelfId,
      reconnectBaseMs,
      reconnectMaxMs,
      heartbeatMs: obHeartbeatMs,
      forwardInputStatus,
      actionTimeoutMs,
      maxQueueSize,
    },
  };
}

export function loadAdapterConfigFile(
  filePath: string,
  env: NodeJS.ProcessEnv = process.env,
): ValidatedAdapterConfig {
  if (!filePath || !fs.existsSync(filePath)) {
    throw new Error(`adapter config file not found: ${filePath || '(empty path)'}`);
  }
  const text = fs.readFileSync(filePath, 'utf8');
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch (err) {
    throw new Error(`failed to parse adapter config JSON: ${(err as Error).message}`);
  }
  return validateAdapterConfig(parsed, env);
}
