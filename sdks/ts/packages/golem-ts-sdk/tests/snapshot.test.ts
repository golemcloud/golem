/// <reference types="node" />

// Snapshot ergonomics: typed `state` schema (scoped + validated),
// config exclusion, and custom `save`/`restore` factories.

import { constants, DatabaseSync } from 'node:sqlite';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { z } from 'zod';
import * as vb from 'valibot';
import { defineAgent } from '../src/defineAgent';
import { method } from '../src/method';
import { AgentInitiatorRegistry } from '../src/internal/registry/agentInitiatorRegistry';
import { AgentTypeRegistry } from '../src/internal/registry/agentTypeRegistry';
import {
  schemaValueFromWit,
  schemaValueToWit,
  v,
  type SchemaValue,
} from '../src/internal/schema-model';
import type { ResolvedAgent, SnapshotTransport } from '../src/internal/resolvedAgent';
import type { SnapshotDatabases } from '../src/internal/databaseSnapshot';
import { selectSelfAgent, SELF_AGENT_ID } from './selfAgentTestSupport';
import { anonymousContext } from './callerTestSupport';
import { PrincipalRef } from '../src/caller';
import { s } from '../src/schema/markers';

type Resolved = ResolvedAgent;

const databaseInput = schemaValueToWit(v.record([v.string('database')]));

async function initiate(name: string): Promise<Resolved> {
  // id is `{ name: z.string() }` → a one-field record.
  const idValue = v.record([v.string('c1')]);
  // The self-agent-id embeds a JSON WIT value tree (mirrors the mocked makeAgentId).
  selectSelfAgent(name);
  const initiator = AgentInitiatorRegistry.lookup(name);
  if (!initiator) throw new Error(`${name} not registered`);
  const res = await initiator.initiate(schemaValueToWit(idValue), anonymousContext);
  if (res.tag !== 'ok') throw new Error(`initiate failed: ${JSON.stringify(res.val)}`);
  return res.val;
}

async function restore(name: string, data: Uint8Array): Promise<Resolved> {
  const idValue = v.record([v.string('c1')]);
  selectSelfAgent(name);
  const initiator = AgentInitiatorRegistry.lookup(name);
  if (!initiator) throw new Error(`${name} not registered`);
  const res = await initiator.loadSnapshot(
    schemaValueToWit(idValue),
    anonymousContext,
    data,
    'application/json',
    { inMemory: [], fileDatabases: {} },
  );
  if (res.tag !== 'ok') throw new Error(`restore failed: ${JSON.stringify(res.val)}`);
  return res.val;
}

/** What 2.0 saves after loading a 1.6 envelope: the same state with no principal. */
const upgraded = ({
  principal: _principal,
  ...rest
}: {
  principal?: unknown;
  version: number;
}) => ({
  ...rest,
  version: 2,
});

const jsonOf = (data: Uint8Array) => JSON.parse(new TextDecoder().decode(data));
const simpleSnapshot = (snapshot: SnapshotTransport) => {
  if (snapshot.kind === 'multipart') throw new Error('expected a simple snapshot');
  return snapshot;
};
const multipartSnapshot = (snapshot: SnapshotTransport) => {
  if (snapshot.kind !== 'multipart') throw new Error('expected a multipart snapshot');
  return snapshot;
};

let separationInitCount = 0;
let separationRestoreCount = 0;
let restoredCallerKind: string | undefined;
let restoredId: unknown;
let restoredAgentId: unknown;
let restoredConfig: unknown;

function snapshotStateTypeChecks(): void {
  defineAgent({
    name: 'SnapshotTypeCompatible',
    id: {},
    snapshotting: { state: z.object({ count: z.number() }) },
    methods: {},
  }).implement({
    init: () => ({ count: 0, transient: true }),
    methods: {},
  });

  defineAgent({
    name: 'SnapshotTypeMissingField',
    id: {},
    snapshotting: { state: z.object({ count: z.number() }) },
    methods: {},
  }).implement({
    // @ts-expect-error snapshot state schema requires a numeric `count` field
    init: () => ({}),
    methods: {},
  });

  defineAgent({
    name: 'SnapshotTypeWrongField',
    id: {},
    snapshotting: { state: z.object({ count: z.number() }) },
    methods: {},
  }).implement({
    // @ts-expect-error snapshot state schema requires `count` to be a number
    init: () => ({ count: 'zero' }),
    methods: {},
  });

  defineAgent({
    name: 'SnapshotBarePolicyUnconstrained',
    id: {},
    snapshotting: 'default',
    methods: {},
  }).implement({
    init: () => ({ arbitrary: true }),
    methods: {},
  });

  defineAgent({
    name: 'SnapshotBarePolicyRequiresSave',
    id: {},
    snapshotting: 'default',
    methods: {},
  }).implement({
    init: () => ({}),
    methods: {},
    // @ts-expect-error snapshotting without a state schema requires custom save and load
    snapshot: { load: () => ({}) },
  });
}
void snapshotStateTypeChecks;

// ── Typed state: only the schema fields are persisted ──────────────────────────
defineAgent({
  name: 'SnapTypedCounter',
  id: { name: z.string() },
  snapshotting: { state: z.object({ count: z.number() }), policy: { everyNInvocations: 5 } },
  methods: { inc: method({ input: {}, returns: z.number() }) },
}).implement({
  init: () => ({ count: 7 }),
  methods: {
    inc() {
      this.count += 1;
      return this.count;
    },
  },
});

defineAgent({
  name: 'SnapUndeclaredState',
  id: { name: z.string() },
  snapshotting: { state: z.object({ count: z.number() }) },
  methods: {},
}).implement({
  init: () => ({ count: 7, scratch: 'undeclared' }),
  methods: {},
});

defineAgent({
  name: 'SnapFunctionState',
  id: { name: z.string() },
  snapshotting: { state: z.object({ callback: z.any() }) },
  methods: {},
}).implement({
  init: () => ({ callback: () => 'not restorable' }),
  methods: {},
});

defineAgent({
  name: 'SnapSeparatedFactories',
  id: { name: z.string() },
  snapshotting: 'default',
  config: { greeting: z.string() },
  methods: { get: method({ input: {}, returns: z.number() }) },
}).implement({
  init: () => {
    separationInitCount += 1;
    return { count: 1 };
  },
  methods: {
    get() {
      return this.count;
    },
  },
  snapshot: {
    save() {
      return new TextEncoder().encode(
        JSON.stringify({
          count: this.count,
          agentId: this.getId().toString(),
        }),
      );
    },
    load(bytes, ctx) {
      separationRestoreCount += 1;
      expect(ctx.actorId).toBe(ctx.agentId);
      expect(Object.getOwnPropertyDescriptor(ctx, 'actorId')?.enumerable).toBe(false);
      expect(Object.keys(ctx)).toEqual(['id', 'agentId', 'config', 'signal', 'caller']);
      expect({ ...ctx }).not.toHaveProperty('actorId');
      restoredCallerKind = ctx.caller.original.kind;
      restoredId = ctx.id;
      restoredAgentId = ctx.agentId;
      restoredConfig = ctx.config;
      return JSON.parse(new TextDecoder().decode(bytes));
    },
  },
});

// ── Schema-backed state with config: config must NOT be snapshotted ────────────
defineAgent({
  name: 'SnapReflConfig',
  id: { name: z.string() },
  snapshotting: { state: z.object({ count: z.number() }) },
  config: { greeting: z.string() },
  methods: { get: method({ input: {}, returns: z.number() }) },
}).implement({
  init: () => ({ count: 3 }),
  methods: {
    get() {
      return this.count;
    },
  },
});

// ── Custom save/load: user owns the bytes ──────────────────────────────────────
defineAgent({
  name: 'SnapCustom',
  id: { name: z.string() },
  snapshotting: 'default',
  methods: { get: method({ input: {}, returns: z.number() }) },
}).implement({
  init: () => ({ count: 5 }),
  methods: {
    get() {
      return this.count;
    },
  },
  snapshot: {
    save() {
      return new TextEncoder().encode(`count=${this.count}`);
    },
    load(bytes, _ctx) {
      return { count: Number(new TextDecoder().decode(bytes).split('=')[1]) };
    },
  },
});

defineAgent({
  name: 'SnapCustomWithStateSchema',
  id: { name: z.string() },
  snapshotting: { state: z.object({ count: z.number() }) },
  methods: {},
}).implement({
  init: () => ({ count: 0, resource: { marker: 'fresh' } }),
  methods: {},
  snapshot: {
    save() {
      return new TextEncoder().encode(JSON.stringify(this));
    },
    load() {
      return { count: 11, resource: { marker: 'restored' } };
    },
  },
});

defineAgent({
  name: 'SnapTypedSaveCustomLoad',
  id: { name: z.string() },
  snapshotting: { state: z.object({ count: z.number() }) },
  methods: {},
}).implement({
  init: () => ({ count: 4 }),
  methods: {},
  snapshot: {
    load(bytes) {
      return {
        count: JSON.parse(new TextDecoder().decode(bytes)).count,
      };
    },
  },
});

describe('snapshot — typed state', () => {
  it('restores state-held PrincipalRef values without converting ordinary records', async () => {
    const original = new PrincipalRef('https://login.example/', 'Subject-1');
    const other = new PrincipalRef('https://other.example/', 'Subject-2');
    const name = 'PrincipalSnapshot';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({
          creator: s.principalRef(),
          nested: z.object({ approver: s.principalRef() }),
          ordinary: z.object({ issuer: z.string(), subject: z.string() }),
        }),
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({
        creator: original,
        nested: { approver: other },
        ordinary: { issuer: 'https://login.example/', subject: 'Subject-1' },
      }),
      methods: {
        check() {
          expect(this.creator).toBeInstanceOf(PrincipalRef);
          expect(this.creator.equals(new PrincipalRef('https://login.example/', 'Subject-1'))).toBe(
            true,
          );
          expect(this.creator.equals(new PrincipalRef('https://login.example', 'Subject-1'))).toBe(
            false,
          );
          expect(this.creator.equals(new PrincipalRef('https://login.example/', 'subject-1'))).toBe(
            false,
          );
          expect(this.nested.approver).toBeInstanceOf(PrincipalRef);
          expect(this.nested.approver.equals(other)).toBe(true);
          expect(Object.getPrototypeOf(this.ordinary)).toBe(Object.prototype);
        },
      },
    });
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    expect(jsonOf(snapshot.data)).toEqual({
      creator: { issuer: 'https://login.example/', subject: 'Subject-1' },
      nested: {
        approver: { issuer: 'https://other.example/', subject: 'Subject-2' },
      },
      ordinary: { issuer: 'https://login.example/', subject: 'Subject-1' },
    });
    const restored = await restore(name, snapshot.data);
    expect(
      await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext),
    ).toEqual({ tag: 'ok', val: undefined });
    await expect(
      restore(
        name,
        new TextEncoder().encode(
          JSON.stringify({
            ...jsonOf(snapshot.data),
            creator: { issuer: 'https://login.example/', subject: 42 },
          }),
        ),
      ),
    ).rejects.toThrow('restoration failed');
  });

  it('saves and loads a runtime image agent through its hooks or state schema', async () => {
    defineAgent({
      name: 'RuntimeImageWithHooks',
      id: { name: z.string() },
      snapshotting: { policy: 'default', kind: 'runtime-image' },
      methods: { get: method({ input: {}, returns: z.number() }) },
    }).implement({
      init: () => ({ count: 7 }),
      methods: {
        get() {
          return this.count;
        },
      },
      snapshot: {
        save() {
          return new TextEncoder().encode(`count=${this.count}`);
        },
        load(bytes) {
          return { count: Number(new TextDecoder().decode(bytes).split('=')[1]) };
        },
      },
    });
    const hooks = simpleSnapshot(await (await initiate('RuntimeImageWithHooks')).saveSnapshot());
    expect(new TextDecoder().decode(hooks.data)).toBe('count=7');
    const restoredFromHooks = await restore('RuntimeImageWithHooks', hooks.data);
    expect(
      new TextDecoder().decode(simpleSnapshot(await restoredFromHooks.saveSnapshot()).data),
    ).toBe('count=7');

    defineAgent({
      name: 'RuntimeImageWithState',
      id: { name: z.string() },
      snapshotting: { state: z.object({ count: z.number() }), kind: 'runtime-image' },
      methods: {},
    }).implement({ init: () => ({ count: 9 }), methods: {} });
    const state = simpleSnapshot(await (await initiate('RuntimeImageWithState')).saveSnapshot());
    expect(jsonOf(state.data)).toEqual({ count: 9 });
    const restoredFromState = await restore('RuntimeImageWithState', state.data);
    expect(jsonOf(simpleSnapshot(await restoredFromState.saveSnapshot()).data)).toEqual({
      count: 9,
    });

    defineAgent({
      name: 'RuntimeImageMultipart',
      id: { name: z.string() },
      snapshotting: { policy: 'default', kind: 'runtime-image', multipart: { state: z.null() } },
      methods: {},
    }).implement({
      init: () => ({}),
      methods: {},
      snapshot: {
        save: () => ({ state: null, parts: new Map() }),
        load: () => ({}),
      },
    });
    expect((await (await initiate('RuntimeImageMultipart')).saveSnapshot()).kind).toBe('multipart');
  });

  it('declines to save a runtime image agent without snapshot hooks', async () => {
    const name = 'RuntimeImageNoHooksSave';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: { policy: 'default', kind: 'runtime-image' },
      methods: {},
    }).implement({ init: () => ({}), methods: {} });
    await expect((await initiate(name)).saveSnapshot()).rejects.toThrow(
      `agent type "${name}" has no snapshot hooks, so it can only have runtime image snapshots`,
    );
  });

  it('refuses at save a state that holds a PrincipalRef and a field of the wrong type', async () => {
    for (const [label, wrong] of [
      ['number', 5],
      ['missing', undefined],
    ] as const) {
      const name = `PrincipalSnapshotWrongField${label}`;
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: { state: z.object({ creator: s.principalRef(), label: z.string() }) },
        methods: { check: method({ input: {}, returns: z.void() }) },
      }).implement({
        init: () => ({
          creator: new PrincipalRef('https://login.example/', 'Subject-1'),
          label: wrong as unknown as string,
        }),
        methods: { check() {} },
      });
      await expect((await initiate(name)).saveSnapshot()).rejects.toContain(
        'snapshot state does not match its declared schema',
      );
    }
  });

  it('refuses at registration a state with a PrincipalRef and a field type the SDK cannot snapshot', () => {
    const name = 'PrincipalSnapshotWithDate';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: { state: z.object({ at: z.date(), creator: s.principalRef() }) },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({ init: () => ({}) as never, methods: { check() {} } });
    expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
      expect.stringContaining("Zod schema of kind 'date' is not yet supported"),
    ]);
  });

  it('refuses at registration a state with a PrincipalRef and an object that keeps unknown keys', () => {
    for (const [label, meta] of [
      ['loose', z.looseObject({ a: z.string() })],
      ['passthrough', z.object({ a: z.string() }).passthrough()],
      ['catchall', z.object({ a: z.string() }).catchall(z.number())],
    ] as const) {
      const name = `PrincipalSnapshotWith${label}`;
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: {
          state: z.object({ creator: s.principalRef(), nested: z.object({ meta }) }),
        },
        methods: { check: method({ input: {}, returns: z.void() }) },
      }).implement({ init: () => ({}) as never, methods: { check() {} } });
      expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
        expect.stringContaining('keeps unknown keys'),
      ]);
    }
  });

  it('restores a root option and a root discriminated union state with a marker', async () => {
    const creator = new PrincipalRef('https://login.example/', 'Subject-1');
    let seen: Record<string, unknown> = {};
    const cases = [
      {
        name: 'MarkerRootOption',
        state: s.option(z.object({ note: z.string() })),
        init: { note: 'retained' },
      },
      {
        name: 'MarkerRootUnion',
        state: z.discriminatedUnion('kind', [
          z.object({ kind: z.literal('a'), creator: s.principalRef() }),
          z.object({ kind: z.literal('b') }),
        ]),
        init: { kind: 'a', creator },
      },
    ];
    for (const { name, state, init } of cases) {
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: { state: state as never },
        methods: { check: method({ input: {}, returns: z.void() }) },
      }).implement({
        init: () => init as never,
        methods: {
          check(this: Record<string, unknown>) {
            seen = { ...this };
          },
        },
      } as never);
      const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
      const restored = await restore(name, snapshot.data);
      await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext);
      for (const [key, value] of Object.entries(init)) {
        if (value instanceof PrincipalRef) {
          expect(seen[key]).toBeInstanceOf(PrincipalRef);
          expect((seen[key] as PrincipalRef).equals(value)).toBe(true);
        } else {
          expect(seen[key]).toEqual(value);
        }
      }
    }
  });

  it('restores an absent and a present nullable optional field next to a marker, and refuses null at save', async () => {
    const creator = new PrincipalRef('https://login.example/', 'Subject-1');
    const define = (name: string, note: string | null | undefined, seen: { note?: unknown }) =>
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: {
          state: z.object({ creator: s.principalRef(), note: z.string().nullable().optional() }),
        },
        methods: { check: method({ input: {}, returns: z.void() }) },
      }).implement({
        init: () => (note === undefined ? { creator } : { creator, note }),
        methods: {
          check() {
            seen.note = this.note;
          },
        },
      });
    for (const [label, note] of [
      ['Absent', undefined],
      ['Present', 'x'],
    ] as const) {
      const name = `PrincipalSnapshotNullable${label}`;
      const seen: { note?: unknown } = { note: 'unset' };
      define(name, note, seen);
      const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
      expect(jsonOf(snapshot.data)).toEqual({
        creator: { issuer: 'https://login.example/', subject: 'Subject-1' },
        note: note ?? null,
      });
      const restored = await restore(name, snapshot.data);
      await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext);
      expect(seen.note).toBe(note);
    }
    define('PrincipalSnapshotNullableNull', null, {});
    await expect(
      (await initiate('PrincipalSnapshotNullableNull')).saveSnapshot(),
    ).rejects.toContain('the restored state differs at note');
  });

  it('restores a PrincipalRef inside a tagged union member', async () => {
    const creator = new PrincipalRef('https://login.example/', 'Subject-1');
    const name = 'PrincipalSnapshotTaggedUnion';
    let seen: unknown;
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({
          owner: z.union([
            z.object({ kind: z.literal('person'), creator: s.principalRef() }),
            z.object({ kind: z.literal('team'), team: z.string() }),
          ]),
        }),
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({ owner: { kind: 'person' as const, creator } }),
      methods: {
        check() {
          seen = 'creator' in this.owner ? this.owner.creator : undefined;
        },
      },
    });
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    const restored = await restore(name, snapshot.data);
    await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext);
    expect(seen).toBeInstanceOf(PrincipalRef);
    expect((seen as PrincipalRef).equals(creator)).toBe(true);
  });

  it('saves a negative zero next to a marker', async () => {
    const creator = new PrincipalRef('https://login.example/', 'Subject-1');
    const name = 'PrincipalSnapshotNegativeZero';
    let seen: { n: number; creator: PrincipalRef } | undefined;
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({ n: z.number(), creator: s.principalRef() }),
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({ n: Math.round(-0.4), creator }),
      methods: {
        check() {
          seen = { n: this.n, creator: this.creator };
        },
      },
    });
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    const restored = await restore(name, snapshot.data);
    await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext);
    expect(seen!.n).toBe(0);
    expect(seen!.creator.equals(creator)).toBe(true);
  });

  it('returns the member of a tagged union that the method chose', async () => {
    const creator = new PrincipalRef('https://login.example/', 'Subject-1');
    const name = 'PrincipalTaggedUnionResult';
    defineAgent({
      name,
      id: { name: z.string() },
      methods: {
        pick: method({
          input: {},
          returns: z.union([
            z.object({ kind: z.literal('a'), creator: s.principalRef() }),
            z.object({ kind: z.literal('b'), creator: s.principalRef() }),
          ]),
        }),
      },
    }).implement({
      init: () => ({}),
      methods: { pick: () => ({ kind: 'b' as const, creator }) },
    });
    const result = await (
      await initiate(name)
    ).invoke('pick', schemaValueToWit(v.record([])), anonymousContext);
    expect(result.tag).toBe('ok');
    const wire = schemaValueFromWit(result.val as never) as Extract<
      SchemaValue,
      { tag: 'variant' }
    >;
    expect(wire.tag).toBe('variant');
    expect(wire.caseIndex).toBe(1);
  });

  it('restores a PrincipalRef inside a lazy object', async () => {
    const creator = new PrincipalRef('https://login.example/', 'Subject-1');
    const name = 'PrincipalSnapshotLazyObject';
    let seen: unknown;
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({
          owner: z.lazy(() => z.object({ creator: s.principalRef() })),
        }),
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({ owner: { creator } }),
      methods: {
        check() {
          seen = this.owner.creator;
        },
      },
    });
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    const restored = await restore(name, snapshot.data);
    await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext);
    expect(seen).toBeInstanceOf(PrincipalRef);
    expect((seen as PrincipalRef).equals(creator)).toBe(true);
  });

  it('refuses at registration a lazy state with a PrincipalRef and a field type the SDK cannot snapshot', () => {
    const name = 'PrincipalSnapshotLazyDate';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.lazy(() => z.object({ at: z.date(), creator: s.principalRef() })) as never,
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({ init: () => ({}) as never, methods: { check() {} } });
    expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
      expect.stringContaining("Zod schema of kind 'date' is not yet supported"),
    ]);
  });

  it('lets custom byte hooks own their snapshot format', () => {
    const name = 'CustomSnapshotWithDate';
    const owner = new PrincipalRef('https://example.test/', 'alice');
    defineAgent({
      name,
      id: {},
      methods: {},
      snapshotting: { state: z.object({ owner: s.principalRef(), at: z.date() }) },
    }).implement({
      init: () => ({ owner, at: new Date(10) }),
      methods: {},
      snapshot: {
        save() {
          return new Uint8Array([(this as unknown as { at: Date }).at.getTime()]);
        },
        load(data: Uint8Array) {
          return { owner, at: new Date(data[0]) };
        },
      },
    } as never);
    expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
    expect(AgentInitiatorRegistry.lookup(name)).toBeDefined();
  });

  it('does not unroll a marker-free recursive lazy state schema at definition', () => {
    for (const [label, extra] of [
      ['WithUnknown', { label: z.unknown() }],
      ['Plain', {}],
    ] as const) {
      let expansions = 0;
      const tree = (): z.ZodType => {
        expansions++;
        return z.object({ children: z.array(z.lazy(tree)) });
      };
      const name = `MarkerFreeRecursiveSnapshot${label}`;
      defineAgent({
        name,
        id: {},
        methods: {},
        snapshotting: { state: z.object({ ...extra, tree: z.lazy(tree) }) },
      } as never).implement({ init: () => ({ tree: { children: [] } }), methods: {} } as never);
      expect(expansions).toBeLessThanOrEqual(1001);
      expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
    }
  });

  it.each([
    ['Zod', 'first'],
    ['Zod', 'last'],
    ['Valibot', 'first'],
    ['Valibot', 'last'],
  ] as const)(
    'saves a %s PrincipalRef declared %s among more lazy fields than the scan calls',
    async (vendor, order) => {
      const names = Array.from({ length: 1001 }, (_, i) => `field${i}`);
      const lazyFields = Object.fromEntries(
        names.map((field) => {
          const leaf = vendor === 'Zod' ? z.string() : vb.string();
          return [
            field,
            vendor === 'Zod'
              ? z.lazy(() => leaf as z.ZodString)
              : vb.lazy(() => leaf as vb.StringSchema<undefined>),
          ];
        }),
      );
      const values = Object.fromEntries(names.map((field) => [field, field]));
      const owner = new PrincipalRef('https://example.test/', 'alice');
      const marker =
        vendor === 'Zod'
          ? s.principalRef()
          : (s.principalRef() as unknown as vb.GenericSchema<PrincipalRef>);
      const shape =
        order === 'first' ? { owner: marker, ...lazyFields } : { ...lazyFields, owner: marker };
      const state = vendor === 'Zod' ? z.object(shape as never) : vb.object(shape as never);
      const name = `LazyFieldOrder${vendor}${order}`;
      defineAgent({
        name,
        id: { name: z.string() },
        methods: {},
        snapshotting: { state },
      } as never).implement({ init: () => ({ ...values, owner }), methods: {} } as never);
      const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
      expect(jsonOf(snapshot.data).owner).toEqual({ issuer: owner.issuer, subject: owner.subject });
    },
  );

  it('does not spend the lazy scan budget on one getter that many wrappers share', async () => {
    const owner = new PrincipalRef('https://example.test/', 'alice');
    const shared = () => z.object({ v: z.string() });
    const names = Array.from({ length: 1001 }, (_, i) => `field${i}`);
    const name = 'LazySharedGetter';
    defineAgent({
      name,
      id: { name: z.string() },
      methods: {},
      snapshotting: {
        state: z.object({
          holder: z.lazy(() => z.object({ owner: s.principalRef() })),
          ...Object.fromEntries(names.map((field) => [field, z.lazy(shared)])),
        }),
      },
    } as never).implement({
      init: () => ({
        holder: { owner },
        ...Object.fromEntries(names.map((field) => [field, { v: field }])),
      }),
      methods: {},
    } as never);
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    expect(jsonOf(snapshot.data).holder.owner).toEqual({
      issuer: owner.issuer,
      subject: owner.subject,
    });
  });

  it.each([999, 1000])(
    'saves a PrincipalRef behind a lazy field next to %i lazy siblings with their own thunks',
    async (count) => {
      const owner = new PrincipalRef('https://example.test/', 'alice');
      const shared = () => z.object({ v: z.string() });
      const names = Array.from({ length: count }, (_, i) => `field${i}`);
      const name = `LazySiblings${count}`;
      defineAgent({
        name,
        id: { name: z.string() },
        methods: {},
        snapshotting: {
          state: z.object({
            holder: z.lazy(() => z.object({ owner: s.principalRef() })),
            ...Object.fromEntries(names.map((field) => [field, z.lazy(() => shared())])),
          }),
        },
      } as never).implement({
        init: () => ({
          holder: { owner },
          ...Object.fromEntries(names.map((field) => [field, { v: field }])),
        }),
        methods: {},
      } as never);
      const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
      expect(jsonOf(snapshot.data).holder.owner).toEqual({
        issuer: owner.issuer,
        subject: owner.subject,
      });
    },
  );

  it.each([
    [64, true],
    [65, false],
  ] as const)('finds a PrincipalRef behind %i nested lazy schemas: %s', async (levels, found) => {
    const owner = new PrincipalRef('https://example.test/', 'alice');
    let schema: z.ZodType = z.object({ owner: s.principalRef() });
    let value: Record<string, unknown> = { owner };
    for (let level = 0; level < levels; level++) {
      const inner = schema;
      schema = z.lazy(() => z.object({ next: inner }));
      value = { next: value };
    }
    const state = value;
    const name = `LazyDepth${levels}`;
    defineAgent({
      name,
      id: { name: z.string() },
      methods: {},
      snapshotting: { state: z.object({ root: schema }) },
    } as never).implement({ init: () => ({ root: state }), methods: {} } as never);
    expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
    const save = (await initiate(name)).saveSnapshot();
    if (found) await expect(save).resolves.toBeDefined();
    else await expect(save).rejects.toBeDefined();
  });

  it('finds a PrincipalRef behind a shared getter that the scan first meets deep', async () => {
    const owner = new PrincipalRef('https://example.test/', 'alice');
    const shared = () => z.object({ inner: z.lazy(() => z.object({ owner: s.principalRef() })) });
    let deep: z.ZodType = z.lazy(shared);
    for (let level = 0; level < 63; level++) {
      const inner = deep;
      deep = z.lazy(() => z.object({ next: inner }));
    }
    const name = 'LazySharedDeepFirst';
    defineAgent({
      name,
      id: { name: z.string() },
      methods: {},
      snapshotting: { state: z.object({ near: z.lazy(shared), far: z.optional(deep) }) },
    } as never).implement({ init: () => ({ near: { inner: { owner } } }), methods: {} } as never);
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    expect(jsonOf(snapshot.data).near.inner.owner).toEqual({
      issuer: owner.issuer,
      subject: owner.subject,
    });
  });

  it('refuses at registration a marker state that holds a capability', () => {
    for (const [label, field, kind] of [
      ['Secret', s.secret(z.string()), 'secret at state.held'],
      ['QuotaToken', s.quotaToken(), 'quota-token at state.held'],
      ['PermissionCard', s.permissionCard({ polymorphic: true }), 'permission-card at state.held'],
      ['Stream', s.stream(z.string()), 'stream at state.held'],
      [
        'NestedSecret',
        z.object({ inner: z.array(s.secret(z.string()) as never) }),
        'secret at state.held.inner',
      ],
    ] as const) {
      const name = `PrincipalSnapshotHolding${label}`;
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: { state: z.object({ creator: s.principalRef(), held: field as never }) },
        methods: { check: method({ input: {}, returns: z.void() }) },
      }).implement({ init: () => ({}) as never, methods: { check() {} } });
      expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
        expect.stringContaining(`holds a ${kind}`),
      ]);
    }
  });

  it('registers a marker state that holds a capability when custom hooks own the format', () => {
    const name = 'PrincipalSnapshotSecretCustomHooks';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({ creator: s.principalRef(), held: s.secret(z.string()) as never }),
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({}) as never,
      methods: { check() {} },
      snapshot: { save: () => new Uint8Array(), load: () => ({}) as never },
    } as never);
    expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
  });

  it('refuses at save a state with a marker that holds a key its schema drops', async () => {
    const name = 'PrincipalSnapshotExtraKey';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({ creator: s.principalRef(), nested: z.object({ a: z.string() }) }),
      },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({
        creator: new PrincipalRef('https://login.example/', 'Subject-1'),
        nested: { a: 'x', extra: 1 } as { a: string },
      }),
      methods: { check() {} },
    });
    await expect((await initiate(name)).saveSnapshot()).rejects.toContain(
      'the restored state differs at nested.extra',
    );
  });

  it.each(['config', 'getId'])(
    'rejects the reserved top-level state field %s during initialization and restoration',
    async (key) => {
      const message = JSON.stringify(`State field "${key}" is reserved by the SDK`).slice(1, -1);
      for (const asynchronous of [false, true]) {
        const name = `ReservedState${key}${asynchronous}`;
        defineAgent({
          name,
          id: { name: z.string() },
          snapshotting: { state: z.object({ [key]: z.string().optional() }) },
          methods: {},
        }).implement({
          init: () => {
            const state = { [key]: undefined };
            return asynchronous ? Promise.resolve(state) : state;
          },
          methods: {},
        });
        await expect(initiate(name)).rejects.toThrow(`initialization failed: ${message}`);
        await expect(
          restore(name, new TextEncoder().encode(JSON.stringify({ [key]: 'collision' }))),
        ).rejects.toThrow(`restoration failed: ${message}`);
      }

      const name = `ReservedCustomState${key}`;
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: 'default',
        methods: {},
      }).implement({
        init: () => ({}),
        methods: {},
        snapshot: {
          save: () => new Uint8Array(),
          load: () => ({ [key]: undefined }),
        },
      });
      await expect(restore(name, new Uint8Array())).rejects.toThrow(
        `restoration failed: ${message}`,
      );
    },
  );

  it('preserves nested state fields with reserved names', async () => {
    const data = {
      config: 'user config',
      getId: 'id',
      getPrincipal: 'user',
    };
    const name = 'NestedReservedState';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({
          data: z.object({
            config: z.string(),
            getId: z.string(),
            getPrincipal: z.string(),
          }),
        }),
      },
      methods: {},
    }).implement({ init: () => ({ data }), methods: {} });
    const agent = await initiate(name);
    const snapshot = simpleSnapshot(await agent.saveSnapshot());
    expect(jsonOf(snapshot.data)).toEqual({ data });
    const restored = await restore(name, snapshot.data);
    expect(jsonOf(simpleSnapshot(await restored.saveSnapshot()).data)).toEqual({ data });
  });

  it('serializes the declared state fields without config or helpers', async () => {
    const agent = await initiate('SnapTypedCounter');
    const snap = simpleSnapshot(await agent.saveSnapshot());
    expect(snap.mimeType).toBe('application/json');
    expect(jsonOf(snap.data)).toEqual({ count: 7 });
  });

  it('omits optional undefined object fields when saving and restoring typed state', async () => {
    const state = z.object({
      items: z.array(z.object({ text: z.string(), tag: z.string().optional(), count: z.number() })),
      labels: z.record(z.string(), z.string().optional()),
    });
    const name = 'OptionalUndefinedSnapshot';
    let seen: unknown;
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: { state },
      methods: { check: method({ input: {}, returns: z.void() }) },
    }).implement({
      init: () => ({
        items: [
          { text: 'untagged', tag: undefined, count: -0 },
          { text: 'tagged', tag: 'x', count: 3 },
        ],
        labels: { constructor: undefined, text: 'keep me' },
      }),
      methods: {
        check() {
          seen = { items: this.items, labels: this.labels };
        },
      },
    });
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    const expected = {
      items: [
        { text: 'untagged', count: 0 },
        { text: 'tagged', tag: 'x', count: 3 },
      ],
      labels: { text: 'keep me' },
    };
    expect(jsonOf(snapshot.data)).toStrictEqual(expected);
    const restored = await restore(name, snapshot.data);
    await restored.invoke('check', schemaValueToWit(v.record([])), anonymousContext);
    expect(seen).toStrictEqual(expected);
    expect(state.safeParse(seen).success).toBe(true);
  });

  it.each([
    ['undefined', z.undefined()],
    ['union', z.union([z.string(), z.undefined()])],
  ])('rejects typed snapshots that omit a required %s key', async (label, tag) => {
    const name = `RequiredUndefinedSnapshot${label}`;
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: { state: z.object({ items: z.array(z.object({ tag })) }) },
      methods: {},
    }).implement({
      init: () => ({ items: [{ tag: undefined }] }),
      methods: {},
    });
    await expect((await initiate(name)).saveSnapshot()).rejects.toContain(
      'snapshot state does not match its declared schema',
    );
  });

  it('rejects an omission that selects a schema branch which discards defined state', async () => {
    const name = 'UndefinedSnapshotUnionBranch';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: {
        state: z.object({
          item: z.union([z.object({ tag: z.undefined(), text: z.string() }), z.object({})]),
        }),
      },
      methods: {},
    }).implement({
      init: () => ({ item: { tag: undefined, text: 'keep me' } }),
      methods: {},
    });
    await expect((await initiate(name)).saveSnapshot()).rejects.toContain(
      'snapshot state does not match its declared schema',
    );
  });

  it('rejects typed omission when the validator reuses its output object', async () => {
    const output = { tag: undefined, text: '' };
    const state = z
      .object({ tag: z.undefined().optional(), text: z.string() })
      .transform((input) => {
        output.text = Object.hasOwn(input, 'tag') ? input.text : 'fallback';
        return output;
      });
    const name = 'ReusedTypedOutput';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: { state },
      methods: {},
    }).implement({
      init: () => ({ tag: undefined, text: 'keep me' }),
      methods: {},
    });
    await expect((await initiate(name)).saveSnapshot()).rejects.toContain(
      'the restored state differs',
    );
  });

  it.each(['absent', 'defined'])(
    'validates once per typed save when the optional field is %s',
    async (tag) => {
      let validations = 0;
      const name = `UnchangedSnapshotProjection${tag}`;
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: {
          state: z.object({
            items: z
              .array(z.object({ text: z.string(), tag: z.string().optional() }))
              .superRefine(() => {
                validations++;
              }),
          }),
        },
        methods: {},
      }).implement({
        init: () => ({
          items: [tag === 'absent' ? { text: 'keep me' } : { text: 'keep me', tag }],
        }),
        methods: {},
      });
      const agent = await initiate(name);
      validations = 0;
      const snapshot = simpleSnapshot(await agent.saveSnapshot());
      expect(jsonOf(snapshot.data)).toStrictEqual({
        items: [tag === 'absent' ? { text: 'keep me' } : { text: 'keep me', tag }],
      });
      expect(validations).toBe(1);
    },
  );

  it('lets a custom loader rebuild a required key omitted from typed snapshot JSON', async () => {
    const name = 'CustomRequiredUndefinedSnapshot';
    defineAgent({
      name,
      id: { name: z.string() },
      snapshotting: { state: z.object({ tag: z.undefined() }) },
      methods: {},
    }).implement({
      init: () => ({ tag: undefined }),
      methods: {},
      snapshot: { load: () => ({ tag: undefined }) },
    });
    const snapshot = simpleSnapshot(await (await initiate(name)).saveSnapshot());
    expect(jsonOf(snapshot.data)).toStrictEqual({});
    const restored = await restore(name, snapshot.data);
    expect(jsonOf(simpleSnapshot(await restored.saveSnapshot()).data)).toStrictEqual({});
  });

  it('rejects ordinary state fields missing from the declared snapshot schema', async () => {
    const agent = await initiate('SnapUndeclaredState');
    await expect(agent.saveSnapshot()).rejects.toContain('undeclared fields: scratch');
  });

  it('rejects user function state instead of silently omitting it', async () => {
    const agent = await initiate('SnapFunctionState');
    await expect(agent.saveSnapshot()).rejects.toContain(
      'Cannot automatically snapshot function field "callback"',
    );
  });

  it('round-trips through the schema on load', async () => {
    const agent = await restore(
      'SnapTypedCounter',
      new TextEncoder().encode(JSON.stringify({ count: 42 })),
    );
    expect(jsonOf(simpleSnapshot(await agent.saveSnapshot()).data)).toEqual({ count: 42 });
  });

  it('rejects a snapshot that violates the declared schema', async () => {
    await expect(
      restore('SnapTypedCounter', new TextEncoder().encode(JSON.stringify({ count: 'nope' }))),
    ).rejects.toBeTruthy();
  });
});

describe('snapshot — schema-backed config', () => {
  it('does NOT serialize the live config accessor', async () => {
    const agent = await initiate('SnapReflConfig');
    const state = jsonOf(simpleSnapshot(await agent.saveSnapshot()).data);
    expect(state).toEqual({ count: 3 });
    expect('config' in state).toBe(false);
  });
});

describe('snapshot — custom save/load', () => {
  it('uses typed saving with a custom load-only restoration factory', async () => {
    const initial = await initiate('SnapTypedSaveCustomLoad');
    const snapshot = simpleSnapshot(await initial.saveSnapshot());
    expect(snapshot.mimeType).toBe('application/json');
    expect(jsonOf(snapshot.data)).toEqual({ count: 4 });

    const restored = await restore('SnapTypedSaveCustomLoad', snapshot.data);
    expect(jsonOf(simpleSnapshot(await restored.saveSnapshot()).data)).toEqual({ count: 4 });
  });

  it('returns the bytes of a custom save as a custom result and restores from them', async () => {
    const agent = await initiate('SnapCustom');
    const snap = simpleSnapshot(await agent.saveSnapshot());
    expect(snap.mimeType).toBe('application/octet-stream');
    expect(new TextDecoder().decode(snap.data)).toBe('count=5');

    const restored = await restore('SnapCustom', new TextEncoder().encode('count=99'));
    expect(new TextDecoder().decode(simpleSnapshot(await restored.saveSnapshot()).data)).toBe(
      'count=99',
    );
  });

  it('keeps the complete custom-restored state when a state schema is also declared', async () => {
    const restored = await restore('SnapCustomWithStateSchema', new Uint8Array());
    expect(jsonOf(simpleSnapshot(await restored.saveSnapshot()).data)).toMatchObject({
      count: 11,
      resource: { marker: 'restored' },
    });
  });

  it('uses restoration as an alternative factory and supplies identity and the caller', async () => {
    separationInitCount = 0;
    separationRestoreCount = 0;
    const restored = await restore(
      'SnapSeparatedFactories',
      new TextEncoder().encode('{"count":12}'),
    );

    expect(separationInitCount).toBe(0);
    expect(separationRestoreCount).toBe(1);
    expect(restoredCallerKind).toBe('anonymous');
    expect(restoredId).toEqual({ name: 'c1' });
    expect(String(restoredAgentId)).toBe(SELF_AGENT_ID);
    expect(Object.getOwnPropertyDescriptor(restoredConfig, 'greeting')?.get).toBeTypeOf('function');
    const saved = jsonOf(simpleSnapshot(await restored.saveSnapshot()).data);
    expect(saved).toMatchObject({ count: 12 });
    expect(saved.agentId).toBe(SELF_AGENT_ID);

    await initiate('SnapSeparatedFactories');
    expect(separationInitCount).toBe(1);
    expect(separationRestoreCount).toBe(1);
  });
});

type Constructed = { path: string; options: unknown };

/**
 * Loads a fresh copy of the SDK with fakes of the `node:sqlite` builtin and of `existsSync`,
 * which record the databases that the SDK opens, warms, serializes and restores.
 */
async function isolate() {
  vi.resetModules();
  const constructed: Constructed[] = [];
  const warmed: string[] = [];
  const databaseDefaults = {
    pragmas: { page_count: 1, page_size: 4096, cache_size: -2000 } as Record<string, number>,
  };
  class FakeDatabaseSync {
    bytes = new Uint8Array();
    inTransaction = false;
    isOpen = true;
    pragmas: Record<string, number> = { ...databaseDefaults.pragmas };
    returnArrays = false;
    warmUpError: string | undefined = undefined;
    constructor(
      readonly path: string,
      options?: unknown,
    ) {
      constructed.push({ path, options });
    }
    location() {
      return this.path === ':memory:' || this.path === '' ? null : this.path;
    }
    prepare(sql: string) {
      const pragma = sql.match(/^PRAGMA (\w+)$/)?.[1];
      return {
        get: () => {
          if (this.warmUpError !== undefined) {
            throw new Error(this.warmUpError);
          }
          if (pragma !== undefined) {
            return this.returnArrays ? [this.pragmas[pragma]] : { [pragma]: this.pragmas[pragma] };
          }
          warmed.push(`${this.path}: ${sql}`);
          return undefined;
        },
      };
    }
  }
  class FakeStatementSync {}
  class FakeSession {}
  class FakeSqlTagStore {}
  const serializeDatabaseSync = vi.fn((db: FakeDatabaseSync) => db.bytes.slice());
  const restoreDatabaseSync = vi.fn((db: FakeDatabaseSync, bytes: Uint8Array) => {
    db.bytes = bytes.slice();
  });
  vi.doMock('../src/internal/sqlite', () => ({
    DatabaseSync: FakeDatabaseSync,
    StatementSync: FakeStatementSync,
    Session: FakeSession,
    SQLTagStore: FakeSqlTagStore,
    serializeDatabaseSync,
    restoreDatabaseSync,
    isAutocommitDatabaseSync: (db: FakeDatabaseSync) => {
      if (!db.isOpen) throw new Error('database is not open');
      return !db.inTransaction;
    },
  }));
  const existingFiles = new Set(['/data/app.db', '/data/other.db']);
  const existsSync = vi.fn((path: string) => existingFiles.has(path));
  vi.doMock('node:fs', async (importOriginal) => ({
    ...(await importOriginal<typeof import('node:fs')>()),
    existsSync,
  }));
  const [
    { defineAgent: isolatedDefineAgent },
    { method: isolatedMethod },
    isolatedGuest,
    multipart,
    { AgentInitiatorRegistry: isolatedInitiators },
    { REOPENED_DATABASE_OPTIONS },
  ] = await Promise.all([
    import('../src/defineAgent'),
    import('../src/method'),
    import('../src'),
    import('../src/internal/multipart'),
    import('../src/internal/registry/agentInitiatorRegistry'),
    import('../src/internal/databaseSnapshot'),
  ]);
  const idValue = v.record([v.string('database')]);
  const select = (name: string) => {
    selectSelfAgent(name);
  };
  const initiateIsolated = async (name: string) => {
    select(name);
    const result = await isolatedInitiators
      .lookup(name)!
      .initiate(schemaValueToWit(idValue), anonymousContext);
    if (result.tag === 'err') throw result.val;
    return result.val as unknown as {
      saveSnapshot(): Promise<SnapshotTransport>;
    };
  };
  const boundaryOf = (mimeType: string) => mimeType.match(/boundary=([^\s;]+)/)![1];
  return {
    FakeDatabaseSync,
    FakeStatementSync,
    existingFiles,
    existsSync,
    databaseDefaults,
    constructed,
    warmed,
    serializeDatabaseSync,
    restoreDatabaseSync,
    isolatedDefineAgent,
    isolatedMethod,
    isolatedGuest,
    multipart,
    REOPENED_DATABASE_OPTIONS,
    select,
    initiateIsolated,
    boundaryOf,
  };
}

function unmockSqlite() {
  vi.doUnmock('../src/internal/sqlite');
  vi.doUnmock('node:fs');
  vi.resetModules();
}

describe('snapshot — multipart databases', () => {
  afterEach(unmockSqlite);

  it('hydrates a loader-owned database without warming it before installation', async () => {
    const env = await isolate();
    let initializeCalls = 0;
    env
      .isolatedDefineAgent({
        name: 'NestedDatabaseState',
        id: { name: z.string() },
        snapshotting: { state: z.object({ nested: z.any() }) },
        methods: {},
      })
      .implement({
        init: () => ({ nested: { database: new env.FakeDatabaseSync(':memory:') } }),
        methods: {},
      });
    env
      .isolatedDefineAgent({
        name: 'OpenDatabaseState',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          const database = new env.FakeDatabaseSync(':memory:');
          database.inTransaction = true;
          return { count: 1, database };
        },
        methods: {},
      });
    env
      .isolatedDefineAgent({
        name: 'MultipartRestore',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: { get: env.isolatedMethod({ input: {}, returns: z.number() }) },
      })
      .implement({
        init: () => {
          initializeCalls += 1;
          return { count: 0 };
        },
        methods: {
          get() {
            return this.count;
          },
        },
        snapshot: {
          load(bytes) {
            const { count } = JSON.parse(new TextDecoder().decode(bytes));
            return { count, database: new env.FakeDatabaseSync(':memory:') };
          },
        },
      });

    const nestedDatabase = await env.initiateIsolated('NestedDatabaseState');
    await expect(nestedDatabase.saveSnapshot()).rejects.toContain(
      'Cannot automatically snapshot nested resource field "nested.database"',
    );
    const openDatabase = await env.initiateIsolated('OpenDatabaseState');
    await expect(openDatabase.saveSnapshot()).rejects.toContain('an open transaction exists');

    env.select('MultipartRestore');
    const databaseBytes = new Uint8Array([4, 5, 6]);
    const encoded = env.multipart.encodeMultipart([
      {
        name: 'state',
        contentType: 'application/json',
        body: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 17 },
            fileDatabases: {},
          }),
        ),
      },
      {
        name: 'db:database',
        contentType: 'application/x-sqlite3',
        body: databaseBytes,
      },
    ]);

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: encoded.data,
        mimeType: `multipart/mixed; boundary=${encoded.boundary}`,
      },
      databaseInput,
    );
    expect(initializeCalls).toBe(0);
    expect(env.restoreDatabaseSync).toHaveBeenCalledTimes(1);
    expect(env.restoreDatabaseSync.mock.calls[0][1]).toEqual(databaseBytes);
    expect(env.warmed).toEqual([]);

    const saved = await env.isolatedGuest.saveSnapshot.save();
    const parts = env.multipart.decodeMultipart(saved.payload, env.boundaryOf(saved.mimeType));
    const statePart = parts.find((part) => part.name === 'state');
    const databasePart = parts.find((part) => part.name === 'db:database');
    expect(JSON.parse(new TextDecoder().decode(statePart!.body)).state).toEqual({ count: 17 });
    expect(databasePart!.body).toEqual(databaseBytes);
  });
});

describe('snapshot — database plan', () => {
  it('records a field named __proto__ as an own field', async () => {
    const { planDatabases, takeDatabases } = await import('../src/internal/databaseSnapshot');
    const plan = planDatabases([{ name: '__proto__', autocommit: true, location: '/data/app.db' }]);
    if (plan.tag !== 'ok') throw new Error(plan.val);
    expect(Object.hasOwn(plan.val.fileDatabases, '__proto__')).toBe(true);
    expect(JSON.parse(JSON.stringify(plan.val.fileDatabases))).toEqual(
      JSON.parse('{"__proto__":"/data/app.db"}'),
    );

    const { ordinary } = takeDatabases([['__proto__', 5]]);
    expect(Object.hasOwn(ordinary, '__proto__')).toBe(true);
    expect(JSON.stringify(ordinary)).toBe('{"__proto__":5}');
  });

  it('serializes databases without a location and records the location of the others', async () => {
    const { planDatabases } = await import('../src/internal/databaseSnapshot');
    expect(
      planDatabases([
        { name: 'memory', autocommit: true, location: null },
        { name: 'file', autocommit: true, location: '/data/app.db' },
      ]),
    ).toEqual({
      tag: 'ok',
      val: { inMemory: ['memory'], fileDatabases: { file: '/data/app.db' } },
    });
    expect(planDatabases([])).toEqual({ tag: 'ok', val: { inMemory: [], fileDatabases: {} } });
  });

  it('fails on an in-memory field name that a multipart part name cannot hold', async () => {
    const { planDatabases } = await import('../src/internal/databaseSnapshot');
    for (const name of ['a"b', 'a\rb', 'a\nb', 'db\uD800x', 'db\uDC00x', 'db\uD800']) {
      const plan = planDatabases([{ name, autocommit: true, location: null }]);
      expect(plan).toEqual({
        tag: 'err',
        val: expect.stringContaining(
          `Cannot snapshot in-memory database ${JSON.stringify(name)}: its field name contains`,
        ),
      });
    }
  });

  it('rejects a snapshot that names a field both in memory and in fileDatabases', async () => {
    const { decodeSnapshotDatabases } = await import('../src/internal/databaseSnapshot');
    const parts = [
      { name: 'state', contentType: 'application/json', body: new Uint8Array() },
      { name: 'db:db', contentType: 'application/x-sqlite3', body: new Uint8Array([1]) },
    ];
    expect(() =>
      decodeSnapshotDatabases(
        parts,
        { fileDatabases: { db: '/data/app.db' } },
        'multipart state part',
      ),
    ).toThrow(
      `multipart state part names database field "db" both in memory and in 'fileDatabases'`,
    );
    expect(
      decodeSnapshotDatabases(parts, { fileDatabases: { other: '/data/app.db' } }, 'x'),
    ).toEqual({
      inMemory: [{ name: 'db', bytes: new Uint8Array([1]) }],
      fileDatabases: { other: '/data/app.db' },
    });
  });

  it('keeps an in-memory field name with a surrogate pair', async () => {
    const { planDatabases } = await import('../src/internal/databaseSnapshot');
    expect(planDatabases([{ name: 'db\uD83D\uDE00', autocommit: true, location: null }])).toEqual({
      tag: 'ok',
      val: { inMemory: ['db\uD83D\uDE00'], fileDatabases: {} },
    });
  });

  it('keeps a file-backed field name that a multipart part name cannot hold, as a JSON key', async () => {
    const { planDatabases, decodeSnapshotDatabases } =
      await import('../src/internal/databaseSnapshot');
    const name = 'a"b\r\nc';
    const plan = planDatabases([{ name, autocommit: true, location: '/data/app.db' }]);
    if (plan.tag !== 'ok') throw new Error(plan.val);
    const envelope = JSON.parse(JSON.stringify({ fileDatabases: plan.val.fileDatabases }));
    expect(decodeSnapshotDatabases([], envelope, 'JSON snapshot').fileDatabases).toEqual({
      [name]: '/data/app.db',
    });
  });

  it('fails on an open transaction of any database and names the field', async () => {
    const { planDatabases } = await import('../src/internal/databaseSnapshot');
    for (const location of [null, '/data/app.db']) {
      const plan = planDatabases([
        { name: 'first', autocommit: true, location: null },
        { name: 'busy', autocommit: false, location },
      ]);
      expect(plan.tag).toBe('err');
      expect(plan.val).toContain('Cannot snapshot database "busy": an open transaction exists');
    }
  });
});

describe('snapshot — restore plan', () => {
  it('reads every page only of a database that fits in its page cache', async () => {
    const { fitsInPageCache } = await import('../src/internal/databaseSnapshot');
    // The default cache_size of -2000 is 2000 KiB. With 88 bytes of extra space per page, that
    // is a limit of floor(2048000 / 4184) = 489 pages of 4096 bytes, and SQLite keeps at most 488.
    expect(fitsInPageCache({ pageCount: 488, pageSize: 4096, cacheSize: -2000 })).toBe(true);
    expect(fitsInPageCache({ pageCount: 489, pageSize: 4096, cacheSize: -2000 })).toBe(false);
    expect(fitsInPageCache({ pageCount: 500, pageSize: 4096, cacheSize: -2000 })).toBe(false);
    // 1024-byte pages: floor(2048000 / 1112) = 1841 pages, so at most 1840.
    expect(fitsInPageCache({ pageCount: 1840, pageSize: 1024, cacheSize: -2000 })).toBe(true);
    expect(fitsInPageCache({ pageCount: 1841, pageSize: 1024, cacheSize: -2000 })).toBe(false);
    // A positive cache_size is a limit in pages, so at most that many pages minus one stay.
    expect(fitsInPageCache({ pageCount: 99, pageSize: 4096, cacheSize: 100 })).toBe(true);
    expect(fitsInPageCache({ pageCount: 100, pageSize: 4096, cacheSize: 100 })).toBe(false);
    expect(fitsInPageCache({ pageCount: 1, pageSize: 4096, cacheSize: 0 })).toBe(false);
    // An empty database never fits, because serializing it writes its first page.
    expect(fitsInPageCache({ pageCount: 0, pageSize: 4096, cacheSize: -2000 })).toBe(false);
    expect(fitsInPageCache({ pageCount: NaN, pageSize: 4096, cacheSize: -2000 })).toBe(false);
  });

  const bytes = new Uint8Array([1, 2, 3]);

  it('opens a new database for each empty field and warms every new database once', async () => {
    const { planRestore } = await import('../src/internal/databaseSnapshot');
    expect(
      planRestore([['count', { kind: 'other' }]], {
        inMemory: [{ name: 'memDb', bytes }],
        fileDatabases: { fileDb: '/data/app.db' },
      }),
    ).toEqual({
      tag: 'ok',
      val: {
        open: [
          { name: 'memDb', location: null },
          { name: 'fileDb', location: '/data/app.db' },
        ],
        warm: [
          { name: 'memDb', allPages: false },
          { name: 'fileDb', allPages: true },
        ],
      },
    });
  });

  it('keeps the databases that the state holds and warms each eligible connection once', async () => {
    const { planRestore } = await import('../src/internal/databaseSnapshot');
    expect(
      planRestore(
        [
          ['memDb', { kind: 'database', warming: { instance: 0, location: null } }],
          ['fileDb', { kind: 'database', warming: { instance: 1, location: '/data/app.db' } }],
          ['alias', { kind: 'database', warming: { instance: 1, location: '/data/app.db' } }],
          ['otherDb', { kind: 'database' }],
        ],
        { inMemory: [{ name: 'memDb', bytes }], fileDatabases: { fileDb: '/data/app.db' } },
      ),
    ).toEqual({
      tag: 'ok',
      val: {
        open: [],
        warm: [
          { name: 'memDb', allPages: false },
          { name: 'fileDb', allPages: true },
        ],
      },
    });
  });

  it('fails when a file that the load must open does not exist', async () => {
    const { missingDatabaseFile } = await import('../src/internal/databaseSnapshot');
    const plan = {
      open: [
        { name: 'memDb', location: null },
        { name: 'fileDb', location: '/data/app.db' },
        { name: 'otherDb', location: '/data/other.db' },
      ],
      warm: [],
    };
    expect(missingDatabaseFile(plan, new Set(['/data/app.db', '/data/other.db']))).toBeNull();
    expect(missingDatabaseFile(plan, new Set(['/data/app.db']))).toBe(
      'snapshot database field "otherDb": no database file at /data/other.db',
    );
    expect(missingDatabaseFile(plan, new Set())).toBe(
      'snapshot database field "fileDb": no database file at /data/app.db',
    );
  });

  it('fails when a recorded field holds a value that is not a database', async () => {
    const { planRestore } = await import('../src/internal/databaseSnapshot');
    const cases: SnapshotDatabases[] = [
      { inMemory: [{ name: 'db', bytes }], fileDatabases: {} },
      { inMemory: [], fileDatabases: { db: '/data/app.db' } },
    ];
    for (const databases of cases) {
      expect(planRestore([['db', { kind: 'other' }]], databases)).toEqual({
        tag: 'err',
        val: 'snapshot database field "db" is not a DatabaseSync',
      });
    }
  });
});

describe('snapshot — custom SQLite connections', () => {
  it.each([
    { name: 'CustomSqliteCount', warmDatabases: undefined, denyCatalog: false },
    { name: 'CustomSqliteAuthorizer', warmDatabases: undefined, denyCatalog: true },
    { name: 'OptInSqliteCount', warmDatabases: true, denyCatalog: false },
    { name: 'OptInSqliteAuthorizer', warmDatabases: true, denyCatalog: true },
  ])(
    'loads $name with empty managed database metadata',
    async ({ name, warmDatabases, denyCatalog }) => {
      using db = new DatabaseSync(':memory:');
      let countCalls = 0;
      let catalogReads = 0;
      defineAgent({
        name,
        id: { name: z.string() },
        snapshotting: { state: z.object({ label: z.string() }) },
        methods: {},
      }).implement({
        init: () => ({ label: 'initial', db }),
        methods: {},
        snapshot: {
          warmDatabases,
          load() {
            db.exec('CREATE TABLE app (value INTEGER); INSERT INTO app VALUES (17)');
            db.function('count', () => ++countCalls);
            db.setAuthorizer((action, table) => {
              if (action === constants.SQLITE_READ && table === 'sqlite_master') {
                catalogReads += 1;
                if (denyCatalog) return constants.SQLITE_DENY;
              }
              return constants.SQLITE_OK;
            });
            return { label: 'restored', db };
          },
        },
      });

      const restored = restore(name, new TextEncoder().encode('{"label":"restored"}'));
      if (warmDatabases && denyCatalog) {
        await expect(restored).rejects.toThrow(/sqlite_master.*prohibited/);
      } else {
        await restored;
      }

      expect(catalogReads > 0).toBe(warmDatabases === true);
      expect(countCalls).toBe(0);
      expect(db.prepare('SELECT value FROM app').get()).toEqual({ value: 17 });
      if (denyCatalog) {
        expect(() => db.prepare('SELECT name FROM sqlite_master')).toThrow(/prohibited|authorized/);
      }
    },
  );
});

describe('snapshot — in-memory and file-backed databases', () => {
  afterEach(unmockSqlite);

  it('leaves databases returned by custom multipart hooks entirely under user control', async () => {
    const env = await isolate();
    const db = new env.FakeDatabaseSync(':memory:');
    const prepare = vi.spyOn(db, 'prepare');
    env
      .isolatedDefineAgent({
        name: 'CustomDatabaseParts',
        id: { name: z.string() },
        snapshotting: { multipart: { state: z.null() } },
        methods: {},
      })
      .implement({
        init: () => ({ db }),
        methods: {},
        snapshot: {
          save: () => ({ state: null, parts: new Map() }),
          load: () => ({ db }),
        },
      });
    env.select('CustomDatabaseParts');
    const encoded = env.multipart.encodeMultipart([
      {
        name: 'state',
        contentType: 'application/json',
        body: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: null,
          }),
        ),
      },
    ]);
    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: encoded.data,
        mimeType: `multipart/mixed; boundary=${encoded.boundary}`,
      },
      databaseInput,
    );
    await env.isolatedGuest.saveSnapshot.save();
    expect(prepare).not.toHaveBeenCalled();
    expect(env.serializeDatabaseSync).not.toHaveBeenCalled();
    expect(env.restoreDatabaseSync).not.toHaveBeenCalled();
    expect(env.warmed).toEqual([]);
  });

  it('serializes an in-memory database as a db part and records a file-backed database by its location', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'MixedDatabases',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          const memDb = new env.FakeDatabaseSync(':memory:');
          memDb.bytes = new Uint8Array([1, 2, 3]);
          return { count: 1, memDb, fileDb: new env.FakeDatabaseSync('/data/app.db') };
        },
        methods: {},
      });

    const saved = multipartSnapshot(
      await (await env.initiateIsolated('MixedDatabases')).saveSnapshot(),
    );

    expect(saved.state).toEqual({ count: 1 });
    expect(saved.parts.map((part) => part.name)).toEqual(['db:memDb']);
    expect(saved.parts[0].body).toEqual(new Uint8Array([1, 2, 3]));
    expect(saved.fileDatabases).toEqual({ fileDb: '/data/app.db' });
    expect(env.serializeDatabaseSync).toHaveBeenCalledTimes(1);
  });

  it('saves application/json when only file-backed databases are present', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'FileDatabaseOnly',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 2, fileDb: new env.FakeDatabaseSync('/data/app.db') }),
        methods: {},
      });

    const saved = await (await env.initiateIsolated('FileDatabaseOnly')).saveSnapshot();
    if (saved.kind !== 'json') throw new Error('expected JSON');

    expect(saved.mimeType).toBe('application/json');
    expect(jsonOf(saved.data)).toEqual({ count: 2 });
    expect(saved.fileDatabases).toEqual({ fileDb: '/data/app.db' });
    expect(env.serializeDatabaseSync).not.toHaveBeenCalled();
  });

  it('serializes a temporary database whose location is null', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'TemporaryDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 3, tempDb: new env.FakeDatabaseSync('') }),
        methods: {},
      });

    const saved = multipartSnapshot(
      await (await env.initiateIsolated('TemporaryDatabase')).saveSnapshot(),
    );

    expect(saved.state).toEqual({ count: 3 });
    expect(saved.parts.map((part) => part.name)).toEqual(['db:tempDb']);
    expect(saved.fileDatabases).toEqual({});
  });

  it.each([
    ['file-backed', '/data/app.db'],
    ['in-memory', ':memory:'],
  ])('round-trips a database in a field named __proto__ (%s)', async (_description, location) => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'ProtoNamedDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          const db = new env.FakeDatabaseSync(location);
          db.bytes = new Uint8Array([4, 2]);
          return { count: 1, ['__proto__']: db };
        },
        methods: {},
      });

    const first = await env.initiateIsolated('ProtoNamedDatabase');
    const saved = await first.saveSnapshot();
    if (saved.kind === 'binary') throw new Error('expected a typed snapshot');
    const fileDatabases = location === ':memory:' ? {} : JSON.parse(`{"__proto__":"${location}"}`);
    expect(JSON.stringify(saved.fileDatabases)).toBe(JSON.stringify(fileDatabases));
    const parts = saved.kind === 'multipart' ? saved.parts : [];
    expect(parts.map((part) => part.name)).toEqual(location === ':memory:' ? ['db:__proto__'] : []);

    const envelope = JSON.stringify({
      version: 1,
      principal: { tag: 'anonymous' },
      state: { count: 1 },
      fileDatabases: saved.fileDatabases,
    });
    env.select('ProtoNamedDatabase');
    await env.isolatedGuest.loadSnapshot.load(
      location === ':memory:'
        ? (() => {
            const encoded = env.multipart.encodeMultipart([
              {
                name: 'state',
                contentType: 'application/json',
                body: new TextEncoder().encode(envelope),
              },
              parts[0],
            ]);
            return {
              payload: encoded.data,
              mimeType: `multipart/mixed; boundary=${encoded.boundary}`,
            };
          })()
        : { payload: new TextEncoder().encode(envelope), mimeType: 'application/json' },
      databaseInput,
    );
    expect(env.constructed.at(-1)?.path).toBe(location);

    const resaved = await env.isolatedGuest.saveSnapshot.save();
    const resavedEnvelope =
      location === ':memory:'
        ? new TextDecoder().decode(
            env.multipart.decodeMultipart(resaved.payload, env.boundaryOf(resaved.mimeType))[0]
              .body,
          )
        : new TextDecoder().decode(resaved.payload);
    expect(resavedEnvelope).toBe(JSON.stringify(upgraded(JSON.parse(envelope))));
  });

  it('fails the save of an in-memory database whose field name a part name cannot hold', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'QuotedDatabaseName',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 1, ['a"b']: new env.FakeDatabaseSync(':memory:') }),
        methods: {},
      });

    await expect(
      (await env.initiateIsolated('QuotedDatabaseName')).saveSnapshot(),
    ).rejects.toContain('Cannot snapshot in-memory database "a\\"b": its field name contains');
  });

  it('fails the save of a closed database and names its field', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'ClosedDatabaseSave',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          const fileDb = new env.FakeDatabaseSync('/data/app.db');
          fileDb.isOpen = false;
          return { count: 1, fileDb };
        },
        methods: {},
      });

    await expect((await env.initiateIsolated('ClosedDatabaseSave')).saveSnapshot()).rejects.toBe(
      'Cannot snapshot database "fileDb": database is not open',
    );
  });

  it('fails the save when a file-backed database has an open transaction', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'OpenFileDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          const fileDb = new env.FakeDatabaseSync('/data/app.db');
          fileDb.inTransaction = true;
          return { count: 4, fileDb };
        },
        methods: {},
      });

    await expect((await env.initiateIsolated('OpenFileDatabase')).saveSnapshot()).rejects.toContain(
      'Cannot snapshot database "fileDb": an open transaction exists',
    );
  });

  it('fails the save when two fields hold the same database', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'SharedDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          const db = new env.FakeDatabaseSync('/data/app.db');
          return { count: 0, first: db, second: db };
        },
        methods: {},
      });

    await expect((await env.initiateIsolated('SharedDatabase')).saveSnapshot()).rejects.toContain(
      'Multiple agent fields reference the same DatabaseSync instance (field "second")',
    );
  });

  it('fails the save when a field holds a prepared statement', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'StatementField',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 0, statement: new env.FakeStatementSync() }),
        methods: {},
      });

    await expect((await env.initiateIsolated('StatementField')).saveSnapshot()).rejects.toContain(
      'Cannot automatically snapshot resource field "statement"',
    );
  });

  it('reopens a file-backed database at its recorded location on a typed load and warms it', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'ReopenFileDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          throw new Error('init must not run on load');
        },
        methods: {},
      });
    env.select('ReopenFileDatabase');

    const envelope = {
      version: 1,
      principal: { tag: 'anonymous' },
      state: { count: 5 },
      fileDatabases: { fileDb: '/data/app.db' },
    };
    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(JSON.stringify(envelope)),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.existsSync).toHaveBeenCalledWith('/data/app.db');
    expect(env.constructed).toEqual([
      { path: '/data/app.db', options: env.REOPENED_DATABASE_OPTIONS },
    ]);
    expect(env.warmed).toEqual(['/data/app.db: SELECT name FROM main.sqlite_master LIMIT 1']);
    expect(env.serializeDatabaseSync.mock.calls.map(([db]) => db.path)).toEqual(['/data/app.db']);
    expect(env.restoreDatabaseSync).not.toHaveBeenCalled();

    const saved = await env.isolatedGuest.saveSnapshot.save();
    expect(saved.mimeType).toBe('application/json');
    expect(jsonOf(saved.payload)).toEqual(upgraded(envelope));
  });

  it('fails the load when no file exists at a recorded location', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'MissingFileDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          throw new Error('init must not run on load');
        },
        methods: {},
      });
    env.select('MissingFileDatabase');
    env.existingFiles.delete('/data/app.db');

    await expect(
      env.isolatedGuest.loadSnapshot.load(
        {
          payload: new TextEncoder().encode(
            JSON.stringify({
              version: 1,
              principal: { tag: 'anonymous' },
              state: { count: 5 },
              fileDatabases: { fileDb: '/data/app.db' },
            }),
          ),
          mimeType: 'application/json',
        },
        databaseInput,
      ),
    ).rejects.toContain('snapshot database field \\"fileDb\\": no database file at /data/app.db');
    expect(env.existsSync).toHaveBeenCalledWith('/data/app.db');
    expect(env.constructed).toEqual([]);
  });

  it('round-trips in-memory and file-backed databases through a multipart snapshot', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'MultipartDatabases',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          throw new Error('init must not run on load');
        },
        methods: {},
      });
    env.select('MultipartDatabases');

    const envelope = {
      version: 1,
      principal: { tag: 'anonymous' },
      state: { count: 6 },
      fileDatabases: { fileDb: '/data/app.db' },
    };
    const memoryBytes = new Uint8Array([7, 8, 9]);
    const encoded = env.multipart.encodeMultipart([
      {
        name: 'state',
        contentType: 'application/json',
        body: new TextEncoder().encode(JSON.stringify(envelope)),
      },
      { name: 'db:memDb', contentType: 'application/x-sqlite3', body: memoryBytes },
    ]);
    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: encoded.data,
        mimeType: `multipart/mixed; boundary=${encoded.boundary}`,
      },
      databaseInput,
    );

    expect(env.constructed).toEqual([
      { path: ':memory:', options: env.REOPENED_DATABASE_OPTIONS },
      { path: '/data/app.db', options: env.REOPENED_DATABASE_OPTIONS },
    ]);
    expect(env.restoreDatabaseSync).toHaveBeenCalledTimes(1);
    expect(env.warmed).toEqual([
      ':memory:: SELECT name FROM main.sqlite_master LIMIT 1',
      '/data/app.db: SELECT name FROM main.sqlite_master LIMIT 1',
    ]);
    expect(env.serializeDatabaseSync.mock.calls.map(([db]) => db.path)).toEqual(['/data/app.db']);

    const saved = await env.isolatedGuest.saveSnapshot.save();
    const parts = env.multipart.decodeMultipart(saved.payload, env.boundaryOf(saved.mimeType));
    expect(parts.map((part) => part.name)).toEqual(['state', 'db:memDb']);
    expect(JSON.parse(new TextDecoder().decode(parts[0].body))).toEqual(upgraded(envelope));
    expect(parts[1].body).toEqual(memoryBytes);
  });

  it('warms only the database that the SDK opens when custom and SDK connections coexist', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'CustomLoadFileDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          throw new Error('init must not run on load');
        },
        methods: {},
        snapshot: {
          load(bytes) {
            const { count } = JSON.parse(new TextDecoder().decode(bytes));
            return {
              count,
              fileDb: new env.FakeDatabaseSync('/data/app.db'),
            };
          },
        },
      });
    env.select('CustomLoadFileDatabase');
    env.existingFiles.delete('/data/app.db');

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 7 },
            fileDatabases: { fileDb: '/data/app.db', sdkDb: '/data/other.db' },
          }),
        ),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.constructed.map((database) => database.path)).toEqual([
      '/data/app.db',
      '/data/other.db',
    ]);
    expect(env.warmed).toEqual(['/data/other.db: SELECT name FROM main.sqlite_master LIMIT 1']);
    expect(env.serializeDatabaseSync.mock.calls.map(([db]) => db.path)).toEqual(['/data/other.db']);
    expect(env.existsSync).toHaveBeenCalledExactlyOnceWith('/data/other.db');
  });

  it.each([
    ['null', null],
    ['a value that is not a database', { path: '/data/app.db' }],
  ])(
    'fails the load when a custom load returns %s for a recorded database field',
    async (_description, value) => {
      const env = await isolate();
      env
        .isolatedDefineAgent({
          name: 'WrongDatabaseField',
          id: { name: z.string() },
          snapshotting: { state: z.object({ count: z.number() }) },
          methods: {},
        })
        .implement({
          init: () => ({ count: 0 }),
          methods: {},
          snapshot: {
            load() {
              return { count: 9, fileDb: value };
            },
          },
        });
      env.select('WrongDatabaseField');

      await expect(
        env.isolatedGuest.loadSnapshot.load(
          {
            payload: new TextEncoder().encode(
              JSON.stringify({
                version: 1,
                principal: { tag: 'anonymous' },
                state: { count: 9 },
                fileDatabases: { fileDb: '/data/app.db' },
              }),
            ),
            mimeType: 'application/json',
          },
          databaseInput,
        ),
      ).rejects.toContain('snapshot database field \\"fileDb\\" is not a DatabaseSync');
      expect(env.constructed).toEqual([]);
    },
  );

  it('reads only the schema of a database that does not fit in its page cache', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'LargeFileDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 0 }),
        methods: {},
        snapshot: {
          warmDatabases: true,
          load() {
            const fileDb = new env.FakeDatabaseSync('/data/app.db');
            fileDb.pragmas = { page_count: 489, page_size: 4096, cache_size: -2000 };
            const smallDb = new env.FakeDatabaseSync('/data/other.db');
            return { count: 8, fileDb, smallDb };
          },
        },
      });
    env.select('LargeFileDatabase');

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 8 },
            fileDatabases: {},
          }),
        ),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.warmed).toEqual([
      '/data/app.db: SELECT name FROM main.sqlite_master LIMIT 1',
      '/data/other.db: SELECT name FROM main.sqlite_master LIMIT 1',
    ]);
    expect(env.serializeDatabaseSync.mock.calls.map(([db]) => db.path)).toEqual(['/data/other.db']);
  });

  it('reads only the schema of an empty file-backed database', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'EmptyFileDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => {
          throw new Error('init must not run on load');
        },
        methods: {},
      });
    env.select('EmptyFileDatabase');
    env.databaseDefaults.pragmas = { page_count: 0, page_size: 4096, cache_size: -2000 };

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 3 },
            fileDatabases: { fileDb: '/data/app.db' },
          }),
        ),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.constructed.map(({ path }) => path)).toEqual(['/data/app.db']);
    expect(env.warmed).toEqual(['/data/app.db: SELECT name FROM main.sqlite_master LIMIT 1']);
    expect(env.serializeDatabaseSync).not.toHaveBeenCalled();
  });

  it('reads the page cache of a connection that returns rows as arrays', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'ArrayRowsDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 0 }),
        methods: {},
        snapshot: {
          warmDatabases: true,
          load() {
            const fileDb = new env.FakeDatabaseSync('/data/app.db');
            fileDb.returnArrays = true;
            const largeDb = new env.FakeDatabaseSync('/data/other.db');
            largeDb.returnArrays = true;
            largeDb.pragmas = { page_count: 489, page_size: 4096, cache_size: -2000 };
            return { count: 8, fileDb, largeDb };
          },
        },
      });
    env.select('ArrayRowsDatabase');

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 8 },
            fileDatabases: {},
          }),
        ),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.serializeDatabaseSync.mock.calls.map(([db]) => db.path)).toEqual(['/data/app.db']);
  });

  it('names the field of a database whose warm-up fails', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'FailingWarmUp',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 0 }),
        methods: {},
        snapshot: {
          warmDatabases: true,
          load() {
            const fileDb = new env.FakeDatabaseSync('/data/app.db');
            fileDb.warmUpError = 'database disk image is malformed';
            return { count: 8, fileDb };
          },
        },
      });
    env.select('FailingWarmUp');

    await expect(
      env.isolatedGuest.loadSnapshot.load(
        {
          payload: new TextEncoder().encode(
            JSON.stringify({
              version: 1,
              principal: { tag: 'anonymous' },
              state: { count: 8 },
              fileDatabases: {},
            }),
          ),
          mimeType: 'application/json',
        },
        databaseInput,
      ),
    ).rejects.toContain('snapshot database field \\"fileDb\\": database disk image is malformed');
  });

  it('warms a database once when a custom load puts it in two fields', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'AliasedDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 0 }),
        methods: {},
        snapshot: {
          warmDatabases: true,
          load() {
            const fileDb = new env.FakeDatabaseSync('/data/app.db');
            return { count: 8, fileDb, alias: fileDb };
          },
        },
      });
    env.select('AliasedDatabase');

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 8 },
            fileDatabases: {},
          }),
        ),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.warmed).toEqual(['/data/app.db: SELECT name FROM main.sqlite_master LIMIT 1']);
    expect(env.serializeDatabaseSync).toHaveBeenCalledTimes(1);
  });

  it('does not warm a database that a custom load leaves closed', async () => {
    const env = await isolate();
    env
      .isolatedDefineAgent({
        name: 'ClosedDatabase',
        id: { name: z.string() },
        snapshotting: { state: z.object({ count: z.number() }) },
        methods: {},
      })
      .implement({
        init: () => ({ count: 0 }),
        methods: {},
        snapshot: {
          warmDatabases: true,
          load() {
            const closedDb = new env.FakeDatabaseSync('/data/closed.db');
            closedDb.isOpen = false;
            return { count: 8, closedDb };
          },
        },
      });
    env.select('ClosedDatabase');

    await env.isolatedGuest.loadSnapshot.load(
      {
        payload: new TextEncoder().encode(
          JSON.stringify({
            version: 1,
            principal: { tag: 'anonymous' },
            state: { count: 8 },
            fileDatabases: {},
          }),
        ),
        mimeType: 'application/json',
      },
      databaseInput,
    );

    expect(env.warmed).toEqual([]);
    expect(env.serializeDatabaseSync).not.toHaveBeenCalled();
  });
});
