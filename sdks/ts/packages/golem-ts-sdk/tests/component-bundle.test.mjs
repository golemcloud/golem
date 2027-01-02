import { afterEach, describe, expect, it, vi } from 'vitest';
import { rollup } from 'rollup';
import nodeResolve from '@rollup/plugin-node-resolve';
import commonjs from '@rollup/plugin-commonjs';
import ts from 'typescript';
import path from 'node:path';
import fs from 'node:fs';
import { tmpdir } from 'node:os';
import { createRequire, SourceMap } from 'node:module';
import { z } from 'zod';
import { compileSchema } from '../src/schema/adapter';
import { typedSchemaValueToWit, schemaValueFromWit } from '../src/internal/schema-model';
import { createToolClientRuntime } from '../src/bridge/tool';
import { ToolType } from '../src/toolReflection';
import '../src/schema/zod';
import { componentPlugin, discoverCapabilities } from '../scripts/component.mjs';
import { hostInvocationMetadata } from './invocationMetadataTestSupport';
import {
  bundleSourcePath,
  writeBundleFixture,
} from '../../../../javascript/js-bundle-fixtures.mjs';

const nativeRequire = createRequire(import.meta.url);
const COUNTER_AGENT_ID = '00000007-0000-8000-8000-000000000021';
const fixtures = path.resolve('tests/components');
const richToolContract = JSON.parse(
  fs.readFileSync(path.resolve('../../../../test-data/gol-40/rich-tool-conformance-v1.json')),
);
const expected = {
  empty: { agents: false, tools: false, middleware: false, schemas: false },
  'tool-only': { agents: false, tools: true, middleware: false, schemas: false },
  'agent-only': { agents: true, tools: false, middleware: false, schemas: false },
  'exported-agent': { agents: true, tools: false, middleware: false, schemas: false },
  'agent-tool': { agents: true, tools: true, middleware: false, schemas: false },
  'agent-reflection': { agents: true, tools: false, middleware: false, schemas: false },
  'durable-json': { agents: true, tools: false, middleware: false, schemas: false },
  'symbolic-schema-apis': { agents: false, tools: false, middleware: false, schemas: true },
  'middleware-only': { agents: false, tools: false, middleware: true, schemas: false },
  mixed: { agents: true, tools: true, middleware: true, schemas: false },
};

function configuration(main) {
  return {
    fileNames: [main],
    options: {
      module: ts.ModuleKind.ESNext,
      moduleResolution: ts.ModuleResolutionKind.Bundler,
      target: ts.ScriptTarget.ES2022,
      skipLibCheck: true,
    },
  };
}

async function build(name, pluginOptions = {}, format = 'cjs', outputOptions = {}) {
  const main = path.join(fixtures, `${name}.ts`);
  const config = configuration(main);
  if (expected[name]) expect(discoverCapabilities(config)).toEqual(expected[name]);
  let unminified;
  const bundle = await rollup({
    input: 'virtual:agent-main',
    external: (id) => /^(golem:|wasi:|node:|wasm-rquickjs:)/.test(id),
    onwarn(warning, warn) {
      if (warning.code === 'CIRCULAR_DEPENDENCY') return;
      if (
        warning.code === 'INVALID_ANNOTATION' &&
        warning.id?.replaceAll('\\', '/').includes('/node_modules/')
      )
        return;
      warn(warning);
    },
    plugins: [
      {
        name: 'inspect-dce',
        renderChunk(code) {
          unminified = code;
        },
      },
      componentPlugin(config, main, pluginOptions),
      nodeResolve({ extensions: ['.ts', '.mjs', '.js'] }),
      commonjs(),
      {
        name: 'fixture-typescript',
        transform(_code, id) {
          if (!id.endsWith('.ts')) return;
          // Like @rollup/plugin-typescript, emit from its TypeScript program
          // rather than preserving an earlier plugin's transformed source.
          const { outputText, sourceMapText } = ts.transpileModule(fs.readFileSync(id, 'utf8'), {
            compilerOptions: { ...config.options, sourceMap: true },
            fileName: id,
          });
          return {
            code: outputText.replace(/\n\/\/# sourceMappingURL=.*\s*$/, '\n'),
            map: { ...JSON.parse(sourceMapText), sources: [id] },
          };
        },
      },
    ],
  });
  try {
    const { output } = await bundle.generate({
      format,
      inlineDynamicImports: true,
      ...outputOptions,
    });
    return { ...output[0], unminified };
  } finally {
    await bundle.close();
  }
}

it('builds JS guest bundle fixtures', async () => {
  const chunk = await build('js-guest-smoke', {}, 'es', {
    file: path.resolve(process.env.GOLEM_JS_GUEST_BUNDLE_DIR ?? fixtures, 'ts/smoke/smoke.mjs'),
    sourcemap: true,
    sourcemapPathTransform: bundleSourcePath,
  });
  expect(chunk.code).toContain('JsGuestSmoke');
  expect(chunk.map).not.toBeNull();
  writeBundleFixture('ts', 'smoke', {
    'smoke.mjs': chunk.code,
    'smoke.mjs.map': chunk.map.toString() + '\n',
  });
}, 30000);

it.each(['config-read', 'throw', 'package'])(
  'builds JS guest bundle fixtures for a failed %s',
  async (failure) => {
    // `golem build` resolves the sources of the map relative to the bundle.
    const file = path.resolve(
      process.env.GOLEM_JS_GUEST_BUNDLE_DIR ?? fixtures,
      `ts/${failure}/main.js`,
    );
    const chunk = await build(`preinit-failure/src/${failure}`, {}, 'es', {
      file,
      sourcemap: 'hidden',
    });
    writeBundleFixture('ts', failure, {
      'main.js': chunk.code,
      'main.js.map': chunk.map.toString(),
    });
  },
  30000,
);

describe('source maps', () => {
  /** The source file, line and column (from 1) of the only occurrence of `text` in the bundle. */
  function sourcePosition(chunk, text) {
    const offset = chunk.code.indexOf(text);
    expect(offset).toBeGreaterThanOrEqual(0);
    expect(chunk.code.indexOf(text, offset + 1)).toBe(-1);
    const before = chunk.code.slice(0, offset).split('\n');
    const entry = new SourceMap(JSON.parse(chunk.map.toString())).findEntry(
      before.length - 1,
      before.at(-1).length,
    );
    return {
      file: path.basename(entry.originalSource),
      line: entry.originalLine + 1,
      column: entry.originalColumn + 1,
    };
  }

  it.each([
    [
      'preinit-failure/src/throw',
      {},
      '"retries are missing"',
      'limits.ts',
      "'retries are missing'",
    ],
    ['preinit-failure/src/config-read', {}, '["verbose"]', 'settings.ts', "['verbose']"],
    [
      'node-http-auto-modules',
      {
        nodeHttpRouters: {
          3000: { name: 'AutoWeb', mount: '/auto' },
          3001: { name: 'Dependency', mount: '/dependency' },
        },
      },
      '__golemAutoCallback',
      'node-http-auto.ts',
      '__golemAutoCallback',
    ],
  ])(
    'maps the minified %s to its sources without changing it',
    async (name, options, minified, file, original) => {
      const mapped = await build(name, options, 'es', { sourcemap: 'hidden' });
      const source = fs
        .readFileSync(path.join(fixtures, path.dirname(name), file), 'utf8')
        .split('\n');
      const line = source.findIndex((text) => text.includes(original));
      expect(sourcePosition(mapped, minified)).toEqual({
        file,
        line: line + 1,
        column: source[line].indexOf(original) + 1,
      });

      const unmapped = await build(name, options, 'es', { sourcemap: false });
      expect(unmapped.map).toBeNull();
      expect(mapped.code).toBe(unmapped.code);
      expect(mapped.code).not.toContain('sourceMappingURL');
    },
    60000,
  );
});

it('keeps JS guest fixture outputs isolated by SDK and application', () => {
  const directory = fs.mkdtempSync(path.join(tmpdir(), 'golem-js-bundles-'));
  vi.stubEnv('GOLEM_JS_GUEST_BUNDLE_DIR', directory);
  try {
    writeBundleFixture('ts', 'smoke', { 'smoke.mjs': 'old', 'obsolete.map': '{}' });
    writeBundleFixture('ts', 'other', { 'other.mjs': 'other application' });
    writeBundleFixture('effect', 'smoke', { 'smoke.mjs': 'other SDK' });
    writeBundleFixture('ts', 'smoke', { 'smoke.mjs': 'new' });
    expect(fs.readFileSync(path.join(directory, 'ts/smoke/smoke.mjs'), 'utf8')).toBe('new');
    expect(fs.existsSync(path.join(directory, 'ts/smoke/obsolete.map'))).toBe(false);
    expect(fs.readFileSync(path.join(directory, 'ts/other/other.mjs'), 'utf8')).toBe(
      'other application',
    );
    expect(fs.readFileSync(path.join(directory, 'effect/smoke/smoke.mjs'), 'utf8')).toBe(
      'other SDK',
    );
  } finally {
    vi.unstubAllEnvs();
    fs.rmSync(directory, { recursive: true, force: true });
  }
});

const unit = { valueNodes: [{ tag: 'record-value', val: [] }], root: 0 };
function wireValue(schema, value) {
  const codec = compileSchema(schema);
  return typedSchemaValueToWit({ graph: codec.graph, value: codec.toValue(value) });
}
function instantiate(code, overrides = {}, format = 'cjs') {
  if (format === 'es')
    code = ts.transpileModule(code, {
      compilerOptions: {
        target: ts.ScriptTarget.ES2022,
        module: ts.ModuleKind.CommonJS,
        esModuleInterop: true,
      },
    }).outputText;
  const module = { exports: {} };
  const host = {
    DatabaseSync: class {},
    getEnvironment: () => [
      ['GOLEM_AGENT_ID', COUNTER_AGENT_ID],
      ['GOLEM_AGENT_TYPE', 'Counter'],
    ],
    caller: () => ({ original: { tag: 'anonymous' }, immediate: { tag: 'anonymous' }, tokens: [] }),
    invocationId: () => undefined,
    cancelRequested: () => {
      const future = new Promise(() => undefined);
      return Object.assign(future, { weak: () => future });
    },
    parseUuid: (uuid) => {
      const hex = uuid.replace(/-/g, '');
      return { highBits: BigInt(`0x${hex.slice(0, 16)}`), lowBits: BigInt(`0x${hex.slice(16)}`) };
    },
    withSignal: (_signal, fn) => fn(),
    uuidToString: ({ highBits, lowBits }) => {
      const hex = [highBits, lowBits]
        .map((bits) => BigInt.asUintN(64, bits).toString(16).padStart(16, '0'))
        .join('');
      return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
    },
    ...overrides,
  };
  new Function('require', 'module', 'exports', code)(
    (id) =>
      ['node:http', 'node:events', 'node:stream', 'node:buffer'].includes(id)
        ? nativeRequire(id)
        : host,
    module,
    module.exports,
  );
  return module.exports.default ?? module.exports;
}

describe('Node HTTP automatic registration', () => {
  const mapping = {
    3000: { name: 'AutoWeb', mount: '/auto', auth: true, cors: ['https://example.test'] },
  };
  afterEach(() => {
    for (const key of Object.keys(globalThis))
      if (key.startsWith('__golemAuto')) delete globalThis[key];
  });

  it('discovers a listen-only component and reports logical registration, not a socket', async () => {
    const main = path.join(fixtures, 'node-http-auto.ts');
    expect(discoverCapabilities(configuration(main)).agents).toBe(false);
    const output = await build('node-http-auto', { nodeHttpRouters: mapping }, 'es');
    const exports = await instantiate(output.code, {}, 'es');
    const [agent] = exports.guest.discoverAgentTypes();
    expect(agent.typeName).toBe('AutoWeb');
    expect(agent.httpMount.pathPrefix).toEqual([
      { tag: 'segment', val: { tag: 'literal', val: 'auto' } },
    ]);
    expect(agent.httpMount.authDetails.required).toBe(true);
    expect(agent.httpMount.corsOptions.allowedPatterns).toEqual(['https://example.test']);
    expect(globalThis.__golemAutoServer.listening).toBe(true);
    expect(globalThis.__golemAutoServer.address()).toBeNull();
    expect(globalThis.__golemAutoEvents).toBe(1);
    expect(globalThis.__golemAutoCallback).toBe(true);
    expect(() => globalThis.__golemAutoServer.close()).toThrow(/deployment/);
    expect(() => globalThis.__golemAutoCreateServer().listen(3000)).toThrow(/initialization/);
  }, 30000);

  it('brackets static/CJS dependency initialization and a controllable top-level await', async () => {
    let release;
    globalThis.__golemAutoWait = new Promise((resolve) => {
      release = resolve;
    });
    const output = await build(
      'node-http-auto-modules',
      {
        nodeHttpRouters: {
          ...mapping,
          3001: { name: 'Dependency', mount: '/dependency' },
        },
      },
      'es',
    );
    let settled = false;
    const initialized = instantiate(output.code, {}, 'es').finally(() => {
      settled = true;
    });
    await new Promise((resolve) => setImmediate(resolve));
    expect(globalThis.__golemAutoEvaluated).toBe(true);
    expect(settled).toBe(false);
    expect(globalThis.__golemAutoServer.listening).toBe(false);
    release();
    const exports = await initialized;
    expect(
      exports.guest
        .discoverAgentTypes()
        .map((agent) => agent.typeName)
        .sort(),
    ).toEqual(['AutoWeb', 'Dependency']);
    expect(() => globalThis.__golemAutoCreateServer().listen(3001)).toThrow(/initialization/);
  }, 30000);

  it.each(['sync', 'async'])(
    'closes registration and preserves a %s application failure',
    async (kind) => {
      globalThis.__golemAutoFail = kind;
      globalThis.__golemAutoError = new Error('application initialization failed');
      const output = await build('node-http-auto', { nodeHttpRouters: mapping }, 'es');
      await expect(instantiate(output.code, {}, 'es')).rejects.toBe(globalThis.__golemAutoError);
      expect(() => globalThis.__golemAutoCreateServer().listen(3000)).toThrow(/initialization/);
    },
    30000,
  );

  it('rejects invalid and unused configuration before any application side effect', async () => {
    for (const table of [
      null,
      [],
      { '03000': mapping[3000] },
      { 65536: mapping[3000] },
      { 3000: { name: '2Invalid', mount: '/' } },
      { 3000: { name: 'Unused', mount: 'relative' } },
      { 3000: { name: 'Unused', mount: '/', auth: 'false' } },
      { 3000: { name: 'Unused', mount: '/', cors: [1] } },
      { 3000: { name: 'Unused', mount: '/', unexpected: true } },
      { ...mapping, 3001: mapping[3000] },
    ]) {
      const output = await build('node-http-auto', { nodeHttpRouters: table }, 'es');
      await expect(instantiate(output.code, {}, 'es')).rejects.toBeInstanceOf(Error);
      expect(globalThis.__golemAutoEvaluated).toBeUndefined();
    }
  }, 120000);

  it('rejects duplicate/mixed registration, missing mappings and unsupported overloads', async () => {
    const output = await build('node-http-auto-registrations', { nodeHttpRouters: mapping }, 'es');
    for (const action of [
      ({ createServer }) => {
        const server = createServer();
        server.listen(3000);
        server.listen(3000);
      },
      ({ createServer }) => {
        createServer().listen(3000);
        createServer().listen(3000);
      },
      ({ createServer, nodeHttpHandler }) => {
        const server = createServer();
        nodeHttpHandler(server);
        server.listen(3000);
      },
      ({ createServer, nodeHttpHandler }) => {
        const server = createServer().listen(3000);
        nodeHttpHandler(server);
      },
      ({ createServer, nodeHttpHandler, defineHttpRouter }) => {
        defineHttpRouter('AutoWeb')
          .mount('/explicit')
          .implementRaw(nodeHttpHandler(createServer()));
        createServer().listen(3000);
      },
      ({ createServer }) => createServer().listen(3001),
      ...[
        [],
        [0],
        [65536],
        [1.5],
        ['3000'],
        [{ port: 3000 }],
        [3000, 'localhost'],
        [3000, () => {}, 1],
      ].map(
        (args) =>
          ({ createServer }) =>
            createServer().listen(...args),
      ),
    ]) {
      globalThis.__golemAutoAction = action;
      await expect(instantiate(output.code, {}, 'es')).rejects.toBeInstanceOf(Error);
    }
    globalThis.__golemAutoAction = ({ createServer, nodeHttpHandler, defineHttpRouter }) => {
      const server = createServer().listen(3000);
      defineHttpRouter('AutoWeb').mount('/explicit').implementRaw(nodeHttpHandler(createServer()));
      expect(server.listening).toBe(true);
    };
    const conflicted = await instantiate(output.code, {}, 'es');
    expect(() => conflicted.guest.discoverAgentTypes()).toThrow();
    globalThis.__golemAutoAction = ({ createServer, nodeHttpHandler, defineHttpRouter }) => {
      const explicit = createServer();
      const handler = nodeHttpHandler(explicit);
      expect(() => nodeHttpHandler(explicit)).not.toThrow();
      defineHttpRouter('Explicit').mount('/explicit').implementRaw(handler);
      createServer().listen(3000);
    };
    const both = await instantiate(output.code, {}, 'es');
    expect(
      both.guest
        .discoverAgentTypes()
        .map((agent) => agent.typeName)
        .sort(),
    ).toEqual(['AutoWeb', 'Explicit']);
  }, 30000);
});

describe('component exports', () => {
  it('shares the HTTP facade across import forms and preserves outgoing HTTP', async () => {
    const output = await build('node-http-imports');
    await instantiate(output.code);
    const imports = globalThis.__golemNodeHttpImports;
    delete globalThis.__golemNodeHttpImports;
    const native = nativeRequire('node:http');
    expect(nativeRequire('http')).toBe(native);
    expect(imports.createServer).not.toBe(native.createServer);
    for (const module of [
      imports.http,
      imports.nodeHttp,
      imports.bundled.http,
      imports.bundled.nodeHttp,
    ]) {
      expect(module.createServer).toBe(imports.createServer);
      for (const name of ['request', 'get', 'IncomingMessage', 'Agent'])
        expect(module[name]).toBe(native[name]);
    }
    for (const name of ['request', 'get', 'IncomingMessage', 'Agent'])
      expect(imports[name]).toBe(native[name]);
    const server = native.createServer((_request, response) => response.end('outgoing preserved'));
    try {
      await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
      const body = await new Promise((resolve, reject) => {
        imports
          .get(`http://127.0.0.1:${server.address().port}/`, (response) => {
            expect(response).toBeInstanceOf(imports.IncomingMessage);
            const chunks = [];
            response.on('data', (chunk) => chunks.push(chunk));
            response.on('end', () => resolve(Buffer.concat(chunks).toString()));
            response.on('error', reject);
          })
          .on('error', reject);
      });
      expect(body).toBe('outgoing preserved');
    } finally {
      await new Promise((resolve, reject) =>
        server.close((error) => (error ? reject(error) : resolve())),
      );
    }
  }, 30000);

  it('discovers and serves the exact router-only node:http example', async () => {
    const main = path.join(fixtures, 'node-http.ts');
    expect(discoverCapabilities(configuration(main))).toEqual({
      agents: true,
      tools: false,
      middleware: false,
      schemas: false,
    });
    const output = await build('node-http');
    const exports = await instantiate(output.code);
    expect(exports.guest.discoverAgentTypes().map((agent) => agent.typeName)).toEqual(['Web']);
    const handler = globalThis.__golemNodeHttpHandler;
    delete globalThis.__golemNodeHttpHandler;
    const { AgentStream } = await import('../src/schema/agentStream');
    const response = await handler(
      {
        method: 'GET',
        scheme: 'https',
        authority: 'example.test',
        path: '/',
        query: undefined,
        headers: [],
        body: AgentStream.from([]),
      },
      { config: {} },
    );
    expect(response.status).toBe(200);
    expect(
      response.headers.map(({ name, value }) => [name, Buffer.from(value).toString()]),
    ).toEqual([['content-type', 'text/plain']]);
    const chunks = [];
    for await (const chunk of response.body) chunks.push(Buffer.from(chunk));
    expect(Buffer.concat(chunks).toString()).toBe('Hello from Golem');
  }, 30000);

  it('retains schema adapters for symbolic durable and storage forSchema APIs', async () => {
    const output = await build('symbolic-schema-apis');
    await instantiate(output.code);
    try {
      expect(globalThis.__golemRegisteredSchemaVendors().sort()).toEqual([
        'arktype',
        'effect',
        'valibot',
        'zod',
      ]);
    } finally {
      delete globalThis.__golemRegisteredSchemaVendors;
    }
  }, 30000);

  it('retains the schema adapter used by runtime Durable Stream codecs', async () => {
    const output = await build('durable-json');
    const retained = Object.entries(output.modules)
      .filter(([, info]) => info.renderedLength > 0)
      .map(([id]) => id);
    expect(retained.some((id) => id.includes('/schema/zod.'))).toBe(true);
  }, 30000);

  it('executes runtime tool clients with validation and resource cleanup', async () => {
    const output = await build('runtime-tool-client');

    await instantiate(output.code);
    const client = globalThis.__golemRuntimeToolClient;
    const affineDrops = globalThis.__golemRuntimeToolClientAffineDrops;
    delete globalThis.__golemRuntimeToolClient;
    delete globalThis.__golemRuntimeToolClientAffineDrops;
    expect(await client.asymmetric({ input: { count: 7, labels: [null, 'right'] } })).toEqual({
      label: 'left',
      values: [2, 9],
    });
    await expect(client.asymmetric({ input: { count: 1, labels: [] } })).rejects.toMatchObject({
      name: 'ToolCallError',
    });
    await expect(client.affine({})).rejects.toMatchObject({ name: 'ToolCallError' });
    expect(affineDrops()).toBe(1);
    await expect(client.fail({})).rejects.toMatchObject({
      cause: { tag: 'tool', error: { name: 'broken', payload: { code: 41 } } },
    });
  }, 30000);

  it('keeps generated rich-tool clients equivalent to the definition-owned proxy', async () => {
    const output = await build('gol-40-rich-tool');
    const exports = await instantiate(output.code);
    const conformance = globalThis.__golemGol40TypeScriptConformance;
    delete globalThis.__golemGol40TypeScriptConformance;
    const request = {
      region: 'us-east-1',
      trace: true,
      profile: 'release',
      request: {
        source: 'src/main.wasm',
        labels: new Map([
          ['team', 'runtime'],
          ['tier', 'gold'],
        ]),
      },
      inputs: ['src/a.wasm', 'src/b.wat'],
      format: 'json',
      tag: ['release', 'signed'],
      define: new Map([
        ['opt', 3n],
        ['workers', 2n],
      ]),
      color: 'never',
      checksum: true,
      verbose: 2,
      stdin: new ReadableStream({
        start(controller) {
          controller.enqueue(Uint8Array.of(0, 97, 115, 109));
          controller.close();
        },
      }),
    };

    const generated = await conformance.generated.render(request).collect();
    const proxy = await conformance.definitionOwned.render(request).collect();
    expect(generated).toEqual(proxy);
    expect(generated).toEqual({
      result: {
        status: 'fulfilled',
        value: {
          artifactId: 18446744073709551614n,
          digest: 'deadbeef',
          labels: new Map([
            ['tier', 'gold'],
            ['team', 'runtime'],
          ]),
          warnings: ['unsigned metadata'],
        },
      },
      stdout: {
        status: 'fulfilled',
        value: new TextEncoder().encode('compiled 2 inputs\n'),
      },
      stderr: {
        status: 'fulfilled',
        value: Uint8Array.of(0, 1, 2),
      },
    });
    expect(
      conformance.observations.map(({ path, stdout, stderr }) => ({ path, stdout, stderr })),
    ).toEqual([
      { path: ['render'], stdout: true, stderr: true },
      { path: ['render'], stdout: true, stderr: true },
    ]);
    expect(conformance.observations[0].input).toEqual(conformance.observations[1].input);

    const status = {
      region: 'eu-west-1',
      trace: false,
      profile: 'release',
      artifactId: 9223372036854775809n,
    };
    await expect(conformance.generated.render.status(status)).resolves.toBe('ready');
    await expect(conformance.definitionOwned.render.status(status)).resolves.toBe('ready');
    expect(conformance.observations.slice(-2).map(({ path }) => path)).toEqual([
      ['render', 'status'],
      ['render', 'status'],
    ]);

    conformance.failNext();
    await expect(conformance.generated.render(request).result).rejects.toMatchObject({
      cause: {
        tag: 'tool',
        error: {
          name: 'invalid-request',
          payload: {
            field: 'request.source',
            reason: 'unsupported module',
            retryable: false,
          },
        },
      },
    });
    conformance.failNext();
    await expect(conformance.definitionOwned.render(request).result).rejects.toMatchObject({
      cause: {
        tag: 'tool',
        error: {
          name: 'invalid-request',
          payload: {
            field: 'request.source',
            reason: 'unsupported module',
            retryable: false,
          },
        },
      },
    });
    const [metadata] = exports.tool.discoverTools();
    const expectedMetadata = richToolContract.tool;
    const expectedRender = expectedMetadata.commands.subcommands[0];
    const expectedStatus = expectedRender.subcommands[0];
    expect(metadata).toMatchObject({
      version: expectedMetadata.version,
      requiresFilesystem: expectedMetadata.requiresFilesystem,
    });
    expect(
      metadata.commands.nodes.map(({ name, aliases, doc, subcommands }) => ({
        name,
        aliases,
        doc,
        subcommands,
      })),
    ).toEqual([
      {
        name: expectedMetadata.commands.name,
        aliases: expectedMetadata.commands.aliases,
        doc: expectedMetadata.commands.doc,
        subcommands: [1],
      },
      {
        name: expectedRender.name,
        aliases: expectedRender.aliases,
        doc: expectedRender.doc,
        subcommands: [2],
      },
      {
        name: expectedStatus.name,
        aliases: expectedStatus.aliases,
        doc: expectedStatus.doc,
        subcommands: [],
      },
    ]);
    const root = metadata.commands.nodes[0];
    const render = metadata.commands.nodes[1];
    const statusNode = metadata.commands.nodes[2];
    expect(
      root.globals.options.map(({ long, short, aliases, valueName, required, envVar, doc }) => ({
        long,
        short,
        aliases,
        valueName,
        required,
        envVar,
        doc,
      })),
    ).toEqual(
      expectedMetadata.commands.globals.options.map(
        ({ shape: _shape, default: _default, ...option }) => option,
      ),
    );
    expect(
      root.globals.flags.map(({ long, short, aliases, envVar, doc, shape }) => ({
        long,
        short,
        aliases,
        envVar: envVar ?? null,
        doc,
        shape: {
          kind: shape.tag,
          default: shape.val.default_,
          negatable: shape.val.negatable,
        },
      })),
    ).toEqual(expectedMetadata.commands.globals.flags);
    expect(render.globals.options[0]).toMatchObject({
      long: expectedRender.globals.options[0].long,
      short: expectedRender.globals.options[0].short,
      aliases: expectedRender.globals.options[0].aliases,
      valueName: expectedRender.globals.options[0].valueName,
      required: expectedRender.globals.options[0].required,
      doc: expectedRender.globals.options[0].doc,
    });
    expect(
      render.body.positionals.fixed.map(({ name, valueName, required, acceptsStdio, doc }) => ({
        name,
        valueName,
        required,
        acceptsStdio,
        doc,
      })),
    ).toEqual(
      expectedRender.body.positionals.fixed.map(
        ({ type: _type, default: _default, ...rest }) => rest,
      ),
    );
    expect(render.body.positionals.tail).toMatchObject({
      name: expectedRender.body.positionals.tail.name,
      valueName: expectedRender.body.positionals.tail.valueName,
      min: expectedRender.body.positionals.tail.min,
      max: expectedRender.body.positionals.tail.max,
      separator: expectedRender.body.positionals.tail.separator,
      verbatim: expectedRender.body.positionals.tail.verbatim,
      acceptsStdio: expectedRender.body.positionals.tail.acceptsStdio,
      doc: expectedRender.body.positionals.tail.doc,
    });
    expect(
      render.body.options.map(
        ({ long, short, aliases, valueName, required, envVar, doc, shape }) => ({
          long,
          short: short ?? null,
          aliases,
          valueName,
          required,
          envVar: envVar ?? null,
          doc,
          shape: shape.tag,
        }),
      ),
    ).toEqual(
      expectedRender.body.options.map(({ shape, default: _default, ...option }) => ({
        ...option,
        shape: shape.kind,
      })),
    );
    expect(
      render.body.flags.map(({ long, short, aliases, envVar, doc, shape }) => ({
        long,
        short: short ?? null,
        aliases,
        envVar: envVar ?? null,
        doc,
        shape: shape.tag,
      })),
    ).toEqual(
      expectedRender.body.flags.map(({ shape, ...flag }) => ({ ...flag, shape: shape.kind })),
    );
    expect(render.body.constraints.map(({ tag }) => tag)).toEqual(
      expectedRender.body.constraints.map(({ kind }) => kind),
    );
    expect(render.body.stdin).toEqual(expectedRender.body.stdin);
    expect(render.body.stdout).toEqual(expectedRender.body.stdout);
    expect(render.body.stderr).toEqual(expectedRender.body.stderr);
    expect(render.body.result).toMatchObject({
      doc: expectedRender.body.result.doc,
      formatters: expectedRender.body.result.formatters,
      defaultFormatter: expectedRender.body.result.defaultFormatter,
    });
    expect(
      render.body.errors.map(({ name, kind, exitCode, doc }) => ({
        name,
        kind,
        exitCode,
        doc,
      })),
    ).toEqual(expectedRender.body.errors.map(({ payload: _payload, ...error }) => error));
    for (const [actual, expected] of [
      [render, expectedRender],
      [statusNode, expectedStatus],
    ]) {
      const { cacheTtlNanos, ...annotations } = expected.body.annotations;
      expect(actual.body.annotations).toEqual({
        ...annotations,
        cacheTtlNanos: cacheTtlNanos === null ? undefined : BigInt(cacheTtlNanos),
      });
    }

    const schemaTag = (index) => metadata.schema.typeNodes[index].body.tag;
    expect(schemaTag(render.body.positionals.fixed[0].type)).toBe('record-type');
    expect(metadata.schema.typeNodes[render.body.positionals.tail.itemType].body).toEqual({
      tag: 'path-type',
      val: {
        direction: 'input',
        kind: 'file',
        allowedMimeTypes: undefined,
        allowedExtensions: ['wasm', 'wat'],
      },
    });
    expect(schemaTag(render.body.result.type)).toBe('record-type');
    const resultFields = metadata.schema.typeNodes[render.body.result.type].body.val;
    const digest = resultFields.find(({ name }) => name === 'digest');
    expect(metadata.schema.typeNodes[digest.body].body).toEqual({
      tag: 'text-type',
      val: expectedMetadata.schemaDefinitions.ArtifactReport.fields.find(
        ({ name }) => name === 'digest',
      ).type.restrictions,
    });
    expect(statusNode.body.positionals.fixed[0].name).toBe('artifact-id');
    expect(schemaTag(statusNode.body.positionals.fixed[0].type)).toBe('u64-type');
    expect(metadata.schema.typeNodes[statusNode.body.result.type].body).toEqual({
      tag: 'enum-type',
      val: expectedStatus.body.result.type.cases,
    });

    const reflected = new ToolType(
      {
        lookupName: 'artifact',
        definition: metadata,
        implementedBy: { uuid: { highBits: 0n, lowBits: 1n } },
      },
      createToolClientRuntime('artifact', conformance.transport),
    );
    await expect(
      reflected.client.command(['build', 'show']).invokeJson({
        region: 'eu-west-1',
        trace: false,
        profile: 'release',
        'artifact-id': '9223372036854775809',
      }),
    ).resolves.toBe('ready');
    conformance.failNext();
    await expect(
      reflected.client.command(['render']).startJson(
        {
          region: 'us-east-1',
          trace: true,
          profile: 'release',
          request: {
            source: 'src/main.wasm',
            labels: [
              ['team', 'runtime'],
              ['tier', 'gold'],
            ],
          },
          inputs: ['src/a.wasm', 'src/b.wat'],
          format: 'text',
          tag: ['release', 'signed'],
          define: [],
          color: 'never',
          checksum: true,
          verbose: 2,
        },
        request.stdin,
      ).result,
    ).rejects.toMatchObject({ cause: { tag: 'tool', error: { name: 'invalid-request' } } });
  }, 30000);

  it('shares a runtime agent definition between dispatch and clients, including config and typed streams', async () => {
    const output = await build('runtime-agent');
    const calls = [];
    let closes = 0;
    let configReads = 0;
    let secretDrops = 0;
    let title;
    const runtime = await instantiate(output.code, {
      caller: () => ({
        original: { tag: 'anonymous' },
        immediate: { tag: 'anonymous' },
        tokens: [],
      }),
      getConfigValue(path, graph) {
        expect(graph.typeNodes.length).toBeGreaterThan(0);
        if (path.join('.') === 'group')
          return title === undefined
            ? { valueNodes: [{ tag: 'option-value', val: undefined }], root: 0 }
            : {
                valueNodes: [
                  { tag: 'string-value', val: title },
                  { tag: 'record-value', val: [0] },
                  { tag: 'option-value', val: 1 },
                ],
                root: 2,
              };
        expect(path).toEqual(['key']);
        configReads++;
        return {
          valueNodes: [
            {
              tag: 'secret-value',
              val: {
                [Symbol.dispose]() {
                  secretDrops++;
                },
              },
            },
          ],
          root: 0,
        };
      },
      reveal: () => ({
        valueNodes: [{ tag: 'string-value', val: `value${configReads}` }],
        root: 0,
      }),
      WasmRpc: class {
        static upsert(agentTypeName, input) {
          calls.push({ upsert: agentTypeName, input });
          return new this();
        }
        async invokeAndAwait(method, input) {
          calls.push({ method, input });
          return {
            metadata: hostInvocationMetadata(COUNTER_AGENT_ID),
            result: { valueNodes: [{ tag: 'u32-value', val: 41 }], root: 0 },
          };
        }
      },
      SchemaValueStream: {
        wrap: async (iterable, outcome) => ({ iterable, outcome }),
        unwrap: async (wrapped) => [
          wrapped.iterable,
          wrapped.outcome ?? Promise.resolve({ tag: 'ok', val: undefined }),
        ],
      },
    });
    expect(runtime.guest.discoverAgentTypes()).toHaveLength(1);
    await runtime.guest.initialize('Counter', structuredClone(unit));
    const principalRefResult = await runtime.guest.invoke('principalRef', {
      root: 3,
      valueNodes: [
        { tag: 'string-value', val: 'https://login.example' },
        { tag: 'string-value', val: 'u-1' },
        { tag: 'record-value', val: [0, 1] },
        { tag: 'record-value', val: [2] },
      ],
    });
    expect(schemaValueFromWit(principalRefResult)).toEqual({
      tag: 'record',
      fields: [
        { tag: 'string', value: 'https://login.example' },
        { tag: 'string', value: 'u-1' },
      ],
    });
    expect(configReads).toBe(0);
    expect(await runtime.guest.invoke('configured', structuredClone(unit))).toEqual({
      valueNodes: [{ tag: 'string-value', val: 'absent:value1' }],
      root: 0,
    });
    title = 'present';
    expect(await runtime.guest.invoke('configured', structuredClone(unit))).toEqual({
      valueNodes: [{ tag: 'string-value', val: 'present:value2' }],
      root: 0,
    });
    expect(secretDrops).toBe(2);
    expect(
      await runtime.guest.invoke('unitResult', {
        valueNodes: [
          { tag: 'record-value', val: [] },
          { tag: 'result-value', val: { tag: 'ok-value', val: 0 } },
          { tag: 'record-value', val: [1] },
        ],
        root: 2,
      }),
    ).toEqual({
      valueNodes: [
        { tag: 'record-value', val: [] },
        { tag: 'result-value', val: { tag: 'ok-value', val: 0 } },
      ],
      root: 1,
    });
    const remote = await runtime.guest.invoke('remote', {
      valueNodes: [
        { tag: 'u32-value', val: 17 },
        { tag: 'record-value', val: [0] },
      ],
      root: 1,
    });
    expect(remote).toEqual({ valueNodes: [{ tag: 'u32-value', val: 41 }], root: 0 });
    expect(calls).toEqual([
      { upsert: 'Counter', input: expect.objectContaining({ valueNodes: expect.any(Array) }) },
      {
        method: 'scalar',
        input: {
          valueNodes: [
            { tag: 'u32-value', val: 17 },
            { tag: 'record-value', val: [0] },
          ],
          root: 1,
        },
      },
    ]);
    const item = {
      valueNodes: [
        { tag: 'u32-value', val: 13 },
        { tag: 'option-value', val: undefined },
        { tag: 'string-value', val: 'first' },
        { tag: 'option-value', val: 2 },
        { tag: 'list-value', val: [1, 3] },
        { tag: 'record-value', val: [0, 4] },
      ],
      root: 5,
    };
    const endpoint = () => ({
      iterable: {
        [Symbol.asyncIterator]() {
          let read = false;
          return {
            next: async () =>
              read
                ? { done: true }
                : ((read = true), { done: false, value: structuredClone(item) }),
            return: async () => {
              closes++;
              return { done: true };
            },
          };
        },
      },
    });
    const input = (suffix) => ({
      valueNodes: [
        { tag: 'stream-value', val: endpoint() },
        suffix,
        { tag: 'record-value', val: [0, 1] },
      ],
      root: 2,
    });
    const streamed = await runtime.guest.invoke(
      'stream',
      input({ tag: 'string-value', val: 'last' }),
    );
    const iterator = streamed.valueNodes[streamed.root].val.iterable[Symbol.asyncIterator]();
    expect(schemaValueFromWit((await iterator.next()).value)).toMatchObject({
      tag: 'record',
      fields: [
        { tag: 'u32', value: 16 },
        {
          tag: 'list',
          elements: [
            { tag: 'option', value: undefined },
            { tag: 'option', value: { value: 'first' } },
            { tag: 'option', value: { value: 'last' } },
          ],
        },
      ],
    });
    await iterator.return();
    expect(closes).toBe(1);
    await expect(runtime.guest.invoke('stream', unit)).rejects.toMatchObject({
      tag: 'invalid-input',
    });
    expect(closes).toBe(1);
  }, 30000);

  it('evaluates runtime tool metadata for nested variants, recursive records and resources', async () => {
    const output = await build('runtime-tools');
    const runtime = await instantiate(output.code);
    expect(runtime.tool.discoverTools()).toHaveLength(1);
    const graph = { typeNodes: [], defs: [], root: 999 };
    const inputGraphs = globalThis.__golemRuntimeToolInputs;
    delete globalThis.__golemRuntimeToolInputs;
    const invoke = (path, value) =>
      runtime.tool.invoke(
        'runtime',
        path,
        { graph: inputGraphs[path[0]] ?? graph, value },
        undefined,
        undefined,
        undefined,
      );
    const choice = {
      valueNodes: [
        { tag: 'option-value', val: undefined },
        { tag: 'string-value', val: 'asymmetric' },
        { tag: 'option-value', val: 1 },
        { tag: 'list-value', val: [0, 2] },
        { tag: 'record-value', val: [3] },
      ],
      root: 4,
    };
    const result = await invoke(['n'], choice);
    expect(schemaValueFromWit(result.result.value)).toMatchObject({
      tag: 'variant',
      caseIndex: 1,
      payload: {
        tag: 'record',
        fields: [
          {
            tag: 'list',
            elements: [
              { tag: 'option', value: undefined },
              { tag: 'option', value: { tag: 'string', value: 'asymmetric' } },
            ],
          },
        ],
      },
    });
    const wrongTag = structuredClone(choice);
    wrongTag.valueNodes[1] = { tag: 'bool-value', val: true };
    await expect(invoke(['nested'], wrongTag)).rejects.toMatchObject({ tag: 'invalid-input' });
    const alias = structuredClone(choice);
    alias.valueNodes[3].val = [0, 0];
    await expect(invoke(['nested'], alias)).rejects.toMatchObject({ tag: 'invalid-input' });
    await expect(
      invoke(['n', 'fail'], {
        valueNodes: [
          { tag: 'u32-value', val: 17 },
          { tag: 'record-value', val: [0] },
        ],
        root: 1,
      }),
    ).rejects.toMatchObject({
      tag: 'custom-error',
      val: {
        name: 'broken',
        payload: {
          value: {
            valueNodes: [
              { tag: 'u32-value', val: 22 },
              { tag: 'record-value', val: [0] },
            ],
            root: 1,
          },
        },
      },
    });
    const tree = {
      valueNodes: [
        { tag: 'string-value', val: 'leaf' },
        { tag: 'list-value', val: [] },
        { tag: 'record-value', val: [0, 1] },
        { tag: 'string-value', val: 'root' },
        { tag: 'list-value', val: [2] },
        { tag: 'record-value', val: [3, 4] },
        { tag: 'record-value', val: [5] },
      ],
      root: 6,
    };
    expect(schemaValueFromWit((await invoke(['tree'], tree)).result.value)).toMatchObject({
      tag: 'record',
      fields: [
        { value: 'root' },
        {
          tag: 'list',
          elements: [{ tag: 'record', fields: [{ value: 'leaf' }, { tag: 'list', elements: [] }] }],
        },
      ],
    });
    const concrete = await invoke(['concrete'], {
      valueNodes: [
        { tag: 'u16-value', val: 7 },
        { tag: 'u16-value', val: 8 },
        { tag: 'list-value', val: [0, 1] },
        { tag: 'record-value', val: [2] },
      ],
      root: 3,
    });
    expect(concrete.result.value).toEqual({
      valueNodes: [
        {
          tag: 'binary-value',
          val: { bytes: new Uint8Array([7, 2]), mimeType: 'application/test' },
        },
        { tag: 'variant-value', val: { case_: 0, payload: 0 } },
      ],
      root: 1,
    });
    await expect(invoke(['restricted-binary'], unit)).rejects.toMatchObject({
      tag: 'invalid-result',
    });
    expect((await invoke(['valibot'], unit)).result.value).toEqual({
      valueNodes: [
        { tag: 'string-value', val: 'four' },
        { tag: 'record-value', val: [0] },
        { tag: 'variant-value', val: { case_: 1, payload: 1 } },
      ],
      root: 2,
    });
    let drops = 0;
    const raw = {
      [Symbol.dispose]() {
        drops++;
      },
    };
    const resourceInput = (count) => ({
      valueNodes: [
        { tag: 'secret-value', val: raw },
        { tag: 'u32-value', val: count },
        { tag: 'record-value', val: [0, 1] },
        { tag: 'record-value', val: [2] },
      ],
      root: 3,
    });
    const valid = resourceInput(23);
    expect((await invoke(['secret'], valid)).result.value.valueNodes[0].val).toBe(raw);
    expect(valid.valueNodes[0].val).toBeUndefined();
    expect(drops).toBe(0);
  }, 30000);

  it('resolves application initialization before exposing synchronous WIT exports', async () => {
    const bundle = await rollup({
      input: path.resolve('dist/wrapper.mjs'),
      plugins: [
        {
          name: 'injected-user',
          resolveId(id) {
            if (id === 'user') return '\0user';
          },
          load(id) {
            if (id === '\0user')
              return `import * as exports from ${JSON.stringify(path.resolve('dist/runtime/emptyGuest.mjs'))}; export default Promise.resolve(exports);`;
          },
        },
      ],
    });
    try {
      const { output } = await bundle.generate({ format: 'es', inlineDynamicImports: true });
      const wrapper = await import(
        `data:text/javascript;base64,${Buffer.from(output[0].code).toString('base64')}`
      );
      expect(wrapper.golemAgent200Guest).toBe(wrapper.guest);
      expect(wrapper.golemTool010Guest).toBe(wrapper.tool);
      expect(wrapper.golemTool010ToolMiddlewareGuest).toBe(wrapper.toolMiddlewareGuest);
      expect(wrapper.guest.discoverAgentTypes()).toEqual([]);
      expect(wrapper.tool.discoverTools()).toEqual([]);
      expect(wrapper.toolMiddlewareGuest.discoverToolMiddlewares()).toEqual([]);
    } finally {
      await bundle.close();
    }
  });

  for (const [name, capabilities] of Object.entries(expected)) {
    it(`${name}: discovers capabilities and preserves mandatory exports`, async () => {
      const output = await build(name);
      const retained = Object.entries(output.modules)
        .filter(([, info]) => info.renderedLength > 0)
        .map(([id]) => id)
        .join('\n');
      if (!capabilities.agents)
        for (const module of [
          'agentTypeRegistry.mjs',
          'agentInitiatorRegistry.mjs',
          'multipart.mjs',
        ])
          expect(retained).not.toContain(module);
      if (name === 'agent-reflection') expect(retained).toContain('schema-model/wit.mjs');
      if (!capabilities.agents) {
        expect(output.unminified).not.toContain('validateLegacySnapshotPrincipal');
        expect(output.unminified).not.toContain('initializedAgent');
      }
      const exports = await instantiate(output.code);
      expect(Object.keys(exports).sort()).toEqual([
        'guest',
        'loadSnapshot',
        'saveSnapshot',
        'tool',
        'toolMiddlewareGuest',
      ]);
      expect(exports.guest.discoverAgentTypes().map((a) => a.typeName)).toEqual(
        capabilities.agents ? ['Counter'] : [],
      );
      expect(exports.tool.discoverTools().map((t) => t.commands.nodes[0].name)).toEqual(
        capabilities.tools ? ['greet'] : [],
      );
      expect(exports.toolMiddlewareGuest.discoverToolMiddlewares().map((m) => m.name)).toEqual(
        capabilities.middleware ? ['greeting-policy'] : [],
      );
      if (!capabilities.agents) {
        await expect(exports.guest.initialize('missing', unit)).rejects.toEqual({
          tag: 'invalid-type',
          val: 'missing',
        });
        await expect(
          exports.loadSnapshot.load(
            { payload: new Uint8Array(), mimeType: 'application/json' },
            unit,
          ),
        ).rejects.toBe('This component does not define agents');
      } else {
        await exports.guest.initialize('Counter', unit);
        const result = await exports.guest.invoke(
          'add',
          wireValue(z.object({ amount: z.number() }), { amount: 11 }).value,
        );
        expect(compileSchema(z.number()).fromValue(schemaValueFromWit(result))).toBe(18);
        const snapshot = await exports.saveSnapshot.save();
        expect(JSON.parse(new TextDecoder().decode(snapshot.payload))).toEqual({
          version: 2,
          state: { count: 18 },
          fileDatabases: {},
        });
        const restored = await instantiate(output.code);
        await restored.loadSnapshot.load(snapshot, unit);
        expect(await restored.saveSnapshot.save()).toEqual(snapshot);
      }
      const input = wireValue(z.object({ name: z.string() }), { name: 'Ada' });
      if (capabilities.tools) {
        const result = await exports.tool.invoke(
          'greet',
          [],
          input,
          undefined,
          undefined,
          undefined,
        );
        expect(compileSchema(z.string()).fromValue(schemaValueFromWit(result.result.value))).toBe(
          'Hello, Ada!',
        );
        const poisonGraphInput = {
          graph: { typeNodes: [], defs: [], root: 99 },
          value: input.value,
        };
        await expect(
          exports.tool.invoke('greet', [], poisonGraphInput, undefined, undefined, undefined),
        ).resolves.toHaveProperty('result.value');
        await expect(
          exports.tool.invoke(
            'greet',
            [],
            { graph: poisonGraphInput.graph, value: unit },
            undefined,
            undefined,
            undefined,
          ),
        ).rejects.toMatchObject({ tag: 'invalid-input' });
      } else {
        await expect(
          exports.tool.invoke('greet', [], input, undefined, undefined, undefined),
        ).rejects.toEqual({ tag: 'invalid-tool-name', val: 'greet' });
        let closed = false;
        const stdin = {
          [Symbol.asyncIterator]() {
            return {
              next: async () => ({ done: true }),
              async return() {
                closed = true;
                throw new Error('Cleanup failure');
              },
            };
          },
        };
        await expect(
          exports.tool.invoke('greet', [], input, stdin, undefined, undefined),
        ).rejects.toEqual({ tag: 'invalid-tool-name', val: 'greet' });
        expect(closed).toBe(true);
      }
      if (capabilities.middleware) {
        const middleware = exports.toolMiddlewareGuest.getToolMiddleware('greeting-policy');
        const result = await exports.toolMiddlewareGuest.invokeToolMiddleware(
          'greeting-policy',
          'greet',
          middleware.scope.val.presented,
          wireValue(z.object({}), {}),
          [],
          input,
          undefined,
          undefined,
          undefined,
          {
            invoke() {
              throw new Error('The short-circuit middleware must not invoke the underlying tool');
            },
          },
        );
        expect(compileSchema(z.string()).fromValue(schemaValueFromWit(result.result.value))).toBe(
          'Welcome, Ada!',
        );
      }
      console.log(`${name}: ${Buffer.byteLength(output.code)} JS bytes`);
    }, 30000);
  }

  it('resolves aliases, namespace and destructured registrations, with conservative computed access', () => {
    const dir = fs.mkdtempSync(path.join(fixtures, '.capabilities-'));
    try {
      for (const [source, expectedCapabilities] of [
        [
          'import { defineAgent as agent } from "@golemcloud/golem-ts-sdk"; agent({name:"A", id:{}, methods:{}});',
          { agents: true, tools: false, middleware: false, schemas: false },
        ],
        [
          'import * as sdk from "@golemcloud/golem-ts-sdk"; sdk.toolDefinition("x")["implement"]({});',
          { agents: false, tools: true, middleware: false, schemas: false },
        ],
        [
          'import { toolDefinition } from "@golemcloud/golem-ts-sdk"; const { implement: register } = toolDefinition("x"); register({});',
          { agents: false, tools: true, middleware: false, schemas: false },
        ],
        [
          'import { toolDefinition } from "@golemcloud/golem-ts-sdk"; const { middleware: register } = toolDefinition("x"); register({});',
          { agents: false, tools: false, middleware: true, schemas: false },
        ],
        [
          'import { universalToolMiddleware as policy } from "@golemcloud/golem-ts-sdk"; policy({});',
          { agents: false, tools: false, middleware: true, schemas: false },
        ],
        [
          'import type { AgentDefinition } from "@golemcloud/golem-ts-sdk"; export type Definition = AgentDefinition;',
          { agents: false, tools: false, middleware: false, schemas: false },
        ],
        [
          'import { durable as once } from "@golemcloud/golem-ts-sdk"; export const run = () => once;',
          { agents: false, tools: false, middleware: false, schemas: true },
        ],
        [
          'import type { Bucket } from "@golemcloud/golem-ts-sdk"; export const view = (bucket: Bucket, schema: any) => bucket.forSchema(schema);',
          { agents: false, tools: false, middleware: false, schemas: true },
        ],
        [
          'const bucket = { forSchema() { return 1; } }; export const view = bucket.forSchema();',
          { agents: false, tools: false, middleware: false, schemas: false },
        ],
        [
          'import { toolDefinition } from "@golemcloud/golem-ts-sdk"; const key = Math.random() ? "implement" : "middleware"; toolDefinition("x")[key]({});',
          { agents: true, tools: true, middleware: true, schemas: true },
        ],
      ]) {
        const main = path.join(dir, 'main.ts');
        fs.writeFileSync(main, source);
        expect(discoverCapabilities(configuration(main)), source).toEqual(expectedCapabilities);
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }, 30000);

  it('is one-shot, rejects watch/cache, and permits multiple outputs', async () => {
    const main = path.join(fixtures, 'empty.ts');
    const create = () => componentPlugin(configuration(main), main);
    await expect(
      rollup({ input: 'virtual:agent-main', cache: {}, plugins: [create()] }),
    ).rejects.toThrow('Rollup cache');
    await expect(
      rollup({ input: 'virtual:agent-main', watch: {}, plugins: [create()] }),
    ).rejects.toThrow('watch mode');
    const plugin = create();
    const bundle = await rollup({
      input: 'virtual:agent-main',
      external: () => true,
      plugins: [plugin],
    });
    await bundle.generate({ format: 'es' });
    await bundle.generate({ format: 'cjs' });
    await bundle.close();
    await expect(
      rollup({ input: 'virtual:agent-main', external: () => true, plugins: [plugin] }),
    ).rejects.toThrow('one-shot');
    const fresh = await rollup({
      input: 'virtual:agent-main',
      external: () => true,
      plugins: [create()],
    });
    await fresh.close();
  }, 30000);
});
