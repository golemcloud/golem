import { execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const variant = process.argv[2];
if (variant !== 'ts' && variant !== 'effect') {
  throw new Error('Usage: node build.mjs <ts|effect>');
}
const sdk = join(here, '../../sdks', variant === 'ts' ? 'ts/packages/golem-ts-sdk' : 'effect');
const require = createRequire(join(sdk, 'package.json'));
const manifest = require('./package.json');
const sdkPackage = manifest.name;
const { rollup } = require('rollup');
const { nodeResolve } = require('@rollup/plugin-node-resolve');
const ts = require('typescript');
const input = join(here, `${variant}.ts`);
const entry = join(here, `${variant}.js`);
const dependencies =
  variant === 'ts' ? { zod: 'zod/index.d.cts' } : { effect: 'effect/dist/index.d.ts' };

const outputJs = join(here, 'dist', `${variant}.mjs`);
const program = ts.createProgram([input], {
  target: ts.ScriptTarget.ES2022,
  module: ts.ModuleKind.ESNext,
  moduleResolution: ts.ModuleResolutionKind.Bundler,
  strict: true,
  skipLibCheck: true,
  paths: {
    [sdkPackage]: [join(sdk, variant === 'ts' ? 'dist/index.d.mts' : 'dist/effect-golem.d.ts')],
    ...Object.fromEntries(
      Object.entries(dependencies).map(([name, file]) => [name, [join(sdk, 'node_modules', file)]]),
    ),
  },
});
const javascript = new Map();
const emitted = program.emit(undefined, (file, text) => javascript.set(file, text));
const diagnostics = [...ts.getPreEmitDiagnostics(program), ...emitted.diagnostics];
if (diagnostics.length > 0) {
  throw new Error(
    ts.formatDiagnosticsWithColorAndContext(diagnostics, {
      getCanonicalFileName: (name) => name,
      getCurrentDirectory: () => here,
      getNewLine: () => '\n',
    }),
  );
}

const bundle = await rollup({
  input: entry,
  external: (id) =>
    /^(golem|wasi|wasm-rquickjs|node):/.test(id) ||
    (variant === 'effect' && ['effect', 'effect/http', 'effect/http-api'].includes(id)),
  plugins: [
    {
      name: 'fixture-source',
      load: (id) => javascript.get(id) ?? null,
      resolveId(id, importer) {
        const source = resolve(importer ? dirname(importer) : here, id);
        if (javascript.has(source)) return source;
        if (importer !== entry) return null;
        if (id === sdkPackage) {
          return join(sdk, manifest.exports['.']['golem-component']);
        }
        if (variant === 'ts' && id === 'zod') {
          return this.resolve(id, join(sdk, 'package.json'), { skipSelf: true });
        }
        return null;
      },
    },
    // Use the SDK's shared Effect runtime instead of bundling a second copy.
    ...(variant === 'effect'
      ? [
          (
            await import(pathToFileURL(join(sdk, 'build/shared-effect.mjs')).href)
          ).sharedEffectRuntime(join(sdk, 'package.json')),
        ]
      : []),
    nodeResolve(),
  ],
  onwarn(warning, warn) {
    if (warning.code === 'UNRESOLVED_IMPORT') throw new Error(warning.message);
    if (warning.code === 'CIRCULAR_DEPENDENCY') return;
    if (warning.code === 'INVALID_ANNOTATION' && warning.id?.includes('/node_modules/')) return;
    warn(warning);
  },
});
try {
  await bundle.write({ file: outputJs, format: 'es', inlineDynamicImports: true });
} finally {
  await bundle.close();
}

execFileSync(
  'wasm-rquickjs',
  [
    'inject-js',
    '--input',
    join(sdk, 'wasm/oplog_processor_guest.wasm'),
    '--output',
    join(here, '..', `oplog_processor_${variant}.wasm`),
    '--js',
    outputJs,
  ],
  { stdio: 'inherit' },
);
