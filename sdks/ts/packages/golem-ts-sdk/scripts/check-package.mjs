import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import {
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';
import nodeResolve from '@rollup/plugin-node-resolve';
import { rollup } from 'rollup';
import ts from 'typescript';
import { templateMatrix } from './template-matrix.mjs';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
// Rollup reports resolved paths; on macOS the temporary directory is behind a symlink.
const directory = realpathSync(mkdtempSync(join(tmpdir(), 'golem-ts-package-')));
const npm = (args, cwd = directory) =>
  execFileSync(process.platform === 'win32' ? 'npm.cmd' : 'npm', args, {
    cwd,
    encoding: 'utf8',
    shell: process.platform === 'win32',
    stdio: 'pipe',
  });

try {
  const packed = JSON.parse(npm(['pack', '--json', '--pack-destination', directory], root));
  writeFileSync(join(directory, 'package.json'), '{"private":true,"type":"module"}');
  npm(['install', '--ignore-scripts', join(directory, packed[0].filename)]);
  const installed = join(directory, 'node_modules/@golemcloud/golem-ts-sdk');
  const manifest = JSON.parse(readFileSync(join(installed, 'package.json'), 'utf8'));
  assert.equal(manifest.dependencies['@golemcloud/http-contract'], undefined);
  for (const name of readdirSync(join(installed, 'dist'))) {
    if (!/\.(?:mjs|d\.mts)$/.test(name)) continue;
    assert.ok(
      !readFileSync(join(installed, 'dist', name), 'utf8').includes('@golemcloud/http-contract'),
      name,
    );
  }
  for (const { wasmFile, nameTableFile } of templateMatrix) {
    assert.equal(
      readFileSync(join(installed, 'wasm', wasmFile))
        .subarray(0, 4)
        .toString('hex'),
      '0061736d',
      wasmFile,
    );
    assert.ok(
      JSON.parse(readFileSync(join(installed, 'wasm', nameTableFile), 'utf8')).modules,
      nameTableFile,
    );
  }
  const nodeTypesRange = manifest.peerDependencies['@types/node'];
  assert.equal(nodeTypesRange, manifest.devDependencies['@types/node']);
  assert.match(nodeTypesRange, /^\^\d+\.\d+\.\d+$/);
  const minimumNodeTypes = nodeTypesRange.slice(1);
  npm([
    'install',
    '--ignore-scripts',
    '--no-save',
    `typescript@${manifest.devDependencies.typescript}`,
    `@types/node@${minimumNodeTypes}`,
  ]);
  assert.equal(
    JSON.parse(readFileSync(join(directory, 'node_modules/@types/node/package.json'), 'utf8'))
      .version,
    minimumNodeTypes,
  );
  const publicComponentExports = Object.entries(manifest.exports).filter(
    ([, target]) => target && typeof target === 'object' && typeof target.import === 'string',
  );
  for (const [subpath, target] of publicComponentExports)
    assert.equal(
      typeof target['golem-component'],
      'string',
      `Public runtime export has no component target: ${subpath}`,
    );
  const publicComponentModules = publicComponentExports.map(([subpath]) =>
    subpath === '.' ? manifest.name : `${manifest.name}/${subpath.slice(2)}`,
  );
  const componentInput = join(directory, 'component-public-exports.mjs');
  writeFileSync(
    componentInput,
    `${publicComponentModules
      .map((name, index) => `import * as public${index} from ${JSON.stringify(name)};`)
      .join('\n')}
import { defineHttpRouter } from ${JSON.stringify(manifest.name)};
import { HttpRouterError, compileFileMappings, serializeOpenApi } from ${JSON.stringify(`${manifest.name}/http-router`)};
const mappings = compileFileMappings([{ route: '/a%20b/*', path: '/content/$1' }]);
if (JSON.stringify(mappings) !== JSON.stringify([
  { tag: 'subtree', val: { publicPrefix: ['a b'], filesystemRoot: '/content' } }
])) throw new Error('Packed mapping contract failed');
const document = { openapi: '3.1.0', info: { title: 'Packaged', version: '1' }, paths: {} };
if (JSON.parse(serializeOpenApi(document)).info.title !== 'Packaged')
  throw new Error('Packed OpenAPI contract failed');
const router = defineHttpRouter('PackedIdentity').mount('/packed');
try {
  router.mount('/duplicate');
  throw new Error('Expected defineHttpRouter to reject a second mount');
} catch (error) {
  if (!(error instanceof HttpRouterError)) throw error;
}
export const publicModules = [${publicComponentModules.map((_, index) => `public${index}`).join(',')}];
`,
  );
  const { componentPlugin } = await import(pathToFileURL(join(installed, 'dist/component.mjs')));
  const componentConfiguration = (input) => ({
    fileNames: [input],
    options: {
      allowJs: true,
      module: ts.ModuleKind.ESNext,
      moduleResolution: ts.ModuleResolutionKind.Bundler,
      target: ts.ScriptTarget.ES2022,
      skipLibCheck: true,
    },
  });
  const componentBundle = await rollup({
    input: 'virtual:agent-main',
    external: (id) => /^(golem:|wasi:|node:|wasm-rquickjs:)/.test(id),
    onwarn: (warning, warn) => {
      if (warning.code === 'CIRCULAR_DEPENDENCY') return;
      if (
        warning.code === 'INVALID_ANNOTATION' &&
        warning.id?.replaceAll('\\', '/').includes('/node_modules/')
      )
        return;
      warn(warning);
    },
    plugins: [
      componentPlugin(componentConfiguration(componentInput), componentInput),
      nodeResolve({ extensions: ['.mjs', '.js'] }),
    ],
  });
  try {
    const watched = new Set(componentBundle.watchFiles.map((id) => id.replaceAll('\\', '/')));
    for (const [, target] of publicComponentExports) {
      const expected = join(installed, target['golem-component']).replaceAll('\\', '/');
      assert.ok(
        watched.has(expected),
        `Packed component plugin did not resolve ${target['golem-component']}`,
      );
    }
    const { output } = await componentBundle.generate({
      format: 'cjs',
      inlineDynamicImports: true,
    });
    const chunk = output.find((item) => item.type === 'chunk');
    assert.ok(chunk, 'Packed component plugin omitted its JavaScript chunk');
    const host = new Proxy(function () {}, {
      get: (_, key) => (key === 'DatabaseSync' ? class {} : host),
      apply: () => host,
      construct: () => host,
    });
    const module = { exports: {} };
    const nativeRequire = createRequire(import.meta.url);
    new Function('require', 'module', 'exports', chunk.code)(
      (id) =>
        ['node:http', 'node:events', 'node:stream', 'node:buffer'].includes(id)
          ? nativeRequire(id)
          : host,
      module,
      module.exports,
    );
    await (module.exports.default ?? module.exports);
  } finally {
    await componentBundle.close();
  }
  const privateComponentInput = join(directory, 'component-private-export.mjs');
  writeFileSync(privateComponentInput, `import ${JSON.stringify(`${manifest.name}/component`)};\n`);
  await assert.rejects(
    rollup({
      input: 'virtual:agent-main',
      external: (id) => /^(golem:|wasi:|node:|wasm-rquickjs:)/.test(id),
      plugins: [
        componentPlugin(componentConfiguration(privateComponentInput), privateComponentInput),
        nodeResolve({ extensions: ['.mjs', '.js'] }),
      ],
    }),
    /not available to component builds/,
  );
  writeFileSync(
    join(directory, 'consumer.ts'),
    `
    import { createServer } from 'node:http';
    import { DatabaseSync, SQLTagStore } from 'node:sqlite';
    import { defineHttpRouter, nodeHttpHandler, compileFileMappings, type HttpRequest, type HttpResponse } from '@golemcloud/golem-ts-sdk/http-router';
    const server = createServer((_req, res) => res.end('Hello from Golem'));
    defineHttpRouter('Web').mount('/').implementRaw(nodeHttpHandler(server));
    const store = new SQLTagStore(new DatabaseSync(':memory:'));
    const size: number = store.size;
    // @ts-expect-error SQLTagStore.size is a numeric getter, not a method.
    store.size();
    const response: HttpResponse<Uint8Array> = { status: 200, headers: [], body: new Uint8Array() };
    const request: HttpRequest<Uint8Array> = {
      method: 'GET', scheme: 'http', authority: 'example.test', path: '/', query: '', headers: [], body: response.body
    };
    compileFileMappings([{ route: request.path, path: '/index.html' }]);
  `,
  );
  execFileSync(
    process.execPath,
    [
      join(directory, 'node_modules/typescript/bin/tsc'),
      '--noEmit',
      '--strict',
      '--module',
      'NodeNext',
      '--moduleResolution',
      'NodeNext',
      '--target',
      'ES2022',
      'consumer.ts',
    ],
    { cwd: directory, stdio: 'inherit' },
  );
  writeFileSync(
    join(directory, 'root-consumer.ts'),
    `
    import type { HttpRequest } from '@golemcloud/golem-ts-sdk';
    import type { HttpRequest as PublicRequest } from '@golemcloud/golem-ts-sdk/http-router';
    const request: HttpRequest<Uint8Array> = {
      method: 'GET', scheme: 'http', authority: 'example.test', path: '/', query: '', headers: [], body: new Uint8Array()
    };
    const publicRequest: PublicRequest<Uint8Array> = request;
    // @ts-expect-error Canonical queries are strings, not numbers.
    const query: HttpRequest<Uint8Array>['query'] = 123;
  `,
  );
  // Match generated applications: runtime entries include oplog declarations with
  // unrelated type-only re-export errors, so consumers use skipLibCheck.
  execFileSync(
    process.execPath,
    [
      join(directory, 'node_modules/typescript/bin/tsc'),
      '--noEmit',
      '--strict',
      '--skipLibCheck',
      '--module',
      'NodeNext',
      '--moduleResolution',
      'NodeNext',
      '--target',
      'ES2022',
      'root-consumer.ts',
    ],
    { cwd: directory, stdio: 'inherit' },
  );
  console.log(
    'Packed TypeScript SDK: component HTTP imports, declarations, embedded WASM, and bundled private contract passed',
  );
} finally {
  rmSync(directory, { recursive: true, force: true });
}
