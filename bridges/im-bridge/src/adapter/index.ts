import { AdapterBridge } from './bridge.js';
import { DEFAULT_CONFIG_ENV_VAR, loadAdapterConfigFile } from './config.js';

function parseConfigPath(argv: string[], env: NodeJS.ProcessEnv): string {
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = argv[i + 1];
    if (arg === '--config' && next) {
      return next;
    }
    if (arg?.startsWith('--config=')) {
      return arg.slice('--config='.length);
    }
  }
  return env[DEFAULT_CONFIG_ENV_VAR] ?? '';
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

function main(): void {
  const configPath = parseConfigPath(process.argv.slice(2), process.env);
  let config;
  try {
    config = loadAdapterConfigFile(configPath, process.env);
  } catch (err) {
    console.error(`[im-bridge-adapter] invalid configuration: ${(err as Error).message}`);
    process.exit(2);
  }

  const bridge = new AdapterBridge(config, {
    log: formatLog,
  });

  let stopping = false;
  const shutdown = (signal: string) => {
    if (stopping) return;
    stopping = true;
    formatLog('info', `received ${signal}; shutting down adapter`);
    bridge.stop();
    // Give close frame a brief flush window before exiting.
    setTimeout(() => process.exit(0), 50).unref();
  };

  process.on('SIGTERM', () => shutdown('SIGTERM'));
  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('unhandledRejection', (reason: unknown) => {
    const detail = reason instanceof Error ? reason.message : String(reason);
    formatLog('error', `unhandledRejection: ${detail}`);
  });
  process.on('uncaughtException', (err: Error) => {
    formatLog('error', `uncaughtException: ${err.message}`);
    shutdown('uncaughtException');
  });

  bridge.start();
}

main();
