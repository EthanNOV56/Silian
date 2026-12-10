import { build } from 'esbuild';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const rootDir = path.resolve(__dirname, '..');
const distDir = path.join(rootDir, 'dist');

fs.rmSync(distDir, { recursive: true, force: true });
fs.mkdirSync(distDir, { recursive: true });

// 1. Standalone Mock IM Driver process:
//    - ESM single file (`dist/mock-driver.mjs`)
//    - Zero third-party npm runtime dependencies (only Node builtins allowed)
//    - Zero native `.node` addons
const driverResult = await build({
  entryPoints: [path.join(rootDir, 'src/driver/index.ts')],
  outfile: path.join(distDir, 'mock-driver.mjs'),
  bundle: true,
  platform: 'node',
  target: 'node20',
  format: 'esm',
  sourcemap: false,
  metafile: true,
  packages: 'bundle',
  plugins: [
    {
      name: 'driver-zero-npm-deps',
      setup(buildApi) {
        buildApi.onResolve({ filter: /.*/ }, (args) => {
          if (args.kind === 'entry-point') return null;
          if (args.path.startsWith('node:')) {
            return { path: args.path, external: true };
          }
          if (args.path.startsWith('.') || path.isAbsolute(args.path)) {
            return null;
          }
          return {
            errors: [
              {
                text: `Forbidden non-builtin dependency in mock-driver.mjs: "${args.path}" (only node:* builtins allowed)`,
              },
            ],
          };
        });
      },
    },
  ],
});

// 2. Standalone OneBot v11 adapter process:
//    - ESM single file (`dist/adapter.mjs`)
//    - Bundles `ws` directly so runtime deployment mounts zero `node_modules`
const adapterResult = await build({
  entryPoints: [path.join(rootDir, 'src/adapter/index.ts')],
  outfile: path.join(distDir, 'adapter.mjs'),
  bundle: true,
  platform: 'node',
  target: 'node20',
  format: 'esm',
  sourcemap: false,
  metafile: true,
  // `ws` uses CJS `require('events')` etc.; provide createRequire banner for ESM bundle
  banner: {
    js: "import { createRequire as __silianCreateRequire } from 'node:module'; const require = __silianCreateRequire(import.meta.url);",
  },
  // Optional native peer deps of `ws` (`bufferutil`, `utf-8-validate`) must NOT be bundled
  external: ['bufferutil', 'utf-8-validate'],
});

// Post-build audit: ensure dist/ contains strictly adapter.mjs and mock-driver.mjs, zero .node files
const distEntries = fs.readdirSync(distDir).sort();
const expected = ['adapter.mjs', 'mock-driver.mjs'];
if (JSON.stringify(distEntries) !== JSON.stringify(expected)) {
  throw new Error(
    `Unexpected dist contents: ${JSON.stringify(distEntries)} (expected ${JSON.stringify(expected)})`,
  );
}

const driverInputs = Object.keys(driverResult.metafile.inputs);
const badDriverInput = driverInputs.find(
  (p) => p.includes('node_modules') || p.endsWith('.node'),
);
if (badDriverInput) {
  throw new Error(`mock-driver.mjs unexpectedly included forbidden input: ${badDriverInput}`);
}

const adapterInputs = Object.keys(adapterResult.metafile.inputs);
const badAdapterNative = adapterInputs.find((p) => p.endsWith('.node'));
if (badAdapterNative) {
  throw new Error(`adapter.mjs unexpectedly included native binary: ${badAdapterNative}`);
}

const driverBytes = fs.statSync(path.join(distDir, 'mock-driver.mjs')).size;
const adapterBytes = fs.statSync(path.join(distDir, 'adapter.mjs')).size;
console.log(
  `[@silian/im-bridge] built dist/adapter.mjs (${adapterBytes} B) and dist/mock-driver.mjs (${driverBytes} B)`,
);
