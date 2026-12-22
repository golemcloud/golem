import { beforeEach, describe, expect, it, vi } from 'vitest';
import { z } from 'zod';
import { Snapshot, SnapshotError } from '../src/snapshot';
import { encodeMultipart, decodeMultipart, extractBoundary } from '../src/internal/multipart';
import { schemaValueToWit, v } from '../src/internal/schema-model';
import type { StandardSchemaV1 } from '../src/schema/standardSchema';

const input = schemaValueToWit(v.record([]));
const bytes: Uint8Array = new Uint8Array([0, 255, 13, 10]);
const principal = {
  tag: 'oidc',
  val: { sub: 'Árvíz 🦀', issuer: 'issuer', claims: '{}' },
} as const;

const wireSnapshot = (
  state: unknown,
  extras: Array<{ name: string; contentType: string; body: Uint8Array }> = [],
  metadata: Record<string, unknown> = {},
) => {
  const { data, boundary } = encodeMultipart([
    {
      name: 'state',
      contentType: 'application/json',
      body: new TextEncoder().encode(JSON.stringify({ version: 1, principal, state, ...metadata })),
    },
    ...extras,
  ]);
  return { payload: data, mimeType: `multipart/mixed; boundary=${boundary}` };
};

describe('explicit multipart snapshots', () => {
  beforeEach(() => vi.resetModules());

  it.each(['json', 'multipart', 'sqlite'])(
    '%s round-trips PromiseId, mixed bigint/string arrays and marker-shaped objects',
    async (mode) => {
      const payload = {
        promiseId: {
          agentId: {
            componentId: { uuid: { highBits: 18446744073709551615n, lowBits: 2n } },
            agentId: 'Waiting("snapshot")',
          },
          oplogIdx: 9007199254740993n,
        },
        controls: ['9007199254740993', 9007199254740993n, 0n, -123n],
        collision: Object.fromEntries([
          ['$golemSnapshot', ['bigint', '42']],
          ['__proto__', { $golemSnapshot: ['object', []], nested: [123n] }],
          ['single', { $golemSnapshot: ['bigint', '42'] }],
        ]),
      };
      class DatabaseSync {
        isOpen = true;
        location() {
          return null;
        }
        prepare() {
          return { get() {} };
        }
      }
      if (mode === 'sqlite') {
        vi.doMock('../src/internal/sqlite', () => ({
          DatabaseSync,
          StatementSync: class {},
          Session: class {},
          SQLTagStore: class {},
          isAutocommitDatabaseSync: () => true,
          serializeDatabaseSync: () => bytes,
          restoreDatabaseSync: () => {},
        }));
      }
      try {
        let initCalls = 0;
        const register = async () => {
          const sdk = await import('../src');
          const schema = z.object({ payload: z.unknown() });
          const metadata = {
            name: 'PromiseSnapshot',
            id: {},
            methods: { check: sdk.method({ input: {}, returns: z.void() }) },
          };
          const implementation = {
            init: () => {
              initCalls++;
              return { payload, ...(mode === 'sqlite' ? { main: new DatabaseSync() } : {}) };
            },
            methods: {
              check(this: { payload: unknown }) {
                expect(this.payload).toEqual(payload);
                expect(Object.hasOwn((this.payload as typeof payload).collision, '__proto__')).toBe(
                  true,
                );
              },
            },
          };
          if (mode === 'multipart') {
            sdk
              .defineAgent({ ...metadata, snapshotting: { multipart: { state: schema } } })
              .implement({
                ...implementation,
                snapshot: {
                  save: () => ({
                    state: { payload },
                    parts: new Map([['index', { bytes, contentType: 'application/octet-stream' }]]),
                  }),
                  load(saved) {
                    expect(saved.state.payload).toEqual(payload);
                    expect(saved.parts.get('index')?.bytes).toEqual(bytes);
                    return { payload: saved.state.payload as typeof payload };
                  },
                },
              });
          } else {
            sdk
              .defineAgent({ ...metadata, snapshotting: { state: schema } })
              .implement(implementation);
          }
          return sdk;
        };
        (globalThis as { currentAgentId?: string }).currentAgentId =
          `PromiseSnapshot(${JSON.stringify(input)})`;
        const initial = await register();
        await initial.golemAgent200Guest.initialize('PromiseSnapshot', input, principal);
        const saved = await initial.saveSnapshot.save();
        expect(saved.mimeType).toMatch(
          mode === 'json' ? /^application\/json$/ : /^multipart\/mixed;/,
        );
        vi.resetModules();
        const restored = await register();
        await restored.loadSnapshot.load(saved);
        expect(initCalls).toBe(1);
        await expect(
          restored.golemAgent200Guest.invoke('check', input, principal),
        ).resolves.toBeUndefined();
        const resaved = await restored.saveSnapshot.save();
        const readState = (snapshot: typeof saved) => {
          const body =
            snapshot.mimeType === 'application/json'
              ? snapshot.payload
              : decodeMultipart(snapshot.payload, extractBoundary(snapshot.mimeType)!)[0].body;
          return JSON.parse(new TextDecoder().decode(body)).state;
        };
        expect(readState(resaved)).toEqual(readState(saved));
      } finally {
        if (mode === 'sqlite') vi.doUnmock('../src/internal/sqlite');
      }
    },
  );

  it.each([
    ['bigint', '01'],
    ['bigint', '-0'],
    ['bigint', '+1'],
    ['bigint', '1e3'],
    ['bigint', '1\n'],
    ['bigint', ''],
    ['bigint', '1.0'],
    ['bigint', 1],
    ['bigint'],
    ['bigint', '1', 'extra'],
    ['unknown', '1'],
    [
      'object',
      [
        ['x', 1],
        ['x', 2],
      ],
    ],
    ['object', [[1, 2]]],
    ['object', [['x']]],
  ])('rejects malformed bigint state tag %j before publishing state', async (...tag) => {
    const sdk = await import('../src');
    sdk
      .defineAgent({
        name: 'MalformedBigInt',
        id: {},
        methods: {},
        snapshotting: { state: z.object({ value: z.unknown() }) },
      })
      .implement({ init: () => ({ value: null }), methods: {} });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `MalformedBigInt(${JSON.stringify(input)})`;
    await expect(
      sdk.loadSnapshot.load(
        wireSnapshot({ value: { $golemSnapshot: tag } }, [], { fileDatabases: {} }),
      ),
    ).rejects.toContain('invalid snapshot state');
    await expect(sdk.saveSnapshot.save()).rejects.toThrow(/not initialized/);
  });

  it.each([
    ['required', z.union([z.object({ tag: z.undefined(), text: z.string() }), z.object({})])],
    [
      'optional',
      z.union([
        z.object({ tag: z.string().exactOptional() }),
        z.object({ tag: z.string().optional(), text: z.string() }),
      ]),
    ],
  ])('rejects multipart omission that changes the %s union branch', async (label, item) => {
    const sdk = await import('../src');
    const name = `MultipartUndefinedUnion${label}`;
    sdk
      .defineAgent({
        name,
        id: {},
        methods: {},
        snapshotting: { multipart: { state: z.object({ item }) } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => ({
            state: { item: { tag: undefined, text: 'keep me' } },
            parts: new Map(),
          }),
          load: () => ({}),
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `${name}(${JSON.stringify(input)})`;
    await sdk.golemAgent200Guest.initialize(name, input, principal);
    await expect(sdk.saveSnapshot.save()).rejects.toContain(
      'snapshot state does not match its declared schema',
    );
  });

  it.each(['object', 'array'])(
    'rejects multipart omission that changes scalar output from a shared %s',
    async (kind) => {
      const sdk = await import('../src');
      const shared = kind === 'object' ? { text: 'keep me' } : [{ text: 'keep me' }];
      const savedState = { first: shared, second: shared, tag: undefined };
      const schema = z
        .object({ first: z.unknown(), second: z.unknown(), tag: z.string().optional() })
        .transform(({ first, second }) => ({ label: first === second ? 'shared' : 'separate' }));
      expect(schema.parse(savedState)).toEqual({ label: 'shared' });
      expect(schema.parse(JSON.parse(JSON.stringify(savedState)))).toEqual({ label: 'separate' });
      sdk
        .defineAgent({
          name: 'SharedParts',
          id: {},
          methods: {},
          snapshotting: { multipart: { state: schema } },
        })
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: {
            save: () => ({ state: savedState, parts: new Map() }),
            load: () => ({}),
          },
        });
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `SharedParts(${JSON.stringify(input)})`;
      await sdk.golemAgent200Guest.initialize('SharedParts', input, principal);
      await expect(sdk.saveSnapshot.save()).rejects.toContain('the restored state differs');
      expect(savedState.first).toBe(savedState.second);
      expect(savedState.first).toStrictEqual(
        kind === 'object' ? { text: 'keep me' } : [{ text: 'keep me' }],
      );
    },
  );

  it.each(['non-enumerable', 'symbol', 'array'] as const)(
    'rejects uncopyable %s multipart input properties only on omission',
    async (kind) => {
      const sdk = await import('../src');
      const key = kind === 'symbol' ? Symbol('label') : 'label';
      const payload = Object.defineProperty(kind === 'array' ? [] : {}, key, {
        value: 'present',
        enumerable: kind !== 'non-enumerable',
      });
      let omitted = false;
      const schema = z
        .object({ tag: z.undefined().optional(), payload: z.unknown() })
        .transform(({ payload }) => ({
          label: (payload as Record<string | symbol, unknown>)[key] ?? 'absent',
        }));
      expect(schema.parse({ tag: undefined, payload })).toEqual({ label: 'present' });
      sdk
        .defineAgent({
          name: 'HiddenInputParts',
          id: {},
          methods: {},
          snapshotting: { multipart: { state: schema } },
        })
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: {
            save: () => ({
              state: { payload, ...(omitted ? { tag: undefined } : {}) },
              parts: new Map(),
            }),
            load: () => ({}),
          },
        });
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `HiddenInputParts(${JSON.stringify(input)})`;
      await sdk.golemAgent200Guest.initialize('HiddenInputParts', input, principal);
      await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
      omitted = true;
      await expect(sdk.saveSnapshot.save()).rejects.toContain('Snapshot state.payload');
    },
  );

  it.each(
    ['non-enumerable', 'symbol', 'array'].flatMap((kind) =>
      [true, false].map((before) => ({ kind, before })),
    ),
  )(
    'rejects uncopyable $kind multipart output before=$before only on omission',
    async ({ kind, before }) => {
      const sdk = await import('../src');
      const key = kind === 'symbol' ? Symbol('label') : 'label';
      let omitted = false;
      const schema = z.object({ tag: z.undefined().optional() }).transform((value) => {
        const payload = kind === 'array' ? [] : {};
        if (Object.hasOwn(value, 'tag') === before) {
          Object.defineProperty(payload, key, {
            value: 'present',
            enumerable: kind !== 'non-enumerable',
          });
        }
        return { payload };
      });
      expect((schema.parse({ tag: undefined }).payload as Record<PropertyKey, unknown>)[key]).toBe(
        before ? 'present' : undefined,
      );
      expect((schema.parse({}).payload as Record<PropertyKey, unknown>)[key]).toBe(
        before ? undefined : 'present',
      );
      sdk
        .defineAgent({
          name: 'HiddenOutputParts',
          id: {},
          methods: {},
          snapshotting: { multipart: { state: schema } },
        })
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: {
            save: () => ({ state: omitted ? { tag: undefined } : {}, parts: new Map() }),
            load: () => ({}),
          },
        });
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `HiddenOutputParts(${JSON.stringify(input)})`;
      await sdk.golemAgent200Guest.initialize('HiddenOutputParts', input, principal);
      await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
      omitted = true;
      await expect(sdk.saveSnapshot.save()).rejects.toContain('Snapshot schema output.payload');
    },
  );

  it.each(['frozen', 'sealed', 'non-extensible'] as const)(
    'preserves %s multipart input during omission validation',
    async (kind) => {
      const sdk = await import('../src');
      const payload = { count: 3 };
      if (kind === 'frozen') Object.freeze(payload);
      else if (kind === 'sealed') Object.seal(payload);
      else Object.preventExtensions(payload);
      let omitted = false;
      const schema = z
        .object({ tag: z.undefined().optional(), payload: z.unknown() })
        .transform(({ payload }) => ({
          frozen: Object.isFrozen(payload),
          sealed: Object.isSealed(payload),
          extensible: Object.isExtensible(payload),
        }));
      expect(schema.parse({ payload })).toEqual({
        frozen: kind === 'frozen',
        sealed: kind !== 'non-extensible',
        extensible: false,
      });
      sdk
        .defineAgent({
          name: 'RestrictedInputParts',
          id: {},
          methods: {},
          snapshotting: { multipart: { state: schema } },
        })
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: {
            save: () => ({
              state: { payload, ...(omitted ? { tag: undefined } : {}) },
              parts: new Map(),
            }),
            load: () => ({}),
          },
        });
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `RestrictedInputParts(${JSON.stringify(input)})`;
      await sdk.golemAgent200Guest.initialize('RestrictedInputParts', input, principal);
      await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
      omitted = true;
      await expect(sdk.saveSnapshot.save()).rejects.toContain('the restored state differs');
      expect(payload.count).toBe(3);
    },
  );

  it.each(['non-writable', 'non-configurable', 'accessor'] as const)(
    'rejects uncopyable %s multipart input descriptors only on omission',
    async (kind) => {
      const sdk = await import('../src');
      const payload = Object.defineProperty(
        { count: 3 },
        'count',
        kind === 'accessor'
          ? { get: () => 3 }
          : kind === 'non-writable'
            ? { writable: false }
            : { configurable: false },
      );
      let omitted = false;
      const schema = z
        .object({ tag: z.undefined().optional(), payload: z.unknown() })
        .transform(({ payload }) => {
          const descriptor = Object.getOwnPropertyDescriptor(payload, 'count')!;
          return {
            access: !('value' in descriptor)
              ? 'accessor'
              : !descriptor.writable
                ? 'non-writable'
                : !descriptor.configurable
                  ? 'non-configurable'
                  : 'default',
          };
        });
      expect(schema.parse({ payload })).toEqual({ access: kind });
      sdk
        .defineAgent({
          name: 'DescriptorInputParts',
          id: {},
          methods: {},
          snapshotting: { multipart: { state: schema } },
        })
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: {
            save: () => ({
              state: { payload, ...(omitted ? { tag: undefined } : {}) },
              parts: new Map(),
            }),
            load: () => ({}),
          },
        });
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `DescriptorInputParts(${JSON.stringify(input)})`;
      await sdk.golemAgent200Guest.initialize('DescriptorInputParts', input, principal);
      await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
      omitted = true;
      await expect(sdk.saveSnapshot.save()).rejects.toContain(
        'Snapshot state.payload.count has a descriptor',
      );
      expect(payload.count).toBe(3);
    },
  );

  it.each(
    ['frozen', 'sealed', 'non-extensible'].flatMap((kind) =>
      [true, false].map((before) => ({ kind, before })),
    ),
  )('rejects $kind multipart output before=$before only on omission', async ({ kind, before }) => {
    const sdk = await import('../src');
    let omitted = false;
    const schema = z.object({ tag: z.undefined().optional() }).transform((value) => {
      const counter = { count: 3 };
      if (Object.hasOwn(value, 'tag') === before) {
        if (kind === 'frozen') Object.freeze(counter);
        else if (kind === 'sealed') Object.seal(counter);
        else Object.preventExtensions(counter);
      }
      return { counter };
    });
    expect(Object.isExtensible(schema.parse({ tag: undefined }).counter)).toBe(!before);
    expect(Object.isExtensible(schema.parse({}).counter)).toBe(before);
    sdk
      .defineAgent({
        name: 'RestrictedOutputParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: schema } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => ({ state: omitted ? { tag: undefined } : {}, parts: new Map() }),
          load: () => ({}),
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `RestrictedOutputParts(${JSON.stringify(input)})`;
    await sdk.golemAgent200Guest.initialize('RestrictedOutputParts', input, principal);
    await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
    omitted = true;
    await expect(sdk.saveSnapshot.save()).rejects.toContain(
      'Snapshot schema output.counter is non-extensible',
    );
  });

  it('rejects multipart omission that changes the sign of output zero', async () => {
    const sdk = await import('../src');
    let omitted = false;
    const schema = z
      .object({ tag: z.undefined().optional() })
      .transform((value) => ({ value: Object.hasOwn(value, 'tag') ? -0 : 0 }));
    expect(Object.is(schema.parse({ tag: undefined }).value, -0)).toBe(true);
    expect(Object.is(schema.parse({}).value, 0)).toBe(true);
    sdk
      .defineAgent({
        name: 'SignedZeroParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: schema } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => ({ state: omitted ? { tag: undefined } : {}, parts: new Map() }),
          load: () => ({}),
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `SignedZeroParts(${JSON.stringify(input)})`;
    await sdk.golemAgent200Guest.initialize('SignedZeroParts', input, principal);
    await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
    omitted = true;
    await expect(sdk.saveSnapshot.save()).rejects.toContain('the restored state differs');
  });

  it('rejects multipart omission when the validator reuses its output object', async () => {
    const sdk = await import('../src');
    const result = { label: '' };
    const schema: StandardSchemaV1<{ tag?: undefined }, { label: string }> = {
      '~standard': {
        version: 1,
        vendor: 'reused-output',
        validate(value) {
          result.label = Object.hasOwn(value as object, 'tag') ? 'present' : 'absent';
          return { value: result };
        },
      },
    };
    sdk
      .defineAgent({
        name: 'ReusedOutputParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: schema } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => ({ state: { tag: undefined }, parts: new Map() }),
          load: () => ({}),
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `ReusedOutputParts(${JSON.stringify(input)})`;
    await sdk.golemAgent200Guest.initialize('ReusedOutputParts', input, principal);
    await expect(sdk.saveSnapshot.save()).rejects.toContain('the restored state differs');
  });

  it('persists schema input, restores transformed output into independent live state, and preserves principal/bytes', async () => {
    let initCalls = 0;
    let loads = 0;
    let loadedBytes: Uint8Array | undefined;
    const register = async () => {
      const sdk = await import('../src');
      sdk
        .defineAgent({
          name: 'MultipartIndex',
          id: {},
          methods: {},
          snapshotting: {
            multipart: {
              state: z.object({
                revision: z.string().transform(Number),
                tag: z.string().optional(),
              }),
            },
          },
        })
        .implement({
          init: () => {
            initCalls++;
            return { counter: 0, index: bytes };
          },
          methods: {},
          snapshot: {
            async save() {
              return {
                state: { revision: String(this.counter), tag: undefined },
                parts: new Map([
                  ['index', { bytes: this.index, contentType: 'Application/Octet-Stream' }],
                  ['__proto__', { bytes: new Uint8Array(), contentType: 'text/plain' }],
                  ['state', { bytes: new Uint8Array([1]), contentType: 'application/json' }],
                ]),
              };
            },
            async load(saved, ctx) {
              loads++;
              expect(saved.state.revision).toBe(17);
              expect(saved.state).not.toHaveProperty('tag');
              expect(ctx.principal).toMatchObject({ sub: principal.val.sub });
              expect(ctx.actorId).toBe(ctx.agentId);
              expect(Object.getOwnPropertyDescriptor(ctx, 'actorId')?.enumerable).toBe(false);
              expect({ ...ctx }).not.toHaveProperty('actorId');
              loadedBytes = sdk.Snapshot.requirePart(
                saved.parts,
                'index',
                'APPLICATION/OCTET-STREAM',
              );
              expect([...saved.parts.keys()]).toEqual(['index', '__proto__', 'state']);
              return { counter: saved.state.revision, index: loadedBytes };
            },
          },
        });
      return sdk;
    };
    const sdk = await register();
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `MultipartIndex(${JSON.stringify(input)})`;
    await sdk.loadSnapshot.load(
      wireSnapshot({ revision: '17' }, [
        { name: 'part:index', contentType: 'Application/Octet-Stream', body: bytes },
        { name: 'part:__proto__', contentType: 'text/plain', body: new Uint8Array() },
        { name: 'part:state', contentType: 'application/json', body: new Uint8Array([1]) },
      ]),
    );
    expect(initCalls).toBe(0);
    expect(loads).toBe(1);
    expect(loadedBytes).toEqual(bytes);
    const saved = await sdk.saveSnapshot.save();
    const parts = decodeMultipart(saved.payload, extractBoundary(saved.mimeType)!);
    expect(JSON.parse(new TextDecoder().decode(parts[0].body))).toMatchObject({
      version: 1,
      principal,
      state: { revision: '17' },
    });
    expect(JSON.parse(new TextDecoder().decode(parts[0].body))).not.toHaveProperty('fileDatabases');
    expect(parts[1]).toEqual({
      name: 'part:index',
      contentType: 'application/octet-stream',
      body: bytes,
    });
    vi.resetModules();
    const restored = await register();
    await restored.loadSnapshot.load(saved);
    expect(loads).toBe(2);
    expect(initCalls).toBe(0);
  });

  it('always emits multipart with null state and no parts', async () => {
    const sdk = await import('../src');
    sdk
      .defineAgent({
        name: 'NullParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: z.null() } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: { save: async () => ({ state: null, parts: new Map() }), load: async () => ({}) },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `NullParts(${JSON.stringify(input)})`;
    await sdk.loadSnapshot.load(wireSnapshot(null));
    const saved = await sdk.saveSnapshot.save();
    expect(saved.mimeType).toMatch(/^multipart\/mixed;/);
    const parts = decodeMultipart(saved.payload, extractBoundary(saved.mimeType)!);
    expect(JSON.parse(new TextDecoder().decode(parts[0].body))).not.toHaveProperty('fileDatabases');
  });

  it('validates mode, DB inventory, schema and namespaces before load, and publishes only after success', async () => {
    const sdk = await import('../src');
    let loads = 0;
    let fail = true;
    sdk
      .defineAgent({
        name: 'FailureParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: z.null() } },
      })
      .implement({
        init: () => {
          throw new Error('init must not run');
        },
        methods: {},
        snapshot: {
          save: () => ({ state: null, parts: new Map() }),
          load: async () => {
            loads++;
            if (fail) throw new Error('load failed');
            return {};
          },
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `FailureParts(${JSON.stringify(input)})`;
    for (const snapshot of [
      {
        payload: new TextEncoder().encode(JSON.stringify({ version: 1, principal, state: null })),
        mimeType: 'application/json',
      },
      wireSnapshot(null, [{ name: 'db:main', contentType: 'application/x-sqlite3', body: bytes }]),
      wireSnapshot(null, [], { fileDatabases: {} }),
      wireSnapshot(null, [], { fileDatabases: { main: '/data/app.db' } }),
      wireSnapshot(null, [{ name: 'db:main', contentType: 'application/x-sqlite3', body: bytes }], {
        fileDatabases: {},
      }),
      wireSnapshot(7),
      wireSnapshot(null, [{ name: 'unknown:x', contentType: 'text/plain', body: bytes }]),
      wireSnapshot(null, [{ name: 'part:a/b', contentType: 'text/plain', body: bytes }]),
      wireSnapshot(null, [
        { name: 'part:a', contentType: 'text/plain; charset=utf-8', body: bytes },
      ]),
    ])
      await expect(sdk.loadSnapshot.load(snapshot)).rejects.toBeDefined();
    expect(loads).toBe(0);
    await expect(sdk.loadSnapshot.load(wireSnapshot(null))).rejects.toContain('load failed');
    await expect(sdk.saveSnapshot.save()).rejects.toThrow(/not initialized/);
    fail = false;
    await sdk.loadSnapshot.load(wireSnapshot(null));
    expect(loads).toBe(2);
  });

  it('rejects duplicate JSON keys, lexical versions and invalid UTF-8', async () => {
    const sdk = await import('../src');
    const load = vi.fn(() => ({}));
    sdk
      .defineAgent({
        name: 'MalformedParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: z.null() } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => ({ state: null, parts: new Map() }),
          load,
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `MalformedParts(${JSON.stringify(input)})`;
    for (const body of [
      new TextEncoder().encode(
        '{"version":1,"version":1,"principal":{"tag":"anonymous"},"state":null}',
      ),
      new TextEncoder().encode('{"version":1.0,"principal":{"tag":"anonymous"},"state":null}'),
      new TextEncoder().encode('{"version":1e0,"principal":{"tag":"anonymous"},"state":null}'),
      new Uint8Array([255]),
    ]) {
      const { data, boundary } = encodeMultipart([
        { name: 'state', contentType: 'application/json', body },
      ]);
      await expect(
        sdk.loadSnapshot.load({ payload: data, mimeType: `multipart/mixed; boundary=${boundary}` }),
      ).rejects.toBeDefined();
    }
    expect(load).not.toHaveBeenCalled();
    await expect(sdk.saveSnapshot.save()).rejects.toThrow(/not initialized/);
  });

  it('simple modes reject user parts instead of silently losing them', async () => {
    const sdk = await import('../src');
    sdk
      .defineAgent({
        name: 'SimpleParts',
        id: {},
        methods: {},
        snapshotting: { state: z.object({ count: z.number() }) },
      })
      .implement({ init: () => ({ count: 0 }), methods: {} });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `SimpleParts(${JSON.stringify(input)})`;
    await expect(
      sdk.loadSnapshot.load(
        wireSnapshot({ count: 3 }, [
          { name: 'part:index', contentType: 'application/octet-stream', body: bytes },
        ]),
      ),
    ).rejects.toContain('cannot restore user parts');
  });

  it('requires database metadata in typed multipart, including state-only snapshots', async () => {
    const sdk = await import('../src');
    sdk
      .defineAgent({
        name: 'TypedInventoryParts',
        id: {},
        methods: {},
        snapshotting: { state: z.object({ count: z.number() }) },
      })
      .implement({ init: () => ({ count: 0 }), methods: {} });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `TypedInventoryParts(${JSON.stringify(input)})`;
    await expect(sdk.loadSnapshot.load(wireSnapshot({ count: 3 }))).rejects.toContain(
      "missing 'fileDatabases'",
    );
    await expect(
      sdk.loadSnapshot.load(
        wireSnapshot({ count: 3 }, [
          { name: 'db:main', contentType: 'application/x-sqlite3', body: bytes },
        ]),
      ),
    ).rejects.toBeDefined();
    await sdk.loadSnapshot.load(wireSnapshot({ count: 3 }, [], { fileDatabases: {} }));
    const saved = await sdk.saveSnapshot.save();
    expect(JSON.parse(new TextDecoder().decode(saved.payload)).state).toEqual({ count: 3 });
  });

  it('validates JSON projection and user part metadata on save', async () => {
    const sdk = await import('../src');
    let state: unknown = null;
    let name = 'index';
    let contentType = 'application/octet-stream';
    sdk
      .defineAgent({
        name: 'SaveValidationParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: z.unknown() } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => ({ state, parts: new Map([[name, { bytes, contentType }]]) }),
          load: () => ({}),
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `SaveValidationParts(${JSON.stringify(input)})`;
    await sdk.loadSnapshot.load(wireSnapshot(null));
    for (const invalid of [undefined, NaN, Infinity, new Uint8Array(), [undefined]]) {
      state = invalid;
      await expect(sdk.saveSnapshot.save()).rejects.toBeDefined();
    }
    state = null;
    for (const invalid of ['', 'a/b', 'db:main', '-leading', 'db😀', 'cache db', 'db\\cache']) {
      name = invalid;
      await expect(sdk.saveSnapshot.save()).rejects.toBeDefined();
    }
    name = 'index';
    for (const invalid of ['text/plain; charset=utf-8', 'text/plain\r\nx: y', 'téxt/plain']) {
      contentType = invalid;
      await expect(sdk.saveSnapshot.save()).rejects.toBeDefined();
    }
    contentType = 'Application/Octet-Stream';
    expect((await sdk.saveSnapshot.save()).mimeType).toMatch(/^multipart\/mixed;/);
  });

  it('rejects incomplete hooks and conflicting configuration at runtime', async () => {
    const sdk = await import('../src');
    const missing = sdk.defineAgent({
      name: 'IncompleteParts',
      id: {},
      methods: {},
      snapshotting: { multipart: { state: z.null() } },
    });
    missing.implement({
      init: () => ({}),
      methods: {},
      snapshot: { save: () => ({ state: null, parts: new Map() }) },
    } as never);
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `IncompleteParts(${JSON.stringify(input)})`;
    await expect(sdk.loadSnapshot.load(wireSnapshot(null))).rejects.toContain(
      'snapshot.save and snapshot.load',
    );
    sdk.defineAgent({
      name: 'ConflictingParts',
      id: {},
      methods: {},
      snapshotting: { state: z.null(), multipart: { state: z.null() } },
    } as never);
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `ConflictingParts(${JSON.stringify(input)})`;
    await expect(sdk.loadSnapshot.load(wireSnapshot(null))).rejects.toContain('mutually exclusive');
    for (const [i, multipart] of [
      undefined,
      {},
      { state: null },
      { state: {} },
      { state: { '~standard': { version: 1, vendor: 'test' } } },
    ].entries()) {
      const name = `IncompleteConfig${i}`;
      sdk
        .defineAgent({ name, id: {}, methods: {}, snapshotting: { multipart } } as never)
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: { save: () => bytes, load: () => ({}) },
        } as never);
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `${name}(${JSON.stringify(input)})`;
      await expect(sdk.loadSnapshot.load(wireSnapshot(null))).rejects.toContain(
        'Standard Schema state validator',
      );
    }
  });

  it.each([false, true])('isolates mutating validation with omission=%s', async (omitted) => {
    const sdk = await import('../src');
    const schema: StandardSchemaV1<
      { nested: { revision: string }; tag?: undefined },
      { nested: { revision: number }; tag?: undefined }
    > = {
      '~standard': {
        version: 1,
        vendor: 'mutating',
        validate(value) {
          const state = value as { nested: { revision: string | number }; tag?: undefined };
          if (typeof state.nested.revision !== 'string')
            return { issues: [{ message: 'revision must be input string' }] };
          state.nested.revision = Number(state.nested.revision);
          return { value: state as { nested: { revision: number }; tag?: undefined } };
        },
      },
    };
    const projection = { nested: { revision: '17' }, ...(omitted ? { tag: undefined } : {}) };
    sdk
      .defineAgent({
        name: 'MutatingParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: schema } },
      })
      .implement({
        init: () => ({ counter: 0 }),
        methods: {},
        snapshot: {
          save: () => ({ state: projection, parts: new Map() }),
          load: (saved) => ({ counter: saved.state.nested.revision }),
        },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `MutatingParts(${JSON.stringify(input)})`;
    await sdk.loadSnapshot.load(wireSnapshot({ nested: { revision: '17' } }));
    for (let i = 0; i < 2; i++) {
      const saved = await sdk.saveSnapshot.save();
      const parts = decodeMultipart(saved.payload, extractBoundary(saved.mimeType)!);
      expect(JSON.parse(new TextDecoder().decode(parts[0].body)).state).toEqual({
        nested: { revision: '17' },
      });
      expect(projection).toStrictEqual({
        nested: { revision: '17' },
        ...(omitted ? { tag: undefined } : {}),
      });
    }
  });

  it.each(['Date', 'Set'])(
    'rejects opaque %s comparison outputs only on omission',
    async (kind) => {
      const sdk = await import('../src');
      let omitted = false;
      const schema = z.object({ tag: z.undefined().optional() }).transform((state) => {
        const value = Object.hasOwn(state, 'tag') ? 17 : 23;
        return { value: kind === 'Date' ? new Date(value) : new Set([value]) };
      });
      sdk
        .defineAgent({
          name: 'OpaqueParts',
          id: {},
          methods: {},
          snapshotting: { multipart: { state: schema } },
        })
        .implement({
          init: () => ({}),
          methods: {},
          snapshot: {
            save: () => ({ state: omitted ? { tag: undefined } : {}, parts: new Map() }),
            load: () => ({}),
          },
        });
      (globalThis as { currentAgentId?: string }).currentAgentId =
        `OpaqueParts(${JSON.stringify(input)})`;
      await sdk.loadSnapshot.load(wireSnapshot({}));
      await expect(sdk.saveSnapshot.save()).resolves.toBeDefined();
      omitted = true;
      await expect(sdk.saveSnapshot.save()).rejects.toContain(
        'snapshot state does not match its declared schema: the schema output cannot be compared after omitting undefined fields',
      );
    },
  );

  it('rejects malformed multipart principals before loading or installing state', async () => {
    const sdk = await import('../src');
    const load = vi.fn(() => ({}));
    sdk
      .defineAgent({
        name: 'PrincipalParts',
        id: {},
        methods: {},
        snapshotting: { multipart: { state: z.null() } },
      })
      .implement({
        init: () => ({}),
        methods: {},
        snapshot: { save: () => ({ state: null, parts: new Map() }), load },
      });
    (globalThis as { currentAgentId?: string }).currentAgentId =
      `PrincipalParts(${JSON.stringify(input)})`;
    const invalid: unknown[] = [
      null,
      [],
      { tag: 'oidc', val: null },
      { tag: 'agent', val: { componentId: '00000000-0000-0000-0000-000000000001', agentId: 17 } },
      { tag: 'golem-user', val: { accountId: 17 } },
    ];
    for (const field of [
      'sub',
      'issuer',
      'claims',
      'email',
      'name',
      'givenName',
      'familyName',
      'picture',
      'preferredUsername',
      'emailVerified',
    ]) {
      invalid.push({
        tag: 'oidc',
        val: { ...principal.val, [field]: field === 'emailVerified' ? 'false' : 17 },
      });
    }
    for (const principal of invalid) {
      const { data, boundary } = encodeMultipart([
        {
          name: 'state',
          contentType: 'application/json',
          body: new TextEncoder().encode(JSON.stringify({ version: 1, principal, state: null })),
        },
      ]);
      await expect(
        sdk.loadSnapshot.load({ payload: data, mimeType: `multipart/mixed; boundary=${boundary}` }),
      ).rejects.toBeDefined();
      expect(load).not.toHaveBeenCalled();
      await expect(sdk.saveSnapshot.save()).rejects.toThrow(/not initialized/);
    }
  });

  it.each(['$db', 'db😀', 'cache db', 'db\\cache'])(
    'preserves automatic SQLite field name %s outside the user-part grammar',
    async (fieldName) => {
      class DatabaseSync {
        isOpen = true;
        location() {
          return null;
        }
        prepare() {
          return { get() {} };
        }
      }
      const restore = vi.fn();
      vi.doMock('../src/internal/sqlite', () => ({
        DatabaseSync,
        StatementSync: class {},
        Session: class {},
        SQLTagStore: class {},
        isAutocommitDatabaseSync: () => true,
        serializeDatabaseSync: () => bytes,
        restoreDatabaseSync: restore,
      }));
      try {
        const register = async () => {
          const sdk = await import('../src');
          sdk
            .defineAgent({
              name: 'DollarDbParts',
              id: {},
              methods: {},
              snapshotting: { state: z.object({ count: z.number() }) },
            })
            .implement({
              init: () => ({ count: 17, [fieldName]: new DatabaseSync() }),
              methods: {},
            });
          return sdk;
        };
        (globalThis as { currentAgentId?: string }).currentAgentId =
          `DollarDbParts(${JSON.stringify(input)})`;
        const initial = await register();
        await initial.golemAgent200Guest.initialize('DollarDbParts', input, { tag: 'anonymous' });
        const snapshot = await initial.saveSnapshot.save();
        const parts = decodeMultipart(snapshot.payload, extractBoundary(snapshot.mimeType)!);
        expect(parts[1].name).toBe(`db:${fieldName}`);
        vi.resetModules();
        const restored = await register();
        await restored.loadSnapshot.load(snapshot);
        expect(restore).toHaveBeenCalledTimes(1);
        expect(restore.mock.calls[0][1]).toEqual(bytes);
        const resaved = await restored.saveSnapshot.save();
        const restoredParts = decodeMultipart(resaved.payload, extractBoundary(resaved.mimeType)!);
        expect(restoredParts[1].name).toBe(`db:${fieldName}`);
        expect(restoredParts[1].body).toEqual(bytes);
      } finally {
        vi.doUnmock('../src/internal/sqlite');
      }
    },
  );

  it('requires parts with normalized bare MIME and throws SnapshotError', () => {
    const parts = new Map([['index', { bytes, contentType: 'Application/Octet-Stream' }]]);
    expect(Snapshot.requirePart(parts, 'index', 'APPLICATION/OCTET-STREAM')).toBe(bytes);
    for (const [name, mime] of [
      ['missing', 'text/plain'],
      ['index', 'text/plain'],
      ['index', 'application/octet-stream; charset=utf-8'],
    ]) {
      expect(() => Snapshot.requirePart(parts, name, mime)).toThrow(SnapshotError);
    }
  });
});
