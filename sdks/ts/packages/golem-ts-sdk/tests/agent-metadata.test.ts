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

import { describe, it, expect, vi } from 'vitest';
import { z } from 'zod';
import { defineAgent } from '../src/defineAgent';
import { method } from '../src/method';
import { AgentClassName } from '../src/agentClassName';
import { AgentTypeRegistry } from '../src/internal/registry/agentTypeRegistry';
import { schemaValueFromWit, schemaValueToWit, v } from '../src/internal/schema-model';
import { golemTool010Guest, guest, tool } from '../src';
import { s } from '../src/schema/markers';
import { selectSelfAgent } from './selfAgentTestSupport';

const get = (name: string) => AgentTypeRegistry.get(new AgentClassName(name));

describe('agent metadata (Phase 3)', () => {
  it('exports the canonical empty tool guest', () => {
    expect(tool).toBe(golemTool010Guest);
    expect(tool.discoverTools()).toEqual([]);

    try {
      tool.getTool('missing');
      expect.fail('getTool should reject an unknown tool');
    } catch (error) {
      expect(error).toEqual({ tag: 'invalid-tool-name', val: 'missing' });
    }
  });

  it('propagates agent description and promptHint into the AgentType', () => {
    defineAgent({
      name: 'metaDescribed',
      description: 'A well-described agent',
      promptHint: 'Provide the name to identify the agent',
      id: { name: z.string() },
      methods: {
        ping: method({ input: {}, returns: z.string() }),
      },
    });

    const at = get('metaDescribed');
    expect(at).toBeDefined();
    expect(at!.description).toBe('A well-described agent');
    // promptHint is surfaced on the constructor.
    expect(at!.constructor.promptHint).toBe('Provide the name to identify the agent');
  });

  it('defaults mode to durable and ephemeral mode maps to the ephemeral WIT mode', () => {
    defineAgent({
      name: 'durableByDefault',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('durableByDefault')!.mode).toBe('durable');

    defineAgent({
      name: 'ephemeralAgent',
      mode: 'ephemeral',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('ephemeralAgent')!.mode).toBe('ephemeral');
  });

  it('marks an agent serial unless it sets serial: false', () => {
    defineAgent({
      name: 'serialByDefault',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('serialByDefault')!.serial).toBe(true);

    defineAgent({
      name: 'explicitlySerial',
      serial: true,
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('explicitlySerial')!.serial).toBe(true);

    defineAgent({
      name: 'notSerial',
      serial: false,
      id: {},
      methods: {},
    });
    expect(get('notSerial')!.serial).toBe(false);
    expect(AgentTypeRegistry.getRegistrationError('notSerial')).toBeUndefined();
  });

  it('propagates per-method description / promptHint / readOnly', () => {
    defineAgent({
      name: 'methodMeta',
      id: { name: z.string() },
      methods: {
        read: method({
          input: {},
          returns: z.string(),
          description: 'Reads the value',
          promptHint: 'No arguments needed',
          readOnly: true,
        }),
        write: method({ input: { v: z.string() }, returns: z.void() }),
      },
    });

    const methods = Object.fromEntries(get('methodMeta')!.methods.map((m) => [m.name, m]));

    expect(methods['read'].description).toBe('Reads the value');
    expect(methods['read'].promptHint).toBe('No arguments needed');
    // `readOnly: true` uses the `until-write` cache policy (matching the base SDK).
    expect(methods['read'].readOnly).toEqual({ cachePolicy: { tag: 'until-write' } });

    // Omitted metadata keeps today's defaults.
    expect(methods['write'].description).toBe('');
    expect(methods['write'].promptHint).toBeUndefined();
    expect(methods['write'].readOnly).toBeUndefined();
  });

  it('emits no auto-injected field and no uses-principal flag', () => {
    defineAgent({
      name: 'ContextReadOnlyMetadata',
      id: { creator: s.principalRef() },
      methods: {
        direct: method({ input: { who: s.principalRef() }, returns: z.string(), readOnly: true }),
        ttl: method({
          input: {},
          returns: z.string(),
          readOnly: { cache: { ttlNanos: 123n } },
        }),
        uncached: method({ input: {}, returns: s.principalRef(), readOnly: { cache: 'no-cache' } }),
        mutable: method({ input: {}, returns: z.string() }),
        disabled: method({ input: {}, returns: z.string(), readOnly: false }),
      },
    });

    const type = get('ContextReadOnlyMetadata')!;
    const methods = Object.fromEntries(type.methods.map((m) => [m.name, m]));
    expect(methods.direct.readOnly).toEqual({ cachePolicy: { tag: 'until-write' } });
    expect(methods.ttl.readOnly).toEqual({ cachePolicy: { tag: 'ttl', val: 123n } });
    expect(methods.uncached.readOnly).toEqual({ cachePolicy: { tag: 'no-cache' } });
    expect(methods.mutable.readOnly).toBeUndefined();
    expect(methods.disabled.readOnly).toBeUndefined();
    const sources = (fields: { source: { tag: string } }[]) => fields.map((f) => f.source.tag);
    expect(sources(type.constructor.inputSchema.val)).toEqual(['user-supplied']);
    expect(sources(methods.direct.inputSchema.val)).toEqual(['user-supplied']);
  });

  it('maps snapshotting variants correctly', () => {
    defineAgent({
      name: 'snapDefault',
      snapshotting: 'default',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('snapDefault')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'default' }, kind: 'runtime-image' },
    });

    defineAgent({
      name: 'snapPeriodic',
      snapshotting: { periodicSeconds: 30 },
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('snapPeriodic')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'periodic', val: 30_000_000_000n }, kind: 'runtime-image' },
    });

    defineAgent({
      name: 'snapEveryN',
      snapshotting: { everyNInvocations: 5 },
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('snapEveryN')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'every-n-invocation', val: 5 }, kind: 'runtime-image' },
    });

    defineAgent({
      name: 'snapDisabled',
      snapshotting: 'disabled',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('snapDisabled')!.snapshotting).toEqual({ tag: 'disabled' });
  });

  it.each([
    ['Default', 'default'],
    ['Periodic', { periodicSeconds: 30 }],
    ['EveryN', { everyNInvocations: 5 }],
    ['State', { state: z.object({ count: z.number() }) }],
    ['Multipart', { multipart: { state: z.null() } }],
  ] as const)('rejects an ephemeral agent with %s snapshotting', (label, snapshotting) => {
    const name = `EphemeralSnapshot${label}`;
    defineAgent({
      name,
      mode: 'ephemeral',
      snapshotting,
      id: {},
      methods: {},
    });
    expect(get(name)).toBeUndefined();
    expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
      `Definition failed: Agent "${name}" is ephemeral and declares snapshotting, but ephemeral ` +
        'agents take no snapshots. Remove the snapshotting option or make the agent durable.',
    ]);
  });

  it.each([undefined, 'disabled'] as const)(
    'accepts an ephemeral agent with snapshotting %s',
    (snapshotting) => {
      const name = `EphemeralNoSnapshot${String(snapshotting)}`;
      defineAgent({ name, mode: 'ephemeral', snapshotting, id: {}, methods: {} });
      expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
      expect(get(name)!.snapshotting).toEqual({ tag: 'disabled' });
    },
  );

  it('passes a declared snapshot kind and resolves an undeclared one', () => {
    defineAgent({
      name: 'KindRuntimeImage',
      snapshotting: { policy: { periodicSeconds: 2 }, kind: 'runtime-image' },
      id: {},
      methods: {},
    });
    defineAgent({
      name: 'KindApplicationState',
      snapshotting: { kind: 'application', state: z.object({ n: z.number() }) },
      id: {},
      methods: {},
    });
    defineAgent({
      name: 'KindMultipart',
      snapshotting: {
        policy: { everyNInvocations: 7 },
        kind: 'runtime-image',
        multipart: { state: z.null() },
      },
      id: {},
      methods: {},
    });
    defineAgent({
      name: 'KindUnsetState',
      snapshotting: { policy: { everyNInvocations: 7 }, state: z.object({ n: z.number() }) },
      id: {},
      methods: {},
    });
    for (const name of [
      'KindRuntimeImage',
      'KindApplicationState',
      'KindMultipart',
      'KindUnsetState',
    ])
      expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
    expect(get('KindRuntimeImage')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'periodic', val: 2_000_000_000n }, kind: 'runtime-image' },
    });
    expect(get('KindApplicationState')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'default' }, kind: 'application' },
    });
    expect(get('KindMultipart')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'every-n-invocation', val: 7 }, kind: 'runtime-image' },
    });
    // A state schema is derived serialization, not a custom hook.
    expect(get('KindUnsetState')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'every-n-invocation', val: 7 }, kind: 'runtime-image' },
    });
  });

  it('resolves an undeclared snapshot kind from the custom snapshot hooks', () => {
    const hooks = { save: () => new Uint8Array(), load: () => ({}) };
    defineAgent({
      name: 'ResolvedNoHooks',
      snapshotting: { everyNInvocations: 3 },
      id: {},
      methods: {},
    }).implement({ init: () => ({}), methods: {} });
    defineAgent({
      name: 'ResolvedHooks',
      snapshotting: { everyNInvocations: 3 },
      id: {},
      methods: {},
    }).implement({ init: () => ({}), methods: {}, snapshot: hooks });
    defineAgent({
      name: 'ResolvedStateLoadHook',
      snapshotting: { state: z.object({ n: z.number() }) },
      id: {},
      methods: {},
    }).implement({ init: () => ({ n: 0 }), methods: {}, snapshot: { load: () => ({ n: 1 }) } });
    defineAgent({
      name: 'ResolvedMultipart',
      snapshotting: { multipart: { state: z.null() } },
      id: {},
      methods: {},
    });
    defineAgent({
      name: 'DeclaredImageWithHooks',
      snapshotting: { policy: { everyNInvocations: 3 }, kind: 'runtime-image' },
      id: {},
      methods: {},
    }).implement({ init: () => ({}), methods: {}, snapshot: hooks });
    const kindOf = (name: string) => {
      expect(AgentTypeRegistry.getRegistrationError(name)).toBeUndefined();
      const snapshotting = get(name)!.snapshotting;
      return snapshotting.tag === 'enabled' ? snapshotting.val.kind : undefined;
    };
    expect(kindOf('ResolvedNoHooks')).toBe('runtime-image');
    expect(kindOf('ResolvedHooks')).toBe('application');
    expect(kindOf('ResolvedStateLoadHook')).toBe('application');
    expect(kindOf('ResolvedMultipart')).toBe('application');
    expect(kindOf('DeclaredImageWithHooks')).toBe('runtime-image');
  });

  it('rejects a snapshot kind with a disabled policy', () => {
    defineAgent({
      name: 'KindDisabled',
      snapshotting: { policy: 'disabled', kind: 'runtime-image' },
      id: {},
      methods: {},
    });
    expect(get('KindDisabled')).toBeUndefined();
    expect(AgentTypeRegistry.getRegistrationError('KindDisabled')).toEqual([
      expect.stringContaining("snapshot kind 'runtime-image' needs an enabled snapshotting policy"),
    ]);
  });

  it('rejects a snapshot kind without a policy, state or multipart next to it', () => {
    defineAgent({
      name: 'KindFlatPolicy',
      // @ts-expect-error a kind goes next to `policy`, not inside the policy
      snapshotting: { periodicSeconds: 5, kind: 'runtime-image' },
      id: {},
      methods: {},
    });
    defineAgent({
      name: 'KindAlone',
      // @ts-expect-error a kind alone declares no policy
      snapshotting: { kind: 'runtime-image' },
      id: {},
      methods: {},
    });
    for (const name of ['KindFlatPolicy', 'KindAlone']) {
      expect(get(name)).toBeUndefined();
      expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
        expect.stringContaining(
          "a snapshot kind needs a 'policy', 'state' or 'multipart' next to it",
        ),
      ]);
    }
  });

  it('rejects an unknown snapshot kind', () => {
    defineAgent({
      name: 'KindUnknown',
      // @ts-expect-error not a SnapshotKind
      snapshotting: { policy: 'default', kind: 'image' },
      id: {},
      methods: {},
    });
    expect(get('KindUnknown')).toBeUndefined();
    expect(AgentTypeRegistry.getRegistrationError('KindUnknown')).toEqual([
      expect.stringContaining("unknown snapshot kind 'image'"),
    ]);
  });

  it('needs no save/load hooks for runtime image snapshots', () => {
    defineAgent({
      name: 'KindRuntimeImageNoHooks',
      snapshotting: { policy: 'default', kind: 'runtime-image' },
      id: {},
      methods: {},
    }).implement({ init: () => ({}), methods: {} });
    expect(AgentTypeRegistry.getRegistrationError('KindRuntimeImageNoHooks')).toBeUndefined();

    defineAgent({
      name: 'KindApplicationNoHooks',
      snapshotting: { policy: 'default', kind: 'application' },
      id: {},
      methods: {},
    }).implement({ init: () => ({}), methods: {} });
    expect(AgentTypeRegistry.getRegistrationError('KindApplicationNoHooks')).toEqual([
      'Implementation failed: snapshotting without a state schema requires snapshot.save and snapshot.load',
    ]);

    defineAgent({
      name: 'KindRuntimeImageMultipartNoHooks',
      snapshotting: { policy: 'default', kind: 'runtime-image', multipart: { state: z.null() } },
      id: {},
      methods: {},
      // @ts-expect-error the multipart form requires both snapshot hooks
    }).implement({ init: () => ({}), methods: {} });
    expect(AgentTypeRegistry.getRegistrationError('KindRuntimeImageMultipartNoHooks')).toEqual([
      'Implementation failed: snapshotting without a state schema requires snapshot.save and snapshot.load',
    ]);
  });

  it('accepts enabled snapshotting without a state schema or hooks as runtime images', () => {
    defineAgent({
      name: 'SnapshotMissingLoader',
      snapshotting: 'default',
      id: {},
      methods: {},
    }).implement({
      init: () => ({}),
      methods: {},
    });

    expect(AgentTypeRegistry.getRegistrationError('SnapshotMissingLoader')).toBeUndefined();
    expect(get('SnapshotMissingLoader')!.snapshotting).toEqual({
      tag: 'enabled',
      val: { trigger: { tag: 'default' }, kind: 'runtime-image' },
    });
  });

  it('rejects partial custom snapshot implementations at registration', () => {
    defineAgent({
      name: 'SnapshotLoadOnly',
      snapshotting: 'default',
      id: {},
      methods: {},
    }).implement({
      init: () => ({}),
      methods: {},
      snapshot: { load: () => ({}) },
    } as never);

    defineAgent({
      name: 'SnapshotSaveOnly',
      snapshotting: 'default',
      id: {},
      methods: {},
    }).implement({
      init: () => ({}),
      methods: {},
      snapshot: { save: () => new Uint8Array() },
    } as never);

    expect(AgentTypeRegistry.getRegistrationError('SnapshotLoadOnly')).toEqual([
      'Implementation failed: custom snapshotting requires both snapshot.save and snapshot.load',
    ]);
    expect(AgentTypeRegistry.getRegistrationError('SnapshotSaveOnly')).toEqual([
      'Implementation failed: custom snapshotting requires both snapshot.save and snapshot.load',
    ]);

    defineAgent({
      name: 'SnapshotSchemaLoadOnly',
      snapshotting: { state: z.object({ count: z.number() }) },
      id: {},
      methods: {},
    }).implement({
      init: () => ({ count: 0 }),
      methods: {},
      snapshot: { load: () => ({ count: 1 }) },
    });

    expect(AgentTypeRegistry.getRegistrationError('SnapshotSchemaLoadOnly')).toBeUndefined();
  });

  it.each([123, null, false, 'invalid'])(
    'rejects non-function snapshot save %s with a state schema',
    (save) => {
      const name = `SnapshotInvalidSave${String(save)}`;
      defineAgent({
        name,
        snapshotting: { state: z.object({ count: z.number() }) },
        id: {},
        methods: {},
      }).implement({
        init: () => ({ count: 0 }),
        methods: {},
        snapshot: { save, load: () => ({ count: 1 }) },
      } as never);
      expect(AgentTypeRegistry.getRegistrationError(name)).toBeDefined();
    },
  );

  it.each([undefined, 'disabled'] as const)(
    'rejects schema-less load-only snapshots with policy %s',
    (snapshotting) => {
      const name = `SnapshotLoadOnlyPolicy${String(snapshotting)}`;
      defineAgent({ name, snapshotting, id: {}, methods: {} }).implement({
        init: () => ({}),
        methods: {},
        snapshot: { load: () => ({}) },
      } as never);
      expect(AgentTypeRegistry.getRegistrationError(name)).toBeDefined();
    },
  );

  it('emits an agent-dependency record from a declared dependency', () => {
    const childDef = defineAgent({
      name: 'depChild',
      description: 'The child dependency',
      id: { childId: z.string() },
      methods: {
        childMethod: method({ input: { x: z.number() }, returns: z.number() }),
      },
    });

    defineAgent({
      name: 'depParent',
      dependencies: [childDef],
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });

    const parent = get('depParent')!;
    expect(parent.dependencies).toHaveLength(1);
    const dep = parent.dependencies[0];
    expect(dep.typeName).toBe('depChild');
    expect(dep.description).toBe('The child dependency');
    // Reuses the dependency's registered constructor + methods.
    expect(dep.methods.map((m) => m.name)).toEqual(['childMethod']);
    const child = get('depChild')!;
    expect(dep.schema).toBe(child.schema);
    expect(dep.constructor).toBe(child.constructor);
  });

  it('defers a clear error when a dependency is not yet registered', () => {
    expect(() =>
      defineAgent({
        name: 'depMissingParent',
        dependencies: [{ name: 'neverRegistered' } as never],
        id: { name: z.string() },
        methods: { ping: method({ input: {}, returns: z.string() }) },
      }),
    ).not.toThrow();
    expect(get('depMissingParent')).toBeUndefined();
  });

  it("registers an agent with NO metadata using today's defaults", () => {
    defineAgent({
      name: 'noMeta',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });

    const at = get('noMeta')!;
    expect(at).toBeDefined();
    expect(at.mode).toBe('durable');
    expect(at.snapshotting).toEqual({ tag: 'disabled' });
    expect(at.dependencies).toEqual([]);
    expect(at.config).toEqual([]);
    expect(at.httpMount).toBeUndefined();
    // The agent-type description defaults to the constructor description.
    expect(at.description).toBe('Constructs the agent noMeta');
  });

  it('rejects snapshot restoration for an agent with a deferred registration failure', async () => {
    vi.resetModules();
    const [{ defineAgent: isolatedDefineAgent }, { method: isolatedMethod }, isolatedGuest] =
      await Promise.all([import('../src/defineAgent'), import('../src/method'), import('../src')]);

    const invalidDef = isolatedDefineAgent({
      name: 'SnapshotDeferredInvalid',
      id: {},
      methods: { ping: isolatedMethod({ input: {}, returns: z.string() }) },
    });
    const implementation = {
      init: () => ({}),
      methods: { ping: () => 'ok' },
      snapshot: {
        save: () => new Uint8Array(),
        load: () => ({}),
      },
    };
    invalidDef.implement(implementation);
    invalidDef.implement(implementation);

    const emptyInput = schemaValueToWit(v.record([]));
    selectSelfAgent('SnapshotDeferredInvalid');

    await expect(
      isolatedGuest.loadSnapshot.load(
        {
          payload: new Uint8Array([1]),
          mimeType: 'application/octet-stream',
        },
        emptyInput,
      ),
    ).rejects.toContain('implement() was called more than once');
  });

  it('reports a deferred registration failure before decoding an affected agent snapshot', async () => {
    vi.resetModules();
    const [{ defineAgent: isolatedDefineAgent }, { method: isolatedMethod }, isolatedGuest] =
      await Promise.all([import('../src/defineAgent'), import('../src/method'), import('../src')]);

    const invalidDef = isolatedDefineAgent({
      name: 'MalformedSnapshotDeferredInvalid',
      id: {},
      methods: { ping: isolatedMethod({ input: {}, returns: z.string() }) },
    });
    const implementation = {
      init: () => ({}),
      methods: { ping: () => 'ok' },
    };
    invalidDef.implement(implementation);
    invalidDef.implement(implementation);

    const emptyInput = schemaValueToWit(v.record([]));
    selectSelfAgent('MalformedSnapshotDeferredInvalid');

    const rejection = await isolatedGuest.loadSnapshot
      .load(
        {
          payload: new TextEncoder().encode('{'),
          mimeType: 'application/json',
        },
        emptyInput,
      )
      .then(
        () => undefined,
        (error: unknown) => error,
      );

    expect(typeof rejection).toBe('string');
    expect(rejection).toContain('MalformedSnapshotDeferredInvalid');
    expect(rejection).toContain('implement() was called more than once');
  });

  it('installs restored state only after the restoration factory succeeds and installs no principal', async () => {
    vi.resetModules();
    const [{ defineAgent: isolatedDefineAgent }, { method: isolatedMethod }, isolatedGuest] =
      await Promise.all([import('../src/defineAgent'), import('../src/method'), import('../src')]);

    let initializeCalls = 0;
    let restoreCalls = 0;
    isolatedDefineAgent({
      name: 'AtomicSnapshotRestore',
      id: { name: z.string() },
      snapshotting: 'default',
      methods: { get: isolatedMethod({ input: {}, returns: z.number() }) },
    }).implement({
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
        save() {
          return new TextEncoder().encode(JSON.stringify({ count: this.count }));
        },
        load(bytes, _ctx) {
          restoreCalls += 1;
          const state = JSON.parse(new TextDecoder().decode(bytes));
          if (state.fail) throw new Error('rejected snapshot');
          return state;
        },
      },
    });

    const idValue = v.record([v.string('counter')]);
    selectSelfAgent('AtomicSnapshotRestore');
    const envelope = (state: object) => ({
      payload: new TextEncoder().encode(
        JSON.stringify({ version: 1, principal: { tag: 'anonymous' }, state, fileDatabases: {} }),
      ),
      mimeType: 'application/json',
    });

    const constructorInput = schemaValueToWit(idValue);
    await expect(
      isolatedGuest.loadSnapshot.load(envelope({ fail: true }), constructorInput),
    ).rejects.toContain('rejected snapshot');
    await expect(isolatedGuest.saveSnapshot.save()).rejects.toThrow('agent is not initialized');
    expect(initializeCalls).toBe(0);
    expect(restoreCalls).toBe(1);

    await isolatedGuest.loadSnapshot.load(envelope({ count: 9 }), constructorInput);
    const saved = await isolatedGuest.saveSnapshot.save();
    expect(saved.mimeType).toBe('application/octet-stream');
    expect(saved.payload[0]).toBe(3);
    expect(JSON.parse(new TextDecoder().decode(saved.payload.slice(1)))).toEqual({ count: 9 });
    expect(initializeCalls).toBe(0);
    expect(restoreCalls).toBe(2);
  });

  it('hands the constructor parameters of load to the restoration factory', async () => {
    vi.resetModules();
    const [{ defineAgent: isolatedDefineAgent }, isolatedGuest] = await Promise.all([
      import('../src/defineAgent'),
      import('../src'),
    ]);

    const restoredIds: unknown[] = [];
    isolatedDefineAgent({
      name: 'RestoreParameters',
      id: { region: z.string(), tenant: z.string() },
      methods: {},
    }).implement({
      init: ({ id }) => ({ region: `init:${id.region}`, tenant: `init:${id.tenant}` }),
      methods: {},
      snapshot: {
        save() {
          return new TextEncoder().encode(
            JSON.stringify({ region: this.region, tenant: this.tenant }),
          );
        },
        load(bytes, ctx) {
          restoredIds.push(ctx.id);
          const saved = JSON.parse(new TextDecoder().decode(bytes));
          return { region: ctx.id.region, tenant: `${ctx.id.tenant}:${saved.tenant}` };
        },
      },
    });
    selectSelfAgent('RestoreParameters');

    const principalBytes = new TextEncoder().encode(JSON.stringify({ tag: 'anonymous' }));
    const data = new TextEncoder().encode(JSON.stringify({ region: 'stored', tenant: 'stored' }));
    const payload = new Uint8Array(5 + principalBytes.length + data.length);
    payload[0] = 2;
    new DataView(payload.buffer).setUint32(1, principalBytes.length, false);
    payload.set(principalBytes, 5);
    payload.set(data, 5 + principalBytes.length);
    const snapshot = { payload, mimeType: 'application/octet-stream' };

    await expect(
      isolatedGuest.loadSnapshot.load(snapshot, schemaValueToWit(v.record([v.string('eu-west')]))),
    ).rejects.toBeDefined();
    await expect(isolatedGuest.saveSnapshot.save()).rejects.toThrow('agent is not initialized');
    expect(restoredIds).toEqual([]);

    await isolatedGuest.loadSnapshot.load(
      snapshot,
      schemaValueToWit(v.record([v.string('eu-west'), v.string('acme')])),
    );
    expect(restoredIds).toEqual([{ region: 'eu-west', tenant: 'acme' }]);
    const saved = await isolatedGuest.saveSnapshot.save();
    expect(saved.payload[0]).toBe(3);
    expect(JSON.parse(new TextDecoder().decode(saved.payload.slice(1)))).toEqual({
      region: 'eu-west',
      tenant: 'acme:stored',
    });
  });

  it('strictly validates JSON, multipart, and binary snapshot envelopes', async () => {
    vi.resetModules();
    const [{ defineAgent: isolatedDefineAgent }, isolatedGuest, { encodeMultipart }] =
      await Promise.all([
        import('../src/defineAgent'),
        import('../src'),
        import('../src/internal/multipart'),
      ]);

    isolatedDefineAgent({
      name: 'StrictSnapshotEnvelope',
      id: {},
      snapshotting: 'default',
      methods: {},
    }).implement({
      init: () => ({}),
      methods: {},
      snapshot: {
        save: () => new Uint8Array(),
        load: () => ({}),
      },
    });
    const emptyInput = schemaValueToWit(v.record([]));
    selectSelfAgent('StrictSnapshotEnvelope');

    const jsonSnapshot = (envelope: object) => ({
      payload: new TextEncoder().encode(JSON.stringify(envelope)),
      mimeType: 'application/json',
    });
    const invalidJsonEnvelopes: Array<[object, string]> = [
      [{ principal: { tag: 'anonymous' }, state: {} }, "missing 'version' field"],
      [{ version: 3, state: {} }, 'version must be 1 or 2'],
      [{ version: 2 }, "missing 'state' field"],
      [{ version: 2, state: {} }, "missing 'fileDatabases' field"],
      [{ version: 1, state: {} }, "missing 'principal' field"],
      [{ version: 1, principal: { tag: 'anonymous' } }, "missing 'state' field"],
      [{ version: 1, principal: { tag: 'anonymous' }, state: {} }, "missing 'fileDatabases' field"],
      [
        { version: 1, principal: { tag: 'anonymous' }, state: {}, fileDatabases: { db: 1 } },
        "'fileDatabases' must map field names to locations",
      ],
      [
        { version: 1, principal: { tag: 'anonymous' }, state: {}, fileDatabases: ['db'] },
        "'fileDatabases' must map field names to locations",
      ],
    ];
    for (const [envelope, message] of invalidJsonEnvelopes) {
      await expect(
        isolatedGuest.loadSnapshot.load(jsonSnapshot(envelope), emptyInput),
      ).rejects.toContain(message);
    }

    const multipart = encodeMultipart([
      {
        name: 'state',
        contentType: 'application/json',
        body: new TextEncoder().encode(
          JSON.stringify({ principal: { tag: 'anonymous' }, state: {} }),
        ),
      },
    ]);
    await expect(
      isolatedGuest.loadSnapshot.load(
        {
          payload: multipart.data,
          mimeType: `multipart/mixed; boundary=${multipart.boundary}`,
        },
        emptyInput,
      ),
    ).rejects.toContain("multipart state part missing 'version' field");

    await expect(
      isolatedGuest.loadSnapshot.load(
        {
          payload: new Uint8Array(),
          mimeType: 'application/octet-stream',
        },
        emptyInput,
      ),
    ).rejects.toContain('Snapshot is empty');
    await expect(
      isolatedGuest.loadSnapshot.load(
        {
          payload: new Uint8Array([2, 0, 0, 0]),
          mimeType: 'application/octet-stream',
        },
        emptyInput,
      ),
    ).rejects.toContain('too short for principal length');
    await expect(
      isolatedGuest.loadSnapshot.load(
        {
          payload: new Uint8Array([2, 0, 0, 0, 2, 123]),
          mimeType: 'application/octet-stream',
        },
        emptyInput,
      ),
    ).rejects.toContain('too short for principal data');
  });

  it('attributes deferred implementation failures to the agent definition name', async () => {
    vi.resetModules();
    const {
      defineAgent: isolatedDefineAgent,
      method: isolatedMethod,
      AgentTypeRegistry,
    } = await import('../src');

    const spec = {
      name: 'OriginalAgentName',
      id: {},
      methods: { ping: isolatedMethod({ input: {}, returns: z.string() }) },
    };
    const originalDef = isolatedDefineAgent(spec);
    const implementation = {
      init: () => ({}),
      methods: { ping: () => 'original' },
    };
    originalDef.implement(implementation);

    isolatedDefineAgent({
      name: 'UnrelatedAgentName',
      id: {},
      methods: { ping: isolatedMethod({ input: {}, returns: z.string() }) },
    }).implement({
      init: () => ({}),
      methods: { ping: () => 'unrelated' },
    });

    spec.name = 'UnrelatedAgentName';
    originalDef.implement(implementation);

    expect(AgentTypeRegistry.getRegistrationError('OriginalAgentName')).toEqual([
      expect.stringContaining('implement() was called more than once'),
    ]);
    expect(AgentTypeRegistry.getRegistrationError('UnrelatedAgentName')).toBeUndefined();
  });

  it('does not silently overwrite a re-entrant duplicate definition', async () => {
    vi.resetModules();
    const {
      defineAgent: isolatedDefineAgent,
      method: isolatedMethod,
      AgentTypeRegistry,
      AgentClassName: IsolatedAgentClassName,
    } = await import('../src');

    let nested = false;
    const id = {} as Record<string, z.ZodType>;
    Object.defineProperty(id, 'key', {
      enumerable: true,
      get() {
        if (!nested) {
          nested = true;
          isolatedDefineAgent({
            name: 'ReentrantDuplicateDefinition',
            id: {},
            methods: {
              inner: isolatedMethod({ input: {}, returns: z.string() }),
            },
          });
        }
        return z.string();
      },
    });

    isolatedDefineAgent({
      name: 'ReentrantDuplicateDefinition',
      id,
      methods: {
        outer: isolatedMethod({ input: {}, returns: z.string() }),
      },
    });

    const registered = AgentTypeRegistry.get(
      new IsolatedAgentClassName('ReentrantDuplicateDefinition'),
    );
    expect(registered?.methods.map((registeredMethod) => registeredMethod.name)).toEqual(['outer']);
    expect(AgentTypeRegistry.getRegistrationError('ReentrantDuplicateDefinition')).toEqual([
      expect.stringContaining('already registered'),
    ]);
  });

  it('surfaces deferred definition and implementation failures as typed guest errors', async () => {
    const invalidDef = defineAgent({
      name: 'DeferredInvalidHttp',
      id: {},
      http: { path: 'missing-leading-slash' },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(() =>
      invalidDef.implement({
        init: () => ({}),
        methods: { ping: () => 'invalid' },
      }),
    ).not.toThrow();
    expect(get('DeferredInvalidHttp')).toBeUndefined();

    const duplicateImplDef = defineAgent({
      name: 'DeferredDuplicateImpl',
      id: {},
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    const duplicateImpl = {
      init: () => ({}),
      methods: { ping: () => 'duplicate' },
    };
    duplicateImplDef.implement(duplicateImpl);
    expect(() => duplicateImplDef.implement(duplicateImpl)).not.toThrow();

    const validDef = defineAgent({
      name: 'DeferredValidAgent',
      id: {},
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    validDef.implement({
      init: () => ({}),
      methods: { ping: () => 'valid' },
    });

    let discoveryError: unknown;
    try {
      guest.discoverAgentTypes();
    } catch (error) {
      discoveryError = error;
    }
    expect(discoveryError).toMatchObject({ tag: 'custom-error' });
    const discoveryValue = schemaValueFromWit(
      (discoveryError as { val: { value: Parameters<typeof schemaValueFromWit>[0] } }).val.value,
    );
    expect(discoveryValue).toMatchObject({ tag: 'string' });
    if (discoveryValue.tag !== 'string') throw new Error('expected string custom error');
    expect(discoveryValue.value).toContain('depMissingParent');
    expect(discoveryValue.value).toContain('DeferredInvalidHttp');
    expect(discoveryValue.value).toContain('DeferredDuplicateImpl');

    const emptyInput = schemaValueToWit(v.record([]));
    const invalidInitializeError = await guest.initialize('DeferredInvalidHttp', emptyInput).then(
      () => undefined,
      (error: unknown) => error,
    );
    expect(invalidInitializeError).toMatchObject({ tag: 'custom-error' });

    selectSelfAgent('DeferredValidAgent');
    await expect(guest.initialize('DeferredValidAgent', emptyInput)).resolves.toBeUndefined();
    expect(guest.getDefinition()).toBe(get('DeferredValidAgent'));
  });
});

describe('A2A handler declaration', () => {
  it('surfaces the handler, media types and skills as agent-type.a2a', () => {
    defineAgent({
      name: 'A2aDeclared',
      id: {},
      methods: {
        onMessage: method({ input: { message: s.multimodal() }, returns: s.multimodal() }),
        updates: method({ input: {}, returns: s.stream(s.taskUpdate()) }),
      },
      a2a: {
        handler: 'onMessage',
        accepts: ['text/plain'],
        produces: ['application/json'],
        skills: [{ id: 'order-help', name: 'Order help', tags: ['orders'] }],
      },
    });
    expect(AgentTypeRegistry.getRegistrationError('A2aDeclared')).toBeUndefined();
    expect(get('A2aDeclared')!.a2a).toEqual({
      handler: 'onMessage',
      accepts: ['text/plain'],
      produces: ['application/json'],
      skills: [
        {
          id: 'order-help',
          name: 'Order help',
          description: undefined,
          tags: ['orders'],
          examples: [],
        },
      ],
    });
  });

  it('leaves agent-type.a2a absent without a declaration', () => {
    defineAgent({ name: 'A2aAbsent', id: {}, methods: {} });
    expect(get('A2aAbsent')!.a2a).toBeUndefined();
  });

  it.each([
    [
      'A2aMissingHandler',
      { other: method({ input: { m: s.multimodal() }, returns: s.multimodal() }) },
      'declares A2A handler "onMessage", but it has no method with that name',
    ],
    [
      'A2aTwoInputs',
      {
        onMessage: method({
          input: { m: s.multimodal(), extra: z.string() },
          returns: s.multimodal(),
        }),
      },
      'A2A handler "onMessage" must take exactly one s.multimodal() input',
    ],
    [
      'A2aCustomMultimodalInput',
      {
        onMessage: method({
          input: { m: s.multimodal([{ name: 'text', schema: z.string() }]) },
          returns: s.multimodal(),
        }),
      },
      'A2A handler "onMessage" must take exactly one s.multimodal() input',
    ],
  ] as const)('rejects %s at definition time', (name, methods, message) => {
    defineAgent({
      name,
      id: {},
      methods,
      // The handler name is checked at runtime too, for definitions built without literal types.
      a2a: { handler: 'onMessage' as never },
    });
    expect(get(name)).toBeUndefined();
    expect(AgentTypeRegistry.getRegistrationError(name)).toEqual([
      `Definition failed: Agent "${name}" ${message}`,
    ]);
  });
});
