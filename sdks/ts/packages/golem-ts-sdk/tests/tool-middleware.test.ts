// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import type { InvocationResult, Tool, ToolError, TypedSchemaValue } from 'golem:tool/common@0.1.0';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { SchemaValueStream } from 'golem:core/types@2.0.0';
import { z } from 'zod/v4';
import { compileSchema } from '../src/schema/adapter';
import { s } from '../src/schema/markers';
import { Caller } from '../src/caller';
import {
  command,
  decodeDeclaredToolError,
  err,
  getExtendedToolDefinition,
  ToolInvokeError,
  toolDefinition,
} from '../src/tool';
import { ToolMiddlewareRegistry } from '../src/internal/registry/toolMiddlewareRegistry';
import {
  invokeMonomorphicToolMiddleware,
  type MonomorphicToolMiddlewareInvocation,
} from '../src/internal/tool/middlewareRuntime';
import {
  schemaGraphToWit,
  typedSchemaValueFromWit,
  typedSchemaValueToWit,
  v,
} from '../src/internal/schema-model';
import {
  adaptLegacyRawUnderlying,
  type LegacyRawUnderlyingTool,
} from './tool-middleware-test-support';

type RawUnderlyingTool = LegacyRawUnderlyingTool;

beforeEach(() => {
  ToolMiddlewareRegistry.clearForTests();
});

function wireValue(schema: Parameters<typeof compileSchema>[0], value: unknown): TypedSchemaValue {
  const codec = compileSchema(schema);
  return typedSchemaValueToWit({ graph: codec.graph, value: codec.toValue(value) });
}

function commandInput(
  definition: Parameters<typeof getExtendedToolDefinition>[0],
  commandPath: readonly string[],
  value: Record<string, unknown>,
): TypedSchemaValue {
  const tool = getExtendedToolDefinition(definition);
  const command = tool.commandByPath(commandPath);
  if (!command) throw new Error(`missing test command ${commandPath.join(' ')}`);
  return typedSchemaValueToWit(tool.canonicalInputModel(command).encodeTyped(value));
}

function decodeValue(
  schema: Parameters<typeof compileSchema>[0],
  value: TypedSchemaValue,
): unknown {
  const codec = compileSchema(schema);
  return codec.fromValue(typedSchemaValueFromWit(value).value);
}

function monomorphicSource(name: string) {
  const source = ToolMiddlewareRegistry.getSource(name);
  if (!source || source.kind !== 'monomorphic') {
    throw new Error(`missing monomorphic middleware ${name}`);
  }
  return source;
}

function invoke(
  middlewareName: string,
  options: Omit<MonomorphicToolMiddlewareInvocation, 'toolName' | 'toolMetadata'>,
  raw: RawUnderlyingTool,
): Promise<InvocationResult> {
  return invokeMonomorphicToolMiddleware(
    monomorphicSource(middlewareName),
    {
      toolName: 'runtime-name-is-not-a-codec-input',
      toolMetadata: { intentionally: 'malformed and ignored' } as unknown as Tool,
      parameters: wireValue(z.object({}), {}),
      ...options,
    },
    adaptLegacyRawUnderlying(raw),
  );
}

function rejectionOf(promise: Promise<unknown>): Promise<unknown> {
  return promise.then(
    () => Symbol('resolved'),
    (error) => error,
  );
}

function controllableStream(...values: number[]): {
  stream: AsyncIterable<number>;
  close: ReturnType<typeof vi.fn>;
} {
  let index = 0;
  const close = vi.fn(async () => ({ done: true, value: undefined }) as IteratorResult<number>);
  const iterator: AsyncIterator<number> = {
    next: async () =>
      index < values.length
        ? { done: false, value: values[index++] }
        : { done: true, value: undefined },
    return: close,
  };
  return { stream: { [Symbol.asyncIterator]: () => iterator }, close };
}

const anonymous = Caller.anonymous();

describe('monomorphic tool middleware registration', () => {
  it('normalizes metadata and compiles every presented leaf, including grafted descendants', () => {
    const graft = toolDefinition('remote')
      .body((body) => body.returns(z.string()))
      .command('leaf', (leaf) => leaf.body((body) => body.returns(z.string())));
    const presented = toolDefinition('complete')
      .body((body) => body.returns(z.string()))
      .command('branch', (branch) =>
        branch
          .body((body) => body.returns(z.string()))
          .command('leaf', (leaf) => leaf.body((body) => body.returns(z.string()))),
      )
      .command('remote', graft);

    expect(
      presented.middleware({
        name: 'complete-policy',
        aliases: ['complete-alias'],
        skipOnCacheHit: true,
        doc: {
          summary: 'Complete policy',
          description: 'Covers every presented leaf.',
          examples: [{ title: 'Example', body: 'complete' }],
        },
        implementation: {
          complete: async () => 'root',
          branch: command(async () => 'branch', { leaf: async () => 'branch-leaf' }),
          remote: command(async () => 'remote', { leaf: async () => 'remote-leaf' }),
        },
      }),
    ).toEqual({ name: 'complete-policy' });

    const source = monomorphicSource('complete-policy');
    expect(source.aliases).toEqual(['complete-alias']);
    expect(ToolMiddlewareRegistry.get('complete-policy')!.encoded.skipOnCacheHit).toBe(true);
    expect(source.doc).toEqual({
      summary: 'Complete policy',
      description: 'Covers every presented leaf.',
      examples: [{ title: 'Example', body: 'complete' }],
    });
    expect(source.expected).toBe(source.presented);
    expect(source.runtime.subtreeForwards).toEqual([]);
    expect(source.runtime.bindings.map(({ commandPath }) => commandPath)).toEqual([
      [],
      ['branch'],
      ['branch', 'leaf'],
      ['remote'],
      ['remote', 'leaf'],
    ]);
  });

  it.each([
    {
      name: 'Invalid',
      aliases: undefined,
      doc: undefined,
      message: 'invalid tool middleware name',
    },
    {
      name: 'valid',
      aliases: ['valid'],
      doc: undefined,
      message: 'duplicate tool middleware name or alias',
    },
    {
      name: 'valid',
      aliases: ['Invalid'],
      doc: undefined,
      message: 'invalid tool middleware alias',
    },
    {
      name: 'valid',
      aliases: undefined,
      doc: { summary: 42 },
      message: 'doc summary must be a string',
    },
    {
      name: 'valid',
      aliases: undefined,
      doc: undefined,
      skipOnCacheHit: 'yes',
      message: 'skipOnCacheHit must be a boolean',
    },
  ])(
    'defers invalid metadata without inserting $name',
    ({ name, aliases, doc, skipOnCacheHit, message }) => {
      const definition = toolDefinition('presented').body((body) => body.returns(z.void()));
      definition.middleware({
        name,
        aliases,
        doc: doc as never,
        skipOnCacheHit: skipOnCacheHit as never,
        implementation: { presented: async () => undefined },
      });

      expect(ToolMiddlewareRegistry.getSource(name)).toBeUndefined();
      expect(ToolMiddlewareRegistry.getRegistrationErrors()).toEqual([
        { name, messages: [expect.stringContaining(message)] },
      ]);
    },
  );

  it('rejects an incomplete implementation atomically', () => {
    const definition = toolDefinition('presented').command('leaf', (leaf) =>
      leaf.body((body) => body.returns(z.void())),
    );
    definition.middleware({
      name: 'missing-handler',
      implementation: {} as never,
    });

    expect(ToolMiddlewareRegistry.getSource('missing-handler')).toBeUndefined();
    expect(ToolMiddlewareRegistry.getRegistrationErrors()).toEqual([
      {
        name: 'missing-handler',
        messages: [expect.stringContaining('missing implementation for tool command')],
      },
    ]);
  });

  it('rejects a supplied non-definition wraps value instead of treating it as omitted', () => {
    const definition = toolDefinition('presented').body((body) => body.returns(z.void()));
    definition.middleware({
      name: 'invalid-wraps',
      wraps: null as never,
      implementation: { presented: async () => undefined },
    });

    expect(ToolMiddlewareRegistry.getSource('invalid-wraps')).toBeUndefined();
    expect(ToolMiddlewareRegistry.getRegistrationErrors()).toEqual([
      {
        name: 'invalid-wraps',
        messages: [expect.stringContaining('wraps must be a tool definition')],
      },
    ]);
  });
});

describe('monomorphic tool middleware dispatch', () => {
  it('rejects, short-circuits, forwards, retries, and transforms transparently', async () => {
    const definition = toolDefinition('echo').body((body) =>
      body.positional('value', z.string()).returns(z.string()),
    );
    definition.middleware({
      name: 'echo-policy',
      implementation: {
        echo: async ({ value }, { underlying }) => {
          if (value === 'reject') {
            throw new ToolInvokeError({
              tag: 'constraint-violation',
              val: 'rejected by middleware',
            });
          }
          if (value === 'short') return 'short-circuited';
          if (value === 'retry') {
            try {
              return await underlying.echo({ value });
            } catch {
              return underlying.echo({ value });
            }
          }
          const result = await underlying.echo({ value });
          return value === 'transform' ? `outer(${result})` : result;
        },
      },
    });

    let calls = 0;
    const raw = {
      invoke: vi.fn(async (path, input): Promise<InvocationResult> => {
        expect(path).toEqual([]);
        const decoded = typedSchemaValueFromWit(input);
        const command = getExtendedToolDefinition(definition).commandByPath([])!;
        const fields = getExtendedToolDefinition(definition)
          .canonicalInputModel(command)
          .decode(decoded.value);
        calls++;
        if (fields.value === 'retry' && calls === 1) {
          throw { tag: 'constraint-violation', val: 'transient' } satisfies ToolError;
        }
        return { result: wireValue(z.string(), `inner:${fields.value}`) };
      }),
    } as RawUnderlyingTool;
    const run = (value: string) =>
      invoke(
        'echo-policy',
        {
          commandPath: [],
          input: commandInput(definition, [], { value }),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      );

    const rejected = (await rejectionOf(run('reject'))) as ToolInvokeError;
    expect(rejected).toMatchObject({
      cause: { tag: 'constraint-violation', val: 'rejected by middleware' },
    });
    expect(calls).toBe(0);

    await expect(
      run('short').then((result) => decodeValue(z.string(), result.result!)),
    ).resolves.toBe('short-circuited');
    expect(calls).toBe(0);

    await expect(
      run('forward').then((result) => decodeValue(z.string(), result.result!)),
    ).resolves.toBe('inner:forward');
    expect(calls).toBe(1);

    calls = 0;
    await expect(
      run('retry').then((result) => decodeValue(z.string(), result.result!)),
    ).resolves.toBe('inner:retry');
    expect(calls).toBe(2);

    calls = 0;
    await expect(
      run('transform').then((result) => decodeValue(z.string(), result.result!)),
    ).resolves.toBe('outer(inner:transform)');
    expect(calls).toBe(1);
  });

  it('adapts input, results, and only the typed custom-error branch', async () => {
    const unsignedNumber = z.number().int().nonnegative();
    const presented = toolDefinition('convert').body((body) =>
      body
        .positional('value', unsignedNumber)
        .returns(z.string())
        .error('rejected', { kind: 'runtime', exitCode: 1, payload: z.string() }),
    );
    const expected = toolDefinition('backend').body((body) =>
      body
        .positional('encoded', z.string())
        .returns(unsignedNumber)
        .error('failed', { kind: 'runtime', exitCode: 1, payload: z.string() }),
    );
    presented.middleware({
      name: 'adapter-policy',
      wraps: expected,
      implementation: {
        convert: async ({ value }, { underlying }) => {
          try {
            return `public:${await underlying.backend({ encoded: `backend:${value}` })}`;
          } catch (error) {
            if (!(error instanceof ToolInvokeError)) throw error;
            throw error.mapTool((backendError) => err('rejected', backendError.payload));
          }
        },
      },
    });

    let failure: ToolError | undefined;
    const raw = {
      invoke: vi.fn(async (path, input): Promise<InvocationResult> => {
        expect(path).toEqual([]);
        const command = getExtendedToolDefinition(expected).commandByPath([])!;
        const values = getExtendedToolDefinition(expected)
          .canonicalInputModel(command)
          .decode(typedSchemaValueFromWit(input).value);
        expect(values).toEqual({ encoded: 'backend:42' });
        if (failure) throw failure;
        return { result: wireValue(unsignedNumber, 7) };
      }),
    } as RawUnderlyingTool;
    const run = () =>
      invoke(
        'adapter-policy',
        {
          commandPath: [],
          input: commandInput(presented, [], { value: 42 }),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      );

    await expect(run().then((result) => decodeValue(z.string(), result.result!))).resolves.toBe(
      'public:7',
    );
    expect(monomorphicSource('adapter-policy').presented.toolName).toBe('convert');
    expect(monomorphicSource('adapter-policy').expected.toolName).toBe('backend');

    failure = {
      tag: 'custom-error',
      val: { name: 'failed', payload: wireValue(z.string(), 'denied') },
    };
    const custom = (await rejectionOf(run())) as ToolInvokeError<TypedSchemaValue>;
    expect(custom.cause.tag).toBe('unknown-error');
    if (custom.cause.tag !== 'unknown-error') throw new Error('custom error was not encoded');
    const presentedBody = getExtendedToolDefinition(presented).root.body!;
    expect(
      await decodeDeclaredToolError(
        presentedBody,
        { name: custom.cause.name, payload: custom.cause.payload },
        'convert',
      ),
    ).toEqual(err('rejected', 'denied'));

    failure = { tag: 'invalid-tool-name', val: 'missing-backend' };
    await expect(run()).rejects.toMatchObject({
      cause: { tag: 'invalid-tool-name', val: 'missing-backend' },
    });
  });

  it('resolves aliases, inherited globals, body-plus-children, and grafts without tool registration', async () => {
    const graft = toolDefinition('remote')
      .aliases('r')
      .global('profile', z.string(), { aliases: ['config'], required: true })
      .command('leaf', (leaf) =>
        leaf.aliases('l').body((body) => body.positional('name', z.string()).returns(z.string())),
      );
    const presented = toolDefinition('nested')
      .global('config', z.string(), { required: true })
      .command('branch', (branch) =>
        branch
          .aliases('b')
          .body((body) => body.returns(z.string()))
          .command('leaf', (leaf) =>
            leaf
              .aliases('l')
              .body((body) => body.positional('name', z.string()).returns(z.string())),
          ),
      )
      .command('remote', graft);
    const observations: unknown[] = [];
    presented.middleware({
      name: 'nested-policy',
      implementation: {
        branch: command(async ({ config }) => `branch:${config}`, {
          leaf: async (args) => {
            observations.push(args);
            return `branch-leaf:${args.config}:${args.name}`;
          },
        }),
        remote: command({
          leaf: async (args) => {
            observations.push(args);
            return `remote-leaf:${args.config}:${args.name}`;
          },
        }),
      },
    });
    const raw = { invoke: vi.fn(async () => ({})) } as RawUnderlyingTool;
    const run = (path: readonly string[], input: Record<string, unknown>) =>
      invoke(
        'nested-policy',
        {
          commandPath: path,
          input: commandInput(presented, path, input),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      ).then((result) => decodeValue(z.string(), result.result!));

    await expect(run(['b'], { config: 'cfg' })).resolves.toBe('branch:cfg');
    await expect(run(['b', 'l'], { config: 'cfg', name: 'one' })).resolves.toBe(
      'branch-leaf:cfg:one',
    );
    await expect(run(['r', 'l'], { config: 'cfg', name: 'two' })).resolves.toBe(
      'remote-leaf:cfg:two',
    );
    expect(observations).toEqual([
      { config: 'cfg', name: 'one' },
      { config: 'cfg', name: 'two' },
    ]);
    expect(raw.invoke).not.toHaveBeenCalled();
  });

  it('maps malformed outer input and middleware results to the correct protocol errors', async () => {
    const definition = toolDefinition('checked').body((body) =>
      body
        .positional('value', z.string())
        .returns(z.string())
        .error('failed', { kind: 'runtime', exitCode: 1, payload: z.string() }),
    );
    let mode: 'wrong-result' | 'wrong-error' = 'wrong-result';
    let called = false;
    definition.middleware({
      name: 'checked-policy',
      implementation: {
        checked: async () => {
          called = true;
          if (mode === 'wrong-error') {
            throw ToolInvokeError.tool(err('undeclared', 42));
          }
          return 42 as never;
        },
      },
    });
    const raw = { invoke: vi.fn(async () => ({})) } as RawUnderlyingTool;
    const invokeWithInput = (input: TypedSchemaValue) =>
      invoke(
        'checked-policy',
        { commandPath: [], input, stdin: undefined, caller: anonymous },
        raw,
      );

    await expect(invokeWithInput(wireValue(z.boolean(), true))).rejects.toMatchObject({
      cause: { tag: 'invalid-input' },
    });
    expect(called).toBe(false);

    const validInput = typedSchemaValueFromWit(commandInput(definition, [], { value: 'valid' }));
    for (const malformedValue of [
      v.record([]),
      v.record([v.string('valid'), v.string('extra')]),
      v.record([v.bool(true)]),
    ]) {
      await expect(
        invokeWithInput(typedSchemaValueToWit({ graph: validInput.graph, value: malformedValue })),
      ).rejects.toMatchObject({ cause: { tag: 'invalid-input' } });
    }
    expect(called).toBe(false);

    await expect(
      invokeWithInput(commandInput(definition, [], { value: 'valid' })),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-result' } });

    mode = 'wrong-error';
    await expect(
      invokeWithInput(commandInput(definition, [], { value: 'valid' })),
    ).rejects.toMatchObject({
      cause: { tag: 'invalid-result', val: expect.stringContaining('undeclared error') },
    });

    await expect(
      invoke(
        'checked-policy',
        {
          commandPath: ['missing'],
          input: commandInput(definition, [], { value: 'valid' }),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      ),
    ).rejects.toMatchObject({
      cause: { tag: 'invalid-command-path', val: ['missing'] },
    });
  });

  it('projects required stdin and structured stdout through the caller-side contract', async () => {
    const definition = toolDefinition('streaming').body((body) =>
      body.stdin({ required: true }).stdout({ required: true }).returns(z.string()),
    );
    definition.middleware({
      name: 'stream-policy',
      implementation: {
        streaming: async (_args, { underlying, stdin }) => {
          const started = await underlying.streaming.start({ stdin });
          return { result: await started.result, stdout: started.stdout };
        },
      },
    });
    const stdin = controllableStream(1, 2, 3);
    const stdout = controllableStream(4, 5, 6);
    const raw = {
      invoke: vi.fn(async (_path, _input, receivedStdin) => {
        const bytes: number[] = [];
        for await (const byte of receivedStdin!) bytes.push(byte);
        expect(bytes).toEqual([1, 2, 3]);
        return { result: wireValue(z.string(), 'streamed'), stdout: stdout.stream };
      }),
    } as RawUnderlyingTool;

    const result = await invoke(
      'stream-policy',
      {
        commandPath: [],
        input: commandInput(definition, [], {}),
        stdin: stdin.stream,
        caller: anonymous,
      },
      raw,
    );

    expect(decodeValue(z.string(), result.result!)).toBe('streamed');
    expect(result.stdout).toBeDefined();
    expect(stdin.close).not.toHaveBeenCalled();
    expect(stdout.close).not.toHaveBeenCalled();
    await result.stdout?.[Symbol.asyncIterator]().return?.();
    expect(stdout.close).toHaveBeenCalledOnce();
  });

  it('enforces absent/required/optional stream slots and closes rejected streams', async () => {
    const absent = toolDefinition('absent').body((body) => body.returns(z.void()));
    let absentResult: unknown;
    absent.middleware({
      name: 'absent-policy',
      implementation: { absent: async () => absentResult as never },
    });
    const required = toolDefinition('required').body((body) =>
      body.stdin({ required: true }).returns(z.void()),
    );
    required.middleware({
      name: 'required-policy',
      implementation: { required: async () => undefined },
    });
    const optional = toolDefinition('optional').body((body) =>
      body.stdout({ required: false }).returns(z.void()),
    );
    let optionalResult: unknown;
    optional.middleware({
      name: 'optional-policy',
      implementation: { optional: async () => optionalResult as never },
    });
    const raw = { invoke: vi.fn(async () => ({})) } as RawUnderlyingTool;

    const unexpected = controllableStream(1);
    await expect(
      invoke(
        'absent-policy',
        {
          commandPath: [],
          input: commandInput(absent, [], {}),
          stdin: unexpected.stream,
          caller: anonymous,
        },
        raw,
      ),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-input' } });
    expect(unexpected.close).toHaveBeenCalledOnce();

    const undeclaredStdout = controllableStream(2);
    absentResult = { stdout: undeclaredStdout.stream };
    await expect(
      invoke(
        'absent-policy',
        {
          commandPath: [],
          input: commandInput(absent, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      ),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-result' } });
    expect(undeclaredStdout.close).toHaveBeenCalledOnce();

    await expect(
      invoke(
        'required-policy',
        {
          commandPath: [],
          input: commandInput(required, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      ),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-input' } });

    await expect(
      invoke(
        'optional-policy',
        {
          commandPath: [],
          input: commandInput(optional, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      ),
    ).resolves.toEqual({ result: undefined, stdout: undefined });

    optionalResult = 'not-a-stream';
    await expect(
      invoke(
        'optional-policy',
        {
          commandPath: [],
          input: commandInput(optional, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      ),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-result' } });
  });

  it('exports a nested parameter schema and decodes typed parameters per occurrence', async () => {
    const parameterSchema = z.object({
      policy: z.object({ mode: z.enum(['audit', 'enforce']), labels: z.array(z.string()) }),
      retries: z.number().int().optional(),
    });
    const definition = toolDefinition('configured').body((body) => body.returns(z.string()));
    const observed: Array<z.infer<typeof parameterSchema>> = [];
    definition.middleware({
      name: 'configured-policy',
      parameterSchema,
      implementation: {
        configured: async (_args, { parameters }) => {
          observed.push(parameters);
          return `${parameters.policy.mode}:${parameters.policy.labels.join(',')}`;
        },
      },
    });

    const encoded = ToolMiddlewareRegistry.get('configured-policy')!.encoded;
    expect(encoded.parameterSchema).toEqual(
      wireValue(parameterSchema, {
        policy: { mode: 'audit', labels: [] },
      }).graph,
    );
    const raw = { invoke: vi.fn(async () => ({})) } as RawUnderlyingTool;
    const run = (parameters: TypedSchemaValue) =>
      invoke(
        'configured-policy',
        {
          parameters,
          commandPath: [],
          input: commandInput(definition, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        raw,
      );

    await run(wireValue(parameterSchema, { policy: { mode: 'audit', labels: ['one'] } }));
    await run(
      wireValue(parameterSchema, {
        policy: { mode: 'enforce', labels: ['two'] },
        retries: 3,
      }),
    );
    expect(observed).toEqual([
      { policy: { mode: 'audit', labels: ['one'] } },
      { policy: { mode: 'enforce', labels: ['two'] }, retries: 3 },
    ]);

    await expect(
      run(wireValue(z.object({ policy: z.string() }), { policy: 'audit' })),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-input' } });
    expect(observed).toHaveLength(2);
  });

  it.each(['result', 'custom-error'])('closes rejected underlying %s streams', async (mode) => {
    const close = vi.fn(async () => ({ done: true as const, value: undefined }));
    const next = vi.fn();
    const raw = await SchemaValueStream.wrap(
      {
        [Symbol.asyncIterator]: () => ({ next, return: close }),
      },
      Promise.resolve({ tag: 'ok', val: undefined }),
    );
    const schema = z.object({ stream: s.stream(s.u32()), count: s.u32() });
    const definition = toolDefinition('probe').body((body) =>
      body.returns(schema).error('failed', { kind: 'runtime', exitCode: 1, payload: schema }),
    );
    definition.middleware({
      name: 'stream-cleanup',
      implementation: { probe: async (_args, { underlying }) => underlying.probe({}) },
    });
    const payload = {
      graph: schemaGraphToWit(compileSchema(schema).graph),
      value: {
        root: 2,
        valueNodes: [
          { tag: 'stream-value' as const, val: raw },
          { tag: 'bool-value' as const, val: true },
          { tag: 'record-value' as const, val: [0, 1] },
        ],
      },
    };
    await expect(
      invoke(
        'stream-cleanup',
        {
          commandPath: [],
          input: commandInput(definition, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        {
          invoke: async () => {
            if (mode === 'custom-error')
              throw { tag: 'custom-error', val: { name: 'failed', payload } };
            return { result: payload };
          },
        },
      ),
    ).rejects.toMatchObject({ cause: { tag: 'invalid-result' } });
    expect(close).toHaveBeenCalledOnce();
    expect(next).not.toHaveBeenCalled();
  });

  it('disposes an unexpected owned result from an underlying unit command', async () => {
    const dispose = vi.fn();
    const definition = toolDefinition('probe').body((body) => body);
    definition.middleware({
      name: 'unit-cleanup',
      implementation: { probe: async (_args, { underlying }) => underlying.probe({}) },
    });
    const result = wireValue(s.secret(z.string()), { [Symbol.dispose]: dispose });
    await expect(
      invoke(
        'unit-cleanup',
        {
          commandPath: [],
          input: commandInput(definition, [], {}),
          stdin: undefined,
          caller: anonymous,
        },
        { invoke: async () => ({ result }) },
      ),
    ).rejects.toMatchObject({
      cause: { tag: 'invalid-result', val: expect.stringContaining('unexpected result') },
    });
    expect(dispose).toHaveBeenCalledOnce();
    expect(result.value.valueNodes[0].val).toBeUndefined();
  });
});
