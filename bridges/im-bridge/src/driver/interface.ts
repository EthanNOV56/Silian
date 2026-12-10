import type {
  AdapterToDriverRequest,
  DriverEvent,
  DriverResponse,
  IpcHelloAck,
} from '../shared/ipc-protocol.js';

export interface DriverSessionInfo {
  sessionId: string;
  selfId: string;
  selfUid: string;
  nick: string;
  loggedInAtMs: number;
}

export type DriverEventListener = (event: DriverEvent) => void;

/**
 * Pluggable backend driver contract for `@silian/im-bridge`.
 *
 * Implement this interface to connect any compliant IM SDK, official bot API,
 * or local mock backend to the UDS NDJSON IPC server without modifying the
 * OneBot v11 adapter layer.
 */
export interface ImBackendDriver {
  /** Human-readable driver identifier (for logging and diagnostics). */
  readonly name: string;

  /** Start the underlying IM connection or local runtime. */
  start(): Promise<void>;

  /** Gracefully stop the driver and release any held resources. */
  stop(): Promise<void>;

  /** Return the current login/session snapshot sent in IPC `hello_ack`. */
  getHelloSnapshot(): IpcHelloAck;

  /** Handle an authenticated IPC action request from `AdapterBridge`. */
  handleRequest(req: AdapterToDriverRequest): Promise<DriverResponse>;

  /** Subscribe to asynchronous driver lifecycle and IM events. Returns an unsubscribe handle. */
  onEvent(listener: DriverEventListener): () => void;
}
