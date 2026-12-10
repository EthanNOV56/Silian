import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import {
  type AdapterToDriverMessage,
  type AdapterToDriverRequest,
  type DriverResponse,
  type DriverToAdapterMessage,
  IPC_MAX_LINE_BYTES,
  IPC_PROTOCOL_VERSION,
  type IpcHelloAck,
  NdjsonLineSplitter,
  encodeNdjsonLine,
} from '../shared/ipc-protocol.js';
import type { ImBackendDriver } from './interface.js';

export interface DriverIpcServerOptions {
  socketPath: string;
  token: string;
  heartbeatMs?: number;
  disconnectTimeoutMs?: number;
  authTimeoutMs?: number;
  getHelloSnapshot: () => IpcHelloAck;
  onRequest: (req: AdapterToDriverRequest) => Promise<DriverResponse>;
  log?: (level: 'info' | 'warn' | 'error', msg: string) => void;
}

function constantTimeTokenMatch(provided: string, expected: string): boolean {
  const a = Buffer.from(provided, 'utf8');
  const b = Buffer.from(expected, 'utf8');
  if (a.length !== b.length) {
    // Compare against expected buffer to avoid timing leak on length mismatch.
    crypto.timingSafeEqual(b, b);
    return false;
  }
  return crypto.timingSafeEqual(a, b);
}

/**
 * Generic Unix Domain Socket NDJSON IPC server for IM backend drivers.
 *
 * Security & reliability invariants:
 * - Enforces strict `0600` socket permissions (and `0700` parent dir where permitted).
 * - Authenticates the first frame (`hello`) via constant-time token comparison and protocol version check.
 * - Enforces a strict 256 KiB per-line NDJSON frame ceiling.
 * - Maintains bidirectional `ping`/`pong` liveness with idle timeout eviction.
 * - Supports hot restart of the standalone adapter by cleanly replacing a stale client socket.
 */
export class DriverIpcServer {
  private server: net.Server | null = null;
  private activeClient: net.Socket | null = null;
  private lastClientActivityAt = 0;
  private pingTimer: NodeJS.Timeout | null = null;
  private readonly heartbeatMs: number;
  private readonly disconnectTimeoutMs: number;
  private readonly authTimeoutMs: number;

  constructor(private readonly opts: DriverIpcServerOptions) {
    this.heartbeatMs = opts.heartbeatMs ?? 5000;
    this.disconnectTimeoutMs = Math.max(
      this.heartbeatMs * 3,
      opts.disconnectTimeoutMs ?? 30_000,
    );
    this.authTimeoutMs = opts.authTimeoutMs ?? 5000;
  }

  start(): Promise<void> {
    if (this.server) return Promise.resolve();

    const dir = path.dirname(this.opts.socketPath);
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
    try {
      fs.chmodSync(dir, 0o700);
    } catch {
      // Ignore chmod errors on shared runtime dirs (e.g. /tmp in tests).
    }

    if (fs.existsSync(this.opts.socketPath)) {
      fs.unlinkSync(this.opts.socketPath);
    }

    return new Promise<void>((resolve, reject) => {
      const server = net.createServer((sock) => this.handleConnection(sock));
      this.server = server;

      server.once('error', (err) => {
        this.opts.log?.('error', `[driver-ipc] server error: ${err.message}`);
        reject(err);
      });

      server.listen(this.opts.socketPath, () => {
        try {
          fs.chmodSync(this.opts.socketPath, 0o600);
        } catch (err) {
          this.opts.log?.('error', `[driver-ipc] failed to chmod 0600: ${(err as Error).message}`);
          server.close();
          reject(err);
          return;
        }
        this.opts.log?.('info', `[driver-ipc] listening on ${this.opts.socketPath} (mode 0600)`);
        this.startPingTimer();
        resolve();
      });
    });
  }

  emit(msg: DriverToAdapterMessage): boolean {
    const sock = this.activeClient;
    if (!sock || sock.destroyed) return false;
    return this.writeMsg(sock, msg);
  }

  hasActiveClient(): boolean {
    return this.activeClient !== null && !this.activeClient.destroyed;
  }

  async close(flushTimeoutMs = 500): Promise<void> {
    if (this.pingTimer) {
      clearInterval(this.pingTimer);
      this.pingTimer = null;
    }
    if (this.activeClient) {
      const c = this.activeClient;
      this.activeClient = null;
      if (!c.destroyed) {
        await new Promise<void>((resolve) => {
          let settled = false;
          const done = () => {
            if (settled) return;
            settled = true;
            clearTimeout(timer);
            try {
              if (!c.destroyed) c.destroy();
            } catch {
              // ignore
            }
            resolve();
          };
          const timer = setTimeout(done, flushTimeoutMs);
          timer.unref?.();
          c.once('finish', done);
          c.once('close', done);
          c.once('error', done);
          try {
            c.end();
          } catch {
            done();
          }
        });
      }
    }
    const srv = this.server;
    this.server = null;
    if (srv) {
      await new Promise<void>((resolve) => {
        srv.close(() => resolve());
      });
    }
    try {
      if (fs.existsSync(this.opts.socketPath)) {
        fs.unlinkSync(this.opts.socketPath);
      }
    } catch {
      // ignore
    }
  }

  private writeMsg(sock: net.Socket, msg: DriverToAdapterMessage): boolean {
    if (sock.destroyed) return false;
    try {
      sock.write(encodeNdjsonLine(msg));
      return true;
    } catch {
      return false;
    }
  }

  private startPingTimer(): void {
    if (this.pingTimer) clearInterval(this.pingTimer);
    this.pingTimer = setInterval(() => {
      const sock = this.activeClient;
      if (!sock || sock.destroyed) return;
      const idleMs = Date.now() - this.lastClientActivityAt;
      if (this.lastClientActivityAt > 0 && idleMs > this.disconnectTimeoutMs) {
        this.opts.log?.(
          'warn',
          `[driver-ipc] closing unresponsive adapter client (idle ${idleMs}ms > ${this.disconnectTimeoutMs}ms)`,
        );
        this.activeClient = null;
        try {
          sock.destroy();
        } catch {
          // ignore
        }
        return;
      }
      this.writeMsg(sock, { op: 'ping', ts: Date.now() });
    }, this.heartbeatMs);
    this.pingTimer.unref?.();
  }

  private handleConnection(sock: net.Socket): void {
    const splitter = new NdjsonLineSplitter(IPC_MAX_LINE_BYTES);
    let authed = false;

    const authTimer = setTimeout(() => {
      if (!authed && !sock.destroyed) {
        this.opts.log?.('warn', '[driver-ipc] closing unauthenticated client (handshake timeout)');
        sock.destroy();
      }
    }, this.authTimeoutMs);
    authTimer.unref?.();

    sock.on('data', (chunk: Buffer) => {
      if (this.activeClient === sock) {
        this.lastClientActivityAt = Date.now();
      }
      const { lines, overflowed } = splitter.push(chunk);
      if (overflowed) {
        this.opts.log?.('warn', '[driver-ipc] line exceeded 256 KiB; closing client');
        sock.destroy();
        return;
      }
      for (const line of lines) {
        if (sock.destroyed) return;
        let msg: AdapterToDriverMessage;
        try {
          msg = JSON.parse(line) as AdapterToDriverMessage;
        } catch {
          sock.destroy();
          return;
        }
        if (!msg || typeof msg !== 'object' || typeof msg.op !== 'string') {
          sock.destroy();
          return;
        }

        if (!authed) {
          if (
            msg.op !== 'hello' ||
            msg.v !== IPC_PROTOCOL_VERSION ||
            typeof msg.token !== 'string' ||
            !constantTimeTokenMatch(msg.token, this.opts.token)
          ) {
            this.opts.log?.('warn', '[driver-ipc] rejected client hello (invalid token or version)');
            sock.destroy();
            return;
          }
          clearTimeout(authTimer);
          authed = true;

          // Replace any lingering previous adapter cleanly (supports hot restart of adapter).
          if (this.activeClient && this.activeClient !== sock) {
            try {
              this.activeClient.destroy();
            } catch {
              // ignore
            }
          }
          this.activeClient = sock;
          this.lastClientActivityAt = Date.now();
          this.writeMsg(sock, this.opts.getHelloSnapshot());
          continue;
        }

        if (msg.op === 'ping') {
          this.writeMsg(sock, { op: 'pong', ts: msg.ts });
          continue;
        }
        if (msg.op === 'pong') {
          continue;
        }
        if (msg.op === 'hello') {
          continue;
        }

        void this.opts
          .onRequest(msg)
          .then((resp) => {
            if (!sock.destroyed && this.activeClient === sock) {
              this.writeMsg(sock, resp);
            }
          })
          .catch((err) => {
            if (!sock.destroyed && this.activeClient === sock) {
              const req = msg as AdapterToDriverRequest;
              const fallback: DriverResponse =
                req.op === 'send_msg'
                  ? {
                      op: 'response',
                      reqId: req.reqId,
                      action: 'send_msg',
                      ok: false,
                      status: 'unknown',
                      detail: (err as Error).message,
                    }
                  : {
                      op: 'response',
                      reqId: req.reqId,
                      action: req.op,
                      ok: false,
                      errCode: 200,
                      detail: (err as Error).message,
                    };
              this.writeMsg(sock, fallback);
            }
          });
      }
    });

    sock.on('error', () => {
      clearTimeout(authTimer);
      if (this.activeClient === sock) {
        this.activeClient = null;
      }
    });

    sock.on('close', () => {
      clearTimeout(authTimer);
      if (this.activeClient === sock) {
        this.activeClient = null;
      }
    });
  }
}

export interface AttachedDriverServer {
  readonly server: DriverIpcServer;
  start(): Promise<void>;
  close(flushTimeoutMs?: number): Promise<void>;
}

/**
 * Convenience helper that binds any `ImBackendDriver` implementation to a `DriverIpcServer`.
 */
export function attachImBackendDriver(
  driver: ImBackendDriver,
  opts: Omit<DriverIpcServerOptions, 'getHelloSnapshot' | 'onRequest'>,
): AttachedDriverServer {
  const server = new DriverIpcServer({
    ...opts,
    getHelloSnapshot: () => driver.getHelloSnapshot(),
    onRequest: (req) => driver.handleRequest(req),
  });
  let unsubscribe: (() => void) | null = null;

  return {
    server,
    async start(): Promise<void> {
      unsubscribe = driver.onEvent((event) => {
        server.emit(event);
      });
      await driver.start();
      await server.start();
    },
    async close(flushTimeoutMs = 500): Promise<void> {
      await driver.stop();
      if (unsubscribe) {
        unsubscribe();
        unsubscribe = null;
      }
      await server.close(flushTimeoutMs);
    },
  };
}
