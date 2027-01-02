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

// Wasm-RPC clients attached to agent definitions. `def.client.upsert(id)` resolves to a
// typed proxy that calls a remote agent declared with the same definition. The wire encoding
// is built from the LOCAL def's `SchemaCodec`s — the same codecs the exported
// component uses to decode (see runtime.ts `invoke`) — so the two sides are
// symmetric by construction. Reuses the host `WasmRpc` resource (no decorator
// `Type.Type`/metadata).

import { decodeOwnedResult } from './tool';
import { getAgentTypeByAgentId, type Datetime } from 'golem:agent/host@2.0.0';
import type { InvocationMetadata } from './invocationId';
import {
  encodeChild,
  schemaContainsStream,
  v,
  withIsolatedCapabilityAdoptionTransaction,
  schemaValueFromWit,
} from './internal/schema-model';
import type { SchemaValue } from './internal/schema-model';
import { compileConfigTree, ConfigGroupNode, type ConfigObjectShapeOf } from './config';
import { AgentId } from './agentId';
import { compileSchema } from './schema/adapter';
import { SchemaCodec, SchemaValueWriter, SchemaValueReader } from './schema/codec';
import type { SchemaValueTree } from 'golem:core/types@2.0.0';
import type { MarkerKindOf } from './schema/markers';
import type { ScopeCard } from './host/permissions';
import { StandardSchemaV1 } from './schema/standardSchema';
import { nonEnumerableAliases } from './internal/nonEnumerableAliases';
import type {
  FullAgentClientShape,
  MethodOnlyAgentClientDefinition,
  FullAgentClientDefinition,
  ConfigSpec,
  IdRecord,
  MethodsRecord,
} from './defineAgent';
import { MethodSpec } from './method';
import {
  upsertRemoteAgent,
  createRemoteAgent,
  getRemoteAgentById,
  bindSelfRemoteAgent,
  wireRemoteAgent,
  decodeRemoteOutput,
  mapInvocation,
  remoteOutputCodec,
  streamingMethodNotAwaitedError,
  RemoteCallError,
  RemoteOutputError,
  type AgentConfigEntry,
  type Invocation,
  type RemoteAgentHandle,
  type RemoteOutputCodec,
} from './bridge/agent';
export type { AgentConfigEntry } from './bridge/agent';

export {
  isRemoteCallError,
  RemoteCallError,
  RemoteOutputError,
  type RemoteAgentError,
  type RemoteCallErrorCause,
} from './bridge/agent';

type InferRecord<R extends Record<string, StandardSchemaV1>> = {
  [K in keyof R]: StandardSchemaV1.InferOutput<R[K]>;
};

/** The async remote signature for a durable method spec (no-arg when caller input is empty). */
type DurableRemoteMethodFor<M> =
  M extends MethodSpec<infer Input, infer Output, boolean>
    ? keyof Input extends never
      ? {
          (options?: RemoteCallOptions): Promise<Output>;
          /** Starts the invocation without awaiting its result, and resolves to its handle. */
          trigger(): Promise<Invocation<Output>>;
          /** Enqueues the invocation at `at`, and resolves to its handle. */
          schedule(at: Datetime): Promise<Invocation<Output>>;
        }
      : {
          (input: InferRecord<Input>, options?: RemoteCallOptions): Promise<Output>;
          /** Starts the invocation without awaiting its result, and resolves to its handle. */
          trigger(input: InferRecord<Input>): Promise<Invocation<Output>>;
          /** Enqueues the invocation at `at`, and resolves to its handle. */
          schedule(at: Datetime, input: InferRecord<Input>): Promise<Invocation<Output>>;
        }
    : never;

/** Result of an awaited call of an ephemeral agent, including its per-invocation identity. */
export interface EphemeralInvocationResult<T> {
  metadata: InvocationMetadata;
  value: T;
}

/** The async remote signature for an ephemeral method spec. */
type EphemeralRemoteMethodFor<M> =
  M extends MethodSpec<infer Input, infer Output, boolean>
    ? keyof Input extends never
      ? {
          (options?: RemoteCallOptions): Promise<EphemeralInvocationResult<Output>>;
          trigger(): Promise<Invocation<Output>>;
          schedule(at: Datetime): Promise<Invocation<Output>>;
        }
      : {
          (
            input: InferRecord<Input>,
            options?: RemoteCallOptions,
          ): Promise<EphemeralInvocationResult<Output>>;
          trigger(input: InferRecord<Input>): Promise<Invocation<Output>>;
          schedule(at: Datetime, input: InferRecord<Input>): Promise<Invocation<Output>>;
        }
    : never;

/** Options for an awaited remote call. */
export interface RemoteCallOptions {
  /**
   * Stops the call when the signal aborts: the returned promise rejects with the signal's reason.
   * A signal that is already aborted starts no invocation. An abort after the call started drops
   * the call, which withdraws the invocation on a best-effort basis while it has not started,
   * and sends it a cancel request while it runs.
   */
  signal?: AbortSignal;
  /**
   * A scope card for this call. It replaces the client's default scope card;
   * `null` sends no scope card. The call borrows the card: the callee holds its
   * authority until the invocation ends, and the caller keeps the card. A scope
   * card is valid only during the invocation that derived it.
   */
  scopeCard?: ScopeCard | null;
}

/** Options for a remote client. */
export interface RemoteClientOptions {
  /**
   * The default scope card for every awaited call of the client. Each call
   * borrows the card; `trigger` and `schedule` never send a scope card. A scope
   * card is valid only during the invocation that derived it, so a client with
   * a default scope card is too: later awaited calls fail with `denied`.
   */
  scopeCard?: ScopeCard;
}

/** The ID accessor of a durable remote client. */
export interface RemoteAgentIdAccessor {
  /**
   * The ID of the agent the client connects to. On a client of `upsert` it creates the agent
   * when it is missing, without invoking a method. Host failures reject with a
   * {@link RemoteCallError}.
   */
  agentId(): Promise<AgentId>;
}

/**
 * The client property of an agent method. A method named `then` is exposed as `then_`, so that
 * awaiting a client does not call the remote method; its invocations still name `then`.
 */
export type RemoteClientMethodName<K> = K extends 'then' ? 'then_' : K;

/**
 * A typed remote client: one async method per declared method on the def. A durable client also
 * has `agentId()`, so a durable agent type cannot declare a method named `agentId`. Its `actorId()`
 * is the same function, unless the agent type declares a method named `actorId`. A method named
 * `then` is exposed as `then_` (see {@link RemoteClientMethodName}), so an agent type cannot
 * declare both `then` and `then_`.
 */
export type RemoteClient<
  Methods extends MethodsRecord,
  Mode extends 'durable' | 'ephemeral' = 'durable',
> = {
  [K in keyof Methods as RemoteClientMethodName<K>]: Mode extends 'ephemeral'
    ? EphemeralRemoteMethodFor<Methods[K]>
    : DurableRemoteMethodFor<Methods[K]>;
} & (Mode extends 'ephemeral'
  ? unknown
  : RemoteAgentIdAccessor &
      ('actorId' extends keyof Methods ? unknown : { actorId: RemoteAgentIdAccessor['agentId'] }));

type ConfigSecretFields<S> =
  MarkerKindOf<S> extends 'secret'
    ? S
    : ConfigObjectShapeOf<S> extends infer Shape
      ? Shape extends ConfigSpec
        ? { [K in keyof Shape]: ConfigSecretFields<Shape[K]> }[keyof Shape]
        : never
      : never;

type ConfigOverrideField<S> =
  MarkerKindOf<S> extends 'secret'
    ? never
    : [ConfigSecretFields<S>] extends [never]
      ? S extends StandardSchemaV1
        ? StandardSchemaV1.InferOutput<S>
        : never
      : ConfigOverrides<Extract<ConfigObjectShapeOf<S>, ConfigSpec>>;

/** Partial non-secret declarations; each static record value remains complete. */
export type ConfigOverrides<Config extends ConfigSpec> = Config extends ConfigSpec
  ? { readonly [K in keyof Config]?: ConfigOverrideField<Config[K]> }
  : never;

/** Options of `create`. */
export interface RemoteCreateOptions<Config extends ConfigSpec = {}> extends RemoteClientOptions {
  /**
   * Creates the keyed agent of the constructor parameters, and rejects with a `conflict`
   * {@link RemoteCallError} when it already exists. Otherwise the new agent has no key and a
   * new ID.
   */
  readonly keyed?: boolean;
  /** Overrides of the agent type's local configuration values. */
  readonly config?: ConfigOverrides<Config>;
  /** Environment variables added to the ones the manifest defines. */
  readonly env?: Readonly<Record<string, string>>;
}

export interface RemoteClientFactory<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
> {
  /**
   * Bind the current durable incarnation without creating it or waiting for initialization.
   *
   * Use this to schedule work on self from inside the constructor. Normal `upsert` reuses
   * an initialized agent without rerunning its constructor, but waits for an unfinished
   * constructor. Calling `upsert` on self from that constructor would therefore deadlock.
   *
   * Scheduled work runs after construction finishes. This does not make awaited
   * self-calls reentrant or bypass method permissions. A different client type throws
   * an error. Replay preserves the recorded incarnation.
   */
  bindSelf(options?: RemoteClientOptions): Promise<RemoteClient<Methods>>;
  /**
   * Address the keyed agent of these constructor parameters, and create it when it is missing.
   * Host failures throw a {@link RemoteCallError}.
   */
  upsert(id: InferRecord<Id>, options?: RemoteClientOptions): Promise<RemoteClient<Methods>>;
  /**
   * Create an agent, and resolve after its initialization. With `keyed`, it is the keyed agent of
   * these constructor parameters, and an existing one rejects with a `conflict`
   * {@link RemoteCallError}. Without `keyed`, each call creates a new agent with a new ID.
   */
  create(
    id: InferRecord<Id>,
    options?: RemoteCreateOptions<Config>,
  ): Promise<RemoteClient<Methods>>;
  /**
   * Address the existing agent with this ID. Never creates the agent: an unknown ID, or the ID of
   * an agent of another type, throws a `not-found` {@link RemoteCallError}.
   */
  getById(agentId: AgentId, options?: RemoteClientOptions): Promise<RemoteClient<Methods>>;
}

/** Creates logical ephemeral clients whose final identity is allocated per invocation. */
export interface EphemeralRemoteClientFactory<Id extends IdRecord, Methods extends MethodsRecord> {
  /**
   * Create a logical client; each invocation runs on a new one-shot instance whose identity the
   * invocation returns. Host failures throw a {@link RemoteCallError}.
   */
  upsert(
    id: InferRecord<Id>,
    options?: RemoteClientOptions,
  ): Promise<RemoteClient<Methods, 'ephemeral'>>;
}

export type FullAgentClientFactory<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec,
  Mode extends 'durable' | 'ephemeral',
> = Mode extends 'ephemeral'
  ? EphemeralRemoteClientFactory<Id, Methods>
  : RemoteClientFactory<Id, Methods, Config>;

export type FullAgentClientSpec<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
  Mode extends 'durable' | 'ephemeral' = 'durable',
> = {
  readonly name: string;
  readonly id: Id;
  readonly methods: Methods;
  readonly config?: Config;
} & (Mode extends 'ephemeral' ? { readonly mode: 'ephemeral' } : { readonly mode?: 'durable' });

export interface MethodOnlyAgentClientSpec<Methods extends MethodsRecord> {
  readonly methods: Methods;
  readonly name?: never;
  readonly id?: never;
  readonly config?: never;
  readonly mode?: never;
}

/**
 * Build a typed client definition without registering or implementing an agent.
 * Its Standard Schema inputs may come from any schema library supported by the SDK.
 */
export function defineAgentClient<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
>(
  spec: FullAgentClientSpec<Id, Methods, Config, 'ephemeral'>,
): FullAgentClientDefinition<Id, Methods, Config, 'ephemeral'>;
export function defineAgentClient<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
>(
  spec: FullAgentClientSpec<Id, Methods, Config, 'durable'>,
): FullAgentClientDefinition<Id, Methods, Config, 'durable'>;
export function defineAgentClient<Methods extends MethodsRecord>(
  spec: MethodOnlyAgentClientSpec<Methods>,
): MethodOnlyAgentClientDefinition<Methods>;
export function defineAgentClient(spec: {
  readonly name?: string;
  readonly id?: IdRecord;
  readonly methods: MethodsRecord;
  readonly config?: ConfigSpec;
  readonly mode?: 'durable' | 'ephemeral';
}):
  | FullAgentClientDefinition<IdRecord, MethodsRecord, ConfigSpec, 'durable' | 'ephemeral'>
  | MethodOnlyAgentClientDefinition<MethodsRecord> {
  return defineAgentClientImpl(spec);
}

function defineAgentClientImpl(spec: {
  readonly name?: string;
  readonly id?: IdRecord;
  readonly methods: MethodsRecord;
  readonly config?: ConfigSpec;
  readonly mode?: 'durable' | 'ephemeral';
}):
  | FullAgentClientDefinition<IdRecord, MethodsRecord, ConfigSpec, 'durable' | 'ephemeral'>
  | MethodOnlyAgentClientDefinition<MethodsRecord> {
  if (spec.name !== undefined && spec.id !== undefined) {
    const full: FullAgentClientShape<IdRecord, MethodsRecord, ConfigSpec, 'durable' | 'ephemeral'> =
      {
        name: spec.name,
        id: spec.id,
        methods: spec.methods,
        config: spec.config,
        mode: spec.mode ?? 'durable',
      };
    return Object.freeze({ ...full, ...buildAgentClientSurface(full) });
  }
  if (
    spec.name !== undefined ||
    spec.id !== undefined ||
    spec.config !== undefined ||
    spec.mode !== undefined
  ) {
    throw new TypeError(
      'A method-only client may define only methods; name, id, config, and mode require a fully defined client',
    );
  }
  const methodCodecs = compileRemoteMethods(spec.methods);
  const clientNameError = remoteClientNameError(methodCodecs, 'durable');
  return Object.freeze({
    methods: spec.methods,
    getById: async (agentId: AgentId, options?: RemoteClientOptions) => {
      if (clientNameError !== undefined) throw new TypeError(clientNameError);
      const registered = await getAgentTypeByAgentId(AgentId.toWit(agentId));
      if (registered === undefined) {
        throw new RemoteCallError(`Failed to connect to remote agent ${agentId.toString()}`, {
          tag: 'not-found',
          details: `no deployed agent type has the type tag of agent ${agentId.toString()}`,
        });
      }
      if (registered.agentType.mode === 'ephemeral') {
        throw new RemoteCallError(`Failed to connect to remote agent ${agentId.toString()}`, {
          tag: 'not-found',
          details: `agent ${agentId.toString()} has the ephemeral agent type '${registered.agentType.typeName}', which cannot be addressed by ID`,
        });
      }
      return createRemoteClient<MethodsRecord, 'durable'>(
        methodCodecs,
        'durable',
        await getRemoteAgentById(registered.agentType.typeName, agentId),
        options,
      );
    },
  });
}

interface NamedCodec {
  name: string;
  codec: SchemaCodec;
}
interface CompiledRemoteMethod {
  name: string;
  inputCodecs: NamedCodec[];
  output: RemoteOutputCodec;
  streaming: boolean;
}

/** Encode a method/constructor input record (positional, declaration order). */
function encodeRecord(codecs: NamedCodec[], input: Record<string, unknown>) {
  return withIsolatedCapabilityAdoptionTransaction(() =>
    v.record(codecs.map((c) => encodeChild(c.codec, input[c.name]))),
  );
}

/**
 * Encode config overrides (a nested object mirroring the agent's config shape)
 * into the `TypedAgentConfigValue[]` a remote `WasmRpc` accepts. Only `local`
 * (non-secret) leaves present in `overrides` are encoded; overriding a secret
 * leaf over RPC is rejected (secrets are provisioned host-side).
 */
function encodeConfigOverrides(
  tree: ConfigGroupNode,
  overrides: Record<string, unknown>,
): AgentConfigEntry[] {
  const out: AgentConfigEntry[] = [];
  const walk = (group: ConfigGroupNode, value: unknown, prefix: string[]): void => {
    if (value === null || typeof value !== 'object' || Array.isArray(value)) {
      throw new TypeError(`Expected object at config path '${prefix.join('.')}'`);
    }
    const children = new Map(
      group.children.map((node) => [node.kind === 'group' ? node.name : node.decl.name, node]),
    );
    for (const key of Object.keys(value)) {
      if (!children.has(key)) {
        throw new TypeError(`Unknown config path '${[...prefix, key].join('.')}'`);
      }
    }
    for (const [name, node] of children) {
      if (!Object.prototype.hasOwnProperty.call(value, name)) continue;
      const child = (value as Record<string, unknown>)[name];
      if (node.kind === 'group') {
        walk(node, child, [...prefix, name]);
      } else {
        const decl = node.decl;
        if (decl.source === 'secret') {
          throw new Error(
            `Cannot override secret config field '${decl.path.join('.')}' over RPC; secrets are provisioned host-side.`,
          );
        }
        out.push({
          path: [...decl.path],
          value: { graph: decl.graph, value: decl.codec.toValue(child) },
        });
      }
    }
  };
  walk(tree, overrides, []);
  return out;
}

function compileRemoteMethods(methods: MethodsRecord): CompiledRemoteMethod[] {
  return Object.entries(methods).map(([name, spec]) => {
    const inputCodecs: NamedCodec[] = Object.keys(spec.input).map((key) => ({
      name: key,
      codec: compileSchema(spec.input[key]),
    }));
    const output = remoteOutputCodec(compileSchema(spec.returns));
    return {
      name,
      inputCodecs,
      output,
      streaming:
        inputCodecs.some((entry) => schemaContainsStream(entry.codec.graph)) ||
        (output.tag === 'single' && schemaContainsStream(output.codec.graph)),
    };
  });
}

function createRemoteClient<Methods extends MethodsRecord, Mode extends 'durable' | 'ephemeral'>(
  methodCodecs: CompiledRemoteMethod[],
  mode: Mode,
  remote: RemoteAgentHandle,
  clientOptions: RemoteClientOptions = {},
): RemoteClient<Methods, Mode> {
  const wire = wireRemoteAgent(remote);
  const defaultScopeCard = clientOptions.scopeCard;
  const decodeOutput = (method: CompiledRemoteMethod, value: unknown): unknown =>
    decodeRemoteOutput(
      `Remote agent ${remote.target}.${method.name}`,
      method.output,
      value as SchemaValue | undefined,
    );

  const client: Record<string, unknown> = {};
  for (const method of methodCodecs) {
    const direct =
      wire &&
      method.inputCodecs.every((entry) => entry.codec.invocationDirect) &&
      method.output.tag === 'single' &&
      method.output.codec.invocationDirect;
    const encodeWire = (input: Record<string, unknown>) => {
      const writer = new SchemaValueWriter();
      const fields = method.inputCodecs.map(
        (entry) => entry.codec.invocationDirect!.write(input[entry.name], writer)!,
      );
      const root = writer.add({ tag: 'record-value', val: fields });
      return { valueNodes: writer.valueNodes, root };
    };
    const decodeWire = (value: SchemaValueTree | undefined) => {
      if (method.output.tag === 'unit' || value === undefined) return decodeOutput(method, value);
      const codec = method.output.codec;
      if (
        value.valueNodes[value.root]?.tag !== `${codec.graph.root.body.tag}-value` ||
        value.valueNodes.some(
          (node) =>
            node?.tag === 'secret-value' ||
            node?.tag === 'quota-token-handle' ||
            node?.tag === 'permission-card-handle' ||
            node?.tag === 'stream-value',
        )
      )
        return decodeOutput(method, schemaValueFromWit(value));
      try {
        return codec.invocationDirect!.read(
          new SchemaValueReader(value.valueNodes, true),
          value.root,
        );
      } catch (error) {
        throw new RemoteOutputError(
          `Remote agent ${remote.target}.${method.name} returned an invalid output: ${error instanceof Error ? error.message : String(error)}`,
          { cause: error },
        );
      }
    };
    const invoke = async (input: Record<string, unknown> = {}, options?: RemoteCallOptions) => {
      const signal = options?.signal;
      const scopeCard =
        options?.scopeCard === null ? undefined : (options?.scopeCard ?? defaultScopeCard);
      if (direct) {
        const invocation = await wire!.invokeAndAwaitWithMetadata(
          method.name,
          encodeWire(input),
          signal,
          scopeCard,
        );
        const value = await decodeOwnedResult(invocation.value, decodeWire);
        return mode === 'ephemeral' ? { metadata: invocation.metadata, value } : value;
      }
      const invocation = await remote.invokeAndAwaitWithMetadata(
        method.name,
        encodeRecord(method.inputCodecs, input),
        signal,
        scopeCard,
      );
      const value = await decodeOwnedResult(invocation.value, (value) =>
        decodeOutput(method, value),
      );
      return mode === 'ephemeral' ? { metadata: invocation.metadata, value } : value;
    };
    const methodFn =
      method.inputCodecs.length === 0
        ? (options?: RemoteCallOptions) => invoke({}, options)
        : (input: Record<string, unknown>, options?: RemoteCallOptions) => invoke(input, options);
    const rejectStreaming = () => {
      if (method.streaming) {
        throw streamingMethodNotAwaitedError(`Remote agent ${remote.target}.${method.name}`);
      }
    };
    client[method.name === 'then' ? 'then_' : method.name] = Object.assign(methodFn, {
      trigger: async (input: Record<string, unknown> = {}) => {
        rejectStreaming();
        return direct
          ? mapInvocation(await wire!.trigger(method.name, encodeWire(input)), decodeWire)
          : mapInvocation(
              await remote.trigger(method.name, encodeRecord(method.inputCodecs, input)),
              (value) => decodeOutput(method, value),
            );
      },
      schedule: async (at: Datetime, input: Record<string, unknown> = {}) => {
        rejectStreaming();
        return direct
          ? mapInvocation(await wire!.schedule(at, method.name, encodeWire(input)), decodeWire)
          : mapInvocation(
              await remote.schedule(at, method.name, encodeRecord(method.inputCodecs, input)),
              (value) => decodeOutput(method, value),
            );
      },
    });
  }
  if (mode !== 'ephemeral') {
    client.agentId = () => remote.agentId();
    if (!Object.prototype.hasOwnProperty.call(client, 'actorId')) {
      client.actorId = client.agentId;
      nonEnumerableAliases(client, 'actorId');
    }
  }
  return client as RemoteClient<Methods, Mode>;
}

/**
 * The reason why the method names of an agent type cannot form a remote client, or `undefined`.
 * The client factories check it before they create, look up or bind an agent.
 */
function remoteClientNameError(
  methodCodecs: CompiledRemoteMethod[],
  mode: 'durable' | 'ephemeral',
): string | undefined {
  const names = new Set(methodCodecs.map((method) => method.name));
  if (names.has('then') && names.has('then_')) {
    return "A remote client cannot have methods named both 'then' and 'then_'; the client exposes 'then' as 'then_'";
  }
  if (mode !== 'ephemeral' && names.has('agentId')) {
    return "A durable agent client cannot have a method named 'agentId'; the client's agentId() returns the agent ID";
  }
  return undefined;
}

/** @internal Build the typed-client surface attached to a definition. */
export function buildAgentClientSurface<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec,
  Mode extends 'durable' | 'ephemeral',
>(
  def: FullAgentClientShape<Id, Methods, Config, Mode> & {
    readonly name: string;
    readonly id: Id;
  },
): {
  client: FullAgentClientFactory<Id, Methods, Config, Mode>;
} {
  // Compile the def's id + method codecs once (cached in this closure).
  const idCodecs: NamedCodec[] = Object.keys(def.id).map((k) => ({
    name: k,
    codec: compileSchema((def.id as Id)[k]),
  }));
  const methodCodecs = compileRemoteMethods(def.methods);
  const clientNameError = remoteClientNameError(methodCodecs, def.mode);
  const checkClientNames = () => {
    if (clientNameError !== undefined) throw new TypeError(clientNameError);
  };

  const configTree = compileConfigTree(def.config);

  const encodeId = (id: InferRecord<Id>) => encodeRecord(idCodecs, id as Record<string, unknown>);

  const upsert = async (id: InferRecord<Id>, options?: RemoteClientOptions) => {
    checkClientNames();
    return createRemoteClient<Methods, Mode>(
      methodCodecs,
      def.mode,
      await upsertRemoteAgent(def.name, encodeId(id)),
      options,
    );
  };

  let client;
  if (def.mode === 'ephemeral') {
    client = { upsert } as EphemeralRemoteClientFactory<Id, Methods>;
  } else {
    const durableClient = (remote: RemoteAgentHandle, options?: RemoteClientOptions) =>
      createRemoteClient<Methods, 'durable'>(methodCodecs, 'durable', remote, options);
    client = {
      bindSelf: async (options) => {
        checkClientNames();
        return durableClient(await bindSelfRemoteAgent(def.name), options);
      },
      upsert: (id, options) => upsert(id, options) as Promise<RemoteClient<Methods>>,
      create: async (id, options = {}) => {
        checkClientNames();
        const config = options.config
          ? encodeConfigOverrides(configTree, options.config as Record<string, unknown>)
          : [];
        const remote = await createRemoteAgent(def.name, encodeId(id), {
          keyed: options.keyed ?? false,
          config,
          env: Object.entries(options.env ?? {}),
        });
        return durableClient(remote, options);
      },
      getById: async (agentId, options) => {
        checkClientNames();
        return durableClient(await getRemoteAgentById(def.name, agentId), options);
      },
    } as RemoteClientFactory<Id, Methods, Config>;
  }

  return { client: client as FullAgentClientFactory<Id, Methods, Config, Mode> };
}
