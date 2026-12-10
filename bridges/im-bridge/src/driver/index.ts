import path from 'node:path';
import readline from 'node:readline';
import { attachImBackendDriver } from './ipc-server.js';
import { MockImDriver } from './mock-driver.js';

interface CliOptions {
  socketPath: string;
  token: string;
  selfId: string;
  nick: string;
  groupId: string;
  echo: boolean;
  interactive: boolean;
}

function parseCliOptions(argv: string[], env: NodeJS.ProcessEnv): CliOptions {
  let socketPath = env.IM_BRIDGE_IPC_SOCKET ?? '';
  let tokenEnv = 'IM_BRIDGE_IPC_TOKEN';
  let selfId = env.IM_BRIDGE_MOCK_SELF_ID ?? '9000';
  let nick = env.IM_BRIDGE_MOCK_NICK ?? 'SilianMockBot';
  let groupId = env.IM_BRIDGE_MOCK_GROUP_ID ?? '2001';
  let echo = env.IM_BRIDGE_MOCK_ECHO === '1' || env.IM_BRIDGE_MOCK_ECHO === 'true';
  let interactive = Boolean(process.stdin.isTTY);

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = argv[i + 1];
    if (arg === '--socket' && next) {
      socketPath = next;
      i += 1;
    } else if (arg?.startsWith('--socket=')) {
      socketPath = arg.slice('--socket='.length);
    } else if (arg === '--token-env' && next) {
      tokenEnv = next;
      i += 1;
    } else if (arg?.startsWith('--token-env=')) {
      tokenEnv = arg.slice('--token-env='.length);
    } else if (arg === '--self-id' && next) {
      selfId = next;
      i += 1;
    } else if (arg?.startsWith('--self-id=')) {
      selfId = arg.slice('--self-id='.length);
    } else if (arg === '--nick' && next) {
      nick = next;
      i += 1;
    } else if (arg?.startsWith('--nick=')) {
      nick = arg.slice('--nick='.length);
    } else if (arg === '--group-id' && next) {
      groupId = next;
      i += 1;
    } else if (arg?.startsWith('--group-id=')) {
      groupId = arg.slice('--group-id='.length);
    } else if (arg === '--echo') {
      echo = true;
    } else if (arg === '--interactive') {
      interactive = true;
    } else if (arg === '--no-interactive') {
      interactive = false;
    }
  }

  const token = (env[tokenEnv] ?? '').trim();
  if (!socketPath.trim()) {
    throw new Error('missing IPC socket path (--socket or IM_BRIDGE_IPC_SOCKET)');
  }
  if (!token) {
    throw new Error(`missing or empty IPC token in environment variable ${tokenEnv}`);
  }

  return {
    socketPath: socketPath.trim(),
    token,
    selfId: selfId.trim(),
    nick: nick.trim(),
    groupId: groupId.trim(),
    echo,
    interactive,
  };
}

function formatLog(level: 'info' | 'warn' | 'error', msg: string): void {
  const ts = new Date().toISOString();
  const line = `${ts} [${level.toUpperCase()}] ${msg}`;
  if (level === 'error') {
    console.error(line);
  } else {
    console.log(line);
  }
}

async function main(): Promise<void> {
  let opts: CliOptions;
  try {
    opts = parseCliOptions(process.argv.slice(2), process.env);
  } catch (err) {
    console.error(`[im-bridge-mock-driver] invalid configuration: ${(err as Error).message}`);
    process.exit(2);
  }

  const driver = new MockImDriver({
    selfId: opts.selfId,
    nick: opts.nick,
    outboundStagingDir: path.join(path.dirname(opts.socketPath), 'outbound-staging'),
    autoEcho: opts.echo,
    groups: [
      {
        summary: {
          groupCode: opts.groupId,
          groupName: 'Local Mock Group',
          memberCount: 2,
          maxMember: 200,
        },
        members: [
          { userId: '1001', uid: 'u_1001', nick: 'Alice', card: '', role: 'member' },
          { userId: opts.selfId, uid: `u_${opts.selfId}`, nick: opts.nick, card: '', role: 'member' },
        ],
      },
    ],
    log: formatLog,
  });

  const attached = attachImBackendDriver(driver, {
    socketPath: opts.socketPath,
    token: opts.token,
    log: formatLog,
  });

  let rl: readline.Interface | null = null;
  let stopping = false;
  const shutdown = (signal: string) => {
    if (stopping) return;
    stopping = true;
    formatLog('info', `received ${signal}; shutting down mock driver`);
    rl?.close();
    void attached.close().finally(() => {
      process.exit(0);
    });
  };

  process.on('SIGTERM', () => shutdown('SIGTERM'));
  process.on('SIGINT', () => shutdown('SIGINT'));

  await attached.start();
  formatLog(
    'info',
    `[im-bridge-mock-driver] ready (selfId=${opts.selfId}, groupId=${opts.groupId}, socket=${opts.socketPath})`,
  );

  if (opts.interactive) {
    formatLog(
      'info',
      'interactive commands: pm <userId> <text> | gm <groupId> <userId> <text> | offline | online | quit',
    );
    rl = readline.createInterface({ input: process.stdin, output: process.stdout });
    rl.on('line', (raw) => {
      const line = raw.trim();
      if (!line) return;
      const parts = line.split(/\s+/);
      const cmd = parts[0];
      try {
        if (cmd === 'pm' && parts.length >= 3) {
          const userId = parts[1] ?? '1001';
          const text = parts.slice(2).join(' ');
          const msgId = driver.simulateInboundPrivateMessage({ senderId: userId, text });
          formatLog('info', `injected private message ${msgId} from ${userId}`);
        } else if (cmd === 'gm' && parts.length >= 4) {
          const groupCode = parts[1] ?? opts.groupId;
          const userId = parts[2] ?? '1001';
          const text = parts.slice(3).join(' ');
          const msgId = driver.simulateInboundGroupMessage({ groupCode, senderId: userId, text });
          formatLog('info', `injected group message ${msgId} in ${groupCode} from ${userId}`);
        } else if (cmd === 'offline') {
          driver.logout('self_offline', 'manual_offline');
        } else if (cmd === 'online') {
          driver.login();
        } else if (cmd === 'quit' || cmd === 'exit') {
          shutdown('interactive_quit');
        } else {
          formatLog('warn', 'unknown command; use: pm <userId> <text> | gm <groupId> <userId> <text> | offline | online | quit');
        }
      } catch (err) {
        formatLog('error', `command failed: ${(err as Error).message}`);
      }
    });
  }
}

void main();
