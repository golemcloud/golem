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

import { nonEnumerableAliases } from './internal/nonEnumerableAliases';
// Wasm-RPC clients attached to agent definitions. `def.client.get(id)` returns a
// typed proxy that calls a remote agent declared with the same definition. The wire encoding
// is built from the LOCAL def's `SchemaCodec`s — the same codecs the exported
// component uses to decode (see runtime.ts `invoke`) — so the two sides are
// symmetric by construction. Reuses the host `WasmRpc` resource (no decorator
// `Type.Type`/metadata).

import type {
  Datetime,
  CancellationToken,
  InvocationMetadata,
  CancelableScheduledInvocationReceipt,
} from 'golem:agent/host@2.0.0';
import {
  encodeChild,
  v,
  withIsolatedCapabilityAdoptionTransaction,
  schemaValueFromWit,
} from './internal/schema-model';
import type { SchemaGraph, SchemaType, SchemaValue } from './internal/schema-model';
import { compileConfig, ConfigDeclaration } from './config';
import { Uuid } from './uuid';
import { ParsedAgentId, bindAgentClient } from './agentId';
import { compileSchema } from './schema/adapter';
import { SchemaCodec, SchemaValueWriter, SchemaValueReader } from './schema/codec';
import type { SchemaValueTree } from 'golem:core/types@2.0.0';
import { SchemaRef } from './schema/ref';
import type { MarkerKindOf } from './schema/markers';
import type { ScopeCard } from './host/permissions';
import { StandardSchemaV1 } from './schema/standardSchema';
import type {
  FullAgentClientShape,
  MethodOnlyAgentClientDefinition,
  FullAgentClientDefinition,
  FullAgentClientDefinitionView,
  CallerInput,
  ConfigSpec,
  IdRecord,
  MethodsRecord,
} from './defineAgent';
import { MethodSpec } from './method';
import {
  resolveRemoteAgent,
  resolveRemoteAgentFallibly,
  wireRemoteAgent,
  RemoteOutputError,
  type AgentConfigEntry,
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
    ? keyof CallerInput<Input> extends never
      ? {
          (options?: RemoteCallOptions): Promise<Output>;
          /** Fire-and-forget; no result is awaited. */
          trigger(): void;
          /** Enqueue at `at`, returning a token to cancel it before it runs. */
          schedule(at: Datetime): CancellationToken;
        }
      : {
          (input: InferRecord<CallerInput<Input>>, options?: RemoteCallOptions): Promise<Output>;
          trigger(input: InferRecord<CallerInput<Input>>): void;
          /** Enqueue at `at`, returning a token to cancel it before it runs. */
          schedule(at: Datetime, input: InferRecord<CallerInput<Input>>): CancellationToken;
        }
    : never;

/** Result of invoking an ephemeral agent, including its per-invocation identity. */
export interface EphemeralInvocationResult<T> {
  metadata: InvocationMetadata;
  value: T;
}

/** The async remote signature for an ephemeral method spec. */
type EphemeralRemoteMethodFor<M> =
  M extends MethodSpec<infer Input, infer Output, boolean>
    ? keyof CallerInput<Input> extends never
      ? {
          (options?: RemoteCallOptions): Promise<EphemeralInvocationResult<Output>>;
          trigger(): InvocationMetadata;
          schedule(at: Datetime): CancelableScheduledInvocationReceipt;
        }
      : {
          (
            input: InferRecord<CallerInput<Input>>,
            options?: RemoteCallOptions,
          ): Promise<EphemeralInvocationResult<Output>>;
          trigger(input: InferRecord<CallerInput<Input>>): InvocationMetadata;
          schedule(
            at: Datetime,
            input: InferRecord<CallerInput<Input>>,
          ): CancelableScheduledInvocationReceipt;
        }
    : never;

/** Options for an awaited remote call. */
export interface RemoteCallOptions {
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

/** A typed remote client: one async method per declared method on the def. */
export type RemoteClient<
  Methods extends MethodsRecord,
  Mode extends 'durable' | 'ephemeral' = 'durable',
> = {
  [K in keyof Methods]: Mode extends 'ephemeral'
    ? EphemeralRemoteMethodFor<Methods[K]>
    : DurableRemoteMethodFor<Methods[K]>;
};

/** A newly generated phantom client together with its reusable phantom id. */
export interface PhantomClientDetails<Methods extends MethodsRecord> {
  readonly client: RemoteClient<Methods>;
  readonly agentId: ParsedAgentId;
  readonly phantomId: Uuid;
}

/** SDK-produced phantom allocation with forwarding actor aliases. */
export interface PhantomClientDetailsView<
  Methods extends MethodsRecord,
> extends PhantomClientDetails<Methods> {
  readonly actorId: ParsedAgentId;
}

/** Address existing agents or create a fresh phantom agent client. */
type ConfigObjectShapeOf<S> = S extends { readonly shape: infer Shape }
  ? Shape
  : S extends { readonly entries: infer Shape }
    ? Shape
    : S extends { readonly fields: infer Shape }
      ? Shape
      : never;

type ConfigOverrideField<S> =
  MarkerKindOf<S> extends 'secret'
    ? never
    : [ConfigObjectShapeOf<S>] extends [never]
      ? S extends StandardSchemaV1
        ? StandardSchemaV1.InferOutput<S>
        : never
      : ConfigOverrides<Extract<ConfigObjectShapeOf<S>, ConfigSpec>>;

/** Typed, partial non-secret values used when an RPC caller creates a worker. Existing workers retain their initial configuration. */
export type ConfigOverrides<Config extends ConfigSpec> = {
  readonly [K in keyof Config]?: ConfigOverrideField<Config[K]>;
};

export interface RemoteClientFactory<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
> {
  /** Address the durable agent with this constructor identity. */
  get(
    id: InferRecord<CallerInput<Id>>,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): RemoteClient<Methods>;
  /** Address a known phantom instance. */
  getPhantom(
    id: InferRecord<CallerInput<Id>>,
    phantomId: Uuid,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): RemoteClient<Methods>;
  /** Create a client with a newly generated phantom id. */
  newPhantom(
    id: InferRecord<CallerInput<Id>>,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): PhantomClientDetails<Methods>;
}

/** SDK-produced durable factory whose phantom allocations include actor aliases. */
export interface RemoteClientFactoryView<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
> extends RemoteClientFactory<Id, Methods, Config> {
  newPhantom(
    id: InferRecord<CallerInput<Id>>,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): PhantomClientDetailsView<Methods>;
}

/** Creates logical ephemeral clients whose final identity is allocated per invocation. */
export interface EphemeralRemoteClientFactory<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
> {
  /** Address a known ephemeral phantom instance. */
  getPhantom(
    id: InferRecord<CallerInput<Id>>,
    phantomId: Uuid,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): RemoteClient<Methods, 'ephemeral'>;
  /** Create a logical client whose final identity is returned by each invocation. */
  newPhantom(
    id: InferRecord<CallerInput<Id>>,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): RemoteClient<Methods, 'ephemeral'>;
}

export type FullAgentClientFactory<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec,
  Mode extends 'durable' | 'ephemeral',
> = Mode extends 'ephemeral'
  ? EphemeralRemoteClientFactory<Id, Methods, Config>
  : RemoteClientFactory<Id, Methods, Config>;

/** SDK-produced lifecycle factory with enriched durable phantom allocations. */
export type FullAgentClientFactoryView<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec,
  Mode extends 'durable' | 'ephemeral',
> = Mode extends 'ephemeral'
  ? EphemeralRemoteClientFactory<Id, Methods, Config>
  : RemoteClientFactoryView<Id, Methods, Config>;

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
): FullAgentClientDefinitionView<Id, Methods, Config, 'ephemeral'>;
export function defineAgentClient<
  Id extends IdRecord,
  Methods extends MethodsRecord,
  Config extends ConfigSpec = {},
>(
  spec: FullAgentClientSpec<Id, Methods, Config, 'durable'>,
): FullAgentClientDefinitionView<Id, Methods, Config, 'durable'>;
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
    const surface = buildAgentClientSurface(full, true);
    return Object.freeze(
      nonEnumerableAliases(
        {
          ...full,
          ...surface,
          get actorId() {
            return surface.agentId;
          },
        },
        'actorId',
      ),
    );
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
  const binding = buildAgentIdBinding(spec, true);
  return Object.freeze({
    methods: spec.methods,
    ...binding,
  });
}

interface NamedCodec {
  name: string;
  codec: SchemaCodec;
}
interface CompiledRemoteMethod {
  name: string;
  inputCodecs: NamedCodec[];
  output: { tag: 'unit' } | { tag: 'single'; codec: SchemaCodec };
}

/** Encode a method/constructor input record (positional, declaration order). */
function encodeRecord(codecs: NamedCodec[], input: Record<string, unknown>) {
  return withIsolatedCapabilityAdoptionTransaction(() =>
    v.record(codecs.map((c) => encodeChild(c.codec, input[c.name]))),
  );
}

function assertValueMatchesType(value: SchemaValue, type: SchemaType, graph: SchemaGraph): void {
  let body = type.body;
  const seenRefs = new Set<string>();
  while (body.tag === 'ref') {
    if (seenRefs.has(body.id)) throw new Error(`Cyclic schema reference ${body.id}`);
    seenRefs.add(body.id);
    const def = graph.defs.get(body.id);
    if (!def) throw new Error(`Missing schema definition ${body.id}`);
    body = def.body.body;
  }

  if (value.tag !== body.tag) {
    throw new Error(`Expected schema value ${body.tag}, got ${value.tag}`);
  }
}

/** Walk a nested object by path; `present` is false if any segment is missing. */
function getAtPath(
  obj: Record<string, unknown>,
  path: string[],
): { present: boolean; value?: unknown } {
  let cur: unknown = obj;
  for (const seg of path) {
    if (cur === null || typeof cur !== 'object') {
      throw new Error(`Expected object while traversing config path ${path.join('.')}`);
    }
    if (!Object.prototype.hasOwnProperty.call(cur, seg)) {
      return { present: false };
    }
    cur = (cur as Record<string, unknown>)[seg];
  }
  return { present: true, value: cur };
}

/**
 * Encode config overrides (a nested object mirroring the agent's config shape)
 * into the `TypedAgentConfigValue[]` a remote `WasmRpc` accepts. Only `local`
 * (non-secret) leaves present in `overrides` are encoded; overriding a secret
 * leaf over RPC is rejected (secrets are provisioned host-side).
 */
function encodeConfigOverrides(
  declarations: ConfigDeclaration[],
  overrides: Record<string, unknown>,
): AgentConfigEntry[] {
  const paths = declarations.map((decl) => decl.path);
  const checkPaths = (value: unknown, prefix: string[]): void => {
    if (value === null || typeof value !== 'object' || Array.isArray(value)) {
      throw new TypeError(`Expected object at config path '${prefix.join('.')}'`);
    }
    for (const [key, child] of Object.entries(value)) {
      const path = [...prefix, key];
      if (
        paths.some(
          (declared) =>
            declared.length === path.length && declared.every((part, i) => part === path[i]),
        )
      ) {
        continue;
      }
      if (
        !paths.some(
          (declared) =>
            declared.length > path.length && path.every((part, i) => declared[i] === part),
        )
      ) {
        throw new TypeError(`Unknown config path '${path.join('.')}'`);
      }
      checkPaths(child, path);
    }
  };
  checkPaths(overrides, []);
  const out: AgentConfigEntry[] = [];
  for (const decl of declarations) {
    const found = getAtPath(overrides, decl.path);
    if (!found.present) continue;
    if (decl.source === 'secret') {
      throw new Error(
        `Cannot override secret config field '${decl.path.join('.')}' over RPC; secrets are provisioned host-side.`,
      );
    }
    out.push({
      path: [...decl.path],
      value: { graph: decl.graph, value: decl.codec.toValue(found.value) },
    });
  }
  return out;
}

function compileRemoteMethods(methods: MethodsRecord): CompiledRemoteMethod[] {
  return Object.entries(methods).map(([name, spec]) => {
    const inputCodecs: NamedCodec[] = Object.keys(spec.input)
      .map((key) => ({ name: key, codec: compileSchema(spec.input[key]) }))
      .filter((entry) => entry.codec.autoInjected !== 'principal');
    const returnCodec = compileSchema(spec.returns);
    return {
      name,
      inputCodecs,
      output: returnCodec.isUnit
        ? ({ tag: 'unit' } as const)
        : ({ tag: 'single', codec: returnCodec } as const),
    };
  });
}

function createRemoteClient<Methods extends MethodsRecord, Mode extends 'durable' | 'ephemeral'>(
  methodCodecs: CompiledRemoteMethod[],
  mode: Mode,
  remote: ReturnType<typeof resolveRemoteAgentFallibly>,
  clientOptions: RemoteClientOptions = {},
): RemoteClient<Methods, Mode> {
  const wire = wireRemoteAgent(remote);
  const defaultScopeCard = clientOptions.scopeCard;
  const decodeOutput = (method: CompiledRemoteMethod, value: unknown): unknown => {
    if (method.output.tag === 'unit') {
      if (value !== undefined) {
        throw new RemoteOutputError(
          `Remote agent ${remote.agentId}.${method.name} returned a value for a unit output`,
        );
      }
      return undefined;
    }
    if (value === undefined) {
      throw new RemoteOutputError(
        `Remote agent ${remote.agentId}.${method.name} returned no value for a non-unit output`,
      );
    }
    try {
      const decoded = value as SchemaValue;
      assertValueMatchesType(decoded, method.output.codec.graph.root, method.output.codec.graph);
      return method.output.codec.fromValue(decoded);
    } catch (error) {
      throw new RemoteOutputError(
        `Remote agent ${remote.agentId}.${method.name} returned an invalid output: ${error instanceof Error ? error.message : String(error)}`,
        { cause: error },
      );
    }
  };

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
          `Remote agent ${remote.agentId}.${method.name} returned an invalid output: ${error instanceof Error ? error.message : String(error)}`,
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
        const value = decodeWire(invocation.value);
        return mode === 'ephemeral' ? { metadata: invocation.metadata, value } : value;
      }
      const invocation = await remote.invokeAndAwaitWithMetadata(
        method.name,
        encodeRecord(method.inputCodecs, input),
        signal,
        scopeCard,
      );
      const value = decodeOutput(method, invocation.value);
      return mode === 'ephemeral' ? { metadata: invocation.metadata, value } : value;
    };
    const methodFn =
      method.inputCodecs.length === 0
        ? (options?: RemoteCallOptions) => invoke({}, options)
        : (input: Record<string, unknown>, options?: RemoteCallOptions) => invoke(input, options);
    client[method.name] = Object.assign(methodFn, {
      trigger: (input: Record<string, unknown> = {}) => {
        const metadata = direct
          ? wire!.invokeWithMetadata(method.name, encodeWire(input))
          : remote.invokeWithMetadata(method.name, encodeRecord(method.inputCodecs, input));
        return mode === 'ephemeral' ? metadata : undefined;
      },
      schedule: (at: Datetime, input: Record<string, unknown> = {}) => {
        const receipt = direct
          ? wire!.scheduleCancelableWithMetadata(at, method.name, encodeWire(input))
          : remote.scheduleCancelableWithMetadata(
              at,
              method.name,
              encodeRecord(method.inputCodecs, input),
            );
        return mode === 'ephemeral' ? receipt : receipt.cancellationToken;
      },
    });
  }
  return client as RemoteClient<Methods, Mode>;
}

function buildAgentIdBinding<Methods extends MethodsRecord>(
  def: { readonly methods: Methods },
  fallible: boolean,
): {
  [bindAgentClient](
    agentId: ParsedAgentId,
    config?: readonly AgentConfigEntry[],
    options?: RemoteClientOptions,
  ): RemoteClient<Methods>;
} {
  const methodCodecs = compileRemoteMethods(def.methods);
  return {
    [bindAgentClient](agentId, config, options) {
      return bindExistingAgent(
        undefined,
        undefined,
        methodCodecs,
        fallible,
        agentId,
        'durable',
        config ?? [],
        options,
      );
    },
  };
}

function bindExistingAgent<Methods extends MethodsRecord, Mode extends 'durable' | 'ephemeral'>(
  declaredName: string | undefined,
  idCodecs: NamedCodec[] | undefined,
  methodCodecs: CompiledRemoteMethod[],
  fallible: boolean,
  agentId: ParsedAgentId,
  mode: Mode,
  config: readonly AgentConfigEntry[],
  options?: RemoteClientOptions,
): RemoteClient<Methods, Mode> {
  const parts = agentId.parts();
  if (declaredName !== undefined && declaredName !== parts.typeName) {
    throw new TypeError(
      `Full agent client '${declaredName}' cannot bind agent type '${parts.typeName}'`,
    );
  }
  if (mode === 'ephemeral') {
    throw new TypeError(
      `Cannot bind existing ParsedAgentId '${agentId.value}' to ephemeral agent type '${parts.typeName}'; use its client.newPhantom(...) factory`,
    );
  }
  if (idCodecs !== undefined) {
    const constructorValue = parts.constructorValue;
    if (
      constructorValue.tag !== 'record' ||
      constructorValue.fields.length !== idCodecs.length ||
      !idCodecs.every((entry, index) => {
        if (constructorValue.tag !== 'record') return false;
        const field = constructorValue.fields[index];
        return (
          field !== undefined &&
          SchemaRef.fromImmutableGraph(entry.codec.graph, entry.codec.graph.root).validateValue(
            field,
          ).success
        );
      })
    ) {
      throw new TypeError(
        `Full agent client '${declaredName}' cannot bind ParsedAgentId '${agentId.value}': constructor value does not conform to the client ID schema`,
      );
    }
  }
  const remote = (fallible ? resolveRemoteAgentFallibly : resolveRemoteAgent)(
    parts.typeName,
    parts.constructorValue,
    parts.phantomId,
    config,
    mode,
  );
  return createRemoteClient<Methods, Mode>(methodCodecs, mode, remote, options);
}

/** @internal Build the identity and typed-client surface attached to a definition. */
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
  fallible: boolean,
): {
  client: Mode extends 'ephemeral'
    ? EphemeralRemoteClientFactory<Id, Methods, Config>
    : RemoteClientFactoryView<Id, Methods, Config>;
  agentId: Mode extends 'ephemeral'
    ? (id: InferRecord<CallerInput<Id>>, phantomId: Uuid) => ParsedAgentId
    : (id: InferRecord<CallerInput<Id>>, phantomId?: Uuid) => ParsedAgentId;
  actorId: FullAgentClientDefinition<Id, Methods, Config, Mode>['agentId'];
  [bindAgentClient](
    agentId: ParsedAgentId,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): RemoteClient<Methods, Mode>;
} {
  // Compile the def's id + method codecs once (cached in this closure).
  const idCodecs: NamedCodec[] = Object.keys(def.id)
    .map((k) => ({ name: k, codec: compileSchema((def.id as Id)[k]) }))
    .filter((nc) => nc.codec.autoInjected !== 'principal');
  const methodCodecs = compileRemoteMethods(def.methods);

  const configDecls: ConfigDeclaration[] = compileConfig(def.config);

  const createAgentId = (id: InferRecord<CallerInput<Id>>, phantomId?: Uuid): ParsedAgentId =>
    ParsedAgentId.create({
      typeName: def.name,
      constructorValue: encodeRecord(idCodecs, id as Record<string, unknown>),
      phantomId,
    });

  const createClient = (
    id: InferRecord<CallerInput<Id>>,
    phantomId?: Uuid,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): RemoteClient<Methods, Mode> => {
    const agentConfig = config
      ? encodeConfigOverrides(configDecls, config as Record<string, unknown>)
      : [];
    const remote = (fallible ? resolveRemoteAgentFallibly : resolveRemoteAgent)(
      def.name,
      encodeRecord(idCodecs, id as Record<string, unknown>),
      phantomId,
      agentConfig,
      def.mode,
    );
    return createRemoteClient<Methods, Mode>(methodCodecs, def.mode, remote, options);
  };

  const newPhantom = (
    id: InferRecord<CallerInput<Id>>,
    config?: ConfigOverrides<Config>,
    options?: RemoteClientOptions,
  ): PhantomClientDetailsView<Methods> | RemoteClient<Methods, 'ephemeral'> => {
    if (def.mode === 'ephemeral') {
      return createClient(id, undefined, config, options) as RemoteClient<Methods, 'ephemeral'>;
    }
    const phantomId = Uuid.generate();
    const agentId = createAgentId(id, phantomId);
    return nonEnumerableAliases(
      {
        client: createClient(id, phantomId, config, options) as RemoteClient<Methods>,
        agentId,
        get actorId() {
          return agentId;
        },
        phantomId,
      },
      'actorId',
    );
  };

  let client;
  if (def.mode === 'ephemeral') {
    client = {
      getPhantom: (id, phantomId, config, options) =>
        createClient(id, phantomId, config, options) as RemoteClient<Methods, 'ephemeral'>,
      newPhantom,
    } as EphemeralRemoteClientFactory<Id, Methods, Config>;
  } else {
    client = {
      get: (id, config, options) =>
        createClient(id, undefined, config, options) as RemoteClient<Methods>,
      getPhantom: (id, phantomId, config, options) =>
        createClient(id, phantomId, config, options) as RemoteClient<Methods>,
      newPhantom,
    } as RemoteClientFactoryView<Id, Methods, Config>;
  }

  return nonEnumerableAliases(
    {
      client: client as Mode extends 'ephemeral'
        ? EphemeralRemoteClientFactory<Id, Methods, Config>
        : RemoteClientFactoryView<Id, Methods, Config>,
      agentId: createAgentId as Mode extends 'ephemeral'
        ? (id: InferRecord<CallerInput<Id>>, phantomId: Uuid) => ParsedAgentId
        : (id: InferRecord<CallerInput<Id>>, phantomId?: Uuid) => ParsedAgentId,
      get actorId() {
        return this.agentId;
      },
      [bindAgentClient](agentId, config, options) {
        const entries = config
          ? encodeConfigOverrides(configDecls, config as Record<string, unknown>)
          : [];
        return bindExistingAgent(
          def.name,
          idCodecs,
          methodCodecs,
          fallible,
          agentId,
          def.mode,
          entries,
          options,
        );
      },
    },
    'actorId',
  );
}
