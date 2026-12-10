import WebSocket from 'ws';
import { buildHeartbeatEvent, buildLifecycleConnectEvent } from '../shared/onebot-codec.js';

export interface OneBotWsClientOptions {
  wsUrl: string;
  token: string;
  reconnectBaseMs: number;
  reconnectMaxMs: number;
  heartbeatMs: number;
  maxQueueSize?: number;
  onOpen: (selfId: string) => void;
  onMessage: (rawText: string) => void;
  onClose: (code: number, reason: string) => void;
  onHandshakeReject?: (statusCode: number) => void;
  log?: (level: 'info' | 'warn' | 'error', msg: string) => void;
}

export class OneBotWsClient {
  private ws: WebSocket | null = null;
  private armedSelfId: string | null = null;
  private reconnectTimer: NodeJS.Timeout | null = null;
  private heartbeatTimer: NodeJS.Timeout | null = null;
  private reconnectAttempt = 0;
  private lastWsActivityAt = 0;
  private outboundQueue: string[] = [];
  private readonly maxQueueSize: number;

  constructor(private readonly opts: OneBotWsClientOptions) {
    this.maxQueueSize = opts.maxQueueSize ?? 256;
  }

  /**
   * Arm the reverse WS client for a specific live `selfId` and connect immediately.
   * `X-Self-ID` is strictly the live `selfId` reported by the connected driver.
   */
  connect(selfId: string): void {
    if (
      this.armedSelfId === selfId &&
      this.ws &&
      (this.ws.readyState === WebSocket.OPEN || this.ws.readyState === WebSocket.CONNECTING)
    ) {
      return;
    }
    this.disconnect();
    this.armedSelfId = selfId;
    this.reconnectAttempt = 0;
    this.openSocket();
  }

  /**
   * Immediately disarm, clear any queued frames, and close the Silian WS connection.
   * No automatic reconnect will occur until `connect(selfId)` is called again.
   */
  disconnect(): void {
    this.armedSelfId = null;
    this.outboundQueue = [];
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.stopHeartbeat();
    const sock = this.ws;
    this.ws = null;
    if (sock) {
      sock.removeAllListeners();
      sock.on('error', () => {
        // Swallow late errors after intentional teardown.
      });
      try {
        if (sock.readyState === WebSocket.OPEN) {
          sock.close(1000, 'bridge_teardown');
        } else {
          sock.terminate();
        }
      } catch {
        try {
          sock.terminate();
        } catch {
          // ignore
        }
      }
    }
  }

  isOpen(): boolean {
    return this.ws !== null && this.ws.readyState === WebSocket.OPEN;
  }

  getQueueLength(): number {
    return this.outboundQueue.length;
  }

  sendJson(payload: unknown, options?: { queueIfConnecting?: boolean }): boolean {
    const serialized = JSON.stringify(payload);
    if (this.ws && this.ws.readyState === WebSocket.OPEN) {
      this.flushQueue(this.ws);
      try {
        this.ws.send(serialized);
        return true;
      } catch {
        return false;
      }
    }

    if (options?.queueIfConnecting && this.armedSelfId) {
      if (this.outboundQueue.length >= this.maxQueueSize) {
        this.outboundQueue.shift();
        this.log(
          'warn',
          `outbound WS queue reached capacity (${this.maxQueueSize}); dropped oldest frame`,
        );
      }
      this.outboundQueue.push(serialized);
      return true;
    }

    return false;
  }

  private flushQueue(ws: WebSocket): void {
    while (this.outboundQueue.length > 0 && ws.readyState === WebSocket.OPEN) {
      const next = this.outboundQueue.shift();
      if (next === undefined) break;
      try {
        ws.send(next);
      } catch {
        break;
      }
    }
  }

  private log(level: 'info' | 'warn' | 'error', msg: string): void {
    this.opts.log?.(level, `[ws-client] ${msg}`);
  }

  private openSocket(): void {
    const selfId = this.armedSelfId;
    if (!selfId || this.ws) return;

    const ws = new WebSocket(this.opts.wsUrl, {
      headers: {
        Authorization: `Bearer ${this.opts.token}`,
        'X-Self-ID': selfId,
        'X-Client-Role': 'Universal',
      },
      handshakeTimeout: 10000,
    });
    this.ws = ws;

    ws.on('open', () => {
      if (this.ws !== ws || this.armedSelfId !== selfId) {
        ws.terminate();
        return;
      }
      this.reconnectAttempt = 0;
      this.lastWsActivityAt = Date.now();
      try {
        ws.send(JSON.stringify(buildLifecycleConnectEvent(selfId, Math.floor(Date.now() / 1000))));
      } catch {
        // close handler will drive recovery
      }
      this.flushQueue(ws);
      this.startHeartbeat(ws, selfId);
      this.opts.onOpen(selfId);
    });

    ws.on('pong', () => {
      if (this.ws !== ws) return;
      this.lastWsActivityAt = Date.now();
    });

    ws.on('message', (data) => {
      if (this.ws !== ws) return;
      this.lastWsActivityAt = Date.now();
      const text = typeof data === 'string' ? data : data.toString('utf8');
      this.opts.onMessage(text);
    });

    ws.on('unexpected-response', (_req, res) => {
      const code = res.statusCode ?? 0;
      this.log('warn', `WS upgrade rejected by Silian with HTTP ${code}`);
      this.opts.onHandshakeReject?.(code);
      if (this.ws === ws) {
        this.cleanupAndMaybeReconnect(ws, code, `http_${code}`);
      }
    });

    ws.on('error', (err) => {
      if (this.ws !== ws) return;
      this.log('warn', `WS error: ${err.message}`);
    });

    ws.on('close', (code, reasonBuf) => {
      if (this.ws !== ws) return;
      const reason = reasonBuf ? reasonBuf.toString('utf8') : '';
      this.cleanupAndMaybeReconnect(ws, code, reason);
    });
  }

  private startHeartbeat(ws: WebSocket, selfId: string): void {
    this.stopHeartbeat();
    const maxIdleMs = Math.max(this.opts.heartbeatMs * 2 + 5_000, 15_000);
    this.heartbeatTimer = setInterval(() => {
      if (this.ws !== ws || ws.readyState !== WebSocket.OPEN) return;
      const idleMs = Date.now() - this.lastWsActivityAt;
      if (this.lastWsActivityAt > 0 && idleMs > maxIdleMs) {
        this.log(
          'warn',
          `Silian WS pong/activity timeout (${idleMs}ms > ${maxIdleMs}ms); terminating to reconnect`,
        );
        try {
          ws.terminate();
        } catch {
          // ignore
        }
        return;
      }
      try {
        ws.ping();
      } catch {
        // ignore; close event will handle reconnect
      }
      this.sendJson(
        buildHeartbeatEvent(selfId, this.opts.heartbeatMs, Math.floor(Date.now() / 1000)),
      );
    }, this.opts.heartbeatMs);
    this.heartbeatTimer.unref?.();
  }

  private stopHeartbeat(): void {
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = null;
    }
  }

  private cleanupAndMaybeReconnect(ws: WebSocket, code: number, reason: string): void {
    if (this.ws !== ws) return;
    this.stopHeartbeat();
    this.ws = null;
    ws.removeAllListeners();
    this.opts.onClose(code, reason);

    if (!this.armedSelfId) return;
    if (this.reconnectTimer) return;
    const delay = Math.min(
      this.opts.reconnectMaxMs,
      this.opts.reconnectBaseMs * Math.pow(2, Math.min(this.reconnectAttempt, 10)),
    );
    this.reconnectAttempt += 1;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      this.openSocket();
    }, delay);
    this.reconnectTimer.unref?.();
  }
}
