import net from 'node:net';
import {
  type AdapterToDriverMessage,
  type AdapterToDriverRequest,
  type DriverEvent,
  type DriverResponse,
  type DriverToAdapterMessage,
  IPC_MAX_LINE_BYTES,
  IPC_PROTOCOL_VERSION,
  type IpcHelloAck,
  NdjsonLineSplitter,
  encodeNdjsonLine,
} from '../shared/ipc-protocol.js';

export class IpcDisconnectedError extends Error {
  constructor(message = 'IPC connection disconnected') {
    super(message);
    this.name = 'IpcDisconnectedError';
  }
}

export class IpcTimeoutError extends Error {
  constructor(message = 'IPC request timed out') {
    super(message);
    this.name = 'IpcTimeoutError';
  }
}

export interface IpcClientOptions {
  socketPath: string;
  token: string;
  heartbeatMs: number;
  disconnectTimeoutMs: number;
  reconnectBaseMs: number;
  reconnectMaxMs: number;
  onHelloAck: (ack: IpcHelloAck) => void;
  onEvent: (msg: DriverEvent) => void;
  onDisconnect: (reason: string) => void;
  log?: (level: 'info' | 'warn' | 'error', msg: string) => void;
}

interface PendingReq {
  resolve: (resp: DriverResponse) => void;
  reject: (err: Error) => void;
  timer: NodeJS.Timeout;
}

export class IpcClient {
  private socket: net.Socket | null = null;
  private splitter = new NdjsonLineSplitter(IPC_MAX_LINE_BYTES);
  private pending = new Map<string, PendingReq>();
  private running = false;
  private authed = false;
  private lastActivityAt = 0;
  private pingTimer: NodeJS.Timeout | null = null;
  private watchdogTimer: NodeJS.Timeout | null = null;
  private reconnectTimer: NodeJS.Timeout | null = null;
  private reconnectAttempt = 0;
  private consecutiveConnectErrs = 0;
  private lastConnectErrKey = '';

  constructor(private readonly opts: IpcClientOptions) {}

  start(): void {
    if (this.running) return;
    this.running = true;
    this.connect();
  }

  stop(): void {
    this.running = false;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.cleanupSocket('client_stopped', false);
  }

  isConnected(): boolean {
    return this.socket !== null && !this.socket.destroyed && this.authed;
  }

  sendRaw(msg: AdapterToDriverMessage): boolean {
    if (!this.socket || this.socket.destroyed) return false;
    try {
      this.socket.write(encodeNdjsonLine(msg));
      return true;
    } catch {
      return false;
    }
  }

  request<T extends DriverResponse>(req: AdapterToDriverRequest, timeoutMs: number): Promise<T> {
    if (!this.socket || this.socket.destroyed || !this.authed) {
      return Promise.reject(new IpcDisconnectedError('IPC not connected'));
    }
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(req.reqId);
        reject(
          new IpcTimeoutError(`IPC request ${req.op} (${req.reqId}) timed out after ${timeoutMs}ms`),
        );
      }, timeoutMs);
      timer.unref?.();

      this.pending.set(req.reqId, {
        resolve: (resp) => resolve(resp as T),
        reject,
        timer,
      });

      const ok = this.sendRaw(req);
      if (!ok) {
        clearTimeout(timer);
        this.pending.delete(req.reqId);
        reject(new IpcDisconnectedError('failed to write IPC request'));
      }
    });
  }

  private log(level: 'info' | 'warn' | 'error', msg: string): void {
    this.opts.log?.(level, `[ipc-client] ${msg}`);
  }

  private connect(): void {
    if (!this.running || this.socket) return;
    this.splitter.reset();
    this.authed = false;

    const sock = net.createConnection(this.opts.socketPath);
    this.socket = sock;
    this.lastActivityAt = Date.now();

    sock.on('connect', () => {
      if (this.socket !== sock) return;
      this.lastActivityAt = Date.now();
      this.sendRaw({
        op: 'hello',
        v: IPC_PROTOCOL_VERSION,
        token: this.opts.token,
      });
      this.startTimers(sock);
    });

    sock.on('data', (chunk: Buffer) => {
      if (this.socket !== sock) return;
      this.lastActivityAt = Date.now();
      const { lines, overflowed } = this.splitter.push(chunk);
      if (overflowed) {
        this.log('error', 'IPC line exceeded 256 KiB limit; disconnecting');
        this.cleanupSocket('line_overflow', true);
        return;
      }
      for (const line of lines) {
        this.handleLine(sock, line);
        if (this.socket !== sock) return;
      }
    });

    sock.on('error', (err) => {
      if (this.socket !== sock) return;
      const errKey = err.message;
      if (errKey === this.lastConnectErrKey) {
        this.consecutiveConnectErrs += 1;
      } else {
        this.lastConnectErrKey = errKey;
        this.consecutiveConnectErrs = 1;
      }
      if (
        this.consecutiveConnectErrs === 1 ||
        this.consecutiveConnectErrs === 5 ||
        this.consecutiveConnectErrs % 60 === 0
      ) {
        const suffix =
          this.consecutiveConnectErrs > 1
            ? ` (repeated ${this.consecutiveConnectErrs}x; throttling further identical warnings)`
            : '';
        this.log('warn', `socket error: ${err.message}${suffix}`);
      }
      this.cleanupSocket(`socket_error:${err.message}`, true);
    });

    sock.on('close', () => {
      if (this.socket !== sock) return;
      this.cleanupSocket('socket_closed', true);
    });
  }

  private handleLine(sock: net.Socket, line: string): void {
    let msg: DriverToAdapterMessage;
    try {
      msg = JSON.parse(line) as DriverToAdapterMessage;
    } catch {
      this.log('error', 'invalid JSON from driver; disconnecting');
      this.cleanupSocket('invalid_json', true);
      return;
    }
    if (!msg || typeof msg !== 'object' || typeof msg.op !== 'string') {
      this.log('error', 'malformed IPC frame from driver; disconnecting');
      this.cleanupSocket('malformed_frame', true);
      return;
    }

    if (!this.authed) {
      if (msg.op !== 'hello_ack') {
        this.log('error', `expected hello_ack before ${msg.op}; disconnecting`);
        this.cleanupSocket('protocol_violation', true);
        return;
      }
      this.authed = true;
      this.reconnectAttempt = 0;
      if (this.consecutiveConnectErrs > 0) {
        this.log('info', `IPC reconnected after ${this.consecutiveConnectErrs} connect error(s)`);
        this.consecutiveConnectErrs = 0;
        this.lastConnectErrKey = '';
      }
      this.opts.onHelloAck(msg);
      return;
    }

    switch (msg.op) {
      case 'ping':
        this.sendRaw({ op: 'pong', ts: msg.ts });
        break;
      case 'pong':
        break;
      case 'response': {
        const entry = this.pending.get(msg.reqId);
        if (entry) {
          clearTimeout(entry.timer);
          this.pending.delete(msg.reqId);
          entry.resolve(msg);
        }
        break;
      }
      case 'hello_ack':
        // Ignore duplicate hello_ack
        break;
      default:
        if (this.socket === sock) {
          this.opts.onEvent(msg);
        }
        break;
    }
  }

  private startTimers(sock: net.Socket): void {
    this.stopTimers();
    this.pingTimer = setInterval(() => {
      if (this.socket !== sock || sock.destroyed) return;
      if (this.authed) {
        this.sendRaw({ op: 'ping', ts: Date.now() });
      }
    }, this.opts.heartbeatMs);
    this.pingTimer.unref?.();

    const checkInterval = Math.max(100, Math.min(1000, Math.floor(this.opts.heartbeatMs / 2)));
    this.watchdogTimer = setInterval(() => {
      if (this.socket !== sock) return;
      const idleMs = Date.now() - this.lastActivityAt;
      if (idleMs > this.opts.disconnectTimeoutMs) {
        this.log(
          'warn',
          `IPC heartbeat timeout (${idleMs}ms > ${this.opts.disconnectTimeoutMs}ms)`,
        );
        this.cleanupSocket('heartbeat_timeout', true);
      }
    }, checkInterval);
    this.watchdogTimer.unref?.();
  }

  private stopTimers(): void {
    if (this.pingTimer) {
      clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
    if (this.watchdogTimer) {
      clearInterval(this.watchdogTimer);
      this.watchdogTimer = null;
    }
  }

  private cleanupSocket(reason: string, notifyAndReconnect: boolean): void {
    this.stopTimers();
    const sock = this.socket;
    const wasAuthed = this.authed;
    this.socket = null;
    this.authed = false;
    this.splitter.reset();

    if (sock) {
      sock.removeAllListeners();
      try {
        sock.destroy();
      } catch {
        // ignore
      }
    }

    for (const [reqId, entry] of this.pending.entries()) {
      clearTimeout(entry.timer);
      this.pending.delete(reqId);
      entry.reject(new IpcDisconnectedError(`IPC disconnected (${reason})`));
    }

    if (notifyAndReconnect) {
      if (wasAuthed || reason !== 'socket_closed') {
        this.opts.onDisconnect(reason);
      }
      this.scheduleReconnect();
    }
  }

  private scheduleReconnect(): void {
    if (!this.running || this.reconnectTimer) return;
    const delay = Math.min(
      this.opts.reconnectMaxMs,
      this.opts.reconnectBaseMs * Math.pow(2, Math.min(this.reconnectAttempt, 10)),
    );
    this.reconnectAttempt += 1;
    // Between socket attempts this timer keeps the standalone adapter alive.
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      this.connect();
    }, delay);
  }
}
