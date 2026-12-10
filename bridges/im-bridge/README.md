# `@silian/im-bridge`

Pluggable **Unix Domain Socket (NDJSON IPC) ↔ OneBot v11 Reverse WebSocket** bridge framework for [Silian](../../README.md).

`@silian/im-bridge` decouples IM platform drivers from the OneBot v11 WebSocket adapter so any compliant IM SDK, official bot API gateway, or local in-memory mock driver can connect cleanly to Silian Core with strict fate-sharing, bounded buffers, and deterministic message ID mapping.

---

## Architecture

```text
+-----------------------------------+       +----------------------------------------+       +-------------------+
|      Pluggable Backend Driver     |       |          Standalone Adapter            |       |    Silian Core    |
|    (implements ImBackendDriver)   |       |            (AdapterBridge)             |       |  (OneBot v11 WS)  |
|                                   |       |                                        |       |                   |
|  MockImDriver / Official Bot SDK  |       |  IpcClient  <->  FSM & Identity Cache  |       |  silian serve     |
|                |                  |  UDS  |                       |                |  WS   |                   |
|         DriverIpcServer           |<=====>|                 OneBot Codec           |<=====>|  Reverse WS Hub   |
|    (0600 socket, NDJSON v1,       |NDJSON |  (segments, shortId, protobuf,         |OneBot |  (X-Self-ID,      |
|     constant-time Bearer auth)    |       |   bounded queue, media staging)        |  v11  |   Bearer token)   |
+-----------------------------------+       +----------------------------------------+       +-------------------+
```

### Key Engineering Components

| Module | Path | Responsibility |
| --- | --- | --- |
| Pluggable Driver Interface | `src/driver/interface.ts` | Clean `ImBackendDriver` contract for plugging in any compliant IM backend. |
| UDS NDJSON IPC Server | `src/driver/ipc-server.ts` | `0600` Unix socket server, constant-time token verification, 256 KiB frame ceiling, `ping`/`pong` liveness, graceful shutdown flush. |
| Local Mock Driver | `src/driver/mock-driver.ts` & `src/driver/index.ts` | Zero-dependency in-memory driver + interactive CLI (`dist/mock-driver.mjs`) for offline development and integration testing. |
| IPC Protocol & Framer | `src/shared/ipc-protocol.ts` | Versioned NDJSON v1 schema and incremental `NdjsonLineSplitter`. |
| OneBot v11 Codec | `src/shared/onebot-codec.ts` | Strict OneBot v11 array-segment mapping, action parsing, and conservative delivery classification (`confirmed` / `not_executed` / `unknown`). |
| Short Message ID Mapper | `src/shared/short-id.ts` | Deterministic 31-bit non-negative `message_id` generator and canonical positive integer ID validators. |
| Zero-Dep Protobuf Codec | `src/shared/protobuf.ts` | Hand-written wire encoder/decoder for binary group membership change system messages. |
| Standalone Adapter | `src/adapter/` | `AdapterBridge` FSM (`Disconnected` → `IpcConnectedWaitingLogin` → `WsConnecting` → `Ready`), fate-sharing teardown, bounded WS queue, strict config validator, and safe outbound image staging. |

---

## Quickstart (Local Mock Driver)

No external IM account is required to run the full end-to-end bridge locally.

### 1. Install & Build

```bash
pnpm install
pnpm run typecheck
pnpm run build
pnpm run test:unit
```

`pnpm run build` produces two standalone ESM bundles in `dist/`:
- `dist/mock-driver.mjs` (zero third-party npm dependencies; `node:*` built-ins only)
- `dist/adapter.mjs` (bundles `ws` for zero-`node_modules` deployment)

### 2. Start the Mock Driver

```bash
export IM_BRIDGE_IPC_TOKEN="dev-ipc-secret"
node dist/mock-driver.mjs \
  --socket /tmp/silian-im-bridge/bridge.sock \
  --self-id 9000 \
  --nick SilianMockBot \
  --group-id 2001 \
  --echo
```

When run in an interactive terminal, the mock driver accepts live commands:
- `pm <userId> <text>` — inject an inbound private message
- `gm <groupId> <userId> <text>` — inject an inbound group message
- `offline` / `online` — simulate driver session drop and recovery (verifying fate-sharing teardown)
- `quit` — flush `session_offline(closing)` and exit cleanly

### 3. Start the Adapter Bridge

Create an adapter configuration file (e.g. `/tmp/silian-im-bridge/adapter.json`):

```json
{
  "ipc": {
    "socketPath": "/tmp/silian-im-bridge/bridge.sock",
    "tokenEnv": "IM_BRIDGE_IPC_TOKEN",
    "heartbeatMs": 5000,
    "disconnectTimeoutMs": 12000,
    "reconnectBaseMs": 300,
    "reconnectMaxMs": 5000,
    "allowedOutboundRoots": ["/tmp/silian-im-bridge/outbound"]
  },
  "onebot": {
    "wsUrl": "ws://127.0.0.1:6199/ws",
    "tokenEnv": "SILIAN_ONEBOT_TOKEN",
    "expectedSelfId": "9000",
    "reconnectBaseMs": 1000,
    "reconnectMaxMs": 30000,
    "heartbeatMs": 30000,
    "actionTimeoutMs": 15000,
    "forwardInputStatus": true,
    "maxQueueSize": 256
  }
}
```

Launch the adapter via `--config` or `IM_BRIDGE_CONFIG`:

```bash
export IM_BRIDGE_IPC_TOKEN="dev-ipc-secret"
export SILIAN_ONEBOT_TOKEN="dev-onebot-secret"
export IM_BRIDGE_CONFIG="/tmp/silian-im-bridge/adapter.json"
node dist/adapter.mjs
```

---

## Protocol Reference

### UDS NDJSON IPC Protocol (`v: 1`)

All frames are newline-delimited UTF-8 JSON objects (`\n`) capped at **256 KiB** per line.

1. **Authentication Handshake**:
   - Client sends `{ "op": "hello", "v": 1, "token": "<secret>" }` immediately on connect.
   - Server validates `v === 1` and checks `token` with `crypto.timingSafeEqual`. Invalid or timed-out connections are closed with zero response bytes.
   - Server replies with `{ "op": "hello_ack", "loggedIn": false }` or `{ "op": "hello_ack", "loggedIn": true, "sessionId": "...", "selfId": "...", "selfUid": "...", "nick": "..." }`.
2. **Keepalive**:
   - Bidirectional `{ "op": "ping", "ts": <ms> }` / `{ "op": "pong", "ts": <ms> }` with configurable idle disconnect watchdogs on both sides.
3. **Driver → Adapter Events**:
   - `session_ready` / `session_offline` (`kicked` | `self_offline` | `closing`)
   - `im_msg` (`chatType`: `1` = private, `2` = group; ordered elements: `text`, `at`, `reply`, `image`, `card`, `unsupported`)
   - `im_recall`, `im_sys_msg` (base64 binary protobuf payload), `im_group_member_delta`, `im_input_status`
4. **Adapter → Driver Actions (`reqId` / `sessionId` scoped)**:
   - `get_login_info`, `get_group_list`, `get_group_member_list`
   - `send_msg` (returns `status`: `confirmed` with `msgId`, `not_executed`, or `unknown`)
   - `delete_msg`, `fetch_media`, `resolve_uid`, `resolve_user_id`
   - `set_group_ban`, `set_group_whole_ban`, `set_group_kick`, `set_group_card`

### OneBot v11 Mapping & Fate-Sharing Semantics

- **Identity integrity**: `AdapterBridge` always sends the live `selfId` reported by the driver in `X-Self-ID`. If `onebot.expectedSelfId` is configured and differs, the adapter refuses to open the WebSocket instead of spoofing identity.
- **Fate-sharing**: Any IPC disconnect, `session_offline` event, or `sessionId` rotation immediately abandons in-flight sends, clears per-session ID/message caches and outbound WS queues, and closes the OneBot WebSocket so Silian Core records connection gaps accurately.
- **Delivery safety**: Ambiguous send outcomes (IPC timeout or unexpected error after dispatch) strictly map to OneBot `retcode: 200` (`unknown`) so Silian Core never double-sends ambiguous deliveries.

### Implementing a Custom Driver

```ts
import { attachImBackendDriver, type ImBackendDriver } from './src/index.js';

class MyOfficialBotDriver implements ImBackendDriver {
  readonly name = 'my-official-bot';
  // Implement start(), stop(), getHelloSnapshot(), handleRequest(), and onEvent()
}
```

---

## Compliance & Scope Disclaimer

`@silian/im-bridge` is strictly a **standard protocol bridge framework** (UDS NDJSON IPC ↔ OneBot v11 Reverse WebSocket). It contains **no** proprietary client injection, native module hooking, private protocol reverse-engineering, or third-party session/credential extraction. Integrations built on `ImBackendDriver` must use official, authorized APIs or local test mocks in compliance with the target platform's terms of service.

---

## License

Licensed under the [GNU Affero General Public License v3.0 (AGPL-3.0-only)](../../LICENSE).
