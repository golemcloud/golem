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
// Self-contained SDK runtime, built ONLY on the new schema model: it compiles
// id/method schemas to `SchemaCodec`s, assembles the WIT `AgentType` via
// `GraphEncoder`, and dispatches decode → handler (`this` = state) → encode.
// Deliberately avoids the decorator-era machinery (`Type.Type`, `ResolvedAgent`,
// `boundaryValue.ts`) so it stands alone once the decorator SDK is removed.

import {
  AgentConstructor,
  AgentDependency,
  A2aDetails,
  AgentMethod,
  AgentType,
  InputSchema,
  OutputSchema,
  Snapshotting,
  SnapshottingConfig,
} from 'golem:agent/common@2.0.0';
import { Result } from 'golem:agent/host@2.0.0';
import { AgentError, SchemaValueTree } from 'golem:core/types@2.0.0';
import {
  emptyMetadata,
  GraphEncoder,
  mergeGraphDefs,
  resolveShapeType,
  SchemaGraph,
  SchemaType,
  schemaContainsStream,
  schemaShapesMatch,
  schemaValueFromWit,
  schemaValueToWit,
  schemaValueToWitAsync,
} from './internal/schema-model';
import { AgentClassName } from './agentClassName';
import { AgentTypeRegistry } from './internal/registry/agentTypeRegistry';
import { AgentInitiatorRegistry } from './internal/registry/agentInitiatorRegistry';
import { getSelfAgentId } from './host/hostapi';
import { createCustomError, invalidInput, invalidMethod } from './internal/agentError';
import type { InvocationContext } from './caller';
import { valueDifference } from './internal/valueDifference';
import { isInvocationCancellation } from './internal/pollableUtils';
import { assertNotLiveValue } from './liveValues';
import type { AgentId } from './agentId';
import { isSqliteResource, restoreDatabases, takeDatabases } from './internal/databaseSnapshot';
import { MultipartPart } from './internal/multipart';
import type { SnapshotTransport } from './internal/resolvedAgent';
import {
  copySnapshotState,
  decodeSnapshotState,
  encodeSnapshotState,
} from './internal/snapshotState';
import {
  MultipartSnapshot,
  normalizeContentType,
  SnapshotError,
  validatePartName,
} from './snapshot';
import { compileSchema, compileSchemaWithMarkers } from './schema/adapter';
import { fromCanonicalJson, toCanonicalJson } from './schema/render';
import type { JsonValue } from './schema/ref';
import { SchemaCodec, SchemaValueWriter, invocationSchemaValueReader } from './schema/codec';
import { StandardSchemaV1 } from './schema/standardSchema';
import type {
  A2aSpec,
  AgentImplementation,
  AgentMetadataSpec,
  IdRecord,
  MethodsRecord,
  SnapshotKind,
  SnapshotPolicy,
  SnapshotRestoreContextView,
  SnapshottingSpec,
} from './defineAgent';
import { MethodSpec, ReadOnlyOption } from './method';
import {
  buildConfigAccessor,
  collectConfigLeaves,
  compileConfigTree,
  ConfigDeclaration,
  ConfigGroupNode,
  ConfigSpec,
} from './config';
import { compileEndpoint, compileMount, pathVariableNames } from './http';
import { compileRouterMount } from './httpRouterContract';
import {
  httpRequestSchema,
  httpResponseSchema,
  httpStringSchema,
} from './internal/http/routerSchema';
import {
  HttpEndpointDetails,
  HttpMountDetails,
  ReadOnlyConfig,
  CachePolicy,
} from 'golem:agent/common@2.0.0';

const reservedStateFields = new Set(['config', 'getId']);

/**
 * Resolve a method's `readOnly` option to the WIT `read-only-config`, or
 * `undefined` when the method is not read-only. A bare `true` uses the
 * `until-write` cache policy (matching the base SDK default); an object form
 * selects `no-cache` / `until-write` / `ttl` caching.
 */
function resolveReadOnly(
  readOnly: boolean | ReadOnlyOption | undefined,
): ReadOnlyConfig | undefined {
  if (!readOnly) return undefined;
  const opt: ReadOnlyOption = readOnly === true ? {} : readOnly;
  const cache = opt.cache;
  let cachePolicy: CachePolicy;
  if (cache === undefined || cache === 'until-write') {
    cachePolicy = { tag: 'until-write' };
  } else if (cache === 'no-cache') {
    cachePolicy = { tag: 'no-cache' };
  } else {
    cachePolicy = { tag: 'ttl', val: cache.ttlNanos };
  }
  return { cachePolicy };
}

/** A named parameter and its compiled codec, in declaration order. */
interface NamedCodec {
  name: string;
  codec: SchemaCodec;
}

/** A compiled method: ordered input codecs + a unit-or-single output + metadata. */
interface MethodCodec {
  name: string;
  inputCodecs: NamedCodec[];
  output: { tag: 'unit' } | { tag: 'single'; codec: SchemaCodec };
  /** Method-level metadata (description / promptHint / readOnly). */
  meta: Pick<MethodSpec, 'description' | 'promptHint' | 'readOnly'>;
  /** Compiled WIT HTTP endpoints declared on this method (empty if none). */
  httpEndpoints: HttpEndpointDetails[];
}

/** Runtime dispatch accepts concrete wire operations, independently of metadata compilation. */
export interface AgentRuntime {
  name: string;
  className: AgentClassName;
  agentType: AgentType;
  readId(input: SchemaValueTree): Record<string, unknown>;
  runtimeMethods: Map<
    string,
    {
      hasInput: boolean;
      read(input: SchemaValueTree): unknown;
      write(value: unknown): Promise<SchemaValueTree | undefined>;
    }
  >;
  configAccessor(): ReturnType<typeof buildConfigAccessor>;
  snapshotStateSchema?: StandardSchemaV1;
  /** Codec of a state schema that holds an SDK marker, such as `s.principalRef()`. */
  snapshotStateCodec?: SchemaCodec;
  multipartSnapshotSchema?: StandardSchemaV1;
}

/** Dynamic metadata compilation retains model codecs only for explicit runtime definitions. */
export interface RegisteredAgent extends AgentRuntime {
  idCodecs: NamedCodec[];
  methodCodecs: Map<string, MethodCodec>;
  configDeclarations: ConfigDeclaration[];
  /** Presence tree driving the runtime config accessor (optional-group aware). */
  configTree: ConfigGroupNode;
  /**
   * Typed snapshot-state schema from `snapshotting: { state }`. When set, the
   * JSON snapshot is scoped to + validated by this schema. Without it,
   * snapshotting requires custom save/load functions.
   */
  snapshotStateSchema?: StandardSchemaV1;
}

function errorMessage(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** Compile id + method schemas to codecs and assemble + register the `AgentType`. */
export function registerAgentType(
  name: string,
  id: IdRecord,
  methods: MethodsRecord,
  metadata: AgentMetadataSpec = {},
): RegisteredAgent {
  const className = new AgentClassName(name);
  if (AgentTypeRegistry.exists(className)) {
    throw new Error(`Agent "${name}" is already registered`);
  }
  AgentTypeRegistry.beginRegistration(className);

  // Declaration order (Object.keys) is the single authoritative field order; it
  // drives both the AgentType named-field list and the value record codec.
  const idCodecs: NamedCodec[] = Object.keys(id).map((k) => ({
    name: k,
    codec: compileSchema(id[k]),
  }));

  const methodCodecs = new Map<string, MethodCodec>();
  for (const [methodName, spec] of Object.entries(methods)) {
    const inputCodecs: NamedCodec[] = Object.keys(spec.input).map((k) => ({
      name: k,
      codec: compileSchema(spec.input[k]),
    }));
    const returnsCodec = compileSchema(spec.returns);
    const output: MethodCodec['output'] = returnsCodec.isUnit
      ? { tag: 'unit' }
      : { tag: 'single', codec: returnsCodec };

    const httpSpecs =
      spec.http === undefined ? [] : Array.isArray(spec.http) ? spec.http : [spec.http];
    const httpEndpoints = httpSpecs.map((ep) => {
      try {
        return compileEndpoint(ep);
      } catch (e) {
        throw new Error(
          `Agent "${name}" method "${methodName}" has an invalid HTTP endpoint: ${errorMessage(e)}`,
        );
      }
    });

    methodCodecs.set(methodName, {
      name: methodName,
      inputCodecs,
      output,
      meta: {
        description: spec.description,
        promptHint: spec.promptHint,
        readOnly: spec.readOnly,
      },
      httpEndpoints,
    });
  }

  const configTree = compileConfigTree(metadata.config);
  const configDeclarations = collectConfigLeaves(configTree);

  const snap = metadata.snapshotting;
  if (snap !== undefined && typeof snap === 'object' && 'multipart' in snap) {
    if ('state' in snap)
      throw new SnapshotError('snapshotting state and multipart are mutually exclusive');
    const config = snap.multipart;
    const standard = config?.state?.['~standard'];
    if (
      config === null ||
      typeof config !== 'object' ||
      standard?.version !== 1 ||
      typeof standard.vendor !== 'string' ||
      typeof standard.validate !== 'function'
    ) {
      throw new SnapshotError('multipart snapshotting requires a Standard Schema state validator');
    }
  }
  const agentType = assembleAgentType(name, idCodecs, methodCodecs, configDeclarations, metadata);
  AgentTypeRegistry.completeRegistration(className, agentType);
  const snapshotStateSchema =
    snap !== undefined && typeof snap === 'object' && 'state' in snap ? snap.state : undefined;
  const multipartSnapshotSchema =
    snap !== undefined &&
    typeof snap === 'object' &&
    'multipart' in snap &&
    snap.multipart !== undefined
      ? snap.multipart.state
      : undefined;
  return {
    name,
    className,
    agentType,
    idCodecs,
    methodCodecs,
    configDeclarations,
    configTree,
    snapshotStateSchema,
    multipartSnapshotSchema,
    readId: compileNamedInputReader(idCodecs),
    runtimeMethods: new Map(
      [...methodCodecs].map(([methodName, mc]) => {
        const output = mc.output;
        // Direct codecs cannot contain owned resources, so no asynchronous
        // stream preparation is needed. Retain the ordinary value codec.
        const encode =
          output.tag === 'single' && output.codec.direct ? schemaValueToWit : schemaValueToWitAsync;
        return [
          methodName,
          {
            hasInput: mc.inputCodecs.length !== 0,
            read: compileNamedInputReader(mc.inputCodecs),
            write: async (value: unknown) => {
              if (output.tag === 'unit') return undefined;
              if (output.codec.invocationDirect) {
                const writer = new SchemaValueWriter();
                const root = output.codec.invocationDirect.write(value, writer)!;
                return { valueNodes: writer.valueNodes, root };
              }
              return encode(output.codec.toValue(value));
            },
          },
        ];
      }),
    ),
    configAccessor: () => buildConfigAccessor(configTree),
  };
}

function compileNamedInputReader(
  codecs: NamedCodec[],
): (input: SchemaValueTree) => Record<string, unknown> {
  const expected = codecs.length;
  const direct = codecs.every((c) => c.codec.invocationDirect);
  return (input) => {
    // Unexpected resources retain the ordinary lifting and cleanup boundary.
    if (
      direct &&
      !input.valueNodes.some(
        (node) =>
          node?.tag === 'secret-value' ||
          node?.tag === 'quota-token-handle' ||
          node?.tag === 'permission-card-handle' ||
          node?.tag === 'stream-value',
      )
    ) {
      const reader = invocationSchemaValueReader(input);
      return reader.node(input.root, 'record-value', (node) => {
        const fields = (node as Extract<typeof node, { tag: 'record-value' }>).val;
        if (fields.length !== expected)
          throw new TypeError(`expected a record with ${expected} user-supplied fields`);
        let index = 0;
        return Object.fromEntries(
          codecs.map(({ name, codec }) => [
            name,
            codec.invocationDirect!.read(reader, fields[index++]),
          ]),
        );
      });
    }
    const value = schemaValueFromWit(input);
    if (value.tag !== 'record' || value.fields.length !== expected)
      throw new TypeError(`expected a record with ${expected} user-supplied fields`);
    let index = 0;
    return Object.fromEntries(
      codecs.map(({ name, codec }) => [name, codec.fromValue(value.fields[index++])]),
    );
  };
}

/**
 * Build the WIT `AgentType` from the compiled codecs: merge the per-schema graphs
 * into one pool and encode each root into a shared `schema-graph` via
 * `GraphEncoder`. The decorator-SDK analog is `buildAgentType`.
 */
/** Extract the WHEN-policy and the snapshot kind from a snapshotting spec (the object forms default to `'default'`). */
function snapshotPolicyOf(spec: SnapshottingSpec | undefined): {
  policy: SnapshotPolicy | undefined;
  kind: SnapshotKind | undefined;
} {
  if (spec !== undefined && typeof spec === 'object') {
    if ('policy' in spec || 'state' in spec || 'multipart' in spec)
      return { policy: spec.policy ?? 'default', kind: spec.kind };
    if ('kind' in spec)
      throw new SnapshotError(
        "a snapshot kind needs a 'policy', 'state' or 'multipart' next to it, as in { policy, kind }",
      );
  }
  return { policy: spec, kind: undefined };
}

/**
 * Map the {@link SnapshottingSpec} to the WIT `snapshotting` variant. Without a declared kind,
 * `customHooks` selects it: custom save and load hooks or the multipart form select
 * `application`, and otherwise periodic snapshots are runtime images.
 */
export function toWitSnapshotting(
  spec: SnapshottingSpec | undefined,
  customHooks: boolean,
): Snapshotting {
  const { policy, kind } = snapshotPolicyOf(spec);
  if (kind !== undefined && kind !== 'application' && kind !== 'runtime-image')
    throw new SnapshotError(
      `unknown snapshot kind '${String(kind)}', expected 'application' or 'runtime-image'`,
    );
  if (policy === undefined || policy === 'disabled') {
    if (kind !== undefined)
      throw new SnapshotError(`snapshot kind '${kind}' needs an enabled snapshotting policy`);
    return { tag: 'disabled' };
  }
  const trigger: SnapshottingConfig =
    policy === 'default'
      ? { tag: 'default' }
      : 'periodicSeconds' in policy
        ? // WIT `periodic` takes a `duration` (u64 nanoseconds).
          {
            tag: 'periodic',
            val: BigInt(
              Math.round((policy.periodicSeconds < 0 ? 0 : policy.periodicSeconds) * 1e9),
            ),
          }
        : { tag: 'every-n-invocation', val: policy.everyNInvocations };
  return {
    tag: 'enabled',
    val: { trigger, kind: kind ?? (customHooks ? 'application' : 'runtime-image') },
  };
}

/**
 * Resolve the declared dependency type-names into WIT `agent-dependency`
 * records, reusing each dependency's already-registered `AgentType`. Throws a
 * clear error if a dependency has not been registered yet.
 */
function resolveDependencies(name: string, depNames: readonly string[]): AgentDependency[] {
  return depNames.map((depName) => {
    const dep = AgentTypeRegistry.get(new AgentClassName(depName));
    if (dep === undefined) {
      throw new Error(
        `Agent "${name}" declares a dependency on "${depName}", but "${depName}" has not been ` +
          `registered yet. Define the dependency agent before the agent that depends on it.`,
      );
    }
    return {
      typeName: dep.typeName,
      description: dep.description,
      schema: dep.schema,
      constructor: dep.constructor,
      methods: dep.methods,
    };
  });
}

/** Compile the agent's HTTP mount, wrapping parse failures with the agent name. */
function compileHttpMount(
  name: string,
  http: NonNullable<AgentMetadataSpec['http']>,
): HttpMountDetails {
  try {
    return compileMount(http);
  } catch (e) {
    throw new Error(`Agent "${name}" has an invalid HTTP mount: ${errorMessage(e)}`);
  }
}

/**
 * Registry-free consistency checks for the HTTP surface:
 *  - a method declaring endpoints requires the agent to have a mount;
 *  - every `{var}` in the mount prefix must be an id-record field;
 *  - every path/query/header variable in an endpoint must be a method input
 *    parameter (mount path vars are also accepted, since the host resolves them
 *    from the constructor-supplied id).
 */
function validateHttpConsistency(
  name: string,
  httpMount: HttpMountDetails | undefined,
  idCodecs: NamedCodec[],
  methodCodecs: Map<string, MethodCodec>,
): void {
  const idNames = new Set(idCodecs.map((c) => c.name));
  const mountVars = httpMount ? pathVariableNames(httpMount.pathPrefix) : new Set<string>();

  if (httpMount) {
    const selector = httpMount.agentIdBinding;
    if (httpMount.createRoute !== undefined) {
      if (!selector) throw new Error('Create routes require an agent ID binding');
      if (pathVariableNames(httpMount.createRoute).size) {
        throw new Error('Create routes cannot contain captures');
      }
      if (
        httpMount.createRoute.some(
          (segment) =>
            segment.tag === 'segment' &&
            segment.val.tag === 'literal' &&
            (!segment.val.val ||
              segment.val.val === '.' ||
              segment.val.val === '..' ||
              /[\x00-\x1f\x7f/\\]/.test(segment.val.val)),
        )
      ) {
        throw new Error('Create routes require valid literal or system segments');
      }
    }
    if (selector) {
      const { name: selectorName } = selector.val;
      if (
        typeof selectorName !== 'string' ||
        !selectorName ||
        !['path', 'query'].includes(selector.tag)
      ) {
        throw new Error('Agent ID binding must have a valid source and nonempty name');
      }
      if (httpMount.phantomAgent) {
        throw new Error('Agent ID binding cannot use phantomAgent');
      }
      if (selector.tag === 'path') {
        if (
          httpMount.pathPrefix.filter(
            (s) =>
              s.tag === 'segment' &&
              s.val.tag === 'path-variable' &&
              s.val.val.variableName === selectorName,
          ).length !== 1
        ) {
          throw new Error('Agent ID path selector must name exactly one mount capture');
        }
        mountVars.delete(selectorName);
      }
      if (
        mountVars.size ||
        httpMount.pathPrefix.some(
          (segment) => segment.tag === 'segment' && segment.val.tag === 'remaining-path-variable',
        )
      ) {
        throw new Error(
          'Agent ID binding cannot mix constructor captures: ' + [...mountVars].join(', '),
        );
      }
      for (const mc of methodCodecs.values()) {
        for (const ep of mc.httpEndpoints) {
          if (
            (selector.tag === 'query' &&
              ep.queryVars.some((q) => q.queryParamName === selectorName)) ||
            (selector.tag === 'path' && pathVariableNames(ep.pathSuffix).has(selectorName)) ||
            ((ep.mode ??
              (mc.inputCodecs.some((input) => schemaContainsStream(input.codec.graph)) ||
              (mc.output.tag === 'single' && schemaContainsStream(mc.output.codec.graph))
                ? 'durable-streams'
                : 'plain')) === 'durable-streams' &&
              selector.tag === 'query' &&
              ['offset', 'cursor', 'live'].includes(selectorName))
          ) {
            throw new Error(
              'Agent ID binding conflicts with an endpoint binding or durable-stream control',
            );
          }
        }
      }
    }
    for (const v of mountVars) {
      if (!idNames.has(v)) {
        throw new Error(
          `Agent "${name}" HTTP mount references path variable "${v}", but it is not a field of ` +
            `the agent id. Mount path variables must match id fields.`,
        );
      }
    }
  }

  for (const mc of methodCodecs.values()) {
    if (mc.httpEndpoints.length === 0) continue;
    if (!httpMount) {
      throw new Error(
        `Agent "${name}" method "${mc.name}" declares HTTP endpoint(s) but the agent has no HTTP ` +
          `mount. Add an "http" mount to defineAgent.`,
      );
    }
    const inputNames = new Set(mc.inputCodecs.map((c) => c.name));
    for (const ep of mc.httpEndpoints) {
      for (const v of pathVariableNames(ep.pathSuffix)) {
        assertEndpointVar(name, mc.name, v, 'path', inputNames, mountVars);
      }
      for (const q of ep.queryVars) {
        assertEndpointVar(name, mc.name, q.variableName, 'query', inputNames, mountVars);
      }
      for (const h of ep.headerVars) {
        assertEndpointVar(name, mc.name, h.variableName, 'header', inputNames, mountVars);
      }
      const explicitQuery = new Set(ep.queryVars.map((q) => q.variableName));
      const bound = new Set([
        ...pathVariableNames(ep.pathSuffix),
        ...explicitQuery,
        ...ep.headerVars.map((h) => h.variableName),
      ]);
      const implicitQuery =
        ep.httpMethod.tag === 'method' && ['get', 'head', 'delete'].includes(ep.httpMethod.val.tag);
      for (const input of mc.inputCodecs) {
        if (!explicitQuery.has(input.name) && !(implicitQuery && !bound.has(input.name))) continue;
        // Stream resource slots are classified by the registry's route compiler.
        const shape = resolveShapeType(input.codec.graph, input.codec.graph.root);
        if (!explicitQuery.has(input.name) && shape?.tag === 'stream') continue;
        if (
          httpMount.agentIdBinding?.tag === 'query' &&
          !bound.has(input.name) &&
          input.name === httpMount.agentIdBinding.val.name
        ) {
          throw new Error('Agent ID binding conflicts with an implicit query input');
        }
        if (!isQueryShape(input.codec.graph, input.codec.graph.root)) {
          throw new Error(
            `Agent "${name}" method "${mc.name}" input "${input.name}" cannot bind from query: expected a scalar, scalar list, scalar map, or outer option`,
          );
        }
      }
    }
  }
}

function isQueryShape(graph: SchemaGraph, type: SchemaType, collections = true): boolean {
  const shape = resolveShapeType(graph, type);
  if (!shape) return false;
  switch (shape.tag) {
    case 'bool':
    case 's8':
    case 's16':
    case 's32':
    case 's64':
    case 'u8':
    case 'u16':
    case 'u32':
    case 'u64':
    case 'f32':
    case 'f64':
    case 'char':
    case 'string':
    case 'enum':
      return true;
    case 'option':
      return collections && isQueryShape(graph, shape.element);
    case 'list':
      return collections && isQueryShape(graph, shape.element, false);
    case 'map':
      return (
        collections &&
        isQueryShape(graph, shape.key, false) &&
        isQueryShape(graph, shape.value, false)
      );
    default:
      return false;
  }
}

function assertEndpointVar(
  name: string,
  methodName: string,
  variable: string,
  location: 'path' | 'query' | 'header',
  inputNames: Set<string>,
  mountVars: Set<string>,
): void {
  if (inputNames.has(variable) || mountVars.has(variable)) return;
  throw new Error(
    `Agent "${name}" method "${methodName}" HTTP ${location} variable "${variable}" is not a ` +
      `parameter of the method (nor a mount path variable).`,
  );
}

function assembleAgentType(
  name: string,
  idCodecs: NamedCodec[],
  methodCodecs: Map<string, MethodCodec>,
  configDeclarations: ConfigDeclaration[],
  metadata: AgentMetadataSpec,
): AgentType {
  const graphs: SchemaGraph[] = [];
  for (const ic of idCodecs) graphs.push(ic.codec.graph);
  for (const mc of methodCodecs.values()) {
    for (const ic of mc.inputCodecs) graphs.push(ic.codec.graph);
    if (mc.output.tag === 'single') graphs.push(mc.output.codec.graph);
  }
  // Pool each config field's *declaration* graph (inner for local,
  // `secret<inner>` for secret) so the shared GraphEncoder includes it.
  for (const d of configDeclarations) graphs.push(d.graph);

  const encoder = new GraphEncoder(mergeGraphDefs(graphs));

  // Every parameter is supplied by the caller. The invocation context reaches a handler
  // out of band and is not part of the input schema.
  const encodeInput = (codecs: NamedCodec[]): InputSchema => ({
    tag: 'parameters',
    val: codecs.map((c) => ({
      name: c.name,
      source: { tag: 'user-supplied' },
      schema: encoder.encodeType(c.codec.graph.root),
      metadata: emptyMetadata(),
    })),
  });

  const constructorInput = encodeInput(idCodecs);

  // Compile the HTTP mount (if any), then validate mount + endpoint variable
  // consistency against the id record / method inputs (registry-free checks;
  // the decorator-era validators are param-registry coupled and unusable here).
  const router = metadata.router ? compileRouterMount(metadata.router) : undefined;
  const httpMount: HttpMountDetails | undefined =
    router?.mount ?? (metadata.http ? compileHttpMount(name, metadata.http) : undefined);
  if (httpMount?.agentIdBinding && (metadata.mode === 'ephemeral' || router)) {
    throw new Error('Agent ID bindings require a regular durable mount');
  }
  if (router) {
    if (
      idCodecs.length ||
      metadata.mode !== 'ephemeral' ||
      (metadata.snapshotting !== undefined && metadata.snapshotting !== 'disabled') ||
      metadata.http
    ) {
      throw new Error(
        'HTTP routers require an empty constructor, ephemeral mode, and disabled snapshots',
      );
    }
    for (const mc of methodCodecs.values()) {
      if (
        mc.httpEndpoints.length ||
        mc.meta.readOnly ||
        (mc.name !== metadata.router!.handlerMethod &&
          mc.name !== metadata.router!.openapiProviderMethod)
      ) {
        throw new Error(
          'HTTP router methods must be the handler or provider without endpoint overrides',
        );
      }
      if (mc.name === metadata.router!.handlerMethod) {
        if (
          mc.inputCodecs.length !== 1 ||
          mc.inputCodecs[0].name !== 'request' ||
          mc.output.tag !== 'single' ||
          !schemaShapesMatch(
            mc.inputCodecs[0].codec.graph,
            compileSchema(httpRequestSchema).graph,
          ) ||
          !schemaShapesMatch(mc.output.codec.graph, compileSchema(httpResponseSchema).graph)
        ) {
          throw new Error('HTTP router handler must use the canonical streaming envelope');
        }
        mc.httpEndpoints = [router.handlerBinding!];
      } else if (
        mc.inputCodecs.length ||
        mc.output.tag !== 'single' ||
        !schemaShapesMatch(mc.output.codec.graph, compileSchema(httpStringSchema).graph)
      ) {
        throw new Error('HTTP router provider must be parameterless and return a string');
      }
    }
    for (const method of [metadata.router!.handlerMethod, metadata.router!.openapiProviderMethod]) {
      if (method !== undefined && !methodCodecs.has(method))
        throw new Error('HTTP router method is missing');
    }
  } else if (
    metadata.mode === 'ephemeral' &&
    toWitSnapshotting(metadata.snapshotting, false).tag === 'enabled'
  ) {
    throw new Error(
      `Agent "${name}" is ephemeral and declares snapshotting, but ephemeral agents take no ` +
        'snapshots. Remove the snapshotting option or make the agent durable.',
    );
  }
  if (httpMount?.filesystemBindings.length) {
    const captures = httpMount.pathPrefix.flatMap((segment) =>
      segment.tag === 'segment' && segment.val.tag === 'path-variable'
        ? [segment.val.val.variableName]
        : [],
    );
    if (
      router ||
      metadata.mode === 'ephemeral' ||
      httpMount.phantomAgent ||
      httpMount.pathPrefix.some(
        (segment) => segment.tag === 'segment' && segment.val.tag === 'remaining-path-variable',
      ) ||
      httpMount.pathPrefix.some(
        (segment) =>
          segment.tag === 'segment' &&
          segment.val.tag === 'literal' &&
          (!segment.val.val ||
            segment.val.val === '.' ||
            segment.val.val === '..' ||
            /[\x00-\x1f\x7f/\\]/.test(segment.val.val)),
      ) ||
      (!httpMount.agentIdBinding &&
        (captures.length !== idCodecs.length ||
          idCodecs.some(
            (c) =>
              captures.filter((v) => v === c.name).length !== 1 ||
              ![
                'string',
                'char',
                'bool',
                'enum',
                'u8',
                'u16',
                'u32',
                'u64',
                's8',
                's16',
                's32',
                's64',
                'f32',
                'f64',
              ].includes(resolveShapeType(c.codec.graph, c.codec.graph.root)?.tag ?? ''),
          )))
    ) {
      throw new Error(
        'File exposure requires a durable non-phantom agent with every constructor parameter bound exactly once in the mount',
      );
    }
  }
  validateHttpConsistency(name, httpMount, idCodecs, methodCodecs);
  const a2a = metadata.a2a ? compileA2a(name, metadata.a2a, methodCodecs) : undefined;

  const methods: AgentMethod[] = [];
  for (const mc of methodCodecs.values()) {
    const outputSchema: OutputSchema =
      mc.output.tag === 'unit'
        ? { tag: 'unit' }
        : { tag: 'single', val: encoder.encodeType(mc.output.codec.graph.root) };
    methods.push({
      name: mc.name,
      description: mc.meta.description ?? '',
      promptHint: mc.meta.promptHint,
      httpEndpoint: mc.httpEndpoints,
      readOnly: resolveReadOnly(mc.meta.readOnly),
      inputSchema: encodeInput(mc.inputCodecs),
      outputSchema,
    });
  }

  // `agent-type.description` carries the agent's own description; the
  // constructor keeps its generated "Constructs the agent ..." description.
  const ctorDescription = `Constructs the agent ${name}`;
  const constructor: AgentConstructor = {
    name: undefined,
    description: ctorDescription,
    promptHint:
      metadata.promptHint ??
      (idCodecs.length
        ? `Enter the following parameters: ${idCodecs.map((c) => c.name).join(', ')}`
        : undefined),
    inputSchema: constructorInput,
  };

  return {
    typeName: name,
    kind: router ? 'http-router' : 'regular',
    description: metadata.description ?? ctorDescription,
    sourceLanguage: 'typescript',
    schema: encoder.finish(),
    constructor,
    methods,
    dependencies: resolveDependencies(name, metadata.dependencies ?? []),
    mode: metadata.mode ?? 'durable',
    serial: metadata.serial ?? true,
    httpMount,
    // The multipart form always has custom hooks; `implement` resolves the other forms.
    snapshotting: toWitSnapshotting(
      metadata.snapshotting,
      typeof metadata.snapshotting === 'object' && 'multipart' in metadata.snapshotting,
    ),
    config: configDeclarations.map((d) => ({
      source: d.source,
      path: d.path,
      valueType: encoder.encodeType(d.graph.root),
      defaultValue: d.defaultValue === undefined ? undefined : schemaValueToWit(d.defaultValue),
    })),
    a2a,
  };
}

/**
 * Check what the SDK sees of an A2A handler: the method exists and takes one
 * `s.multimodal()` input. The host checks the rest of the handler's shape when
 * the component is deployed.
 */
function compileA2a(
  name: string,
  spec: A2aSpec,
  methodCodecs: Map<string, MethodCodec>,
): A2aDetails {
  const method = methodCodecs.get(spec.handler);
  if (method === undefined) {
    throw new Error(
      `Agent "${name}" declares A2A handler "${spec.handler}", but it has no method with that name`,
    );
  }
  if (
    method.inputCodecs.length !== 1 ||
    method.inputCodecs[0].codec.graph.root.metadata.role?.tag !== 'standard-multimodal'
  ) {
    throw new Error(
      `Agent "${name}" A2A handler "${spec.handler}" must take exactly one s.multimodal() input`,
    );
  }
  return {
    handler: spec.handler,
    accepts: [...(spec.accepts ?? [])],
    produces: [...(spec.produces ?? [])],
    skills: (spec.skills ?? []).map((skill) => ({
      id: skill.id,
      name: skill.name,
      description: skill.description,
      tags: [...(skill.tags ?? [])],
      examples: [...(skill.examples ?? [])],
    })),
  };
}

/**
 * Self-contained resolved agent (the decorator `ResolvedAgent` analog) exposing
 * exactly what the guest entry calls: `invoke` / `getAgentType` / `getId` /
 * `saveSnapshot`.
 */
class ResolvedAgentImpl {
  constructor(
    private readonly reg: AgentRuntime,
    /** The handler `this`: state fields and the `getId` helper. */
    private readonly instance: Record<string, unknown>,
    private readonly methods: Record<string, (...args: unknown[]) => unknown>,
    /** Optional user-supplied snapshot serializer (`implement({ snapshot })`). */
    private readonly customSnapshot?: {
      save?: () =>
        | Uint8Array
        | MultipartSnapshot<unknown>
        | Promise<Uint8Array | MultipartSnapshot<unknown>>;
    },
  ) {}

  getAgentType(): AgentType {
    return this.reg.agentType;
  }

  getId(): AgentId {
    return getSelfAgentId();
  }

  async invoke(
    methodName: string,
    methodArgs: SchemaValueTree,
    ctx: InvocationContext,
  ): Promise<Result<SchemaValueTree | undefined, AgentError>> {
    const mc = this.reg.runtimeMethods.get(methodName);
    if (!mc) {
      return {
        tag: 'err',
        val: invalidMethod(`Method ${methodName} not found on agent ${this.reg.name}`),
      };
    }
    const handler = this.methods[methodName];
    if (typeof handler !== 'function') {
      return {
        tag: 'err',
        val: invalidMethod(`No handler for method ${methodName} on agent ${this.reg.name}`),
      };
    }

    let args: unknown;
    try {
      args = await mc.read(methodArgs);
    } catch (e) {
      return {
        tag: 'err',
        val: invalidInput(
          `Failed to decode input for ${methodName} on agent ${this.reg.name}: ${errorMessage(e)}`,
        ),
      };
    }

    let result: unknown;
    try {
      result = await handler.call(this.instance, mc.hasInput ? args : {}, ctx);
    } catch (e) {
      return {
        tag: 'err',
        val: isInvocationCancellation(e, ctx.signal)
          ? { tag: 'cancelled' }
          : createCustomError(errorMessage(e)),
      };
    }

    try {
      assertNotLiveValue(result);
      return { tag: 'ok', val: await mc.write(result) };
    } catch (e) {
      return {
        tag: 'err',
        val: createCustomError(`Failed to encode result of ${methodName}: ${errorMessage(e)}`),
      };
    }
  }

  // Snapshot serialization. Two modes:
  //  - custom (`implement({ snapshot })`): user save/load own the bytes verbatim.
  //  - typed  (`snapshotting: { state }`): JSON of ONLY the schema-validated state
  //           fields of `this`, plus a `db:<field>` part per in-memory SQLite
  //           database and the location of each file-backed database.
  // The version envelope is added by the guest (`src/index.ts`).
  async saveSnapshot(): Promise<SnapshotTransport> {
    if (this.reg.multipartSnapshotSchema) {
      const saved = await this.customSnapshot!.save!.call(this.instance);
      if (saved instanceof Uint8Array || !(saved.parts instanceof Map)) {
        throw new SnapshotError('multipart save must return state and a Map of parts');
      }
      // Standard Schema validates input but has no reverse encoder. Persist the
      // original JSON, not transformed output that may not validate on load.
      let omitted = false;
      const stateJson = JSON.stringify(
        encodeSnapshotState(saved.state, () => {
          omitted = true;
        }),
      );
      let state: unknown = omitted
        ? await validateSnapshotState(
            this.reg.multipartSnapshotSchema,
            copySnapshotState(saved.state, 'input'),
          )
        : undefined;
      if (omitted) {
        // Check and detach the output before the validator can reuse it.
        try {
          encodeSnapshotState(state);
        } catch {
          throw 'snapshot state does not match its declared schema: the schema output cannot be compared after omitting undefined fields; leave undefined keys out of the saved input or return plain schema output';
        }
        state = copySnapshotState(state, 'output', 'schema output');
      }
      let restored: unknown = await validateSnapshotState(
        this.reg.multipartSnapshotSchema,
        decodeSnapshotState(JSON.parse(stateJson)),
      );
      if (omitted) {
        // The comparison only supports values whose contents the encoder can inspect.
        try {
          encodeSnapshotState(restored);
        } catch {
          throw 'snapshot state does not match its declared schema: the schema output cannot be compared after omitting undefined fields; leave undefined keys out of the saved input or return plain schema output';
        }
        restored = copySnapshotState(restored, 'output', 'schema output');
        const difference = valueDifference(state, restored, [], true);
        if (difference !== undefined) {
          throw `snapshot state does not match its declared schema: the restored state differs at ${difference}`;
        }
      }
      const parts: MultipartPart[] = Array.from(saved.parts, ([name, part]) => {
        validatePartName(name);
        if (!(part.bytes instanceof Uint8Array))
          throw new SnapshotError(`part '${name}' bytes must be Uint8Array`);
        return {
          name: `part:${name}`,
          contentType: normalizeContentType(part.contentType),
          body: part.bytes,
        };
      });
      return { kind: 'multipart', state: JSON.parse(stateJson), parts };
    }
    if (this.customSnapshot?.save) {
      const data = await this.customSnapshot.save.call(this.instance);
      if (!(data instanceof Uint8Array))
        throw new SnapshotError('custom save must return Uint8Array');
      return { kind: 'binary', data, mimeType: 'application/octet-stream' };
    }
    if (!this.reg.snapshotStateSchema) {
      const snapshotting = this.reg.agentType.snapshotting;
      if (snapshotting.tag === 'enabled' && snapshotting.val.kind === 'runtime-image')
        throw new SnapshotError(
          `agent type "${this.reg.name}" has no snapshot hooks, so it can only have runtime image snapshots`,
        );
      throw 'snapshot saving requires a declared state schema or custom save/load functions';
    }

    const { ordinary, databaseParts, fileDatabases } = takeDatabases(
      Object.entries(this.instance).filter(([k]) => !reservedStateFields.has(k)),
    );
    for (const [k, val] of Object.entries(ordinary)) {
      assertNoNestedSnapshotResources(val, k);
    }

    const state = this.reg.snapshotStateCodec
      ? ordinary
      : await validateSnapshotState(this.reg.snapshotStateSchema, ordinary, true);
    let omitted = false;
    const encodedState = this.reg.snapshotStateCodec
      ? encodeCodecSnapshotState(this.reg.snapshotStateCodec, state)
      : encodeSnapshotState(state, () => {
          omitted = true;
        });

    const stateJson = JSON.stringify(encodedState);
    if (omitted && !this.customSnapshot && !this.reg.snapshotStateCodec) {
      const comparisonState = copySnapshotState(state);
      const restored = await validateSnapshotState(
        this.reg.snapshotStateSchema,
        decodeSnapshotState(JSON.parse(stateJson)),
      );
      encodeSnapshotState(restored);
      const difference = valueDifference(comparisonState, restored, []);
      if (difference !== undefined) {
        throw `snapshot state does not match its declared schema: the restored state differs at ${difference}`;
      }
    }
    if (databaseParts.length === 0) {
      return {
        kind: 'json',
        data: new TextEncoder().encode(stateJson),
        mimeType: 'application/json',
        fileDatabases,
      };
    }
    return { kind: 'multipart', state: encodedState, parts: databaseParts, fileDatabases };
  }
}

function assertNoNestedSnapshotResources(
  value: unknown,
  path: string,
  ancestors = new Set<object>(),
): void {
  if (typeof value === 'function') {
    throw `Cannot automatically snapshot function field "${path}"; use custom save/load functions.`;
  }
  if (value === null || typeof value !== 'object') return;
  if (isSqliteResource(value)) {
    throw `Cannot automatically snapshot nested resource field "${path}"; use custom save/load functions.`;
  }
  if (ancestors.has(value)) return;
  ancestors.add(value);
  for (const [key, nested] of Object.entries(value)) {
    assertNoNestedSnapshotResources(nested, `${path}.${key}`, ancestors);
  }
  ancestors.delete(value);
}

/**
 * Encode snapshot state through the codec of its schema, as canonical JSON. A
 * `PrincipalRef` field becomes the record `{ issuer, subject }`. The codec does
 * not check leaf types and drops keys that its schema does not declare, so the
 * encoded JSON is decoded as restoration reads it and compared with the state:
 * state that restoration would refuse or change is refused here.
 */
function encodeCodecSnapshotState(codec: SchemaCodec, state: Record<string, unknown>): JsonValue {
  let json: JsonValue;
  let restored: unknown;
  try {
    json = toCanonicalJson(codec.graph, codec.graph.root, codec.toValue(state));
    restored = decodeCodecSnapshotState(codec, JSON.parse(JSON.stringify(json)));
  } catch (e) {
    throw `snapshot state does not match its declared schema: ${errorMessage(e)}`;
  }
  const difference = valueDifference(state, restored, []);
  if (difference !== undefined) {
    throw `snapshot state does not match its declared schema: the restored state differs at ${difference}`;
  }
  return json;
}

/** Decode canonical JSON snapshot state through the codec of its schema. */
function decodeCodecSnapshotState(codec: SchemaCodec, json: JsonValue): Record<string, unknown> {
  return codec.fromValue(fromCanonicalJson(codec.graph, codec.graph.root, json)) as Record<
    string,
    unknown
  >;
}

/**
 * Validate a snapshot state object through the declared Standard Schema.
 * Shape mismatches are rejected. During serialization, fields removed by the
 * schema are also rejected as undeclared state.
 */
async function validateSnapshotState(
  schema: StandardSchemaV1,
  value: unknown,
  rejectUndeclaredFields = false,
): Promise<Record<string, unknown>> {
  let result = schema['~standard'].validate(value);
  if (result instanceof Promise) result = await result;
  if (result.issues) {
    throw `snapshot state does not match its declared schema: ${result.issues
      .map((i) => i.message)
      .join('; ')}`;
  }
  const restored = result.value as Record<string, unknown>;
  if (rejectUndeclaredFields && value !== null && typeof value === 'object') {
    const declared = new Set(Object.keys(restored));
    const undeclared = Object.keys(value).filter((key) => !declared.has(key));
    if (undeclared.length > 0) {
      throw `snapshot state contains undeclared fields: ${undeclared.join(', ')}`;
    }
  }
  return restored;
}

/** Adds the invocation context without reading its caller before it is used. */
function withCaller<T extends object>(ctx: InvocationContext, fields: T): T & InvocationContext {
  return Object.defineProperty({ ...fields, signal: ctx.signal }, 'caller', {
    enumerable: true,
    get: () => ctx.caller,
  }) as T & InvocationContext;
}

/** Register the agent's initiator. On `initiate`, decode id, run `init`, wire handlers. */
export function registerAgentInitiator(
  reg: AgentRuntime,
  impl: AgentImplementation<
    IdRecord,
    MethodsRecord,
    ConfigSpec,
    object,
    boolean | StandardSchemaV1,
    SnapshotRestoreContextView<IdRecord, ConfigSpec>
  >,
): void {
  if (AgentInitiatorRegistry.exists(reg.name)) {
    throw new Error(`Agent "${reg.name}" already has an implementation`);
  }
  // A custom save hook owns the snapshot format, so only the default save needs the codec.
  if (reg.snapshotStateSchema !== undefined && typeof impl.snapshot?.save !== 'function') {
    reg.snapshotStateCodec = compileSchemaWithMarkers(reg.snapshotStateSchema);
  }
  const resolveContext = (
    constructorInput: SchemaValueTree | { readonly tag: 'record'; readonly fields: readonly [] },
  ):
    | { tag: 'err'; val: AgentError }
    | {
        tag: 'ok';
        val: {
          idRecord: Record<string, unknown>;
          agentId: AgentId;
          config: ReturnType<typeof buildConfigAccessor>;
        };
      } => {
    let idRecord: Record<string, unknown>;
    try {
      const wireInput =
        'valueNodes' in constructorInput
          ? constructorInput
          : { valueNodes: [{ tag: 'record-value' as const, val: [] }], root: 0 };
      idRecord = reg.readId(wireInput);
    } catch (e) {
      return {
        tag: 'err',
        val: createCustomError(
          `Failed to deserialize constructor arguments for agent ${reg.name}: ${errorMessage(e)}`,
        ),
      };
    }

    const agentId = getSelfAgentId();

    // Fresh-reading config accessor; shared by `init` (via context) and the
    // handler `this`. Each getter re-fetches on access (config may change
    // between invocations).
    const config = reg.configAccessor();

    return {
      tag: 'ok',
      val: { idRecord, agentId, config },
    };
  };

  const complete = (
    state: object,
    context: Extract<ReturnType<typeof resolveContext>, { tag: 'ok' }>['val'],
  ): ResolvedAgentImpl => {
    const { config } = context;
    const instance: Record<string, unknown> = { ...(state as Record<string, unknown>) };
    for (const key of Object.keys(instance)) {
      if (reservedStateFields.has(key)) {
        const purpose = key === 'config' ? 'the agent configuration' : 'an SDK helper';
        throw new Error(
          `State field "${key}" is reserved by the SDK (this.${key} is ${purpose}); rename it.`,
        );
      }
    }
    instance.getId = getSelfAgentId;
    instance.config = config;
    return new ResolvedAgentImpl(
      reg,
      instance,
      impl.methods as Record<string, (...args: unknown[]) => unknown>,
      impl.snapshot,
    );
  };

  AgentInitiatorRegistry.register(reg.className, {
    async initiate(constructorInput: SchemaValueTree, ctx: InvocationContext) {
      const resolved = resolveContext(constructorInput);
      if (resolved.tag === 'err') return resolved;
      const { idRecord, config } = resolved.val;

      // `init` may be synchronous or async (return a Promise); awaiting a plain
      // value is a no-op, so both forms work. The guest `initialize`/load-snapshot
      // paths await the initiate result.
      let state: object;
      try {
        state = await impl.init(
          withCaller(ctx, {
            id: idRecord as never,
            config,
          }),
        );
        return {
          tag: 'ok',
          val: complete(state, resolved.val) as never,
        };
      } catch (e) {
        return {
          tag: 'err',
          val: isInvocationCancellation(e, ctx.signal)
            ? { tag: 'cancelled' }
            : createCustomError(`Agent ${reg.name} initialization failed: ${errorMessage(e)}`),
        };
      }
    },
    async loadSnapshot(constructorInput, ctx, bytes, mimeType, databases, parts = new Map()) {
      const resolved = resolveContext(constructorInput);
      if (resolved.tag === 'err') return resolved;
      const { idRecord, config } = resolved.val;
      let state: object;
      try {
        if (reg.multipartSnapshotSchema) {
          if (mimeType !== 'multipart/mixed' || databases !== undefined) {
            throw new SnapshotError(
              'explicit multipart restoration requires multipart without database metadata',
            );
          }
          const savedState = await validateSnapshotState(
            reg.multipartSnapshotSchema,
            decodeSnapshotState(JSON.parse(new TextDecoder().decode(bytes))),
          );
          const load = (
            impl.snapshot as AgentImplementation<
              IdRecord,
              MethodsRecord,
              ConfigSpec,
              object,
              StandardSchemaV1,
              SnapshotRestoreContextView<IdRecord, ConfigSpec>
            >['snapshot']
          ).load;
          state = await load(
            { state: savedState, parts },
            nonEnumerableAliases(
              withCaller(ctx, {
                id: idRecord as never,
                agentId: resolved.val.agentId,
                get actorId() {
                  return resolved.val.agentId;
                },
                config,
              }),
              'actorId',
            ),
          );
        } else {
          if (parts.size > 0) {
            throw new SnapshotError('simple snapshot modes cannot restore user parts');
          }
          if (databases === undefined) {
            throw new SnapshotError("typed snapshot missing 'fileDatabases' field");
          }
          const snapshot = impl.snapshot as AgentImplementation<
            IdRecord,
            MethodsRecord,
            ConfigSpec,
            object,
            boolean,
            SnapshotRestoreContextView<IdRecord, ConfigSpec>
          >['snapshot'];
          if (snapshot?.load) {
            const load = snapshot.load;
            state = await load(
              bytes,
              nonEnumerableAliases(
                withCaller(ctx, {
                  id: idRecord as never,
                  agentId: resolved.val.agentId,
                  get actorId() {
                    return resolved.val.agentId;
                  },
                  config,
                }),
                'actorId',
              ),
            );
          } else if (reg.snapshotStateCodec) {
            state = decodeCodecSnapshotState(
              reg.snapshotStateCodec,
              JSON.parse(new TextDecoder().decode(bytes)),
            );
          } else if (reg.snapshotStateSchema) {
            state = await validateSnapshotState(
              reg.snapshotStateSchema,
              decodeSnapshotState(JSON.parse(new TextDecoder().decode(bytes))),
            );
          } else {
            throw new Error('snapshot restoration is not configured');
          }

          restoreDatabases(
            state as Record<string, unknown>,
            databases,
            snapshot?.warmDatabases === true,
          );
        }
        return { tag: 'ok', val: complete(state, resolved.val) as never };
      } catch (e) {
        return {
          tag: 'err',
          val: createCustomError(`Agent ${reg.name} restoration failed: ${errorMessage(e)}`),
        };
      }
    },
  });
}
