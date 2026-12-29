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

import { beforeEach, describe, expect, it, vi } from 'vitest';
import { z } from 'zod/v4';
import {
  AgentStream,
  KeyValue,
  ToolStreamError,
  c,
  command,
  err,
  ok,
  s,
  toolDefinition,
  type ToolImplementation,
} from '../src/index';
import { compileSchema } from '../src/schema/adapter';
import { ToolRegistry } from '../src/internal/registry/toolRegistry';
import { CanonicalInputModel } from '../src/internal/tool';
import {
  t,
  typedSchemaValueFromWit,
  typedSchemaValueToWit,
  typedSchemaValueToWitAsync,
  v,
} from '../src/internal/schema-model';
import { tool } from '../src';
import { withWireValueOwnership } from '../src/tool';
import { encodeToolValue } from '../src/internal/tool/invocationResult';
import { PermissionCard } from '../src/host/permissions';
import {
  permissionCardFromRaw,
  polymorphicPermissionCardFromRaw,
  rawOfPermissionCard,
  fakeRawCard,
} from './permissionCardTestSupport';

// Each permission-card schema flag with a card of its declared type.
const cardKinds = [
  {
    kind: 'concrete',
    schema: () => s.permissionCard({ polymorphic: false }),
    card: (raw: unknown) => permissionCardFromRaw(raw),
  },
  {
    kind: 'template',
    schema: () => s.permissionCard({ polymorphic: true }),
    card: (raw: unknown) => polymorphicPermissionCardFromRaw(raw),
  },
] as const;
import type { ByteStreamFailure } from 'golem:tool/host@0.1.0';

const streamFailures = [
  { tag: 'cancelled' },
  { tag: 'abandoned' },
  { tag: 'resource-exhausted' },
  { tag: 'failed', val: 'source failed' },
] satisfies ByteStreamFailure[];

beforeEach(() => {
  ToolRegistry.clearForTests();
});

describe('tool registration', () => {
  it('keeps definitions inert until implement is called', () => {
    toolDefinition('inert').body((body) => body.returns(z.void()));

    expect(ToolRegistry.getRegisteredTools()).toEqual([]);
    expect(ToolRegistry.get('inert')).toBeUndefined();
    expect(ToolRegistry.getRegistrationErrors()).toEqual([]);
  });

  it('atomically registers metadata, the extended model, and local command bindings', () => {
    const rootHandler = async () => ok(undefined);
    const remoteHandler = async () => ok('remote');
    const addHandler = async () => ok(undefined);
    const definition = toolDefinition('git')
      .version('2.0.0')
      .body((body) => body.returns(z.void()))
      .command('remote', (remote) =>
        remote
          .body((body) => body.returns(z.string()))
          .command('add', (add) => add.body((body) => body.returns(z.void()))),
      );

    expect(
      definition.implement({
        git: rootHandler,
        remote: command(remoteHandler, { add: addHandler }),
      }),
    ).toEqual({ name: 'git' });

    const registered = ToolRegistry.get('git');
    expect(registered?.encoded.version).toBe('2.0.0');
    expect(registered?.encoded.commands.nodes.map((node) => node.name)).toEqual([
      'git',
      'remote',
      'add',
    ]);
    expect(registered?.extended.toolName).toBe('git');
    expect(registered?.runtime.bindings.map((binding) => binding.commandPath)).toEqual([
      [],
      ['remote'],
      ['remote', 'add'],
    ]);
    expect(registered?.runtime.bindings.map((binding) => binding.handler)).toEqual([
      rootHandler,
      remoteHandler,
      addHandler,
    ]);
    expect(registered?.runtime.subtreeForwards).toEqual([]);
  });

  it('keeps grafted child ownership separate and forwards through its independent registration', async () => {
    const context = { caller: 'caller' };
    let received: { input: unknown; context: unknown } | undefined;
    const remote = toolDefinition('remote')
      .aliases('rmt')
      .command('add', (add) =>
        add.body((body) => body.positional('name', z.string()).returns(z.string())),
      );
    const git = toolDefinition('git')
      .global('git-dir', z.string(), { required: true })
      .command('remote', remote);

    git.implement({});

    const registeredGit = ToolRegistry.get('git');
    const commandNode = registeredGit?.extended.commandByPath(['remote', 'add']);
    if (!registeredGit || !commandNode) throw new Error('git subtree was not registered');
    const input = registeredGit.extended
      .canonicalInputModel(commandNode)
      .encodeTyped({ 'git-dir': '.git', name: 'origin' });

    expect(registeredGit.runtime.bindings).toEqual([]);
    expect(registeredGit.runtime.subtreeForwards).toEqual([
      { pathPrefix: ['remote'], childToolName: 'remote' },
    ]);
    expect(ToolRegistry.getRegisteredTools().map((tool) => tool.commands.nodes[0].name)).toEqual([
      'git',
    ]);
    await expect(registeredGit.invoker(['remote', 'add'], input, context)).rejects.toEqual({
      tag: 'invalid-tool-name',
      val: 'remote',
    });

    remote.implement({
      add: async (handlerInput, handlerContext) => {
        received = { input: handlerInput, context: handlerContext };
        return ok(`added ${handlerInput.name}`);
      },
    });

    await expect(registeredGit.invoker(['rmt', 'add'], input, context)).resolves.toEqual(
      ok('added origin'),
    );
    expect(received).toEqual({ input: { name: 'origin' }, context });
    expect(ToolRegistry.getRegisteredTools().map((tool) => tool.commands.nodes[0].name)).toEqual([
      'git',
      'remote',
    ]);
  });

  it('forwards an inherited canonical value to a de-projected child field', async () => {
    let received: unknown;
    const remote = toolDefinition('remote')
      .global('config', z.string(), { required: true })
      .body((body) =>
        body.constraint(c.requiresAll([c.valueIs('config', 'prod')])).returns(z.string()),
      )
      .command('show', (show) => show.body((body) => body.returns(z.string())));
    const git = toolDefinition('git')
      .global('profile', z.string(), {
        aliases: ['config'],
        required: true,
        doc: 'Parent profile',
      })
      .command('remote', remote);

    git.implement({});
    remote.implement({
      remote: async (input) => {
        received = input;
        return ok(input.config);
      },
      show: async (input) => {
        received = input;
        return ok(input.config);
      },
    });

    const registeredGit = ToolRegistry.get('git');
    const registeredRemote = ToolRegistry.get('remote');
    const remoteNode = registeredGit?.extended.commandByPath(['remote']);
    const showNode = registeredGit?.extended.commandByPath(['remote', 'show']);
    if (!registeredGit || !registeredRemote || !remoteNode || !showNode) {
      throw new Error('de-projected tools were not registered');
    }

    expect(remoteNode.globals.options).toEqual([]);
    expect(remoteNode.body?.constraints).toMatchObject([
      {
        refs: [
          {
            tag: 'value-is',
            name: 'config',
            value: { tag: 'resolved', schemaValue: { tag: 'string', value: 'prod' } },
          },
        ],
      },
    ]);
    expect(
      registeredGit.extended.canonicalInputFields(remoteNode).map((field) => field.name),
    ).toEqual(['profile']);
    expect(
      registeredGit.extended.canonicalInputFields(showNode).map((field) => field.name),
    ).toEqual(['profile']);
    expect(
      registeredRemote.extended
        .canonicalInputFields(registeredRemote.extended.root)
        .map((field) => field.name),
    ).toEqual(['config']);
    expect(registeredGit.encoded.commands.nodes[0].globals.options[0]).toMatchObject({
      long: 'profile',
      aliases: ['config'],
      doc: { summary: 'Parent profile' },
    });
    expect(registeredGit.encoded.commands.nodes[1].globals.options).toEqual([]);

    const rootInput = registeredGit.extended
      .canonicalInputModel(remoteNode)
      .encodeTyped({ profile: 'prod' });
    await expect(registeredGit.invoker(['remote'], rootInput, {})).resolves.toEqual(ok('prod'));
    expect(received).toEqual({ config: 'prod' });

    const nestedInput = registeredGit.extended
      .canonicalInputModel(showNode)
      .encodeTyped({ profile: 'dev' });
    await expect(registeredGit.invoker(['remote', 'show'], nestedInput, {})).resolves.toEqual(
      ok('dev'),
    );
    expect(received).toEqual({ config: 'dev' });
  });

  it('adapts an optional ancestor carrier for a required standalone child field', async () => {
    let received: unknown;
    const child = toolDefinition('child')
      .global('config', z.string(), { required: true })
      .body((body) => body.returns(z.void()));
    const parent = toolDefinition('parent')
      .global('profile', z.string(), { aliases: ['config'], optionalScalar: true })
      .command('child', child);

    parent.implement({});
    child.implement({
      child: async (input) => {
        received = input.config;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('parent');
    const childNode = registered?.extended.commandByPath(['child']);
    if (!registered || !childNode) throw new Error('child graft was not registered');
    const model = registered.extended.canonicalInputModel(childNode);

    await expect(
      registered.invoker(['child'], model.encodeTyped({ profile: 'production' }), {}),
    ).resolves.toEqual(ok(undefined));
    expect(received).toBe('production');

    received = undefined;
    await expect(
      registered.invoker(['child'], model.encodeTyped({ profile: undefined }), {}),
    ).rejects.toMatchObject({ tag: 'invalid-input' });
    expect(received).toBeUndefined();
  });

  it('projects inherited aliases through more than one separately registered graft', async () => {
    let received: unknown;
    const leaf = toolDefinition('leaf')
      .global('config', z.string(), { required: true })
      .body((body) => body.returns(z.string()));
    const middle = toolDefinition('middle')
      .global('profile', z.string(), { aliases: ['config'], required: true })
      .command('leaf', leaf);
    const root = toolDefinition('root')
      .global('tenant', z.string(), {
        aliases: ['profile', 'config'],
        required: true,
      })
      .command('middle', middle);

    root.implement({});
    middle.implement({});
    leaf.implement({
      leaf: async (input) => {
        received = input;
        return ok(input.config);
      },
    });

    const registered = ToolRegistry.get('root');
    const leafNode = registered?.extended.commandByPath(['middle', 'leaf']);
    if (!registered || !leafNode) throw new Error('nested graft was not registered');
    expect(registered.extended.canonicalInputFields(leafNode).map((field) => field.name)).toEqual([
      'tenant',
    ]);
    expect(registered.encoded.commands.nodes[1].globals.options).toEqual([]);
    expect(registered.encoded.commands.nodes[2].globals.options).toEqual([]);

    const input = registered.extended
      .canonicalInputModel(leafNode)
      .encodeTyped({ tenant: 'production' });
    await expect(registered.invoker(['middle', 'leaf'], input, {})).resolves.toEqual(
      ok('production'),
    );
    expect(received).toEqual({ config: 'production' });
  });

  it('does not propagate aliases from a de-projected declaration into nested grafts', async () => {
    let received: unknown;
    const leaf = toolDefinition('leaf')
      .global('config', z.string(), { required: true })
      .body((body) => body.returns(z.string()));
    const middle = toolDefinition('middle')
      .global('profile', z.string(), { aliases: ['config'], required: true })
      .command('leaf', leaf);
    const root = toolDefinition('root')
      .global('tenant', z.string(), { aliases: ['profile'], required: true })
      .command('middle', middle);

    root.implement({});
    middle.implement({});
    leaf.implement({
      leaf: async (input) => {
        received = input;
        return ok(input.config);
      },
    });

    const registered = ToolRegistry.get('root');
    const leafNode = registered?.extended.commandByPath(['middle', 'leaf']);
    if (!registered || !leafNode) throw new Error('nested graft was not registered');
    expect(registered.extended.canonicalInputFields(leafNode).map((field) => field.name)).toEqual([
      'tenant',
      'config',
    ]);

    const input = registered.extended
      .canonicalInputModel(leafNode)
      .encodeTyped({ tenant: 'production', config: 'leaf-production' });
    await expect(registered.invoker(['middle', 'leaf'], input, {})).resolves.toEqual(
      ok('leaf-production'),
    );
    expect(received).toEqual({ config: 'leaf-production' });
  });

  it('reconstructs a child-native value when equal wire graphs use different codecs', async () => {
    let received: unknown;
    const child = toolDefinition('child')
      .global('labels', KeyValue(z.string()), { required: true })
      .body((body) => body.returns(z.void()));
    const parent = toolDefinition('parent')
      .global('labels', z.record(z.string(), z.string()), { required: true })
      .command('child', child);

    parent.implement({});
    child.implement({
      child: async (input) => {
        received = input.labels;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('parent');
    const childNode = registered?.extended.commandByPath(['child']);
    if (!registered || !childNode) throw new Error('child graft was not registered');
    expect(childNode.globals.options).toEqual([]);
    expect(registered.extended.canonicalInputFields(childNode).map((field) => field.name)).toEqual([
      'labels',
    ]);

    const input = registered.extended
      .canonicalInputModel(childNode)
      .encodeTyped({ labels: { environment: 'production' } });
    await expect(registered.invoker(['child'], input, {})).resolves.toEqual(ok(undefined));
    expect(received).toEqual(new Map([['environment', 'production']]));
  });

  it('forwards values accepted by structurally compatible restricted graft fields', async () => {
    let received: unknown;
    const child = toolDefinition('child')
      .global('config', z.number().min(1), { required: true })
      .body((body) => body.returns(z.void()));
    const parent = toolDefinition('parent')
      .global('config', z.number().max(10), { required: true })
      .command('child', child);

    parent.implement({});
    child.implement({
      child: async (input) => {
        received = input.config;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('parent');
    const childNode = registered?.extended.commandByPath(['child']);
    if (!registered || !childNode) throw new Error('child graft was not registered');
    expect(childNode.globals.options).toEqual([]);

    const input = registered.extended.canonicalInputModel(childNode).encodeTyped({ config: 5 });
    await expect(registered.invoker(['child'], input, {})).resolves.toEqual(ok(undefined));
    expect(received).toBe(5);
  });

  it('rejects incompatible canonical field shapes when forwarding to a registered child', async () => {
    const declaredRemote = toolDefinition('remote').body((body) =>
      body.positional('value', z.string()).returns(z.void()),
    );
    const git = toolDefinition('git').command('remote', declaredRemote);
    git.implement({});
    toolDefinition('remote')
      .body((body) => body.positional('value', z.boolean()).returns(z.void()))
      .implement({ remote: async () => ok(undefined) });

    const registeredGit = ToolRegistry.get('git');
    const commandNode = registeredGit?.extended.commandByPath(['remote']);
    if (!registeredGit || !commandNode) throw new Error('git subtree was not registered');
    const input = registeredGit.extended
      .canonicalInputModel(commandNode)
      .encodeTyped({ value: 'text' });

    await expect(registeredGit.invoker(['remote'], input, {})).rejects.toEqual({
      tag: 'invalid-input',
      val: expect.stringContaining('incompatible schema for forwarded field `value`'),
    });
  });

  it('rejects a grafted dispatcher as an invalid command path', async () => {
    const remote = toolDefinition('remote').command('add', (add) =>
      add.body((body) => body.returns(z.void())),
    );
    const git = toolDefinition('git').command('remote', remote);
    git.implement({});

    const registeredGit = ToolRegistry.get('git');
    const dispatcher = registeredGit?.extended.commandByPath(['remote'], false);
    if (!registeredGit || !dispatcher) throw new Error('git subtree was not registered');
    const input = registeredGit.extended.canonicalInputModel(dispatcher).encodeTyped({});

    await expect(registeredGit.invoker(['remote'], input, {})).rejects.toEqual({
      tag: 'invalid-command-path',
      val: ['remote'],
    });

    remote.implement({ add: async () => ok(undefined) });

    await expect(registeredGit.invoker(['remote'], input, {})).rejects.toEqual({
      tag: 'invalid-command-path',
      val: ['remote'],
    });
  });

  it('rejects input values that do not conform to the command schema', async () => {
    const definition = toolDefinition('flag-tool').body((body) =>
      body.flag('force').returns(z.void()),
    );
    let received: unknown;
    definition.implement({
      'flag-tool': async (args) => {
        received = args.force;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('flag-tool');
    if (!registered) throw new Error('flag tool was not registered');
    const incompatibleInput = new CanonicalInputModel([
      {
        name: 'force',
        aliases: [],
        codec: compileSchema(z.string()),
      },
    ]).encodeTyped({ force: 'yes' });

    await expect(registered.invoker([], incompatibleInput, {})).rejects.toMatchObject({
      tag: 'invalid-input',
    });
    expect(received).toBeUndefined();
  });

  it('accepts canonical option carriers for omitted and supplied arguments', async () => {
    const definition = toolDefinition('optional-tool').body((body) =>
      body.option('label', z.string()).returns(z.void()),
    );
    let received: unknown;
    definition.implement({
      'optional-tool': async (args) => {
        received = args.label;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('optional-tool');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('optional tool was not registered');
    const input = registered.extended
      .canonicalInputModel(commandNode)
      .encodeTyped({ label: undefined });

    await expect(registered.invoker([], input, {})).resolves.toEqual(ok(undefined));
    expect(received).toBeUndefined();
    const supplied = registered.extended
      .canonicalInputModel(commandNode)
      .encodeTyped({ label: 'supplied' });
    await expect(registered.invoker([], supplied, {})).resolves.toEqual(ok(undefined));
    expect(received).toBe('supplied');
  });

  it('uses one canonical option carrier for an already optional field', async () => {
    const definition = toolDefinition('nested-optional-tool').body((body) =>
      body.option('label', z.string().optional()).returns(z.void()),
    );
    let received: unknown;
    definition.implement({
      'nested-optional-tool': async (args) => {
        received = args.label;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('nested-optional-tool');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('nested optional tool was not registered');
    const model = registered.extended.canonicalInputModel(commandNode);
    const root = model.codec.graph.root.body;
    if (root.tag !== 'record') throw new Error('expected canonical input record');
    expect(root.fields[0].body.body.tag).toBe('option');
    if (root.fields[0].body.body.tag === 'option') {
      expect(root.fields[0].body.body.element.body.tag).not.toBe('option');
    }

    await expect(
      registered.invoker([], model.encodeTyped({ label: undefined }), {}),
    ).resolves.toEqual(ok(undefined));
    expect(received).toBeUndefined();
    await expect(
      registered.invoker([], model.encodeTyped({ label: 'supplied' }), {}),
    ).resolves.toEqual(ok(undefined));
    expect(received).toBe('supplied');
  });

  it('rejects non-canonical values for required fields without an outer option carrier', async () => {
    const definition = toolDefinition('literal-tool').body((body) =>
      body.option('mode', z.literal('right').optional(), { required: true }).returns(z.void()),
    );
    let called = false;
    definition.implement({
      'literal-tool': async () => {
        called = true;
        return ok(undefined);
      },
    });

    const registered = ToolRegistry.get('literal-tool');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('literal tool was not registered');
    const inputModel = registered.extended.canonicalInputModel(commandNode);
    const nonCanonicalInput = {
      graph: inputModel.codec.graph,
      value: v.record([v.option(v.string('wrong'))]),
    };

    await expect(registered.invoker([], nonCanonicalInput, {})).rejects.toMatchObject({
      tag: 'invalid-input',
    });
    expect(called).toBe(false);
  });

  it('preserves a separately registered child handler receiver when forwarding', async () => {
    const remote = toolDefinition('remote').command('add', (add) =>
      add.body((body) => body.returns(z.string())),
    );
    const git = toolDefinition('git').command('remote', remote);
    git.implement({});

    class RemoteImplementation {
      readonly #prefix = 'added';

      async add() {
        return ok(this.#prefix);
      }
    }

    const implementation: ToolImplementation<typeof remote> = new RemoteImplementation();
    remote.implement(implementation);

    const registeredGit = ToolRegistry.get('git');
    const commandNode = registeredGit?.extended.commandByPath(['remote', 'add']);
    if (!registeredGit || !commandNode) throw new Error('git subtree was not registered');
    const input = registeredGit.extended.canonicalInputModel(commandNode).encodeTyped({});

    await expect(registeredGit.invoker(['remote', 'add'], input, {})).resolves.toEqual(ok('added'));
  });

  it('registers a structurally valid implementation with prototype-defined handlers', () => {
    const definition = toolDefinition('prototype-tool').command('leaf', (leaf) =>
      leaf.body((body) => body.returns(z.void())),
    );

    class Implementation {
      async leaf() {
        return ok(undefined);
      }
    }

    const implementation: ToolImplementation<typeof definition> = new Implementation();
    definition.implement(implementation);

    expect(ToolRegistry.getRuntime('prototype-tool')?.bindings).toHaveLength(1);
    expect(ToolRegistry.getRegistrationError('prototype-tool')).toBeUndefined();
  });

  it('preserves the receiver of prototype handlers wrapped by command()', async () => {
    const definition = toolDefinition('wrapped-prototype-tool').command('group', (group) =>
      group.command('leaf', (leaf) => leaf.body((body) => body.returns(z.string()))),
    );

    class GroupImplementation {
      readonly #value = 'wrapped receiver';

      async leaf() {
        return ok(this.#value);
      }
    }

    const group = new GroupImplementation();
    definition.implement({ group: command(group) });

    const registered = ToolRegistry.get('wrapped-prototype-tool');
    const commandNode = registered?.extended.commandByPath(['group', 'leaf']);
    if (!registered || !commandNode) throw new Error('wrapped prototype tool was not registered');
    const input = registered.extended.canonicalInputModel(commandNode).encodeTyped({});

    await expect(registered.invoker(['group', 'leaf'], input, {})).resolves.toEqual(
      ok('wrapped receiver'),
    );
  });

  it('preserves non-enumerable child handlers when command wraps an implementation object', () => {
    const definition = toolDefinition('non-enumerable-tool').command('group', (group) =>
      group.command('leaf', (leaf) => leaf.body((body) => body.returns(z.void()))),
    );
    const children = {} as { leaf: () => Promise<ReturnType<typeof ok<undefined>>> };
    Object.defineProperty(children, 'leaf', {
      value: async () => ok(undefined),
      enumerable: false,
    });

    definition.implement({ group: command(children) });

    expect(ToolRegistry.getRuntime('non-enumerable-tool')?.bindings).toHaveLength(1);
    expect(ToolRegistry.getRegistrationError('non-enumerable-tool')).toBeUndefined();
  });

  it('binds a same-named child below a dispatcher root', () => {
    const handler = async () => ok(undefined);
    const definition = toolDefinition('echo').command('echo', (child) =>
      child.body((body) => body.returns(z.void())),
    );

    definition.implement({ echo: handler });

    expect(ToolRegistry.getRegistrationError('echo')).toBeUndefined();
    expect(ToolRegistry.getRuntime('echo')?.bindings).toMatchObject([
      { commandPath: ['echo'], handler },
    ]);
  });

  it('rejects a missing root handler whose name exists on Object.prototype', () => {
    const definition = toolDefinition('constructor').body((body) => body.returns(z.void()));

    definition.implement({} as ToolImplementation<typeof definition>);

    expect(ToolRegistry.get('constructor')).toBeUndefined();
    expect(ToolRegistry.getRegistrationError('constructor')).toEqual([
      expect.stringContaining('implementation must be a function'),
    ]);
  });

  it('discovers registered tools deterministically by root name', () => {
    toolDefinition('zeta')
      .body((body) => body.returns(z.void()))
      .implement({ zeta: async () => ok(undefined) });
    toolDefinition('alpha')
      .body((body) => body.returns(z.void()))
      .implement({ alpha: async () => ok(undefined) });

    expect(ToolRegistry.getRegisteredTools().map((tool) => tool.commands.nodes[0].name)).toEqual([
      'alpha',
      'zeta',
    ]);
  });

  it('defers duplicate implementation and duplicate tool-name diagnostics', () => {
    const firstHandler = async () => ok(undefined);
    const definition = toolDefinition('duplicate').body((body) => body.returns(z.void()));
    definition.implement({ duplicate: firstHandler });
    expect(() => definition.implement({ duplicate: firstHandler })).not.toThrow();

    toolDefinition('duplicate')
      .body((body) => body.returns(z.void()))
      .implement({ duplicate: async () => ok(undefined) });

    expect(ToolRegistry.getRegistrationError('duplicate')).toEqual([
      expect.stringContaining('implement() was called more than once'),
      expect.stringContaining('already registered'),
    ]);
    expect(ToolRegistry.getRuntime('duplicate')?.bindings[0].handler).toBe(firstHandler);
    expect(ToolRegistry.getRegisteredTools()).toHaveLength(1);
  });

  it('reserves a tool name before reading implementation properties', () => {
    const outerHandler = async () => ok(undefined);
    const innerHandler = async () => ok(undefined);
    const outer = toolDefinition('reentrant').body((body) => body.returns(z.void()));
    const inner = toolDefinition('reentrant').body((body) => body.returns(z.void()));
    let entered = false;
    const implementation = {} as ToolImplementation<typeof outer>;
    Object.defineProperty(implementation, 'reentrant', {
      get() {
        if (!entered) {
          entered = true;
          inner.implement({ reentrant: innerHandler });
        }
        return outerHandler;
      },
    });

    outer.implement(implementation);

    expect(ToolRegistry.getRuntime('reentrant')?.bindings[0]?.handler).toBe(outerHandler);
    expect(ToolRegistry.getRegistrationError('reentrant')).toEqual([
      expect.stringContaining('already registered'),
    ]);
  });

  it('does not leave partial state when finalization or binding fails', () => {
    const invalidDefinition = toolDefinition('Invalid').body((body) => body.returns(z.void()));
    invalidDefinition.implement({ Invalid: async () => ok(undefined) });

    const missingHandlerDefinition = toolDefinition('missing-handler').body((body) =>
      body.returns(z.void()),
    );
    missingHandlerDefinition.implement({} as ToolImplementation<typeof missingHandlerDefinition>);

    expect(ToolRegistry.get('Invalid')).toBeUndefined();
    expect(ToolRegistry.get('missing-handler')).toBeUndefined();
    expect(ToolRegistry.getRegistrationError('Invalid')).toEqual([
      expect.stringContaining('invalid command name'),
    ]);
    expect(ToolRegistry.getRegistrationError('missing-handler')).toEqual([
      expect.stringContaining('implementation must be a function'),
    ]);
  });

  it('clears registrations and diagnostics for test isolation', () => {
    const definition = toolDefinition('reset').body((body) => body.returns(z.void()));
    definition.implement({ reset: async () => ok(undefined) });
    definition.implement({ reset: async () => ok(undefined) });

    ToolRegistry.clearForTests();

    expect(ToolRegistry.getRegisteredTools()).toEqual([]);
    expect(ToolRegistry.getRegistrationErrors()).toEqual([]);
  });
});

describe('tool guest exports', () => {
  it('discovers registered descriptors and looks them up by root name', () => {
    toolDefinition('zeta')
      .body((body) => body.returns(z.void()))
      .implement({ zeta: async () => ok(undefined) });
    toolDefinition('alpha')
      .body((body) => body.returns(z.void()))
      .implement({ alpha: async () => ok(undefined) });

    expect(tool.discoverTools()).toMatchObject([
      { commands: { nodes: [{ name: 'alpha' }] } },
      { commands: { nodes: [{ name: 'zeta' }] } },
    ]);
    expect(tool.getTool('zeta')).toBe(ToolRegistry.getTool('zeta'));
    let missing: unknown;
    try {
      tool.getTool('missing');
    } catch (error) {
      missing = error;
    }
    expect(missing).toEqual({
      tag: 'invalid-tool-name',
      val: 'missing',
    });
  });

  it('reports deferred registration diagnostics through discovery', () => {
    toolDefinition('Invalid')
      .body((body) => body.returns(z.void()))
      .implement({ Invalid: async () => ok(undefined) });

    let discoveryError: unknown;
    try {
      tool.discoverTools();
    } catch (error) {
      discoveryError = error;
    }
    expect(discoveryError).toEqual({
      tag: 'invalid-result',
      val: expect.stringContaining('Tool "Invalid"'),
    });
  });

  it('decodes canonical input, injects the caller, and encodes a local result', async () => {
    let received: { input: unknown; callerKind: string } | undefined;
    toolDefinition('echo')
      .body((body) => body.positional('message', z.string()).returns(z.string()))
      .implement({
        echo: async (input, context) => {
          received = { input, callerKind: context.caller.immediate.kind };
          return ok(input.message.toUpperCase());
        },
      });
    const registered = ToolRegistry.get('echo');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('echo tool was not registered');
    const input = registered.extended
      .canonicalInputModel(commandNode)
      .encodeTyped({ message: 'hello' });

    const result = await tool.invoke(
      'echo',
      [],
      typedSchemaValueToWit(input),
      undefined,
      undefined,
      undefined,
    );

    expect(received).toEqual({ input: { message: 'hello' }, callerKind: 'anonymous' });
    expect(result.stdout).toBeUndefined();
    expect(result.result).toBeDefined();
    const decoded = typedSchemaValueFromWit(result.result!);
    expect(commandNode.body?.result?.codec.fromValue(decoded.value)).toBe('HELLO');
  });

  it('rejects lossy direct wire input before calling the handler', async () => {
    const duplicateMap = {
      tag: 'map',
      entries: [
        { key: { tag: 'string', value: 'key' }, value: { tag: 'string', value: 'first' } },
        { key: { tag: 'string', value: 'key' }, value: { tag: 'string', value: 'last' } },
      ],
    } as const;
    const cases = [
      [z.map(z.string(), z.string()), duplicateMap],
      [z.record(z.string(), z.string()), duplicateMap],
      [
        z.record(z.string(), z.string()),
        {
          tag: 'map',
          entries: [
            { key: { tag: 'string', value: '2' }, value: { tag: 'string', value: 'two' } },
            { key: { tag: 'string', value: '1' }, value: { tag: 'string', value: 'one' } },
          ],
        },
      ],
      [s.text(), { tag: 'text', text: 'bonjour', language: 'fr' }],
      [s.binary(), { tag: 'binary', bytes: Uint8Array.of(17), mimeType: 'image/png' }],
    ] as const;
    for (const [schema, value] of cases) {
      ToolRegistry.clearForTests();
      const handler = vi.fn(async () => ok(undefined));
      toolDefinition('lossy-input')
        .body((body) => body.positional('payload', schema).returns(z.void()))
        .implement({ 'lossy-input': handler });
      const registered = ToolRegistry.get('lossy-input')!;
      const inputModel = registered.extended.canonicalInputModel(registered.extended.root);
      expect(inputModel.codec.direct).toBeDefined();
      const input = { graph: inputModel.codec.graph, value: v.record([value]) };
      await expect(registered.invoker([], input, {})).rejects.toMatchObject({
        tag: 'invalid-input',
      });
      await expect(
        tool.invoke(
          'lossy-input',
          [],
          typedSchemaValueToWit(input),
          undefined,
          undefined,
          undefined,
        ),
      ).rejects.toMatchObject({ tag: 'invalid-input' });
      expect(handler).not.toHaveBeenCalled();
    }
  });

  it('maps unknown tools, command paths, and invalid canonical values to exact tool errors', async () => {
    toolDefinition('echo')
      .body((body) => body.positional('message', z.string()).returns(z.void()))
      .implement({ echo: async () => ok(undefined) });
    const registered = ToolRegistry.get('echo');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('echo tool was not registered');
    const inputModel = registered.extended.canonicalInputModel(commandNode);
    const validInput = typedSchemaValueToWit(inputModel.encodeTyped({ message: 'hello' }));

    await expect(
      tool.invoke('missing', [], validInput, undefined, undefined, undefined),
    ).rejects.toEqual({ tag: 'invalid-tool-name', val: 'missing' });
    await expect(
      tool.invoke('echo', ['missing'], validInput, undefined, undefined, undefined),
    ).rejects.toEqual({ tag: 'invalid-command-path', val: ['missing'] });

    const invalidValue = typedSchemaValueToWit({
      graph: inputModel.codec.graph,
      value: v.record([v.bool(true)]),
    });
    await expect(
      tool.invoke('echo', [], invalidValue, undefined, undefined, undefined),
    ).rejects.toMatchObject({ tag: 'invalid-input' });
  });

  it('encodes declared custom errors with and without payloads', async () => {
    toolDefinition('fallible')
      .body((body) =>
        body.returns(z.string()).error('failed', {
          kind: 'runtime',
          exitCode: 1,
          payload: z.object({ reason: z.string() }),
        }),
      )
      .implement({
        fallible: async () => err('failed', { reason: 'nope' }),
      });
    const fallible = ToolRegistry.get('fallible');
    const fallibleCommand = fallible?.extended.commandByPath([]);
    if (!fallible || !fallibleCommand) throw new Error('fallible tool was not registered');
    const fallibleInput = typedSchemaValueToWit(
      fallible.extended.canonicalInputModel(fallibleCommand).encodeTyped({}),
    );

    const customError = await tool
      .invoke('fallible', [], fallibleInput, undefined, undefined, undefined)
      .then(
        () => undefined,
        (error: unknown) => error,
      );
    expect(customError).toMatchObject({ tag: 'custom-error' });
    const payload = typedSchemaValueFromWit(
      (customError as { val: { payload: Parameters<typeof typedSchemaValueFromWit>[0] } }).val
        .payload,
    );
    expect(fallibleCommand.body?.errors[0].payloadCodec?.fromValue(payload.value)).toEqual({
      reason: 'nope',
    });

    toolDefinition('payloadless')
      .body((body) => body.returns(z.void()).error('not-found', { kind: 'runtime', exitCode: 1 }))
      .implement({ payloadless: async () => err('not-found') });
    const payloadless = ToolRegistry.get('payloadless');
    const payloadlessCommand = payloadless?.extended.commandByPath([]);
    if (!payloadless || !payloadlessCommand) {
      throw new Error('payloadless tool was not registered');
    }
    const payloadlessInput = typedSchemaValueToWit(
      payloadless.extended.canonicalInputModel(payloadlessCommand).encodeTyped({}),
    );

    const payloadlessError = await tool
      .invoke('payloadless', [], payloadlessInput, undefined, undefined, undefined)
      .then(
        () => undefined,
        (error: unknown) => error,
      );
    expect(payloadlessError).toMatchObject({ tag: 'custom-error' });
    const unitPayload = typedSchemaValueFromWit(
      (
        payloadlessError as {
          val: { payload: Parameters<typeof typedSchemaValueFromWit>[0] };
        }
      ).val.payload,
    );
    expect(unitPayload).toEqual({
      graph: { defs: new Map(), root: t.tuple([]) },
      value: v.tuple([]),
    });
  });

  it('maps invalid success and declared-error outcomes to invalid-result', async () => {
    toolDefinition('invalid-success-type')
      .body((body) => body.returns(z.string()))
      .implement({ 'invalid-success-type': async () => ok(42 as never) });
    toolDefinition('invalid-unit-success')
      .body((body) => body.returns(z.void()))
      .implement({ 'invalid-unit-success': async () => ok('unexpected' as never) });
    toolDefinition('missing-success-value')
      .body((body) => body.returns(z.string()))
      .implement({
        'missing-success-value': async () => ({ tag: 'ok' }) as never,
      });
    toolDefinition('undeclared-error')
      .body((body) => body.returns(z.void()).error('declared', { kind: 'runtime', exitCode: 1 }))
      .implement({
        'undeclared-error': async () => ({ tag: 'err', name: 'other', hasPayload: false }) as never,
      });
    toolDefinition('missing-error-payload')
      .body((body) =>
        body.returns(z.void()).error('failed', {
          kind: 'runtime',
          exitCode: 1,
          payload: z.object({ reason: z.string() }),
        }),
      )
      .implement({
        'missing-error-payload': async () =>
          ({ tag: 'err', name: 'failed', hasPayload: false }) as never,
      });
    toolDefinition('invalid-error-payload')
      .body((body) =>
        body.returns(z.void()).error('failed', {
          kind: 'runtime',
          exitCode: 1,
          payload: z.object({ reason: z.string() }),
        }),
      )
      .implement({
        'invalid-error-payload': async () => err('failed', { reason: 42 as never }),
      });
    toolDefinition('unexpected-error-payload')
      .body((body) => body.returns(z.void()).error('failed', { kind: 'runtime', exitCode: 1 }))
      .implement({
        'unexpected-error-payload': async () => err('failed', undefined) as never,
      });
    toolDefinition('unknown-outcome')
      .body((body) => body.returns(z.void()))
      .implement({
        'unknown-outcome': async () => ({ tag: 'unknown' }) as never,
      });

    const invoke = async (name: string): Promise<unknown> => {
      const registered = ToolRegistry.get(name);
      const commandNode = registered?.extended.commandByPath([]);
      if (!registered || !commandNode) throw new Error(`${name} tool was not registered`);
      const input = typedSchemaValueToWit(
        registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
      );
      return await tool.invoke(name, [], input, undefined, undefined, undefined);
    };

    await expect(invoke('invalid-success-type')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool result: does not match its declared schema',
    });
    await expect(invoke('invalid-unit-success')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'unit tool handler returned a structured result',
    });
    await expect(invoke('missing-success-value')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool handler success is missing its value',
    });
    await expect(invoke('undeclared-error')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool handler returned undeclared error "other"',
    });
    await expect(invoke('missing-error-payload')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool error "failed" requires a payload',
    });
    await expect(invoke('invalid-error-payload')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool error "failed" payload: does not match its declared schema',
    });
    await expect(invoke('unexpected-error-payload')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool error "failed" does not declare a payload',
    });
    await expect(invoke('unknown-outcome')).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool handler returned unknown outcome tag "unknown"',
    });
  });

  it('rejects non-canonical handler results', async () => {
    toolDefinition('invalid-result')
      .body((body) => body.returns(z.object({ value: z.string() })))
      .implement({
        'invalid-result': async () => ok({ value: 'valid', extra: true } as never),
      });

    const invalid = ToolRegistry.get('invalid-result');
    const invalidCommand = invalid?.extended.commandByPath([]);
    if (!invalid || !invalidCommand) throw new Error('invalid-result tool was not registered');
    const invalidInput = typedSchemaValueToWit(
      invalid.extended.canonicalInputModel(invalidCommand).encodeTyped({}),
    );

    await expect(
      tool.invoke('invalid-result', [], invalidInput, undefined, undefined, undefined),
    ).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool result: is not canonical for its declared schema',
    });
  });

  it('encodes transformed handler outputs without applying the transform again', async () => {
    toolDefinition('transformed-result')
      .body((body) => body.returns(z.string().transform((value) => `${value}!`)))
      .implement({
        'transformed-result': async () => ok('done!'),
      });
    const registered = ToolRegistry.get('transformed-result');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('transformed-result was not registered');
    const input = typedSchemaValueToWit(
      registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
    );

    const result = await tool.invoke(
      'transformed-result',
      [],
      input,
      undefined,
      undefined,
      undefined,
    );

    expect(result.result).toBeDefined();
    const decoded = typedSchemaValueFromWit(result.result!);
    expect(commandNode.body?.result?.codec.fromValue(decoded.value)).toBe('done!');
  });

  it('encodes an owned permission-card returned by a tool handler', async () => {
    const raw = fakeRawCard({ id: 'opaque-permission-card' }) as never;
    toolDefinition('permission-card-result')
      .body((body) => body.returns(s.permissionCard({ polymorphic: false })))
      .implement({
        'permission-card-result': async () => ok(permissionCardFromRaw(raw)),
      });
    const registered = ToolRegistry.get('permission-card-result');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('permission-card-result was not registered');
    const input = typedSchemaValueToWit(
      registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
    );

    const result = await tool.invoke(
      'permission-card-result',
      [],
      input,
      undefined,
      undefined,
      undefined,
    );

    expect(result.result).toBeDefined();
    const decoded = typedSchemaValueFromWit(result.result!);
    const card = commandNode.body?.result?.codec.fromValue(decoded.value);
    expect(card).toBeInstanceOf(PermissionCard);
    expect(rawOfPermissionCard(card)).toBe(raw);
  });

  it('forwards a wire-lifted permission card through a tool handler without consuming it during validation', async () => {
    const raw = fakeRawCard({ id: 'forwarded-permission-card' }) as never;
    toolDefinition('permission-card-forward')
      .body((body) =>
        body
          .positional('card', s.permissionCard({ polymorphic: false }))
          .returns(z.object({ label: z.string(), card: s.permissionCard({ polymorphic: false }) })),
      )
      .implement({
        'permission-card-forward': async ({ card }) => ok({ label: 'forwarded', card }),
      });
    const registered = ToolRegistry.get('permission-card-forward')!;
    const commandNode = registered.extended.commandByPath([])!;
    const input = typedSchemaValueToWit(
      registered.extended
        .canonicalInputModel(commandNode)
        .encodeTyped({ card: permissionCardFromRaw(raw) }),
    );
    const result = await tool.invoke(
      'permission-card-forward',
      [],
      input,
      undefined,
      undefined,
      undefined,
    );
    const output = commandNode.body!.result!.codec.fromValue(
      typedSchemaValueFromWit(result.result!).value,
    ) as { label: string; card: PermissionCard };
    expect(output.label).toBe('forwarded');
    expect(rawOfPermissionCard(output.card)).toBe(raw);
  });

  it('validates native stream input and output without consuming endpoints or pulling producers', async () => {
    let pulls = 0;
    toolDefinition('stream-transform')
      .body((body) => body.positional('input', s.stream(s.u32())).returns(s.stream(s.u32())))
      .implement({
        'stream-transform': async ({ input }) =>
          ok(
            AgentStream.from(
              (async function* () {
                for await (const value of input) yield value * 3 + 1;
              })(),
            ),
          ),
      });
    const registered = ToolRegistry.get('stream-transform')!;
    const commandNode = registered.extended.commandByPath([])!;
    const source = AgentStream.from(
      (async function* () {
        for (const value of [2, 5, 9]) {
          pulls += 1;
          yield value;
        }
      })(),
    );
    const input = await typedSchemaValueToWitAsync(
      registered.extended.canonicalInputModel(commandNode).encodeTyped({ input: source }),
    );
    const result = await tool.invoke(
      'stream-transform',
      [],
      input,
      undefined,
      undefined,
      undefined,
    );
    expect(pulls).toBe(0);
    const output = commandNode.body!.result!.codec.fromValue(
      typedSchemaValueFromWit(result.result!).value,
    ) as AgentStream<number>;
    const values: number[] = [];
    for await (const value of output) values.push(value);
    expect(values).toEqual([7, 16, 28]);
    expect(pulls).toBe(3);
  });

  it('releases a permission card after a non-canonical result so it can be retried', async () => {
    const raw = fakeRawCard({ id: 'retry-permission-card' }) as never;
    const card = permissionCardFromRaw(raw);
    let attempt = 0;
    toolDefinition('permission-card-result-retry')
      .body((body) => body.returns(z.object({ card: s.permissionCard({ polymorphic: false }) })))
      .implement({
        'permission-card-result-retry': async () =>
          ok(attempt++ === 0 ? ({ card, extra: true } as never) : { card }),
      });
    const registered = ToolRegistry.get('permission-card-result-retry');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) {
      throw new Error('permission-card-result-retry was not registered');
    }
    const invoke = () =>
      tool.invoke(
        'permission-card-result-retry',
        [],
        typedSchemaValueToWit(registered.extended.canonicalInputModel(commandNode).encodeTyped({})),
        undefined,
        undefined,
        undefined,
      );

    await expect(invoke()).rejects.toEqual({
      tag: 'invalid-result',
      val: 'tool result: is not canonical for its declared schema',
    });

    const result = await invoke();
    expect(result.result).toBeDefined();
    const decoded = typedSchemaValueFromWit(result.result!);
    const output = commandNode.body?.result?.codec.fromValue(decoded.value) as {
      card: PermissionCard;
    };
    expect(rawOfPermissionCard(output.card)).toBe(raw);
  });

  it.each([
    ['secret', s.secret(z.string())],
    ['quota-token', s.quotaToken()],
  ] as const)('rolls back partial %s result adoption before retry', (_name, schema) => {
    const raw = {} as never;
    const codec = compileSchema(z.array(schema));
    expect(() => encodeToolValue(codec, [raw, raw], 'tool result')).toThrow();
    const result = encodeToolValue(codec, [raw], 'tool result');
    expect(codec.fromValue(typedSchemaValueFromWit(result).value)).toEqual([raw]);
  });

  it.each([
    ['secret', s.secret(z.string())],
    ['quota-token', s.quotaToken()],
  ] as const)('rolls back %s adoption when a later property getter throws', (_name, schema) => {
    const raw = {} as never;
    const codec = compileSchema(z.object({ capability: schema, later: z.string() }));
    expect(() =>
      codec.toValue({
        capability: raw,
        get later() {
          throw new Error('getter failed');
        },
      }),
    ).toThrow('getter failed');
    const result = encodeToolValue(codec, { capability: raw, later: 'ok' }, 'tool result');
    expect(codec.fromValue(typedSchemaValueFromWit(result).value)).toEqual({
      capability: raw,
      later: 'ok',
    });
  });

  it.each(cardKinds)(
    'rejects an aliased $kind permission card in a result and keeps it usable for a retry',
    ({ schema, card: cardFromRaw }) => {
      const raw = fakeRawCard() as never;
      const card = cardFromRaw(raw);
      const codec = compileSchema(z.array(schema()));
      expect(() => encodeToolValue(codec, [card, card], 'tool result')).toThrow();
      expect(card.isMoved()).toBe(false);
      const result = encodeToolValue(codec, [card], 'tool result');
      const [decoded] = codec.fromValue(typedSchemaValueFromWit(result).value) as PermissionCard[];
      expect(decoded).toBeInstanceOf(card.constructor);
      expect(rawOfPermissionCard(decoded)).toBe(raw);
    },
  );

  it.each(cardKinds)(
    'keeps a $kind permission card usable when a later property getter throws',
    ({ schema, card: cardFromRaw }) => {
      const raw = fakeRawCard() as never;
      const card = cardFromRaw(raw);
      const codec = compileSchema(z.object({ capability: schema(), later: z.string() }));
      expect(() =>
        codec.toValue({
          capability: card,
          get later() {
            throw new Error('getter failed');
          },
        }),
      ).toThrow('getter failed');
      const result = encodeToolValue(codec, { capability: card, later: 'ok' }, 'tool result');
      const decoded = codec.fromValue(typedSchemaValueFromWit(result).value) as {
        capability: PermissionCard;
        later: string;
      };
      expect(decoded.capability).toBeInstanceOf(card.constructor);
      expect(rawOfPermissionCard(decoded.capability)).toBe(raw);
      expect(decoded.later).toBe('ok');
    },
  );

  it('moves a lifted card whose resource is disposed after a failed decode', async () => {
    const dispose = vi.fn();
    const raw = fakeRawCard({ [Symbol.dispose]: dispose });
    const codec = compileSchema(s.permissionCard({ polymorphic: false }));
    const wire = typedSchemaValueToWit({
      graph: codec.graph,
      value: codec.toValue(permissionCardFromRaw(raw)),
    });
    let lifted: PermissionCard | undefined;
    expect(() =>
      withWireValueOwnership(wire, (lift) => {
        lifted = codec.fromValue(lift().value) as PermissionCard;
        throw new Error('later validation failed');
      }),
    ).toThrow('later validation failed');
    expect(dispose).toHaveBeenCalledOnce();
    expect(lifted?.isMoved()).toBe(true);
    await expect(lifted!.inspect()).rejects.toThrow(/already been moved/);
  });

  it('delivers an owned permission-card input to a tool handler', async () => {
    const raw = fakeRawCard({ id: 'opaque-permission-card-input' }) as never;
    const handler = vi.fn(async ({ card }: { card: PermissionCard }) => {
      expect(rawOfPermissionCard(card)).toBe(raw);
      return ok(undefined);
    });
    toolDefinition('permission-card-input')
      .body((body) =>
        body.positional('card', s.permissionCard({ polymorphic: false })).returns(z.void()),
      )
      .implement({ 'permission-card-input': handler });
    const registered = ToolRegistry.get('permission-card-input');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('permission-card-input was not registered');
    const input = typedSchemaValueToWit(
      registered.extended
        .canonicalInputModel(commandNode)
        .encodeTyped({ card: permissionCardFromRaw(raw) }),
    );

    await expect(
      tool.invoke('permission-card-input', [], input, undefined, undefined, undefined),
    ).resolves.toMatchObject({ result: undefined });
    expect(handler).toHaveBeenCalledOnce();
  });

  it('still rejects non-canonical values nested beside a permission card', async () => {
    const raw = fakeRawCard({ id: 'opaque-permission-card-with-literal' }) as never;
    const handler = vi.fn(async () => ok(undefined));
    toolDefinition('permission-card-canonicality')
      .body((body) =>
        body
          .positional(
            'payload',
            z.object({
              card: s.permissionCard({ polymorphic: false }),
              mode: z.literal('right'),
            }),
          )
          .returns(z.void()),
      )
      .implement({ 'permission-card-canonicality': handler });
    const registered = ToolRegistry.get('permission-card-canonicality');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) {
      throw new Error('permission-card-canonicality was not registered');
    }
    const encoded = registered.extended
      .canonicalInputModel(commandNode)
      .encodeTyped({ payload: { card: permissionCardFromRaw(raw), mode: 'right' } });
    if (encoded.value.tag !== 'record') throw new Error('expected canonical input record');
    const carrier = encoded.value.fields[0];
    const payload = carrier.tag === 'option' ? carrier.value : carrier;
    if (payload?.tag !== 'record') throw new Error('expected permission-card payload record');
    payload.fields[1] = v.string('wrong');

    await expect(
      tool.invoke(
        'permission-card-canonicality',
        [],
        typedSchemaValueToWit(encoded),
        undefined,
        undefined,
        undefined,
      ),
    ).rejects.toMatchObject({ tag: 'invalid-input' });
    expect(handler).not.toHaveBeenCalled();
  });

  describe('Preview 3 tool streams', () => {
    const stdoutWriter = () => ({
      write: vi.fn().mockResolvedValue(undefined),
      finish: vi.fn().mockResolvedValue(undefined),
      fail: vi.fn().mockResolvedValue(undefined),
    });
    const invocationInput = (name: string) => {
      const registered = ToolRegistry.get(name);
      const commandNode = registered?.extended.commandByPath([]);
      if (!registered || !commandNode) throw new Error(`${name} tool was not registered`);
      return typedSchemaValueToWit(
        registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
      );
    };

    it.each(['reason', 'abort-error', 'ignore', 'unrelated', 'no-request'] as const)(
      'classifies cooperative tool cancellation: %s',
      async (mode) => {
        const host = await import('golem:agent/invocation-context@2.0.0');
        if (mode !== 'no-request') {
          const delivered = Promise.resolve();
          vi.mocked(host.cancelRequested).mockReturnValueOnce(
            Object.assign(delivered, { weak: () => delivered }),
          );
        }
        toolDefinition('cooperative-cancel')
          .body((body) => body.returns(z.void()))
          .implement({
            'cooperative-cancel': async (_, context) => {
              await Promise.resolve();
              if (mode === 'reason') context.signal.throwIfAborted();
              if (mode === 'abort-error' || mode === 'no-request') {
                const error = new Error('aborted operation');
                error.name = 'AbortError';
                throw error;
              }
              if (mode === 'unrelated') throw new Error('unrelated failure');
              return ok(undefined);
            },
          });
        const result = tool.invoke(
          'cooperative-cancel',
          [],
          invocationInput('cooperative-cancel'),
          undefined,
          undefined,
          undefined,
        );
        if (mode === 'ignore') await expect(result).resolves.toEqual({ result: undefined });
        else if (mode === 'reason' || mode === 'abort-error') {
          await expect(result).rejects.toEqual({ tag: 'cancelled' });
        } else
          await expect(result).rejects.toThrow(
            mode === 'no-request' ? 'aborted operation' : 'unrelated failure',
          );
      },
    );

    it('rejects missing required stdin', async () => {
      toolDefinition('required-stdin')
        .body((body) => body.stdin({ required: true }).returns(z.void()))
        .implement({ 'required-stdin': async () => ok(undefined) });

      await expect(
        tool.invoke(
          'required-stdin',
          [],
          invocationInput('required-stdin'),
          undefined,
          undefined,
          undefined,
        ),
      ).rejects.toEqual({
        tag: 'invalid-input',
        val: 'tool invocation did not contain declared stdin stream',
      });
    });

    it('makes byte input readable by the handler and closes its iterator', async () => {
      const iteratorReturn = vi.fn().mockResolvedValue({ done: true, value: undefined });
      const stdin = {
        [Symbol.asyncIterator]() {
          const chunks = [Uint8Array.of(104), Uint8Array.of(105)];
          return {
            next: vi.fn(async () =>
              chunks.length
                ? { done: false as const, value: { tag: 'ok' as const, val: chunks.shift()! } }
                : { done: true as const, value: undefined },
            ),
            return: iteratorReturn,
          };
        },
      };
      let received: number[] = [];
      toolDefinition('read-stdin')
        .body((body) => body.stdin({ required: true }).returns(z.void()))
        .implement({
          'read-stdin': async (_, context) => {
            const reader = context.stdin.getReader();
            while (true) {
              const chunk = await reader.read();
              if (chunk.done) break;
              received.push(...chunk.value);
            }
            return ok(undefined);
          },
        });

      await expect(
        tool.invoke('read-stdin', [], invocationInput('read-stdin'), stdin, undefined, undefined),
      ).resolves.toEqual({ result: undefined });
      expect(received).toEqual([104, 105]);
      expect(iteratorReturn).toHaveBeenCalledOnce();
    });

    it.each(streamFailures)('preserves the $tag stdin failure for the handler', async (failure) => {
      async function* failedInput() {
        yield { tag: 'err' as const, val: failure };
      }
      let received: unknown;
      toolDefinition('failed-stdin')
        .body((body) => body.stdin({ required: true }).returns(z.void()))
        .implement({
          'failed-stdin': async (_, context) => {
            try {
              await context.stdin.getReader().read();
            } catch (error) {
              received = error;
            }
            return ok(undefined);
          },
        });

      await expect(
        tool.invoke(
          'failed-stdin',
          [],
          invocationInput('failed-stdin'),
          failedInput(),
          undefined,
          undefined,
        ),
      ).resolves.toEqual({ result: undefined });
      expect(received).toBeInstanceOf(ToolStreamError);
      expect(received).toMatchObject({ failure });
    });

    it('writes non-empty handler stdout chunks and skips empty chunks', async () => {
      toolDefinition('write-stdout')
        .body((body) => body.stdout({ required: true }).returns(z.void()))
        .implement({
          'write-stdout': async (_, context) => {
            const writer = context.stdout.getWriter();
            await writer.write(new Uint8Array([1, 2]));
            await writer.write(new Uint8Array());
            await writer.write(new Uint8Array([3]));
            return ok(undefined);
          },
        });

      const output = stdoutWriter();
      const result = await tool.invoke(
        'write-stdout',
        [],
        invocationInput('write-stdout'),
        undefined,
        output,
        undefined,
      );
      expect(result).toEqual({ result: undefined });
      expect(output.write).toHaveBeenCalledTimes(2);
      expect(output.write).toHaveBeenCalledWith(new Uint8Array([1, 2]));
      expect(output.write).toHaveBeenCalledWith(new Uint8Array([3]));
      expect(output.finish).toHaveBeenCalledOnce();
    });

    it('default-finishes stdout before returning a declared tool error', async () => {
      toolDefinition('stdout-declared-error')
        .body((body) =>
          body
            .stdout({ required: true })
            .returns(z.void())
            .error('declared', { kind: 'runtime', exitCode: 1 }),
        )
        .implement({
          'stdout-declared-error': async (_, context) => {
            await context.stdout.getWriter().write(Uint8Array.of(1, 2, 3));
            return err('declared');
          },
        });

      const output = stdoutWriter();
      await expect(
        tool.invoke(
          'stdout-declared-error',
          [],
          invocationInput('stdout-declared-error'),
          undefined,
          output,
          undefined,
        ),
      ).rejects.toMatchObject({ tag: 'custom-error' });
      expect(output.write).toHaveBeenCalledWith(Uint8Array.of(1, 2, 3));
      expect(output.finish).toHaveBeenCalledOnce();
      expect(output.fail).not.toHaveBeenCalled();
    });

    it.each([
      { name: 'success', outcome: ok(undefined), expected: 'success' },
      { name: 'declared error', outcome: err('declared'), expected: 'custom-error' },
    ])('preserves $name when implicit stdout finish fails', async ({ name, outcome, expected }) => {
      const toolName = `stdout-finish-failure-${name.replace(' ', '-')}`;
      toolDefinition(toolName)
        .body((body) =>
          body
            .stdout({ required: true })
            .returns(z.void())
            .error('declared', { kind: 'runtime', exitCode: 1 }),
        )
        .implement({ [toolName]: async () => outcome });

      const output = stdoutWriter();
      output.finish.mockRejectedValue({ tag: 'concurrent-operation' });
      const invocation = tool.invoke(
        toolName,
        [],
        invocationInput(toolName),
        undefined,
        output,
        undefined,
      );
      if (expected === 'success') {
        await expect(invocation).resolves.toEqual({ result: undefined });
      } else {
        await expect(invocation).rejects.toMatchObject({ tag: expected });
      }
      expect(output.finish).toHaveBeenCalledOnce();
      expect(output.fail).not.toHaveBeenCalled();
    });

    it('closes active stdin when an explicit stdout finish fails', async () => {
      const iteratorReturn = vi.fn().mockResolvedValue({ done: true, value: undefined });
      const stdin = {
        [Symbol.asyncIterator]: () => ({
          next: vi.fn(() => new Promise(() => {})),
          return: iteratorReturn,
        }),
      };
      const finishFailure = { tag: 'concurrent-operation' } as const;
      toolDefinition('finish-failure-active-stdin')
        .body((body) => body.stdin({ required: true }).stdout({ required: true }).returns(z.void()))
        .implement({
          'finish-failure-active-stdin': async (_, context) => {
            void context.stdin.getReader().read();
            await context.stdout.getWriter().close();
            return ok(undefined);
          },
        });

      const output = stdoutWriter();
      output.finish.mockRejectedValue(finishFailure);
      await expect(
        tool.invoke(
          'finish-failure-active-stdin',
          [],
          invocationInput('finish-failure-active-stdin'),
          stdin,
          output,
          undefined,
        ),
      ).rejects.toBe(finishFailure);
      expect(output.finish).toHaveBeenCalledOnce();
      expect(output.fail).not.toHaveBeenCalled();
      expect(iteratorReturn).toHaveBeenCalledOnce();
    });

    it('errors when stdin yields an empty chunk', async () => {
      async function* invalidInput() {
        yield { tag: 'ok' as const, val: new Uint8Array() };
      }
      toolDefinition('invalid-stdin')
        .body((body) => body.stdin({ required: true }).returns(z.void()))
        .implement({
          'invalid-stdin': async (_, context) => {
            await context.stdin.getReader().read();
            return ok(undefined);
          },
        });

      await expect(
        tool.invoke(
          'invalid-stdin',
          [],
          invocationInput('invalid-stdin'),
          invalidInput(),
          undefined,
          undefined,
        ),
      ).rejects.toThrow('tool stdin yielded an empty chunk');
    });

    it('rejects writes through a retained writer after invocation', async () => {
      let writer: WritableStreamDefaultWriter<Uint8Array> | undefined;
      let writerClosed: Promise<void> | undefined;
      toolDefinition('retained-writer')
        .body((body) => body.stdout({ required: true }).returns(z.void()))
        .implement({
          'retained-writer': async (_, context) => {
            writer = context.stdout.getWriter();
            writerClosed = writer.closed;
            void writerClosed.catch(() => {});
            await writer.write(new Uint8Array([1]));
            return ok(undefined);
          },
        });

      const output = stdoutWriter();
      await tool.invoke(
        'retained-writer',
        [],
        invocationInput('retained-writer'),
        undefined,
        output,
        undefined,
      );
      await expect(writerClosed).rejects.toThrow('tool invocation completed');
      await expect(writer!.write(new Uint8Array([2]))).rejects.toThrow('tool invocation completed');
      expect(output.finish).toHaveBeenCalledOnce();
      expect(output.fail).not.toHaveBeenCalled();
    });

    it('preserves an explicitly failed stdout alongside structured success', async () => {
      const reason = new Error('handler aborted stdout');
      toolDefinition('abort-stdout')
        .body((body) => body.stdout({ required: true }).returns(z.void()))
        .implement({
          'abort-stdout': async (_, context) => {
            await context.stdout.getWriter().abort(reason);
            return ok(undefined);
          },
        });

      const output = stdoutWriter();
      await expect(
        tool.invoke(
          'abort-stdout',
          [],
          invocationInput('abort-stdout'),
          undefined,
          output,
          undefined,
        ),
      ).resolves.toEqual({ result: undefined });
      expect(output.fail).toHaveBeenCalledOnce();
      expect(output.fail).toHaveBeenCalledWith({ tag: 'failed', val: reason.message });
      expect(output.finish).not.toHaveBeenCalled();
    });

    it.each(streamFailures)(
      'preserves an explicitly typed $tag stdout failure',
      async (failure) => {
        toolDefinition('typed-abort-stdout')
          .body((body) => body.stdout({ required: true }).returns(z.void()))
          .implement({
            'typed-abort-stdout': async (_, context) => {
              await context.stdout.getWriter().abort(new ToolStreamError(failure));
              return ok(undefined);
            },
          });

        const output = stdoutWriter();
        await expect(
          tool.invoke(
            'typed-abort-stdout',
            [],
            invocationInput('typed-abort-stdout'),
            undefined,
            output,
            undefined,
          ),
        ).resolves.toEqual({ result: undefined });
        expect(output.fail).toHaveBeenCalledOnce();
        expect(output.fail).toHaveBeenCalledWith(failure);
        expect(output.finish).not.toHaveBeenCalled();
      },
    );

    it('closes active stdin after explicitly cancelling stdout', async () => {
      const iteratorReturn = vi.fn().mockResolvedValue({ done: true, value: undefined });
      const stdin = {
        [Symbol.asyncIterator]: () => ({
          next: vi.fn(() => new Promise(() => {})),
          return: iteratorReturn,
        }),
      };
      const failure = { tag: 'cancelled' } as const;
      toolDefinition('cancel-stdout-active-stdin')
        .body((body) => body.stdin({ required: true }).stdout({ required: true }).returns(z.void()))
        .implement({
          'cancel-stdout-active-stdin': async (_, context) => {
            void context.stdin.getReader().read();
            await context.stdout.getWriter().abort(new ToolStreamError(failure));
            return ok(undefined);
          },
        });

      const output = stdoutWriter();
      await expect(
        tool.invoke(
          'cancel-stdout-active-stdin',
          [],
          invocationInput('cancel-stdout-active-stdin'),
          stdin,
          output,
          undefined,
        ),
      ).resolves.toEqual({ result: undefined });
      expect(output.fail).toHaveBeenCalledWith(failure);
      expect(output.finish).not.toHaveBeenCalled();
      expect(iteratorReturn).toHaveBeenCalledOnce();
    });

    it('preserves an explicitly failed stdout alongside a declared tool error', async () => {
      const reason = new Error('handler aborted stdout');
      toolDefinition('abort-stdout-error')
        .body((body) =>
          body
            .stdout({ required: true })
            .returns(z.void())
            .error('declared', { kind: 'runtime', exitCode: 1 }),
        )
        .implement({
          'abort-stdout-error': async (_, context) => {
            await context.stdout.getWriter().abort(reason);
            return err('declared');
          },
        });

      const output = stdoutWriter();
      await expect(
        tool.invoke(
          'abort-stdout-error',
          [],
          invocationInput('abort-stdout-error'),
          undefined,
          output,
          undefined,
        ),
      ).rejects.toMatchObject({ tag: 'custom-error' });
      expect(output.fail).toHaveBeenCalledOnce();
      expect(output.fail).toHaveBeenCalledWith({ tag: 'failed', val: reason.message });
      expect(output.finish).not.toHaveBeenCalled();
    });

    it('closes supplied stdin when the command does not declare it', async () => {
      const iteratorReturn = vi.fn().mockResolvedValue({ done: true, value: undefined });
      const stdin = {
        [Symbol.asyncIterator]: () => ({
          next: vi.fn(),
          return: iteratorReturn,
        }),
      };
      toolDefinition('no-streams')
        .body((body) => body.returns(z.void()))
        .implement({ 'no-streams': async () => ok(undefined) });

      await expect(
        tool.invoke('no-streams', [], invocationInput('no-streams'), stdin, undefined, undefined),
      ).resolves.toEqual({ result: undefined });
      expect(iteratorReturn).toHaveBeenCalledOnce();
    });

    it('validates canonical input before handler and stdout setup', async () => {
      const handler = vi.fn(async () => ok(undefined));
      const OriginalWritableStream = globalThis.WritableStream;
      const writableStreamConstructor = vi.fn(
        (sink: UnderlyingSink<Uint8Array>) => new OriginalWritableStream(sink),
      );
      vi.stubGlobal('WritableStream', writableStreamConstructor);
      try {
        toolDefinition('stdout-validate')
          .body((body) =>
            body.positional('message', z.string()).stdout({ required: true }).returns(z.void()),
          )
          .implement({ 'stdout-validate': handler });
        const registered = ToolRegistry.get('stdout-validate');
        const commandNode = registered?.extended.commandByPath([]);
        if (!registered || !commandNode) throw new Error('stdout-validate tool was not registered');
        const inputModel = registered.extended.canonicalInputModel(commandNode);
        const invalidInput = typedSchemaValueToWit({
          graph: inputModel.codec.graph,
          value: v.record([v.bool(true)]),
        });

        await expect(
          tool.invoke('stdout-validate', [], invalidInput, undefined, undefined, undefined),
        ).rejects.toMatchObject({ tag: 'invalid-input' });
        expect(handler).not.toHaveBeenCalled();
        expect(writableStreamConstructor).not.toHaveBeenCalled();
      } finally {
        vi.unstubAllGlobals();
      }
    });
  });

  it('does not convert undeclared handler exceptions into tool errors', async () => {
    const failure = new Error('handler failed');
    toolDefinition('traps')
      .body((body) => body.returns(z.void()))
      .implement({
        traps: async () => {
          throw failure;
        },
      });
    const registered = ToolRegistry.get('traps');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('traps tool was not registered');
    const input = typedSchemaValueToWit(
      registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
    );

    await expect(tool.invoke('traps', [], input, undefined, undefined, undefined)).rejects.toBe(
      failure,
    );
  });

  it('resolves a missing grafted child before enforcing its required stdin', async () => {
    const remote = toolDefinition('remote').body((body) =>
      body.stdin({ required: true }).returns(z.void()),
    );
    const git = toolDefinition('git').command('remote', remote);
    git.implement({});
    const registered = ToolRegistry.get('git');
    const commandNode = registered?.extended.commandByPath(['remote']);
    if (!registered || !commandNode) throw new Error('git subtree was not registered');
    const input = typedSchemaValueToWit(
      registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
    );

    await expect(
      tool.invoke('git', ['remote'], input, undefined, undefined, undefined),
    ).rejects.toEqual({
      tag: 'invalid-tool-name',
      val: 'remote',
    });
  });

  it('resolves an invalid command path before decoding malformed input', async () => {
    toolDefinition('echo')
      .body((body) => body.returns(z.void()))
      .implement({ echo: async () => ok(undefined) });
    const registered = ToolRegistry.get('echo');
    const commandNode = registered?.extended.commandByPath([]);
    if (!registered || !commandNode) throw new Error('echo tool was not registered');
    const validInput = typedSchemaValueToWit(
      registered.extended.canonicalInputModel(commandNode).encodeTyped({}),
    );
    const malformedInput = {
      ...validInput,
      value: {
        ...validInput.value,
        root: validInput.value.valueNodes.length,
      },
    };

    await expect(
      tool.invoke('echo', ['missing'], malformedInput, undefined, undefined, undefined),
    ).rejects.toEqual({
      tag: 'invalid-command-path',
      val: ['missing'],
    });
  });
});
