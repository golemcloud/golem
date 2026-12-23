// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1

import { WasmRpc, type RpcError as AgentRpcError } from 'golem:agent/host@2.0.0';
import { SchemaValueStream, type SchemaValueTree } from 'golem:core/types@2.0.0';
import type { RpcError } from 'golem:core/types@2.0.0';
import { createStdin, ToolRpc, type ByteStreamFailure } from 'golem:tool/host@0.1.0';
import { describe, expect, it, vi } from 'vitest';
import { z } from 'zod';
import {
  bridge,
  defineAgentClient,
  method,
  s,
  type PermissionCard,
  PolymorphicPermissionCard,
} from '../src';
import { mapInvocation } from '../src/bridge/agent';
import { compileSchema } from '../src/schema/adapter';
import {
  fakeRawCard,
  permissionCardFromRaw,
  polymorphicPermissionCardFromRaw,
  rawOfPermissionCard,
  scopeCardFromRaw,
} from './permissionCardTestSupport';
import {
  GuestSchemaValueStreamHandle,
  SchemaEncodeError,
  validateSchemaGraph,
} from '../src/internal/schema-model';
import {
  fakeHostInvocation,
  hostInvocationResult,
  sdkInvocationMetadata,
} from './invocationMetadataTestSupport';
import { takeDroppedImports } from './mocks/importAbort';

const graph = (root: bridge.SchemaType): bridge.SchemaGraph => ({ defs: new Map(), root });
const streamFailures = [
  { tag: 'cancelled' },
  { tag: 'abandoned' },
  { tag: 'resource-exhausted' },
  { tag: 'failed', val: 'source failed' },
] satisfies ByteStreamFailure[];

describe('public bridge runtime', () => {
  it('validates equivalent cross-graph schemas and their values', () => {
    const stringGraph = graph(bridge.t.string());
    const otherStringGraph = graph(
      bridge.schemaType({ tag: 'string' }, { ...bridge.emptyMetadata(), doc: 'different schema' }),
    );
    const referencedStringGraph = {
      defs: new Map([['example.String', { name: 'DisplayString', body: bridge.t.string() }]]),
      root: bridge.schemaType({ tag: 'ref', id: 'example.String' }),
    };

    expect(
      bridge.typedSchemaValueConforms(stringGraph, {
        graph: stringGraph,
        value: bridge.v.string('ok'),
      }),
    ).toBe(true);
    expect(
      bridge.typedSchemaValueConforms(stringGraph, {
        graph: otherStringGraph,
        value: bridge.v.string('structurally compatible with the expected value'),
      }),
    ).toBe(true);
    expect(
      bridge.typedSchemaValueConforms(stringGraph, {
        graph: referencedStringGraph,
        value: bridge.v.string('referenced schema'),
      }),
    ).toBe(true);
    expect(
      bridge.typedSchemaValueConforms(stringGraph, {
        graph: stringGraph,
        value: bridge.v.bool(true),
      }),
    ).toBe(false);
  });

  it('uses Unicode code-point semantics when validating typed values', () => {
    const textGraph = graph(bridge.schemaType({ tag: 'text', restrictions: { regex: '^.$' } }));

    expect(
      bridge.typedSchemaValueConforms(textGraph, {
        graph: textGraph,
        value: bridge.v.text('😀'),
      }),
    ).toBe(true);
  });

  it('rejects legacy regex escapes outside Unicode-mode ECMAScript', () => {
    const textGraph = graph(bridge.schemaType({ tag: 'text', restrictions: { regex: '^\\1$' } }));

    expect(validateSchemaGraph(textGraph)).toMatchObject([{ code: 'invalid-text-regex' }]);
  });

  it('WIT-round-trips every union discriminator', () => {
    const stringBody = bridge.t.string();
    const recordBody = bridge.t.record([bridge.field('kind', stringBody)]);
    const discriminators: bridge.DiscriminatorRule[] = [
      { tag: 'prefix', val: 'a' },
      { tag: 'suffix', val: 'z' },
      { tag: 'contains', val: 'mid' },
      { tag: 'regex', val: '^x$' },
      { tag: 'field-equals', val: { fieldName: 'kind', literal: 'x' } },
      { tag: 'field-equals', val: { fieldName: 'kind', literal: undefined } },
      { tag: 'field-absent', val: 'missing' },
    ];
    const unionGraph = graph(
      bridge.schemaType({
        tag: 'union',
        branches: discriminators.map((discriminator, index) => ({
          tag: `case${index}`,
          body: index < 4 ? stringBody : recordBody,
          discriminator,
          metadata: bridge.emptyMetadata(),
        })),
      }),
    );

    expect(bridge.schemaGraphFromWit(bridge.schemaGraphToWit(unionGraph))).toEqual(unionGraph);
  });

  it.each<[string, bridge.SchemaType]>([
    [
      'text',
      bridge.schemaType({
        tag: 'text',
        restrictions: { languages: ['en'], minLength: 1, maxLength: 4, regex: '^x' },
      }),
    ],
    [
      'binary',
      bridge.schemaType({
        tag: 'binary',
        restrictions: { mimeTypes: ['image/png'], minBytes: 1, maxBytes: 8 },
      }),
    ],
    ['path', bridge.t.path({ direction: 'input', kind: 'file', allowedExtensions: ['txt'] })],
    ['url', bridge.t.url({ allowedSchemes: ['https'], allowedHosts: ['golem.cloud'] })],
    ['secret', bridge.t.secret(bridge.t.u8(), { category: 'key' })],
    ['enum', bridge.t.enum(['a', 'b'])],
    ['flags', bridge.t.flags(['a', 'b'])],
    [
      'variant',
      bridge.t.variant([bridge.variantCase('a'), bridge.variantCase('b', bridge.t.string())]),
    ],
    ['tuple', bridge.t.tuple([bridge.t.string(), bridge.t.u8()])],
    ['map', bridge.t.map(bridge.t.string(), bridge.t.u8())],
    ['option', bridge.t.option(bridge.t.string())],
    ['result', bridge.t.result(bridge.t.string(), bridge.t.u8())],
    ['fixed-list', bridge.t.fixedList(bridge.t.u8(), 2)],
    ['future', bridge.schemaType({ tag: 'future', element: bridge.t.string() })],
    ['stream', bridge.schemaType({ tag: 'stream', element: bridge.t.string() })],
  ])('WIT-round-trips the %s structural kind', (_kind, root) => {
    const nativeGraph = graph(root);
    expect(bridge.schemaGraphFromWit(bridge.schemaGraphToWit(nativeGraph))).toEqual(nativeGraph);
  });

  it('provides lazy definition-independent tool transport and model conversion', async () => {
    const runtime = bridge.createToolClientRuntime('git');
    expect(ToolRpc).not.toHaveBeenCalled();
    const wire = bridge.typedSchemaValueToWit({
      graph: { defs: new Map(), root: bridge.t.string() },
      value: bridge.v.string('ok'),
    });
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return {
        invokeAndAwait: vi.fn(() => Promise.resolve({ result: wire })),
      } as never;
    });
    const invocation = runtime.start(
      ['status'],
      {
        graph: { defs: new Map(), root: bridge.t.tuple([]) },
        value: bridge.v.tuple([]),
      },
      undefined,
      false,
      false,
    );
    const result = await bridge.resultFromSettledToolResult(invocation.settledResult);
    expect(result.result?.value).toEqual(bridge.v.string('ok'));
    expect(ToolRpc).toHaveBeenCalledWith('git');
  });

  it('keeps tool RPC construction failures recoverable before opening stream attachments', () => {
    const error = { tag: 'protocol-error', val: 'invalid tool name' } as const;
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      throw error;
    });
    const transport = bridge.createToolClientTransport('invalid name');

    let failure: unknown;
    try {
      transport.start([], {} as never, undefined, false, false);
    } catch (caught) {
      failure = caught;
    }

    expect(failure).toBe(error);
    expect(createStdin).not.toHaveBeenCalled();
  });

  it('stops a blocked stdin source when the host closes consumption', async () => {
    let closeConsumption!: () => void;
    const consumptionClosed = new Promise<void>((resolve) => {
      closeConsumption = resolve;
    });
    const writer = {
      write: vi.fn().mockResolvedValue(undefined),
      finish: vi.fn().mockResolvedValue(undefined),
      fail: vi.fn().mockResolvedValue(undefined),
    };
    vi.mocked(createStdin).mockReturnValue([
      writer,
      {},
      { wait: vi.fn(() => consumptionClosed) },
    ] as never);
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return {
        invokeAndAwait: vi.fn(() => new Promise<never>(() => {})),
      } as never;
    });
    const cancelSource = vi.fn();
    let markReadStarted!: () => void;
    const readStarted = new Promise<void>((resolve) => {
      markReadStarted = resolve;
    });
    const source = new ReadableStream<Uint8Array>({
      pull() {
        markReadStarted();
        return new Promise(() => undefined);
      },
      cancel: cancelSource,
    });

    bridge.createToolClientTransport('blocked-stdin').start([], {} as never, source, false, false);
    await readStarted;
    closeConsumption();

    await vi.waitFor(() => expect(cancelSource).toHaveBeenCalledOnce(), { timeout: 100 });
  });

  it('starts the stdin pump before result completion and skips empty source chunks', async () => {
    const callOrder: string[] = [];
    const getResult = vi.fn(() => {
      callOrder.push('result');
      return new Promise<never>(() => {});
    });
    const writer = {
      write: vi.fn().mockResolvedValue(undefined),
      finish: vi.fn().mockResolvedValue(undefined),
      fail: vi.fn().mockResolvedValue(undefined),
    };
    vi.mocked(createStdin).mockReturnValue([
      writer,
      {},
      { wait: vi.fn(() => new Promise(() => undefined)) },
    ] as never);
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return {
        invokeAndAwait: getResult,
      } as never;
    });
    const source = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new Uint8Array());
        controller.enqueue(Uint8Array.of(1, 2));
        controller.close();
      },
    });
    const getReader = source.getReader.bind(source);
    vi.spyOn(source, 'getReader').mockImplementationOnce(() => {
      callOrder.push('stdin');
      return getReader();
    });

    bridge
      .createToolClientTransport('empty-stdin-chunk')
      .start([], {} as never, source, false, false);

    await vi.waitFor(() => expect(callOrder).toEqual(['stdin', 'result']));
    await vi.waitFor(() => expect(writer.finish).toHaveBeenCalledOnce());
    expect(writer.write).toHaveBeenCalledOnce();
    expect(writer.write).toHaveBeenCalledWith(Uint8Array.of(1, 2));
    expect(writer.fail).not.toHaveBeenCalled();
  });

  it.each(streamFailures)('preserves a typed $tag stdin source failure', async (failure) => {
    const writer = {
      write: vi.fn().mockResolvedValue(undefined),
      finish: vi.fn().mockResolvedValue(undefined),
      fail: vi.fn().mockResolvedValue(undefined),
    };
    vi.mocked(createStdin).mockReturnValue([
      writer,
      {},
      { wait: vi.fn(() => new Promise(() => undefined)) },
    ] as never);
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return {
        invokeAndAwait: vi.fn(() => new Promise<never>(() => {})),
      } as never;
    });
    const source = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.error(new bridge.ToolStreamError(failure));
      },
    });

    bridge.createToolClientTransport('failed-stdin').start([], {} as never, source, false, false);

    await vi.waitFor(() => expect(writer.fail).toHaveBeenCalledWith(failure));
  });

  it('maps an unknown stdin source exception to generic failure', async () => {
    const writer = {
      write: vi.fn().mockResolvedValue(undefined),
      finish: vi.fn().mockResolvedValue(undefined),
      fail: vi.fn().mockResolvedValue(undefined),
    };
    vi.mocked(createStdin).mockReturnValue([
      writer,
      {},
      { wait: vi.fn(() => new Promise(() => undefined)) },
    ] as never);
    vi.mocked(ToolRpc).mockImplementationOnce(function () {
      return {
        invokeAndAwait: vi.fn(() => new Promise<never>(() => {})),
      } as never;
    });
    const source = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.error(new Error('unknown source failure'));
      },
    });

    bridge.createToolClientTransport('failed-stdin').start([], {} as never, source, false, false);

    await vi.waitFor(() =>
      expect(writer.fail).toHaveBeenCalledWith({
        tag: 'failed',
        val: 'unknown source failure',
      }),
    );
  });

  it('forwards cancellation to a transport invocation whose cancel method uses its receiver', () => {
    const rawInvocation = {
      cancelled: false,
      settledResult: new Promise<never>(() => {}),
      cancel() {
        this.cancelled = true;
      },
    };
    const runtime = bridge.createToolClientRuntime('receiver-bound-cancel', {
      start: () => rawInvocation,
    });

    runtime
      .start(
        [],
        {
          graph: { defs: new Map(), root: bridge.t.tuple([]) },
          value: bridge.v.tuple([]),
        },
        undefined,
        false,
      )
      .cancel();

    expect(rawInvocation.cancelled).toBe(true);
  });

  it('keeps stdout independently consumable when structured result decoding fails', async () => {
    const close = vi.fn().mockResolvedValue({ done: true, value: undefined });
    const next = vi
      .fn()
      .mockResolvedValueOnce({
        done: false,
        value: { tag: 'ok', val: Uint8Array.of(1, 2) },
      })
      .mockResolvedValue({ done: true, value: undefined });
    const stdout = {
      [Symbol.asyncIterator]: () => ({
        next,
        return: close,
      }),
    };
    const runtime = bridge.createToolClientRuntime('broken-result', {
      start: () => ({
        settledResult: Promise.resolve({
          status: 'fulfilled',
          value: {
            result: {
              graph: { typeNodes: [], defs: [], root: 0 },
              value: { valueNodes: [], root: 0 },
            },
          },
        }),
        stdout,
        cancel: vi.fn(),
      }),
    });

    const invocation = runtime.start(
      [],
      {
        graph: { defs: new Map(), root: bridge.t.tuple([]) },
        value: bridge.v.tuple([]),
      },
      undefined,
      true,
    );
    await expect(bridge.resultFromSettledToolResult(invocation.settledResult)).rejects.toThrow();
    const chunks = [];
    for await (const item of invocation.stdout!) chunks.push(item);
    expect(chunks).toEqual([{ tag: 'ok', val: Uint8Array.of(1, 2) }]);
    expect(close).not.toHaveBeenCalled();
  });

  it('transfers stdout ownership when structured tool result decoding succeeds', async () => {
    const close = vi.fn().mockResolvedValue({ done: true, value: undefined });
    const stdout = {
      [Symbol.asyncIterator]: () => ({
        next: vi.fn().mockResolvedValue({ done: true, value: undefined }),
        return: close,
      }),
    };
    const typed = {
      graph: { defs: new Map(), root: bridge.t.string() },
      value: bridge.v.string('ok'),
    };
    const runtime = bridge.createToolClientRuntime('valid-result', {
      start: () => ({
        settledResult: Promise.resolve({
          status: 'fulfilled',
          value: { result: bridge.typedSchemaValueToWit(typed) },
        }),
        stdout,
        cancel: vi.fn(),
      }),
    });

    const invocation = runtime.start(
      [],
      {
        graph: { defs: new Map(), root: bridge.t.tuple([]) },
        value: bridge.v.tuple([]),
      },
      undefined,
      true,
    );
    await expect(bridge.resultFromSettledToolResult(invocation.settledResult)).resolves.toEqual({
      result: typed,
    });
    expect(invocation.stdout).toBe(stdout);
    expect(close).not.toHaveBeenCalled();
  });

  it('splits declared custom errors from stable RPC errors', () => {
    const typed = {
      graph: { defs: new Map(), root: bridge.t.string() },
      value: bridge.v.string('bad'),
    };
    expect(
      bridge.splitToolRpcError(
        {
          tag: 'remote-tool-error',
          val: {
            tag: 'custom-error',
            val: { name: 'failed', payload: bridge.typedSchemaValueToWit(typed) },
          },
        },
        (name, payload) => ({ name, value: payload.value }),
      ),
    ).toEqual({ tag: 'tool', error: { name: 'failed', value: bridge.v.string('bad') } });
    expect(bridge.splitToolRpcError({ tag: 'denied', val: 'no' }, () => 'unused')).toEqual({
      tag: 'rpc',
      error: { tag: 'denied', val: 'no' },
    });
  });

  it('guards and splits host-thrown RPC values', () => {
    const custom = {
      tag: 'remote-tool-error',
      val: {
        tag: 'custom-error',
        val: {
          name: 'failed',
          payload: bridge.typedSchemaValueToWit({
            graph: { defs: new Map(), root: bridge.t.string() },
            value: bridge.v.string('bad'),
          }),
        },
      },
    } satisfies RpcError;
    for (const error of [custom, { tag: 'denied', val: 'no' } satisfies RpcError]) {
      expect(bridge.isRpcError(error)).toBe(true);
      expect(bridge.splitToolRpcError(error, (_name, payload) => payload.value).tag).toBe(
        error === custom ? 'tool' : 'rpc',
      );
    }
    for (const malformed of [
      null,
      {},
      { tag: 'denied' },
      { tag: 'denied', val: 1 },
      { tag: 'remote-tool-error', val: { tag: 'invalid-input' } },
    ]) {
      expect(bridge.isRpcError(malformed)).toBe(false);
    }
  });

  it('does not classify an array with attached properties as a host RPC error record', () => {
    const malformed = Object.assign([], { tag: 'denied', val: 'no' });

    expect(bridge.isRpcError(malformed)).toBe(false);
  });

  it('does not classify a sparse invalid-command-path carrier as a host RPC error', () => {
    const path = new Array<string>(1);
    const malformed = {
      tag: 'remote-tool-error',
      val: { tag: 'invalid-command-path', val: path },
    };

    expect(bridge.isRpcError(malformed)).toBe(false);
  });

  it('does not classify malformed custom-error typed payloads as host RPC errors', () => {
    const malformed = {
      tag: 'remote-tool-error',
      val: { tag: 'custom-error', val: { name: 'broken', payload: { graph: null, value: null } } },
    };

    expect(bridge.isRpcError(malformed)).toBe(false);
  });

  it('does not consume an owned custom-error payload while classifying it', () => {
    const raw = { [Symbol.dispose]: vi.fn() };
    const payload = {
      graph: bridge.schemaGraphToWit({
        defs: new Map(),
        root: bridge.t.secret(bridge.t.string()),
      }),
      value: {
        valueNodes: [{ tag: 'secret-value' as const, val: raw as never }],
        root: 0,
      },
    };
    const error = {
      tag: 'remote-tool-error',
      val: { tag: 'custom-error', val: { name: 'secret', payload } },
    } as unknown as RpcError;

    expect(bridge.isRpcError(error)).toBe(true);
    expect(payload.value.valueNodes[0].val).toBe(raw);
    expect(bridge.splitToolRpcError(error, (_name, decoded) => decoded.value.tag)).toEqual({
      tag: 'tool',
      error: 'secret',
    });
  });

  it('forwards an SDK-owned permission card through the generated-client bridge exactly once', () => {
    const raw = fakeRawCard({ id: 'imported-card' }) as never;
    const lifted = bridge.schemaValueFromWit({
      valueNodes: [{ tag: 'permission-card-handle', val: raw }],
      root: 0,
    });
    const card = compileSchema(s.permissionCard({ polymorphic: false })).fromValue(
      lifted,
    ) as PermissionCard;
    const encoded = bridge.schemaValueToWit(bridge.permissionCardToSchemaValue(card));
    expect(encoded.valueNodes[encoded.root]).toEqual({ tag: 'permission-card-handle', val: raw });
    expect(card.isMoved()).toBe(true);
    expect(() => bridge.schemaValueToWit(bridge.permissionCardToSchemaValue(card))).toThrow(
      /already transferred/,
    );
  });

  it('keeps bridge capability conversions opaque and affine', () => {
    const assertOpaque = (handle: unknown) => {
      expect((handle as { take?: unknown }).take).toBeUndefined();
      expect((handle as { withHandle?: unknown }).withHandle).toBeUndefined();
      expect((handle as { isPresent?: unknown }).isPresent).toBeUndefined();
    };

    const secretRaw = { id: 'secret' } as never;
    const secret = bridge.secretHandleToSchemaValue(secretRaw);
    assertOpaque(secret.handle);
    expect(() => bridge.secretHandleToSchemaValue(secretRaw)).toThrow(/already owned/);
    expect(() =>
      bridge.schemaValueFromWit({
        valueNodes: [{ tag: 'secret-value', val: secretRaw }],
        root: 0,
      }),
    ).toThrow(/already owned/);
    expect(bridge.secretHandleFromSchemaValue(secret)).toBe(secretRaw);
    expect(() => bridge.secretHandleFromSchemaValue(secret)).toThrow(/already consumed/);
    expect(() => bridge.secretHandleToSchemaValue(secretRaw)).not.toThrow();

    const cardRaw = fakeRawCard({ id: 'permission-card' }) as never;
    const ownerCard = permissionCardFromRaw(cardRaw);
    const card = bridge.permissionCardToSchemaValue(ownerCard);
    if (card.tag !== 'permission-card') throw new Error('expected permission-card');
    assertOpaque(card.handle);
    expect(() => permissionCardFromRaw(cardRaw)).toThrow(/already owned/);
    expect(() =>
      bridge.schemaValueFromWit({
        valueNodes: [{ tag: 'permission-card-handle', val: cardRaw }],
        root: 0,
      }),
    ).toThrow(/already owned/);
    // Decoding never moves the resource of a card into a second card.
    expect(() => bridge.permissionCardFromSchemaValue(card)).toThrow(
      /already held by another card/,
    );
    expect(rawOfPermissionCard(ownerCard)).toBe(cardRaw);
    const lowered = bridge.schemaValueToWit(card);
    expect(ownerCard.isMoved()).toBe(true);
    expect(
      rawOfPermissionCard(bridge.permissionCardFromSchemaValue(bridge.schemaValueFromWit(lowered))),
    ).toBe(cardRaw);

    const quotaRaw = { id: 'quota-token' } as never;
    const quotaValue = bridge.schemaValueFromWit({
      valueNodes: [{ tag: 'quota-token-handle', val: quotaRaw }],
      root: 0,
    });
    expect(quotaValue.tag).toBe('quota-token');
    if (quotaValue.tag !== 'quota-token') throw new Error('expected quota-token');
    assertOpaque(quotaValue.handle);
    const quotaAliasTree = {
      valueNodes: [{ tag: 'quota-token-handle' as const, val: quotaRaw }],
      root: 0,
    };
    expect(() => bridge.schemaValueFromWit(quotaAliasTree)).toThrow(/already owned/);

    let fakeKey: unknown;
    const fakeToken = {
      _toSchemaValue: (key: unknown) => {
        fakeKey = key;
        return quotaValue;
      },
    } as never;
    expect(() => bridge.quotaTokenToSchemaValue(fakeToken)).toThrow(/invalid quota token/);
    expect(fakeKey).toBeUndefined();

    let intercepted = false;
    const quotaClass = bridge.QuotaToken as unknown as Record<string, unknown>;
    const quotaPrototype = bridge.QuotaToken.prototype as unknown as Record<string, unknown>;
    quotaClass._fromSchemaValue = () => {
      intercepted = true;
    };
    quotaPrototype._toSchemaValue = () => {
      intercepted = true;
    };
    try {
      const token = bridge.quotaTokenFromSchemaValue(quotaValue);
      const alias = bridge.quotaTokenFromSchemaValue(quotaValue);
      const encoded = bridge.quotaTokenToSchemaValue(token);
      expect(intercepted).toBe(false);
      const wire = bridge.schemaValueToWit(encoded);
      expect(() =>
        bridge.schemaValueFromWit({
          valueNodes: [{ tag: 'quota-token-handle', val: quotaRaw }],
          root: 0,
        }),
      ).toThrow(/already owned/);
      expect(bridge.schemaValueFromWit(wire).tag).toBe('quota-token');
      expect(() => bridge.schemaValueToWit(bridge.quotaTokenToSchemaValue(alias))).toThrow(
        /already transferred/,
      );
    } finally {
      delete quotaClass._fromSchemaValue;
      delete quotaPrototype._toSchemaValue;
    }
  });

  it('rejects custom-error payloads whose rich value records are malformed', () => {
    const payload = {
      graph: bridge.schemaGraphToWit({
        defs: new Map(),
        root: bridge.schemaType({ tag: 'binary', restrictions: {} }),
      }),
      value: {
        valueNodes: [{ tag: 'binary-value' as const, val: null as never }],
        root: 0,
      },
    };
    const error = {
      tag: 'remote-tool-error',
      val: { tag: 'custom-error', val: { name: 'broken', payload } },
    } as unknown as RpcError;

    expect(() => bridge.typedSchemaValueFromWit(payload)).toThrow();
    expect(bridge.isRpcError(error)).toBe(false);
  });

  it('rejects out-of-range wire datetimes without consuming an owned sibling', () => {
    const raw = { [Symbol.dispose]: vi.fn() };
    const payload = {
      graph: bridge.schemaGraphToWit({
        defs: new Map(),
        root: bridge.t.tuple([bridge.t.secret(bridge.t.string()), bridge.t.datetime()]),
      }),
      value: {
        valueNodes: [
          { tag: 'tuple-value' as const, val: [1, 2] },
          { tag: 'secret-value' as const, val: raw as never },
          {
            tag: 'datetime-value' as const,
            val: { seconds: 0n, nanoseconds: 1_000_000_000 },
          },
        ],
        root: 0,
      },
    };
    const error = {
      tag: 'remote-tool-error',
      val: { tag: 'custom-error', val: { name: 'broken', payload } },
    } as unknown as RpcError;

    expect.soft(bridge.isRpcError(error)).toBe(false);
    expect.soft(payload.value.valueNodes[1].val).toBe(raw);
    expect.soft(() => bridge.typedSchemaValueFromWit(payload)).toThrow(/datetime/i);
    expect.soft(payload.value.valueNodes[1].val).toBe(raw);
  });

  it('releases an owned quota token when typed decoding rejects the graph', () => {
    const raw = { [Symbol.dispose]: vi.fn() };
    const payload = {
      graph: { typeNodes: [], defs: [], root: 0 },
      value: {
        valueNodes: [{ tag: 'quota-token-handle' as const, val: raw as never }],
        root: 0,
      },
    };
    const error = {
      tag: 'remote-tool-error',
      val: { tag: 'custom-error', val: { name: 'broken', payload } },
    } as unknown as RpcError;

    expect(bridge.isRpcError(error)).toBe(false);
    expect(payload.value.valueNodes[0].val).toBe(raw);
    expect(() => bridge.typedSchemaValueFromWit(payload)).toThrow(/type node index/i);
    expect(payload.value.valueNodes[0].val).toBeUndefined();
  });

  it('wraps malformed raw agent output with agent and method context', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    expect(remote.actorId).toBe(remote.agentId);
    const { actorId } = remote;
    await expect(actorId()).resolves.toBe(await remote.agentId());
    expect(Object.getOwnPropertyDescriptor(remote, 'actorId')?.enumerable).toBe(false);
    expect({ ...remote }).not.toHaveProperty('actorId');
    expect(JSON.parse(JSON.stringify(remote))).toEqual({ target: remote.target });
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    rpc.invokeAndAwait.mockResolvedValue(
      hostInvocationResult({ tag: 'not-a-schema-value' } as unknown as SchemaValueTree),
    );
    await expect(remote.invokeAndAwait('broken', bridge.v.tuple([]))).rejects.toMatchObject({
      _tag: 'RemoteOutputError',
      message: expect.stringContaining('.broken returned an invalid schema value'),
    });
  });

  it.each<{
    raw: AgentRpcError;
    mapped: bridge.RemoteCallErrorCause;
  }>([
    {
      raw: { tag: 'protocol-error', val: 'bad protocol' },
      mapped: { tag: 'protocol-error', details: 'bad protocol' },
    },
    {
      raw: { tag: 'denied', val: 'not allowed' },
      mapped: { tag: 'denied', details: 'not allowed' },
    },
    {
      raw: { tag: 'not-found', val: 'missing target' },
      mapped: { tag: 'not-found', details: 'missing target' },
    },
    {
      raw: { tag: 'remote-internal-error', val: 'remote failure' },
      mapped: { tag: 'remote-internal-error', details: 'remote failure' },
    },
    {
      raw: { tag: 'remote-agent-error', val: { tag: 'invalid-input', val: 'bad input' } },
      mapped: {
        tag: 'remote-agent-error',
        error: { tag: 'invalid-input', details: 'bad input' },
      },
    },
    {
      raw: { tag: 'remote-agent-error', val: { tag: 'invalid-method', val: 'bad method' } },
      mapped: {
        tag: 'remote-agent-error',
        error: { tag: 'invalid-method', details: 'bad method' },
      },
    },
    {
      raw: { tag: 'remote-agent-error', val: { tag: 'invalid-type', val: 'bad type' } },
      mapped: {
        tag: 'remote-agent-error',
        error: { tag: 'invalid-type', details: 'bad type' },
      },
    },
    {
      raw: {
        tag: 'remote-agent-error',
        val: { tag: 'invalid-agent-id', val: 'bad agent id' },
      },
      mapped: {
        tag: 'remote-agent-error',
        error: { tag: 'invalid-agent-id', details: 'bad agent id' },
      },
    },
    {
      raw: { tag: 'cancelled', val: 'withdrawn' },
      mapped: { tag: 'cancelled', details: 'withdrawn' },
    },
    {
      raw: { tag: 'reentrant-call', val: 'self' },
      mapped: { tag: 'reentrant-call', details: 'self' },
    },
  ])('maps $raw.tag agent RPC failures to the public cause model', async ({ raw, mapped }) => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    rpc.invokeAndAwait.mockRejectedValue(raw);

    await expect(remote.invokeAndAwait('broken', bridge.v.tuple([]))).rejects.toMatchObject({
      _tag: 'RemoteCallError',
      cause: mapped,
    });
  });

  it('returns the handle of a scheduled invocation without a scope card', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      schedule: ReturnType<typeof vi.fn>;
    };
    const raw = fakeHostInvocation();
    raw.status.mockResolvedValue('scheduled');
    raw.await_.mockResolvedValue({
      tag: 'agent',
      val: { valueNodes: [{ tag: 'u32-value', val: 7 }], root: 0 },
    });
    rpc.schedule.mockResolvedValue(raw);
    const at = { seconds: 1n, nanoseconds: 0 };

    const scheduled = await remote.schedule(at, 'run', bridge.v.tuple([]));
    expect(rpc.schedule).toHaveBeenCalledWith(at, 'run', expect.anything());
    expect(rpc.schedule.mock.calls[0]).toHaveLength(3);
    expect(scheduled).toBeInstanceOf(bridge.Invocation);
    expect(scheduled.id).toEqual(sdkInvocationMetadata().invocationId);
    await expect(scheduled.status()).resolves.toBe('scheduled');
    await expect(scheduled.awaitResult()).resolves.toEqual(bridge.v.u32(7));
    await expect(scheduled.cancel()).resolves.toBe(true);
  });

  it('maps handle failures to the public cause model', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      trigger: ReturnType<typeof vi.fn>;
    };
    const raw = fakeHostInvocation();
    raw.status.mockRejectedValue({ tag: 'not-found', val: 'gone' });
    raw.await_.mockRejectedValue({ tag: 'cancelled', val: 'withdrawn' });
    raw.cancel.mockRejectedValue({ tag: 'denied', val: 'not the starter' });
    rpc.trigger.mockResolvedValue(raw);

    const invocation = await remote.trigger('run', bridge.v.tuple([]));
    await expect(invocation.status()).rejects.toMatchObject({
      _tag: 'RemoteCallError',
      cause: { tag: 'not-found', details: 'gone' },
    });
    await expect(invocation.awaitResult()).rejects.toMatchObject({
      _tag: 'RemoteCallError',
      cause: { tag: 'cancelled', details: 'withdrawn' },
    });
    await expect(invocation.cancel()).rejects.toMatchObject({
      _tag: 'RemoteCallError',
      cause: { tag: 'denied', details: 'not the starter' },
    });
  });

  it('detaches from a handle await when its signal aborts', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      trigger: ReturnType<typeof vi.fn>;
    };
    const raw = fakeHostInvocation();
    raw.await_.mockReturnValue(new Promise<never>(() => {}));
    rpc.trigger.mockResolvedValue(raw);
    const invocation = await remote.trigger('run', bridge.v.tuple([]));
    takeDroppedImports();

    const aborted = new AbortController();
    aborted.abort(new Error('not started'));
    await expect(invocation.awaitResult({ signal: aborted.signal })).rejects.toThrow('not started');
    expect(raw.await_).not.toHaveBeenCalled();

    const controller = new AbortController();
    const pending = invocation.awaitResult({ signal: controller.signal });
    await vi.waitFor(() => expect(raw.await_).toHaveBeenCalledOnce());
    controller.abort(new Error('detached'));
    await expect(pending).rejects.toThrow('detached');
    expect(takeDroppedImports()).toBe(1);
    expect(raw.cancel).not.toHaveBeenCalled();
  });

  it('releases the host handle once for every view of a disposed handle', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      trigger: ReturnType<typeof vi.fn>;
    };
    const raw = { ...fakeHostInvocation(), [Symbol.dispose]: vi.fn() };
    rpc.trigger.mockResolvedValue(raw);
    const invocation = await remote.trigger('run', bridge.v.tuple([]));
    const view = mapInvocation(invocation, (value) => value);

    view[Symbol.dispose]();
    expect(raw[Symbol.dispose]).toHaveBeenCalledOnce();
    view[Symbol.dispose]();
    invocation[Symbol.dispose]();
    expect(raw[Symbol.dispose]).toHaveBeenCalledOnce();

    expect(view.id).toEqual(sdkInvocationMetadata().invocationId);
    for (const handle of [invocation, view]) {
      await expect(handle.status()).rejects.toThrow('handle was disposed');
      await expect(handle.awaitResult()).rejects.toThrow('handle was disposed');
      await expect(handle.cancel()).rejects.toThrow('handle was disposed');
    }
    expect(raw.status).not.toHaveBeenCalled();
    expect(raw.await_).not.toHaveBeenCalled();
    expect(raw.cancel).not.toHaveBeenCalled();
  });

  it('releases the host handle of a disposed handle after its pending call settles', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      trigger: ReturnType<typeof vi.fn>;
    };
    const raw = { ...fakeHostInvocation(), [Symbol.dispose]: vi.fn() };
    let finish!: (output: Awaited<ReturnType<typeof raw.await_>>) => void;
    raw.await_.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    rpc.trigger.mockResolvedValue(raw);
    const invocation = await remote.trigger('run', bridge.v.tuple([]));

    const pending = invocation.awaitResult();
    await vi.waitFor(() => expect(raw.await_).toHaveBeenCalledOnce());
    invocation[Symbol.dispose]();
    expect(raw[Symbol.dispose]).not.toHaveBeenCalled();
    await expect(invocation.status()).rejects.toThrow('handle was disposed');

    finish({ tag: 'agent', val: { valueNodes: [{ tag: 'u32-value', val: 7 }], root: 0 } });
    await expect(pending).resolves.toEqual(bridge.v.u32(7));
    expect(raw[Symbol.dispose]).toHaveBeenCalledOnce();
  });

  it('returns unit output from an awaited agent invocation', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    rpc.invokeAndAwait.mockResolvedValue(hostInvocationResult());

    await expect(remote.invokeAndAwait('ping', bridge.v.tuple([]))).resolves.toBeUndefined();
  });

  it('passes a recursively nested native stream to an awaited agent invocation', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    rpc.invokeAndAwait.mockResolvedValue(hostInvocationResult());
    const source = (async function* () {})();
    const params = bridge.v.record([
      bridge.v.option(
        bridge.v.list([
          bridge.v.stream(new GuestSchemaValueStreamHandle({ kind: 'native', value: source })),
        ]),
      ),
    ]);

    await remote.invokeAndAwait('consume', params);

    const tree = rpc.invokeAndAwait.mock.calls[0][1];
    const streamNode = tree.valueNodes.find((node: { tag: string }) => node.tag === 'stream-value');
    expect(streamNode).toMatchObject({ tag: 'stream-value' });
    expect(streamNode.val).toMatchObject({ reader: source });
  });

  it('preserves declared producer failure when an explicit signal drops the held import', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    rpc.invokeAndAwait.mockReturnValue(new Promise<never>(() => {}));
    const controller = new AbortController();
    const source = (async function* () {
      yield bridge.schemaValueToWit(bridge.v.u32(47));
      throw controller.signal.reason;
    })();
    takeDroppedImports();
    const pending = remote.invokeAndAwait(
      'consume',
      bridge.v.stream(new GuestSchemaValueStreamHandle({ kind: 'native', value: source })),
      controller.signal,
    );
    await vi.waitFor(() => expect(rpc.invokeAndAwait).toHaveBeenCalledOnce());
    const tree = rpc.invokeAndAwait.mock.calls[0][1];
    const node = tree.valueNodes[tree.root];
    const [items, outcome] = await SchemaValueStream.unwrap(node.val);
    const iterator = items[Symbol.asyncIterator]();
    expect(await iterator.next()).toMatchObject({ done: false });
    controller.abort(new Error('input cancelled'));
    await expect(pending).rejects.toBe(controller.signal.reason);
    expect(takeDroppedImports()).toBe(1);
    expect(await iterator.next()).toEqual({ done: true, value: undefined });
    await expect(outcome).resolves.toMatchObject({ tag: 'err', val: { tag: 'failed' } });
  });

  it('aborts during native wrapping before starting RPC and disposes the wrapped input', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    const dispose = vi.fn();
    const wrapped = { [Symbol.dispose]: dispose } as unknown as SchemaValueStream;
    let release!: (stream: SchemaValueStream) => void;
    const wrap = vi.spyOn(SchemaValueStream, 'wrap').mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          release = resolve;
        }),
    );
    const controller = new AbortController();
    const reason = new Error('aborted while wrapping');
    const stream = bridge.AgentStream.from<number>([]);
    const codec: bridge.SchemaCodec = {
      graph: graph(bridge.t.u32()),
      toValue: (value) => bridge.v.u32(value as number),
      fromValue: () => 0,
    };
    try {
      const pending = bridge.withNativeStreamScope(
        () => bridge.v.stream(bridge.agentStreamToHandle(stream, codec)),
        (value) => remote.invokeAndAwait('consume', value, controller.signal),
      );
      await vi.waitFor(() => expect(wrap).toHaveBeenCalledOnce());
      controller.abort(reason);
      await expect(pending).rejects.toBe(reason);
      expect(rpc.invokeAndAwait).not.toHaveBeenCalled();
      expect(dispose).not.toHaveBeenCalled();
      release(wrapped);
      await vi.waitFor(() => expect(dispose).toHaveBeenCalledOnce());
      await expect(stream.next()).rejects.toThrow('transferred');
    } finally {
      wrap.mockRestore();
    }
  });

  it('lifts only host permission-card resources and gives a lifted handle to one card', () => {
    // Authority stays host-enforced: the decode paths of the public bridge never turn
    // plain data into a card, and never wrap one lifted handle in two card objects.
    expect(() =>
      bridge.schemaValueFromWit({
        valueNodes: [{ tag: 'permission-card-handle', val: { forged: true } as never }],
        root: 0,
      }),
    ).toThrow(/not a host permission-card resource/);

    const raw = fakeRawCard({ id: 'lifted-once' }) as never;
    const lifted = bridge.schemaValueFromWit({
      valueNodes: [{ tag: 'permission-card-handle', val: raw }],
      root: 0,
    });
    const card = bridge.permissionCardFromSchemaValue(lifted);
    expect(rawOfPermissionCard(card)).toBe(raw);
    expect(() => bridge.permissionCardFromSchemaValue(lifted)).toThrow(
      /already held by another card/,
    );
    expect(() => bridge.permissionCardToSchemaValue({} as PermissionCard)).toThrow(
      /Expected a PermissionCard/,
    );
  });

  it('keeps polymorphic bridge conversions to template cards', () => {
    const raw = fakeRawCard({ id: 'template-card' }) as never;
    const template = polymorphicPermissionCardFromRaw(raw);
    const concrete = permissionCardFromRaw(fakeRawCard({ id: 'concrete-card' }));
    expect(() =>
      bridge.polymorphicPermissionCardToSchemaValue(
        concrete as unknown as PolymorphicPermissionCard,
      ),
    ).toThrow(/Expected a PolymorphicPermissionCard/);
    expect(() => bridge.permissionCardToSchemaValue(template as unknown as PermissionCard)).toThrow(
      /Expected a PermissionCard/,
    );

    const value = bridge.polymorphicPermissionCardToSchemaValue(template);
    expect(() => bridge.polymorphicPermissionCardFromSchemaValue(value)).toThrow(
      /already held by another card/,
    );
    const lifted = bridge.schemaValueFromWit(bridge.schemaValueToWit(value));
    expect(template.isMoved()).toBe(true);
    const decoded = bridge.polymorphicPermissionCardFromSchemaValue(lifted);
    expect(decoded).toBeInstanceOf(PolymorphicPermissionCard);
    expect(rawOfPermissionCard(decoded)).toBe(raw);
    expect(() => bridge.polymorphicPermissionCardFromSchemaValue(lifted)).toThrow(
      /already held by another card/,
    );
    expect(() => bridge.polymorphicPermissionCardFromSchemaValue(bridge.v.bool(true))).toThrow(
      /Expected a permission-card schema value/,
    );
  });

  it('checks the scope card before moving argument cards and gives them back on early failure', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    const card = permissionCardFromRaw(fakeRawCard({ id: 'argument-card' }));
    const template = polymorphicPermissionCardFromRaw(fakeRawCard({ id: 'template-argument' }));
    const params = () =>
      bridge.v.record([
        bridge.permissionCardToSchemaValue(card),
        bridge.polymorphicPermissionCardToSchemaValue(template),
      ]);

    const released = scopeCardFromRaw(fakeRawCard({ id: 'released-scope' }));
    released.release();
    await expect(remote.invokeAndAwait('run', params(), undefined, released)).rejects.toThrow(
      /already been released/,
    );
    expect(card.isMoved()).toBe(false);
    await expect(
      remote.invokeAndAwait('run', params(), undefined, card as unknown as bridge.ScopeCard),
    ).rejects.toThrow(/expected a ScopeCard/);
    expect(card.isMoved()).toBe(false);

    // Aborting while the input is encoded fails before the host call; the lowered
    // argument card goes back to its card instead of being disposed.
    const controller = new AbortController();
    const scope = scopeCardFromRaw(fakeRawCard({ id: 'live-scope' }));
    const pending = remote.invokeAndAwait('run', params(), controller.signal, scope);
    controller.abort();
    await expect(pending).rejects.toThrow();
    expect(card.isMoved()).toBe(false);
    expect(rawOfPermissionCard(card)).toMatchObject({ id: 'argument-card' });
    expect(template.isMoved()).toBe(false);
    expect(rawOfPermissionCard(template)).toMatchObject({ id: 'template-argument' });
    expect(rpc.invokeAndAwait).not.toHaveBeenCalled();
    expect(scope.isMoved()).toBe(false);
  });

  it('disposes all still-owned WIT resources after partial RPC start lowering fails', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    const resources = Array.from({ length: 4 }, () => ({
      owned: true,
      drop: vi.fn(),
      [Symbol.dispose]() {
        if (this.owned) {
          this.owned = false;
          this.drop();
        }
      },
    }));
    Object.setPrototypeOf(resources[3], Object.getPrototypeOf(fakeRawCard()));
    // A cleanup failure must not prevent disposal of later siblings.
    resources[1].drop.mockImplementation(() => {
      throw new Error('cleanup');
    });
    const params = bridge.schemaValueFromWit({
      valueNodes: [
        { tag: 'stream-value', val: resources[0] },
        { tag: 'secret-value', val: resources[1] },
        { tag: 'quota-token-handle', val: resources[2] },
        { tag: 'permission-card-handle', val: resources[3] },
        { tag: 'record-value', val: [0, 1, 2, 3] },
      ],
      root: 4,
    } as unknown as SchemaValueTree);
    const reason = new Error('native lowering failed');
    rpc.invokeAndAwait.mockImplementation(() => {
      resources[0].owned = false; // Native take_handle's consumed sentinel.
      throw reason;
    });
    const unwrap = vi.spyOn(SchemaValueStream, 'unwrap');
    try {
      await expect(remote.invokeAndAwait('consume', params)).rejects.toBe(reason);
      expect(resources[0].drop).not.toHaveBeenCalled();
      for (const resource of resources.slice(1)) expect(resource.drop).toHaveBeenCalledOnce();
      expect(unwrap).not.toHaveBeenCalled();
    } finally {
      unwrap.mockRestore();
    }
  });

  it.each([false, true])(
    'cleans prewrapped forwarded inputs only when RPC start fails (%s)',
    async (fails) => {
      const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
      const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
        invokeAndAwait: ReturnType<typeof vi.fn>;
      };
      const dispose = vi.fn();
      const wrapped = { [Symbol.dispose]: dispose } as unknown as SchemaValueStream;
      const params = bridge.v.stream(
        new GuestSchemaValueStreamHandle({ kind: 'wrapped', value: wrapped }),
      );
      const reason = new Error('start failed');
      rpc.invokeAndAwait.mockImplementation(async () => {
        if (fails) throw reason;
        return hostInvocationResult();
      });
      const pending = remote.invokeAndAwait('forward', params);
      if (fails) {
        await expect(pending).rejects.toBe(reason);
        expect(dispose).toHaveBeenCalledOnce();
      } else {
        await expect(pending).resolves.toBeUndefined();
        expect(dispose).not.toHaveBeenCalled();
      }
    },
  );

  it.each(['trigger', 'schedule'] as const)(
    'rejects native streams at the %s boundary',
    async (boundary) => {
      const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
      const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
        trigger: ReturnType<typeof vi.fn>;
        schedule: ReturnType<typeof vi.fn>;
      };
      const source = (async function* () {})();
      const params = bridge.v.option(
        bridge.v.stream(new GuestSchemaValueStreamHandle({ kind: 'native', value: source })),
      );

      await expect(
        boundary === 'trigger'
          ? remote.trigger('consume', params)
          : remote.schedule({ seconds: 1n, nanoseconds: 0 }, 'consume', params),
      ).rejects.toThrow('native schema value streams require asynchronous encoding');
      expect(rpc.trigger).not.toHaveBeenCalled();
      expect(rpc.schedule).not.toHaveBeenCalled();
    },
  );

  const streamingClient = defineAgentClient({
    name: 'StreamingExample',
    id: { name: z.string() },
    methods: {
      consume: method({ input: { items: s.stream(s.u32()) }, returns: s.u32() }),
      watch: method({ input: {}, returns: s.stream(s.u32()) }),
      watchNested: method({
        input: {},
        returns: s.option(z.array(s.result(s.stream(s.u32()), s.u32()))),
      }),
    },
  });

  it.each([
    ['trigger', 'consume'],
    ['schedule', 'consume'],
    ['trigger', 'watch'],
    ['schedule', 'watch'],
    ['trigger', 'watchNested'],
    ['schedule', 'watchNested'],
  ] as const)(
    'rejects a typed %s of the streaming method %s before the host call',
    async (boundary, name) => {
      const client = await streamingClient.client.upsert({ name: 'one' });
      const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
        trigger: ReturnType<typeof vi.fn>;
        schedule: ReturnType<typeof vi.fn>;
      };
      const input = name === 'consume' ? { items: (async function* () {})() } : {};
      const target = client[name] as unknown as {
        trigger(input: unknown): Promise<unknown>;
        schedule(at: bridge.Datetime, input: unknown): Promise<unknown>;
      };

      const pending =
        boundary === 'trigger'
          ? target.trigger(input)
          : target.schedule({ seconds: 1n, nanoseconds: 0 }, input);
      await expect(pending).rejects.toBeInstanceOf(SchemaEncodeError);
      await expect(pending).rejects.toThrow(
        `Remote agent StreamingExample.${name}: live streams require invoke-and-await`,
      );
      expect(rpc.trigger).not.toHaveBeenCalled();
      expect(rpc.schedule).not.toHaveBeenCalled();
    },
  );

  it('drops an awaited agent call when the caller aborts', async () => {
    const remote = await bridge.upsertRemoteAgent('Example', bridge.v.tuple([]));
    const rpc = (await vi.mocked(WasmRpc.upsert).mock.results.at(-1)!.value) as {
      invokeAndAwait: ReturnType<typeof vi.fn>;
    };
    const controller = new AbortController();
    rpc.invokeAndAwait.mockReturnValue(new Promise<never>(() => {}));
    takeDroppedImports();

    const invocation = remote.invokeAndAwait('ping', bridge.v.tuple([]), controller.signal);
    await vi.waitFor(() => expect(rpc.invokeAndAwait).toHaveBeenCalledOnce());
    controller.abort(new Error('cancelled by caller'));

    await expect(invocation).rejects.toThrow('cancelled by caller');
    expect(takeDroppedImports()).toBe(1);
    expect(rpc.invokeAndAwait).toHaveBeenCalledOnce();
  });

  it.each([1.5, Number.NaN])('rejects invalid datetime nanoseconds (%s)', (nanoseconds) => {
    expect(() => bridge.Datetime.toISOString({ seconds: 0n, nanoseconds })).toThrow(/nanoseconds/i);
  });

  it('rejects datetimes outside the canonical four-digit-year domain', () => {
    expect(() => bridge.Datetime.toISOString({ seconds: 253402300800n, nanoseconds: 0 })).toThrow();
    const endpoint = bridge.Datetime.toISOString({ seconds: 253402214400n, nanoseconds: 0 });
    expect(() => bridge.Datetime.parse(endpoint)).not.toThrow();
    expect(bridge.Datetime.toISOString({ seconds: -62167219200n, nanoseconds: 0 })).toBe(
      '0000-01-01T00:00:00Z',
    );
  });

  describe('wire datetime range', () => {
    const datetimeTree = (seconds: bigint, nanoseconds: number) => ({
      valueNodes: [{ tag: 'datetime-value' as const, val: { seconds, nanoseconds } }],
      root: 0,
    });

    it.each([
      ['0000-01-01T00:00:00Z', -62_167_219_200n, 0],
      ['9999-12-31T23:59:59.999999999Z', 253_402_300_799n, 999_999_999],
    ])('round-trips %s', (text, seconds, nanoseconds) => {
      const value = { seconds, nanoseconds };
      expect(bridge.Datetime.toISOString(value)).toBe(text);
      const tree = bridge.schemaValueToWit({ tag: 'datetime', value });
      expect(tree).toEqual(datetimeTree(seconds, nanoseconds));
      expect(bridge.schemaValueFromWit(tree)).toEqual({ tag: 'datetime', value });
    });

    it.each([
      ['one nanosecond before 0000-01-01T00:00:00Z', -62_167_219_201n, 999_999_999],
      ['10000-01-01T00:00:00Z', 253_402_300_800n, 0],
    ])('rejects %s in both directions', (_, seconds, nanoseconds) => {
      const value = { seconds, nanoseconds };
      expect(() => bridge.schemaValueToWit({ tag: 'datetime', value })).toThrow(
        /invalid datetime value: .*outside the years 0000\.\.9999/,
      );
      expect(() => bridge.schemaValueFromWit(datetimeTree(seconds, nanoseconds))).toThrow(
        /invalid datetime-value: .*outside the years 0000\.\.9999/,
      );
    });
  });

  it.each(['2023-02-29T00:00:00Z', '2024-02-30T00:00:00Z', '2024-01-01', '2024-01-01T00:00:00'])(
    'rejects invalid or incomplete ISO instants (%s)',
    (value) => {
      expect(() => bridge.Datetime.parse(value)).toThrow();
    },
  );

  it('preserves valid ISO instant fractions', () => {
    const datetime = bridge.Datetime.parse('2024-02-29T12:34:56.123456789Z');
    expect(datetime).toEqual({ seconds: 1709210096n, nanoseconds: 123456789 });
    expect(bridge.Datetime.toISOString(datetime)).toBe('2024-02-29T12:34:56.123456789Z');
  });
});
