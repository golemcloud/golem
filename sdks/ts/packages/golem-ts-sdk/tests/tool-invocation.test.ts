import { describe, expect, it, vi } from 'vitest';
import { z } from 'zod/v4';
import { ToolRpc, createOutput, createStdin } from 'golem:tool/host@0.1.0';
import { Invocation as HostInvocation } from 'golem:agent/host@2.0.0';
import type { InvocationOutput, InvocationOwner } from 'golem:core/types@2.0.0';
import { toolDefinition, getExtendedToolDefinition } from '../src/tool';
import { DynamicToolClient, ToolType } from '../src/toolReflection';
import { encodeTool } from '../src/internal/tool';
import { s } from '../src/schema/markers';
import { client } from '../src/toolClient';
import { InvocationId } from '../src/invocationId';
import { mapInvocation } from '../src/bridge/agent';
import { createToolClientRuntime, createToolClientTransport } from '../src/bridge/tool';
import { schemaValueToWit, typedSchemaValueToWit, t, v } from '../src/internal/schema-model';
import { currentImportSignal, takeDroppedImports } from './mocks/importAbort';

const empty = () =>
  typedSchemaValueToWit({ graph: { defs: new Map(), root: t.record([]) }, value: v.record([]) });
const text = (value: string) =>
  typedSchemaValueToWit({ graph: { defs: new Map(), root: t.string() }, value: v.string(value) });
const uuid = { highBits: 1n, lowBits: 2n };

describe('tool invocation handles and native calls', () => {
  it.each([new Error('detached'), { detached: true }, NaN])(
    'preserves the original abort reason for a pending typed tool wait: %s',
    async (reason) => {
      takeDroppedImports();
      const raw = {
        id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
        await_: vi.fn(() => new Promise<never>(() => {})),
        cancel: vi.fn(),
        [Symbol.dispose]: vi.fn(),
      };
      vi.mocked(ToolRpc).mockImplementationOnce(function () {
        return { trigger: async () => raw } as never;
      });
      const method = client(toolDefinition('probe').body((body) => body.returns(z.void()))).probe;
      const handle = await method.trigger({});
      const controller = new AbortController();
      const rejected = expect(handle.awaitResult({ signal: controller.signal })).rejects.toBe(
        reason,
      );
      await vi.waitFor(() => expect(raw.await_).toHaveBeenCalledOnce());
      handle[Symbol.dispose]();
      expect(raw[Symbol.dispose]).not.toHaveBeenCalled();
      controller.abort(reason);
      await rejected;
      expect(raw.cancel).not.toHaveBeenCalled();
      expect(raw[Symbol.dispose]).toHaveBeenCalledOnce();
      expect(takeDroppedImports()).toBe(1);
    },
  );

  it('preserves a remote failure when the signal aborts after the import settles', async () => {
    const controller = new AbortController();
    const error = { tag: 'denied', val: 'remote denial' };
    const raw = {
      id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
      await_: () => {
        const terminal = Promise.reject(error);
        queueMicrotask(() => queueMicrotask(() => controller.abort(new Error('too late'))));
        return terminal;
      },
      [Symbol.dispose]: vi.fn(),
    };
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { trigger: async () => raw } as never;
    });
    const method = client(toolDefinition('probe').body((body) => body.returns(z.void()))).probe;
    const handle = await method.trigger({});
    await expect(handle.awaitResult({ signal: controller.signal })).rejects.toMatchObject({
      cause: { tag: 'rpc', error },
    });
    expect(controller.signal.aborted).toBe(true);
    handle[Symbol.dispose]();
  });

  it.each([
    'protocol-error',
    'denied',
    'not-found',
    'remote-internal-error',
    'conflict',
    'cancelled',
    'resource-exhausted',
  ] as const)('dispatches the outer %s terminal through the tool client', async (tag) => {
    const error = { tag, val: 'terminal details' };
    const raw = {
      id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
      await_: async () => {
        throw error;
      },
      [Symbol.dispose]: vi.fn(),
    };
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { trigger: async () => raw } as never;
    });
    const method = client(toolDefinition('probe').body((body) => body.returns(z.void()))).probe;
    const handle = await method.trigger({});
    await expect(handle.awaitResult()).rejects.toMatchObject({ cause: { tag: 'rpc', error } });
    handle[Symbol.dispose]();
    expect(raw[Symbol.dispose]).toHaveBeenCalledOnce();
  });

  it.each(
    ['accepted', 'reconstructed'].flatMap((mode) =>
      ['malformedError', 'json'].flatMap((failure) =>
        ['secret-value', 'quota-token-handle', 'permission-card-handle', 'stream-value'].map(
          (tag) => ({ mode, failure, tag }),
        ),
      ),
    ),
  )('disposes $mode $failure $tag rejected by final decoding', async ({ mode, failure, tag }) => {
    const close = vi.fn(async () => ({ done: true as const, value: undefined }));
    const dispose = vi.fn();
    const raw =
      tag === 'stream-value'
        ? {
            reader: { [Symbol.asyncIterator]: () => ({ next: vi.fn(), return: close }) },
            [Symbol.dispose]: dispose,
          }
        : { [Symbol.dispose]: dispose };
    const schema =
      tag === 'secret-value'
        ? s.secret(z.string())
        : tag === 'quota-token-handle'
          ? s.quotaToken()
          : tag === 'permission-card-handle'
            ? s.permissionCard({ polymorphic: false })
            : s.stream(z.string());
    const graph =
      tag === 'secret-value'
        ? t.secret(t.string())
        : tag === 'quota-token-handle'
          ? t.quotaToken({})
          : tag === 'permission-card-handle'
            ? t.permissionCard({ polymorphic: false })
            : t.stream();
    const payload = typedSchemaValueToWit({
      graph: { defs: new Map(), root: graph },
      value: v.string('unused'),
    });
    payload.value = { root: 0, valueNodes: [{ tag, val: raw } as never] };
    if (failure === 'malformedError') payload.graph = text('').graph;
    const invocation = {
      id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
      await_: async () => {
        if (failure === 'malformedError')
          throw {
            tag: 'remote-tool-error',
            val: { tag: 'custom-error', val: { name: 'failed', payload } },
          };
        return { tag: 'tool', val: payload.value };
      },
      [Symbol.dispose]: vi.fn(),
    };
    vi.mocked(ToolRpc.create).mockReturnValue({ trigger: async () => invocation } as never);
    vi.mocked(HostInvocation.get).mockReturnValue(invocation as never);
    const definition = toolDefinition('probe').body((body) =>
      body.returns(schema).error('failed', { kind: 'runtime', exitCode: 1, payload: schema }),
    );
    const command = new ToolType({
      lookupName: 'probe',
      definition: encodeTool(getExtendedToolDefinition(definition)),
      implementedBy: { uuid },
    }).client.command([]);
    const rebuilt = () => command.getInvocation(new InvocationId({ tool: 'probe' }, uuid));
    const handle =
      mode === 'reconstructed'
        ? failure === 'json'
          ? mapInvocation(rebuilt(), (value) => command.result!.unpackJson(value!))
          : rebuilt()
        : failure === 'json'
          ? await command.triggerJson({})
          : await command.triggerValue(v.record([]));
    await expect(handle.awaitResult()).rejects.toBeDefined();
    expect(dispose).toHaveBeenCalledOnce();
    if (tag === 'stream-value') expect(close).toHaveBeenCalledOnce();
    handle[Symbol.dispose]();
  });

  it.each(['rpc', 'stdin', 'host'])(
    'rolls back lowered inputs only before import: %s',
    async (failure) => {
      const resource = { [Symbol.dispose]: vi.fn() };
      const input = text('unused');
      input.value = { root: 0, valueNodes: [{ tag: 'secret-value', val: resource as never }] };
      if (failure === 'rpc')
        vi.mocked(ToolRpc).mockImplementationOnce(function () {
          throw new Error('rpc setup');
        });
      else
        vi.mocked(ToolRpc).mockImplementationOnce(function () {
          return {
            trigger: async () => {
              throw new Error('host rejected');
            },
          } as never;
        });
      if (failure === 'stdin')
        vi.mocked(createStdin).mockImplementationOnce(() => {
          throw new Error('stdin setup');
        });
      await expect(
        createToolClientTransport('probe').accept!(
          [],
          input,
          new ReadableStream({
            start(controller) {
              controller.enqueue(new Uint8Array([1]));
              controller.close();
            },
          }),
          undefined,
        ),
      ).rejects.toBeDefined();
      expect(resource[Symbol.dispose]).toHaveBeenCalledTimes(failure === 'host' ? 0 : 1);
    },
  );

  it('maps generated-client admission and reconstruction failures', async () => {
    const denied = { tag: 'denied', val: 'not authorized' };
    const mapped = new Error('mapped denial');
    const onError = vi.fn((): never => {
      throw mapped;
    });
    const runtime = createToolClientRuntime('probe', {
      accept: async () => {
        throw denied;
      },
      getInvocation: () => {
        throw denied;
      },
      start: vi.fn(),
    });
    const input = { graph: { defs: new Map(), root: t.record([]) }, value: v.record([]) };
    await expect(
      runtime.accept!([], input, undefined, undefined, () => undefined, onError),
    ).rejects.toBe(mapped);
    expect(() =>
      runtime.getInvocation!(new InvocationId({ tool: 'probe' }, uuid), () => undefined, onError),
    ).toThrow(mapped);
    expect(onError).toHaveBeenNthCalledWith(1, denied);
    expect(onError).toHaveBeenNthCalledWith(2, denied);
  });

  it.each<{ owner: InvocationOwner; resourceRead: boolean }>([
    { owner: { tag: 'agent', val: { uuid } }, resourceRead: false },
    { owner: { tag: 'tool', val: 'nested-tool-name' }, resourceRead: false },
    { owner: { tag: 'agent', val: { uuid } }, resourceRead: true },
    { owner: { tag: 'tool', val: 'nested-tool-name' }, resourceRead: true },
  ])(
    'uses a host-issued $owner.tag owner with resource-read $resourceRead',
    async ({ owner, resourceRead }) => {
      const raw = {
        id: () => ({ owner, id: uuid }),
        status: vi.fn(async () => 'completed' as const),
        await_: async () => ({ tag: 'tool', val: text('done').value }),
        cancel: vi.fn(async () => false),
        [Symbol.dispose]: vi.fn(),
      };
      const trigger = vi.fn(async () => raw);
      const schedule = vi.fn(async () => raw);
      vi.mocked(ToolRpc).mockImplementationOnce(function () {
        return { trigger, schedule } as never;
      });
      vi.mocked(HostInvocation.get).mockReturnValue(raw as never);
      const definition = toolDefinition('probe').body((body) => body.returns(z.string()));
      const method = client(
        resourceRead ? definition.resource({ payload: 'result' }) : definition,
      ).probe;
      const handle = await method.trigger({});
      expect(handle.id.toWit()).toEqual({ owner, id: uuid });
      const parsed = InvocationId.parse(handle.id.toString());
      expect(parsed.toWit()).toEqual({ owner, id: uuid });
      await expect(handle.awaitResult()).resolves.toBe('done');
      await expect(handle.status()).resolves.toBe('completed');
      await expect(handle.cancel()).resolves.toBe(false);
      const at = { seconds: 10n, nanoseconds: 20 };
      await expect((await method.schedule(at, {})).awaitResult()).resolves.toBe('done');
      expect(schedule).toHaveBeenCalledWith(at, [], expect.anything());
      await expect(method.getInvocation(parsed).awaitResult()).resolves.toBe('done');
      expect(HostInvocation.get).toHaveBeenCalledWith({ owner, id: uuid });
      handle[Symbol.dispose]();
      expect(raw[Symbol.dispose]).toHaveBeenCalledOnce();
    },
  );

  it.each(['failed', 'missing'])(
    'keeps declared errors unchanged when resource-read notFound is %s',
    async (notFound) => {
      const raw = {
        id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
        await_: async (): Promise<InvocationOutput> => {
          throw {
            tag: 'remote-tool-error',
            val: { tag: 'custom-error', val: { name: 'failed', payload: text('declared') } },
          };
        },
      };
      vi.mocked(ToolRpc).mockImplementationOnce(function () {
        return { trigger: async () => raw } as never;
      });
      const method = client(
        toolDefinition('probe')
          .resource({ payload: 'result', notFound })
          .body((body) =>
            body
              .returns(z.string())
              .error('missing', { kind: 'runtime', exitCode: 2 })
              .error('failed', { kind: 'runtime', exitCode: 1, payload: z.string() }),
          ),
      ).probe;
      await expect((await method.trigger({})).awaitResult()).rejects.toMatchObject({
        cause: { tag: 'tool', error: { name: 'failed', payload: 'declared' } },
      });
    },
  );

  const accepted = (output: InvocationOutput) => ({
    trigger: async () => ({
      id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
      await_: async () => output,
    }),
    invokeAndAwait: async () => output.val,
  });

  it.each<{ failure: string; returns: z.ZodType; output: InvocationOutput }>([
    { failure: 'missing', returns: z.string(), output: { tag: 'tool', val: undefined } },
    { failure: 'unexpected', returns: z.void(), output: { tag: 'tool', val: text('x').value } },
    { failure: 'agent', returns: z.string(), output: { tag: 'agent', val: text('x').value } },
  ])('reports a $failure result as a protocol error', async ({ returns, output }) => {
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return accepted(output) as never;
    });
    const method = client(toolDefinition('probe').body((body) => body.returns(returns))).probe;
    await expect((await method.trigger({})).awaitResult()).rejects.toMatchObject({
      cause: { tag: 'rpc', error: { tag: 'protocol-error' } },
    });
  });

  it('disposes the value of an agent output that a tool handle refuses', async () => {
    const secret = { [Symbol.dispose]: vi.fn() };
    const value = { valueNodes: [{ tag: 'secret-value', val: secret }], root: 0 };
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return accepted({ tag: 'agent', val: value } as never) as never;
    });
    const method = client(toolDefinition('probe').body((body) => body.returns(z.string()))).probe;
    await expect((await method.trigger({})).awaitResult()).rejects.toMatchObject({
      cause: { tag: 'rpc', error: { tag: 'protocol-error' } },
    });
    expect(secret[Symbol.dispose]).toHaveBeenCalledOnce();
  });

  it.each([
    { name: 'fitting', value: v.string('done'), message: undefined },
    { name: 'mistyped', value: v.bool(true), message: 'returned an invalid output' },
    { name: 'missing', value: undefined, message: 'returned no value' },
  ])('checks a $name reflected value against the discovered output', async ({ value, message }) => {
    const output = { tag: 'tool' as const, val: value && schemaValueToWit(value) };
    vi.mocked(ToolRpc.create).mockReturnValue(accepted(output) as never);
    const command = new ToolType({
      lookupName: 'probe',
      definition: encodeTool(
        getExtendedToolDefinition(toolDefinition('probe').body((body) => body.returns(z.string()))),
      ),
      implementedBy: { uuid },
    }).client.command([]);
    for (const result of [
      command.invokeValue(v.record([])),
      command.triggerValue(v.record([])).then((handle) => handle.awaitResult()),
    ]) {
      if (message === undefined) await expect(result).resolves.toEqual(value);
      else
        await expect(result).rejects.toMatchObject({
          name: 'ToolRemoteOutputError',
          message: expect.stringContaining(message),
        });
    }
  });

  it('returns the bare value from a dynamic client', async () => {
    vi.mocked(ToolRpc.create).mockReturnValue(
      accepted({ tag: 'tool', val: text('done').value }) as never,
    );
    const dynamic = new DynamicToolClient('probe');
    const input = { graph: { defs: new Map(), root: t.record([]) }, value: v.record([]) };
    await expect(dynamic.invoke([], input)).resolves.toEqual(v.string('done'));
    const handle = await dynamic.trigger([], input);
    await expect(handle.awaitResult()).resolves.toEqual(v.string('done'));
  });

  it('decodes the command-specific declared error from an accepted terminal', async () => {
    const raw = {
      id: () => ({ owner: { tag: 'tool', val: 'probe' }, id: uuid }),
      await_: async () => {
        throw {
          tag: 'remote-tool-error',
          val: { tag: 'custom-error', val: { name: 'failed', payload: text('declared') } },
        };
      },
    };
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { trigger: async () => raw } as never;
    });
    const method = client(
      toolDefinition('probe').body((body) =>
        body
          .returns(z.void())
          .error('failed', { kind: 'runtime', exitCode: 1, payload: z.string() }),
      ),
    ).probe;
    await expect((await method.trigger({})).awaitResult()).rejects.toMatchObject({
      cause: { tag: 'tool' },
    });
  });

  it('cancels the actual imported subtask and never changes an already settled terminal', async () => {
    takeDroppedImports();
    let signal: ReturnType<typeof currentImportSignal>;
    const invokeAndAwait = vi.fn(() => {
      signal = currentImportSignal();
      return new Promise<never>(() => {});
    });
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { invokeAndAwait } as never;
    });
    const started = createToolClientTransport('probe').start([], empty(), undefined, false, false);
    await vi.waitFor(() => expect(invokeAndAwait).toHaveBeenCalledOnce());
    started.cancel();
    expect(signal?.aborted).toBe(true);
    expect(await started.settledResult).toMatchObject({
      status: 'rejected',
      reason: { tag: 'cancelled' },
    });
    expect(takeDroppedImports()).toBe(1);
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { invokeAndAwait: async () => undefined } as never;
    });
    const completed = createToolClientTransport('probe').start(
      [],
      empty(),
      undefined,
      false,
      false,
    );
    const terminal = await completed.settledResult;
    completed.cancel();
    expect(await completed.settledResult).toBe(terminal);
    expect(takeDroppedImports()).toBe(0);
  });

  it('a failed attachment creation releases the input and the endpoints opened before it', async () => {
    const stdout = { [Symbol.dispose]: vi.fn() };
    const resource = { [Symbol.dispose]: vi.fn() };
    const input = text('unused');
    input.value = { root: 0, valueNodes: [{ tag: 'secret-value', val: resource as never }] };
    const invokeAndAwait = vi.fn();
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { invokeAndAwait } as never;
    });
    vi.mocked(createOutput)
      .mockResolvedValueOnce([stdout, {}] as never)
      .mockRejectedValueOnce(new Error('no stderr'));
    const started = createToolClientTransport('probe').start([], input, undefined, true, true);
    expect(await started.settledResult).toMatchObject({ status: 'rejected' });
    expect(invokeAndAwait).not.toHaveBeenCalled();
    expect(stdout[Symbol.dispose]).toHaveBeenCalledOnce();
    expect(resource[Symbol.dispose]).toHaveBeenCalledOnce();
  });

  it('can cancel before the first import without calling the host', async () => {
    const invokeAndAwait = vi.fn();
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return { invokeAndAwait } as never;
    });
    const started = createToolClientTransport('probe').start([], empty(), undefined, false, false);
    started.cancel();
    expect(await started.settledResult).toMatchObject({
      status: 'rejected',
      reason: { tag: 'cancelled' },
    });
    expect(invokeAndAwait).not.toHaveBeenCalled();
  });
});
