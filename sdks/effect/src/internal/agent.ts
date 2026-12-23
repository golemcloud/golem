/**
 * @since 1.5.0
 */
import { Cause, Effect, Exit, Layer, ManagedRuntime, Predicate, Schema, Scope } from "effect"
import { isCustomStrategy } from "./snapshotStrategy.js"
import { nonEnumerableAliases } from "./nonEnumerableAliases.js"
import type * as AgentCommon from "golem:agent/common@2.0.0"
import type * as ApiHost from "golem:api/host@1.5.0"
import type * as CoreTypes from "golem:core/types@2.0.0"
import type { DatabaseSync } from "node:sqlite"
import { existsSync } from "node:fs"
import { EnvironmentClient } from "../host/EnvironmentClient.js"
import { HostLive, type HostServices } from "../host/HostLive.js"
import { provideInvocationContext } from "../host/InvocationContextClient.js"
import { SqliteHostExtClient } from "../host/SqliteHostExtClient.js"
import {
  HttpRouteError,
  isQueryOrHeaderBindableSchema,
  isStringBindableSchema,
  validateAgentHttp,
  type CompiledHttp,
  type MethodHttpInput,
  type MountDef,
  type AgentIdSpec,
} from "../Http.js"
import type { BindableKeys, MountDefCovering, WebhookVarsValid } from "./httpTypes.js"
import { isMultimodal } from "../Multimodal.js"
import {
  compileMethodSpec,
  compileParamBindings,
  invokeWireValue,
  type CompiledInputCodec,
  type Handler,
  type MethodCodec,
  type MethodInput,
  type MethodParams,
  type MethodSpec,
  type MethodSuccess,
} from "./method.js"
import { InvocationContext } from "../InvocationContext.js"
import { type RejectLiveValues } from "./liveValues.js"
import { SelfAgentId } from "../SelfAgentId.js"
import {
  compileSnapshot,
  createSnapshot,
  snapshottingToWit,
  InvalidSnapshotError,
  SnapshotDatabaseHasAttachmentsError,
  SnapshotDatabaseMissingPartError,
  SnapshotDatabaseNotInAutocommitError,
  SnapshotDatabaseUnknownPartError,
  type BoundSnapshot,
  type CompiledSnapshot,
  type SnapshotDef,
  type SnapshotRestorationContextView,
  type Strategy as SnapshotStrategy,
} from "../Snapshot.js"
import {
  decodeEnvelope,
  encodeBinaryEnvelope,
  encodeJsonEnvelope,
  encodeMultipartJsonEnvelope,
  SnapshotEnvelopeError,
} from "./snapshotEnvelope.js"
import { decodeSnapshotState, encodeSnapshotState } from "./snapshotState.js"
import { isElementSpec } from "../Unstructured.js"
import { type UnsupportedSchemaError } from "../WitCodec.js"
import {
  bindAgentId,
  bindingFor,
  clientFor,
  type AgentClient,
  type AgentIdBinding,
  type RemoteAgent,
} from "../Client.js"
import type { CompiledConfig, ConfigClass, ConfigFields, ConfigShape } from "../Config.js"
import * as GolemLogging from "../Logging.js"
import * as GolemTracing from "../Tracing.js"
import { withCustomScopes } from "./customScope.js"
import { mergeGraphDefs } from "./schema-model/builder.js"
import { t, v, resolveShapeType, type SchemaGraph, type SchemaType } from "./schema-model/model.js"
import { GraphEncoder, typedSchemaValueToWit } from "./schema-model/wit.js"

/**
 * Combined Logger + Tracer layer applied automatically to every piece
 * of user code the dispatcher runs (`impl`, method handlers, custom
 * snapshot save/load). Routes `Effect.log*` to `wasi:logging` and
 * `Effect.withSpan` to `golem:api/context`.
 */
const observabilityLayer = Layer.mergeAll(GolemLogging.layer, GolemTracing.layer)

/**
 * The runtime layer applied to every piece of user code the dispatcher
 * runs. Provides:
 * - All host services (env, config, …) via {@link HostLive} so user
 *   effects that yield from a host-service tag (e.g. `ConfigClient`)
 *   resolve against the real WIT specifier in production and against
 *   test fakes in tests.
 * - {@link observabilityLayer} on top, so `Effect.log*` /
 *   `Effect.withSpan` route through the host bindings.
 *
 * `Layer.provideMerge` is used (not `Layer.mergeAll`) so that
 * {@link observabilityLayer}'s dependency on `LoggingHost` and
 * `TracingHost` is satisfied by `HostLive`. The result also re-merges
 * `HostLive` into its output, so user code that yields a host-service
 * tag directly resolves the same way.
 *
 * Built once at module load (matches the previous `observabilityLayer`
 * pattern); per-invocation cost is zero allocations.
 */
const userRuntimeLayer = Layer.provideMerge(observabilityLayer, HostLive)

/**
 * Module-level `ManagedRuntime` backed by {@link userRuntimeLayer}.
 * Built lazily on first use; reused across every `dispatch*` entry
 * point (`initialize`, `invoke`, `save-snapshot`, `load-snapshot`).
 * This is what makes the "host services constructed once per process"
 * claim mechanically true: `Layer.scoped` acquire-counters fire
 * exactly once across multiple invocations.
 */
const userRuntime = ManagedRuntime.make(userRuntimeLayer)

/**
 * Run a user effect on the cached {@link userRuntime}. Reuses the
 * pre-built layer context across every `dispatch*` entry point, so
 * host services aren't reconstructed per dispatch.
 *
 * `withInvocationParent` is applied *first* (widening the inner
 * effect's `R` channel with `TracingHost`); the runtime then
 * fulfills `TracingHost` via `HostLive`. This is required because
 * `withInvocationParent` reads the host's invocation context via the
 * `TracingHost` service.
 */
const runUserPromise = <A, E>(eff: Effect.Effect<A, E, HostServices>): Promise<A> =>
  userRuntime.runPromise(withCustomScopes(GolemTracing.withInvocationParent(eff)))

type AnyMethodSpec = MethodSpec<any, any, any>

/**
 * Resolves to `true` when at least one entry in `Methods` carries the
 * `HasHttp = true` phantom (i.e. was built via `method({ http: [...] })`
 * with a non-empty `http` tuple OR via `withHttp(...)` with at least
 * one endpoint), else `false`.
 *
 * Mirrors (defence-in-depth) the runtime "any endpoints declared" check
 * in `validateAgentHttp` (Http.ts L1452: `m.endpoints.length > 0`). The
 * runtime check stays the canonical error source — this helper is
 * consumed by {@link AgentMetadata} below to make the agent's `http`
 * field a *required* mount when at least one method has endpoints, and
 * an *optional* mount otherwise.
 *
 * The `true extends Union ? true : false` shape (rather than
 * `Union extends true ? ...`) is required because the union of
 * per-method `HasHttp` values is a `boolean`-shaped distribution that
 * otherwise distributes back into `boolean` and loses the "any one of
 * them is true" signal.
 *
 * @since 1.5.0
 * @category models
 */
type AnyMethodHasHttp<Methods extends Record<string, AnyMethodSpec>> = true extends {
  [K in keyof Methods]: Methods[K] extends MethodSpec<any, any, any, infer H> ? H : false
}[keyof Methods]
  ? true
  : false

/**
 * Per-call constraint added on top of {@link AgentMetadata} that
 * makes the agent's `http` field required (and fully constrained by
 * {@link MountDefCovering} + {@link WebhookVarsValid}) iff
 * {@link AnyMethodHasHttp} resolves to `true` for the agent's
 * `methods` record. Otherwise resolves to `unknown` — a no-op
 * intersection that keeps the original `http?: …` optional.
 *
 * Intersected with the `def` parameter at the `defineAgent` /
 * `registerAgent` call sites. Intersection rather than
 * an in-line conditional on `AgentMetadata.http` because the
 * interface declares `http?: …` (optional) and there is no per-arity
 * way to flip a property between optional and required inside an
 * interface body. The intersection makes `http` required exactly when
 * `AnyMethodHasHttp<Methods>` is `true` — TS treats the intersection
 * `{ http?: T } & { http: T }` as `{ http: T }` (non-optional).
 *
 * Mirrors (defence-in-depth) the runtime check in `validateAgentHttp`
 * (Http.ts L1452-1461).
 *
 * @since 1.5.0
 * @category models
 */
type AgentHttpRequirement<
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  MV extends string,
  WV extends string,
> = AnyMethodHasHttp<Methods> extends true ? { readonly http: AgentHttpMount<C, MV, WV> } : unknown

type AgentHttpMount<C, MV extends string, WV extends string> =
  | (MountDefCovering<C, MV, WV> & WebhookVarsValid<C, WV>)
  | (MountDef<never, never> & { readonly agentIdBinding: AgentIdSpec })

/**
 * Per-instance handlers derived from a record of method specs. Each
 * handler takes its decoded input record and returns an Effect of the
 * declared success/error. The optional `CfgTag` parameter widens every
 * handler's required-services slot to include an agent-supplied config
 * service tag (provided by the dispatcher); defaults to `never` for
 * agents without `config`.
 *
 * @since 1.5.0
 * @category models
 */
export type Handlers<Methods extends Record<string, AnyMethodSpec>, CfgTag = never> = {
  readonly [K in keyof Methods]: Handler<Methods[K], CfgTag>
}

/**
 * Optional `config` field on an {@link AgentMetadata}. Built with
 * {@link defineConfig}; serves as both an Effect-Context tag (yieldable
 * to its compiled `ConfigShape`) and a carrier for the field schema
 * record so {@link clientFor} can derive a typed `overrides` channel.
 *
 * The structural shape is intentionally loose so that user-extended
 * classes — `class MyCfg extends defineConfig(...) {}` — remain
 * assignable. The runtime tag identity comes from the unique
 * `KeyClass` minted by `Context.Service` for each `defineConfig` call.
 *
 * @since 1.5.0
 * @category models
 */
export type ConfigDef<F extends ConfigFields> = ConfigClass<F>

/**
 * Compute the `CfgTag` (R-slot identity) carried by a config field
 * record. `never` for agents without a `config` field — that collapses
 * the union below back to `Scope.Scope | InvocationContext`.
 *
 * @since 1.5.0
 * @category models
 */
export type CfgTagOf<F> = [F] extends [never]
  ? never
  : F extends ConfigFields
    ? ConfigShape<F>
    : never

type SavedState<S> = S extends import("../Snapshot.js").MultipartSnapshotDef<
  infer Sc extends Schema.Top,
  ReadonlyArray<string>
>
  ? import("../Snapshot.js").MultipartSnapshot<Sc["Type"]>
  : S extends import("../Snapshot.js").AutoSnapshotDef<
        infer Sc extends Schema.Top,
        ReadonlyArray<string>
      >
    ? Sc["Type"]
    : Uint8Array

/** State initialization, shared methods, and optional typed snapshot reconstruction.
 * @since 1.6.0
 * @category models
 */
export type AgentImpl<
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  State,
  F extends ConfigFields = never,
  S extends SnapshotDef = never,
> = {
  readonly init: (
    id: MethodInput<C>,
  ) => Effect.Effect<State, unknown, Scope.Scope | InvocationContext | HostServices | CfgTagOf<F>>
  readonly methods: (
    state: NoInfer<State>,
  ) =>
    | Handlers<Methods, CfgTagOf<F>>
    | Effect.Effect<
        Handlers<Methods, CfgTagOf<F>>,
        unknown,
        Scope.Scope | InvocationContext | HostServices | CfgTagOf<F>
      >
} & ([S] extends [never]
  ? { readonly snapshot?: never }
  : S extends import("../Snapshot.js").MultipartSnapshotDef<
        Schema.Top,
        infer DBs extends ReadonlyArray<string>
      >
    ? { readonly snapshot: StateStrategy<C, State, F, S> } & ([DBs[number]] extends [never]
        ? unknown
        : {
            readonly snapshot: {
              readonly databases: (
                state: NoInfer<State>,
              ) => Readonly<Record<DBs[number], import("../Snapshot.js").AttachableDatabase>>
            }
          })
    : S extends import("../Snapshot.js").AutoSnapshotDef<
          Schema.Top,
          infer DBs extends ReadonlyArray<string>
        >
      ? [DBs[number]] extends [never]
        ? [NoInfer<State>] extends [SavedState<S>]
          ? [SavedState<S>] extends [NoInfer<State>]
            ? { readonly snapshot?: StateStrategy<C, State, F, S> }
            : { readonly snapshot: StateStrategy<C, State, F, S> }
          : { readonly snapshot: StateStrategy<C, State, F, S> }
        : {
            readonly snapshot: StateStrategy<C, State, F, S> & {
              readonly databases: (
                state: NoInfer<State>,
              ) => Readonly<Record<DBs[number], import("../Snapshot.js").AttachableDatabase>>
            }
          }
      : S extends import("../Snapshot.js").RuntimeImageSnapshotDef
        ? { readonly snapshot?: never }
        : { readonly snapshot: StateStrategy<C, State, F, S> })

type StateStrategy<
  C extends MethodParams,
  State,
  F extends ConfigFields,
  S extends SnapshotDef,
> = NoInfer<
  SnapshotStrategy<
    State,
    SavedState<S>,
    Scope.Scope | InvocationContext | HostServices | CfgTagOf<F>,
    MethodInput<C>,
    CfgTagOf<F>,
    SnapshotRestorationContextView<MethodInput<C>, CfgTagOf<F>>
  >
>

/**
 * Metadata describing an agent's *type*: the constructor and method
 * signatures, plus any optional host capabilities (HTTP mount, config
 * service, snapshot policy, execution mode). This is the input to
 * {@link defineAgent}; it carries everything the WIT-visible
 * `AgentType` needs except the per-component implementation, which is
 * supplied separately via {@link AgentSpec.implement}.
 *
 * @since 1.5.0
 * @category models
 */
export interface AgentMetadata<
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  M extends AgentCommon.AgentMode = AgentCommon.AgentMode,
  F extends ConfigFields = never,
  S extends SnapshotDef = never,
  MV extends string = BindableKeys<C>,
  WV extends string = never,
> {
  readonly name: string
  readonly description?: string
  /** Optional `prompt-hint`, surfaced as `agent-constructor.prompt-hint`. */
  readonly promptHint?: string
  readonly mode?: M // defaults to "durable"
  readonly id: C
  readonly methods: Methods
  readonly dependencies?: ReadonlyArray<AgentCommon.AgentDependency>
  /**
   * Optional HTTP mount declaration. When present, this agent is exposed
   * via the Golem host's HTTP server under the declared path prefix.
   *
   * Type-level constraints:
   * - On key mounts, every `{var}` must be a constructor parameter
   *   name AND must be statically eligible for path binding (i.e. not
   *   a {@link Multimodal} or {@link ElementSpec} carrier — see
   *   {@link BindableKeys}); enforced via {@link MountDefCovering}.
   * - ID mounts bind only the required agent ID, not constructor input.
   * - Every `{var}` in the optional `webhookSuffix` must likewise be a
   *   bindable constructor-parameter name; enforced via
   *   {@link WebhookVarsValid}.
   *
   * Full string-bindability (rejecting `Schema.Struct` etc.) and
   * full constructor-coverage are enforced at registration time by
   * the runtime validators in `Http.ts`.
   */
  readonly http?: AgentHttpMount<C, MV, WV>
  /**
   * Optional Effect-Context-based config service. Built with
   * {@link defineConfig}. When present, the dispatcher fetches each
   * declared field from the host on demand and provides the matching
   * service for the duration of an `initialize` / `invoke` call.
   */
  readonly config?: ConfigDef<F>
  /**
   * Optional snapshot definition. Built with `Snapshot.define(...)` for
   * the schema-driven auto path or `Snapshot.custom(...)` for the
   * user-managed path. The implementation's snapshot strategy converts
   * between initialized state and this definition's persisted representation.
   */
  readonly snapshotting?: S
  /**
   * Whether the agent starts an invocation only while it is idle. Every
   * agent is serial; the flag defaults to `true`. Surfaced as
   * `agent-type.serial`.
   */
  readonly serial?: true
  /** Declares one of the methods as the agent's A2A handler; surfaced as `agent-type.a2a`. */
  readonly a2a?: A2aHandler<keyof Methods & string>
}

/**
 * A skill that the agent card of an A2A handler advertises.
 *
 * @since 2.0.0
 * @category models
 */
export interface A2aSkill {
  readonly id: string
  readonly name: string
  readonly description?: string
  readonly tags?: ReadonlyArray<string>
  readonly examples?: ReadonlyArray<string>
}

/**
 * The A2A handler of an agent type. `handler` names the method that handles
 * A2A messages: it takes one `Multimodal.standard()` input and returns a
 * multimodal value, a stream of them or a stream of `TaskUpdate.schema`, with
 * an optional typed error. `accepts` and `produces` are the media types the
 * agent card advertises by default.
 *
 * @since 2.0.0
 * @category models
 */
export interface A2aHandler<Handler extends string = string> {
  readonly handler: Handler
  readonly accepts?: ReadonlyArray<string>
  readonly produces?: ReadonlyArray<string>
  readonly skills?: ReadonlyArray<A2aSkill>
}

/**
 * The value returned by {@link defineAgent}: an immutable, canonical
 * snapshot of the agent's {@link AgentMetadata} plus
 *
 * - a derived `client` namespace for connecting to remote instances of
 *   this agent type via the Golem RPC host, and
 * - an `implement(...)` method that registers the agent with the runtime
 *   and returns an {@link ImplementedAgent}.
 *
 * The `client` shape depends on the agent's `mode`:
 *
 * - durable agents expose `upsert`, `create`, `getById`, and `bindSelf`.
 * - ephemeral agents expose only `upsert`; each invocation runs on a new
 *   one-shot instance.
 *
 * A spec on its own performs NO runtime registration — it is safe for
 * pure RPC callers to import a module that only constructs spec values.
 * Registration happens when `.implement(...)` is invoked.
 *
 * @since 1.5.0
 * @category models
 */
export type AgentSpec<
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  M extends AgentCommon.AgentMode = AgentCommon.AgentMode,
  F extends ConfigFields = never,
  S extends SnapshotDef = never,
> = AgentMetadata<C, Methods, M, F, S> & {
  readonly client: AgentClient<C, Methods, M, F>
  readonly [bindAgentId]: AgentIdBinding<RemoteAgent<Methods>>[typeof bindAgentId]
  /**
   * Attach an implementation to the spec and eagerly register the agent
   * with the runtime. Returns an {@link ImplementedAgent} that exposes
   * the same {@link AgentClient} instance as the spec.
   *
   * Calling `implement` twice on the same spec — or on two specs that
   * share the same `name` — surfaces a {@link DuplicateAgentNameError}
   * via the same deferred-error path as today's eager `defineAgent`
   * (stashed in {@link pendingRegistrationErrors}, re-emitted from
   * {@link dispatchDiscoverAgentTypes}).
   */
  readonly implement: <State>(
    implementation: AgentImpl<C, Methods, State, F, S>,
  ) => ImplementedAgent<C, Methods, M, F, S>
}

/**
 * The value returned by {@link AgentSpec.implement}: the canonical
 * {@link AgentMetadata} plus the same `client` reference the spec
 * exposes, and a `spec` back-reference so consumers can reach the
 * original spec without storing it in a separate top-level binding.
 *
 * Notably, an `ImplementedAgent` does NOT expose `implement(...)`
 * itself — this prevents accidental double-registration at the type
 * level.
 *
 * @since 1.5.0
 * @category models
 */
export type ImplementedAgent<
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  M extends AgentCommon.AgentMode,
  F extends ConfigFields = never,
  S extends SnapshotDef = never,
> = AgentMetadata<C, Methods, M, F, S> & {
  readonly client: AgentClient<C, Methods, M, F>
  readonly [bindAgentId]: AgentIdBinding<RemoteAgent<Methods>>[typeof bindAgentId]
  readonly spec: AgentSpec<C, Methods, M, F, S>
}

/**
 * Define an agent type and build a typed RPC client for it WITHOUT
 * registering the agent with the runtime.
 *
 * **Why the split**
 *
 * The returned {@link AgentSpec} is safe to import from modules whose
 * only job is to make remote calls to this agent type via
 * `spec.client.*`. Importing a spec module does not pull in the
 * implementation code or trigger any registration side effect on the
 * host. Registration happens when {@link AgentSpec.implement} is
 * called — typically from the component's entry point.
 *
 * **Canonicalization**
 *
 * `defineAgent` shallow-clones and freezes the supplied metadata
 * (top-level object, `constructorParams`, `methods`) so that the
 * spec's `client` (built immediately) and any later
 * `spec.implement(...)` registration always agree on the same view of
 * the metadata. Mutating the original user-supplied literal after
 * `defineAgent` returns has no effect on the spec.
 *
 * **Compile-time guarantees on the `http` field**
 *
 * When at least one method in `methods` declares an `http` array of
 * endpoints, the agent's `http: Http.mount(...)` field becomes
 * *required* — `tsc` rejects the call site with "Property 'http' is
 * missing" when it is omitted. When no method declares HTTP
 * endpoints, `http` remains optional, matching the runtime "any
 * endpoints declared" check in `validateAgentHttp`.
 *
 * When `http` IS supplied, two additional type-level constraints
 * apply to it:
 *
 * - On key mounts, every constructor parameter in `id` must appear as
 *   a `{var}` segment in the mount path; missing vars surface as an
 *   `Invalid<"mount path missing var '…'">` carrier on the assigned
 *   {@link MountDefCovering} type.
 * - Every `{var}` in the optional `webhookSuffix` must match a
 *   constructor-parameter name AND must be statically eligible for
 *   binding (i.e. NOT a {@link Multimodal} or {@link ElementSpec}
 *   carrier — see {@link BindableKeys}); violations surface as a
 *   {@link WebhookVarsValid} carrier with a readable reason string.
 *
 * Trivial path-shape rules and per-endpoint duplicate-binding /
 * case-fold / bodyless-unbound checks fire earlier — at the
 * `Http.mount(...)` / `Http.get(...)` / `method({ http: [...] })`
 * call sites.
 *
 * **Runtime fallbacks (defence-in-depth)**
 *
 * Full string-bindability of mount-path / webhook-suffix vars,
 * the brace-balance check, the var-name regex, and any
 * configuration whose path string was supplied as a non-literal
 * `string` value still run inside `validateAgentHttp` /
 * `validateMount` / `validateEndpoint` and surface as `HttpRouteError`
 * from `spec.implement(...)`.
 *
 * **Validation-error reporting**
 *
 * Validation failures from a later `spec.implement(...)` call (i.e.
 * `UnsupportedSchemaError`, `HttpRouteError`, `InvalidSnapshotError`,
 * `DuplicateAgentNameError`, or any other typed failure / defect)
 * are NOT thrown synchronously. Instead the failure is captured in
 * {@link pendingRegistrationErrors} and re-emitted as a typed
 * `golem:core/types@2.0.0.agent-error` (`invalid-type` variant)
 * thrown from the WIT-exported
 * {@link dispatchDiscoverAgentTypes} host call. This lets the
 * Golem CLI's metadata-extraction step surface misconfigurations
 * as proper structured diagnostics rather than as a WASM
 * instantiation crash. The returned {@link ImplementedAgent} value
 * is still constructed so that other modules importing the agent
 * keep working — any subsequent `initialize` / `invoke` against the
 * un-registered type still fails at the dispatcher with the usual
 * "unknown agent" error.
 *
 * @see {@link registerAgent} for the lower-level registration-only
 *      entry point (Effect-typed failures).
 *
 * @since 1.5.0
 * @category constructors
 */
export const defineAgent = <
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  M extends AgentCommon.AgentMode = "durable",
  F extends ConfigFields = never,
  S extends SnapshotDef = never,
  MV extends string = BindableKeys<C>,
  WV extends string = never,
>(
  metadata: AgentMetadata<C, Methods, M, F, S, MV, WV> &
    AgentHttpRequirement<C, Methods, MV, WV> &
    RejectLiveValues<{ id: MethodInput<C> }>,
): AgentSpec<C, Methods, M, F, S> => {
  // Canonicalize: shallow-clone the top-level object and the two
  // nested containers, then freeze them so the spec is immutable from
  // the caller's perspective. This closes the mutation window between
  // spec construction (which `clientFor` reads from) and
  // `.implement(...)` (which `registerAgent` re-reads from later).
  const canonicalId = Object.freeze({ ...metadata.id }) as C
  const canonicalMethods = Object.freeze({ ...metadata.methods }) as Methods
  const canonical = Object.freeze({
    ...metadata,
    id: canonicalId,
    methods: canonicalMethods,
  }) as AgentMetadata<C, Methods, M, F, S, MV, WV>

  // Build the typed RPC client once from the canonical metadata. The
  // same reference is shared between the spec and any
  // `ImplementedAgent` produced by `spec.implement(...)` below.
  const sharedClient = clientFor(canonical as unknown as AgentMetadata<C, Methods, M, F>)
  const sharedBinding = bindingFor(canonical as unknown as AgentMetadata<C, Methods, M, F>)
  // `implement` is created as a closure rather than a prototype method
  // so the generics inferred by `defineAgent` (C, Methods, M, F, S)
  // flow into the constructor parameter shape without requiring the
  // user to re-state them.
  //
  // `.implement(...)` is single-shot per spec — the `consumed` flag is
  // set on the first call regardless of whether registration succeeded
  // or pushed a deferred error. A second call always becomes a deferred
  // {@link DuplicateAgentNameError} so a flaky retry loop cannot leak
  // additional registrations or accumulate stacked errors.
  let consumed = false
  const implement = <State>(
    implementation: AgentImpl<C, Methods, State, F, S>,
  ): ImplementedAgent<C, Methods, M, F, S> => {
    if (consumed) {
      pendingRegistrationErrors.push({
        agentName: canonical.name,
        cause: Cause.fail(new DuplicateAgentNameError(canonical.name)),
      })
    } else {
      consumed = true
      // The caller-side `AgentHttpRequirement` intersection is already
      // satisfied at the `defineAgent` call site; re-introduce it here
      // for `registerAgent`'s strictly-typed input.
      const metadataForRegistration = canonical as AgentMetadata<C, Methods, M, F, S, MV, WV> &
        AgentHttpRequirement<C, Methods, MV, WV>
      const exit = Effect.runSyncExit(registerAgent(metadataForRegistration, implementation))
      if (Exit.isFailure(exit)) {
        pendingRegistrationErrors.push({ agentName: canonical.name, cause: exit.cause })
      }
    }
    // Erase the `MV` / `WV` mount-vars phantoms — the public
    // {@link ImplementedAgent} surfaces only the user-visible fields.
    return Object.freeze({
      ...canonical,
      client: sharedClient,
      [bindAgentId]: sharedBinding[bindAgentId],
      spec,
    }) as unknown as ImplementedAgent<C, Methods, M, F, S>
  }

  // Erase the `MV` / `WV` phantoms as above; the public
  // {@link AgentSpec} surface is generic only over the user-visible
  // parameters.
  const spec = Object.freeze({
    ...canonical,
    client: sharedClient,
    [bindAgentId]: sharedBinding[bindAgentId],
    implement,
  }) as unknown as AgentSpec<C, Methods, M, F, S>
  return spec
}

interface CompiledAgent {
  readonly name: string
  /**
   * The agent's metadata, type-erased over its generics. Carries every
   * field except the implementation (`impl` lives in its own slot).
   */
  readonly metadata: AgentMetadata<
    MethodParams,
    Record<string, AnyMethodSpec>,
    AgentCommon.AgentMode,
    never,
    SnapshotDef
  >
  /**
   * The user-supplied constructor effect, supplied to {@link registerAgent}
   * alongside the metadata. Called by {@link dispatchInitialize} and
   * {@link dispatchLoadSnapshot} with the decoded constructor input.
   */
  readonly impl: AgentImpl<MethodParams, Record<string, AnyMethodSpec>, unknown, never, SnapshotDef>
  readonly constructorCodec: Pick<CompiledInputCodec, "decode">
  readonly methodCodecs: ReadonlyMap<
    string,
    Pick<
      MethodCodec<MethodParams, MethodSuccess, Schema.Top>,
      "encodeOutput" | "errorWrapped" | "successVoid" | "readOnly"
    > & { readonly inputCodec: Pick<CompiledInputCodec, "decode"> }
  >
  readonly agentType: AgentCommon.AgentType
  /** Compiled config bundle when `metadata.config` is set; `null` otherwise. */
  readonly compiledConfig: Pick<CompiledConfig, "buildShape"> | null
  /** Compiled snapshot bundle when `metadata.snapshot` is set; `null` otherwise. */
  readonly compiledSnapshot: CompiledSnapshot | null
}

/** Module-level registry of compiled agents, keyed by `typeName`. */
const registry = new Map<string, CompiledAgent>()

/**
 * Validation failures captured by {@link defineAgent} (i.e. typed
 * failures or defects from {@link registerAgent} — invalid schemas,
 * malformed HTTP routes, malformed snapshot config, duplicate agent
 * names, etc.). These are deliberately NOT thrown at module-import
 * time; instead they are surfaced from the WIT-exported
 * `discover-agent-types` host call as a typed `AgentError` so that
 * tooling (e.g. the Golem CLI's metadata-extraction pass) can present
 * them as structured diagnostics rather than as a WASM instantiation
 * crash.
 */
const pendingRegistrationErrors: Array<{
  readonly agentName: string
  readonly cause: Cause.Cause<unknown>
}> = []

/**
 * Raised by {@link registerAgent} when an agent type name is registered
 * more than once in the same component. The SDK rejects the second
 * registration fail-fast rather than silently overwriting the earlier
 * definition, because two `defineAgent` calls sharing a `name` would
 * otherwise leave `discoverAgentTypes` / `initialize` operating on
 * whichever module happened to be imported last.
 *
 * `defineAgent` does NOT throw this error synchronously: it stashes
 * the failure in {@link pendingRegistrationErrors} and re-emits it as
 * a typed `agent-error` (`invalid-type` variant) from
 * {@link dispatchDiscoverAgentTypes} so the host / CLI can surface
 * the conflict as a structured diagnostic.
 *
 * @since 1.5.0
 * @category errors
 */
export class DuplicateAgentNameError {
  readonly _tag = "DuplicateAgentNameError"
  readonly message: string
  constructor(readonly agentName: string) {
    this.message = `DuplicateAgentNameError: an agent named '${agentName}' is already registered in this component`
  }
}

/**
 * Register an agent metadata + implementation pair with the runtime.
 * Pure schema-walking work for the metadata side — `impl` is captured
 * but NOT executed here; no per-instance state is created. Safe to
 * call at deploy time for type discovery.
 *
 * Surfaces validation failures as typed Effect failures, unlike the
 * chained `defineAgent(...).implement(...)` form, which defers them
 * to {@link dispatchDiscoverAgentTypes}.
 *
 * @see {@link defineAgent} for the chained-API shorthand that additionally
 *      builds a typed RPC client.
 *
 * @since 1.5.0
 * @category constructors
 */
export const registerAgent = <
  C extends MethodParams,
  Methods extends Record<string, AnyMethodSpec>,
  M extends AgentCommon.AgentMode = AgentCommon.AgentMode,
  F extends ConfigFields = never,
  S extends SnapshotDef = never,
  MV extends string = BindableKeys<C>,
  WV extends string = never,
  State = unknown,
>(
  metadata: AgentMetadata<C, Methods, M, F, S, MV, WV> & AgentHttpRequirement<C, Methods, MV, WV>,
  impl: AgentImpl<C, Methods, State, F, S>,
  routerHttp?: CompiledHttp,
): Effect.Effect<
  void,
  UnsupportedSchemaError | HttpRouteError | InvalidSnapshotError | DuplicateAgentNameError
> =>
  Effect.gen(function* () {
    if (registry.has(metadata.name)) {
      return yield* Effect.fail(new DuplicateAgentNameError(metadata.name))
    }

    const constructorCodec = yield* compileParamBindings(
      `${metadata.name} constructor`,
      metadata.id,
    )

    const methodCodecs = new Map<string, MethodCodec<MethodParams, MethodSuccess, Schema.Top>>()
    const methodHttpInputs: Array<MethodHttpInput> = []
    for (const [methodName, spec] of Object.entries(metadata.methods)) {
      const mc = (yield* compileMethodSpec(methodName, spec)) as MethodCodec<
        MethodParams,
        MethodSuccess,
        Schema.Top
      >
      methodCodecs.set(methodName, mc)
      methodHttpInputs.push({
        name: methodName,
        params: Object.fromEntries(
          Object.entries(spec.input).filter(
            ([name]) =>
              mc.inputSchema.tag !== "parameters" ||
              mc.inputSchema.val.some(
                (field) => field.name === name && field.source.tag === "user-supplied",
              ),
          ),
        ),
        endpoints: spec.http ?? [],
        nonStringBindableParams: collectNonStringBindableParams(spec.input),
        stringBindableParams: collectStringBindableParams(spec.input),
        queryOrHeaderBindableParams: collectQueryOrHeaderBindableParams(spec.input),
        ...collectHttpQueryParams(mc.inputCodec.graph),
        usesStreams: mc.schemaGraph.typeNodes.some((node) => node.body.tag === "stream-type"),
      })
    }

    // Validate + compile HTTP routes (mount + per-method endpoints).
    if (
      metadata.http?.agentIdBinding &&
      (metadata.mode === "ephemeral" || metadata.http.phantomAgent)
    ) {
      return yield* Effect.fail(
        new HttpRouteError("Agent ID bindings require a regular durable agent"),
      )
    }
    if (
      metadata.http?.exposeFiles?.length &&
      (metadata.mode === "ephemeral" || metadata.http.phantomAgent)
    ) {
      return yield* Effect.fail(
        new HttpRouteError("File exposure requires a regular durable non-phantom agent"),
      )
    }
    const compiledHttp =
      routerHttp ??
      (yield* validateAgentHttp({
        agentName: metadata.name,
        mount: metadata.http,
        constructorParamNames: Object.keys(metadata.id),
        nonStringBindableConstructorParams: collectNonStringBindableParams(metadata.id),
        stringBindableConstructorParams: collectStringBindableParams(metadata.id),
        methods: methodHttpInputs,
      }))

    let compiledConfig: Pick<CompiledConfig, "graphs" | "declarations" | "buildShape"> | null = null
    if (metadata.config !== undefined) compiledConfig = yield* metadata.config.__compile()
    const graphs: SchemaGraph[] = [
      constructorCodec.graph,
      ...Array.from(methodCodecs.values(), (codec) => codec.graph),
      ...(compiledConfig?.graphs ?? []),
    ]
    const encoder = new GraphEncoder(mergeGraphDefs(graphs))
    const inputSchema = <P extends MethodParams>(
      codec: Pick<CompiledInputCodec<P>, "graph" | "inputSchema">,
    ): AgentCommon.InputSchema => {
      const fields = codec.graph.root.body.tag === "record" ? codec.graph.root.body.fields : []
      return {
        ...codec.inputSchema,
        val: codec.inputSchema.val.map((field, index) => ({
          ...field,
          schema: encoder.encodeType(fields[index]!.body),
        })),
      }
    }

    // Now build the AgentMethod records, attaching the compiled
    // httpEndpoint list per method.
    const agentMethods: Array<AgentCommon.AgentMethod> = []
    for (const [methodName, spec] of Object.entries(metadata.methods)) {
      const mc = methodCodecs.get(methodName)!
      const eps = compiledHttp.endpoints.get(methodName) ?? []
      agentMethods.push({
        name: methodName,
        description: spec.description ?? "",
        httpEndpoint: [...eps],
        promptHint: spec.promptHint,
        inputSchema: inputSchema(mc),
        outputSchema:
          mc.outputCodec === undefined
            ? { tag: "unit" }
            : { tag: "single", val: encoder.encodeType(mc.outputCodec.graph.root) },
        readOnly: mc.readOnly,
      })
    }

    const configDeclarations =
      compiledConfig?.declarations(
        compiledConfig.graphs.map((graph) => encoder.encodeType(graph.root)),
      ) ?? []

    let compiledSnapshot: CompiledSnapshot | null = null
    let snapshotting: AgentCommon.Snapshotting = { tag: "disabled" }
    if (metadata.snapshotting !== undefined) {
      if (metadata.mode === "ephemeral") {
        return yield* Effect.fail(
          new InvalidSnapshotError(
            `agent '${metadata.name}' is ephemeral and declares snapshotting, but ephemeral ` +
              "agents take no snapshots. Remove the snapshotting option or make the agent durable.",
          ),
        )
      }
      const def = metadata.snapshotting
      if (def._tag !== "RuntimeImageSnapshotDef") {
        const cs = yield* compileSnapshot(metadata.name, def)
        if (
          cs.kind === "multipart" &&
          (typeof impl.snapshot?.save !== "function" ||
            typeof impl.snapshot?.restore !== "function")
        ) {
          return yield* Effect.fail(
            new InvalidSnapshotError(
              `agent '${metadata.name}' multipart snapshot requires save and restore strategies`,
            ),
          )
        }
        compiledSnapshot = cs
      }
      snapshotting = {
        tag: "enabled",
        val: yield* snapshottingToWit(metadata.name, def, isCustomStrategy(impl.snapshot)),
      }
    }

    let a2a: AgentCommon.A2aDetails | undefined
    if (metadata.a2a !== undefined) {
      const handler = metadata.a2a.handler
      const mc = methodCodecs.get(handler)
      if (mc === undefined) {
        return yield* Effect.fail({
          _tag: "UnsupportedSchemaError",
          reason: `agent '${metadata.name}' declares A2A handler '${handler}', but it has no method with that name`,
        } as UnsupportedSchemaError)
      }
      const root = mc.inputCodec.graph.root
      const fields = root.body.tag === "record" ? root.body.fields : []
      if (fields.length !== 1 || fields[0]!.body.metadata.role?.tag !== "standard-multimodal") {
        return yield* Effect.fail({
          _tag: "UnsupportedSchemaError",
          reason: `agent '${metadata.name}' A2A handler '${handler}' must take exactly one Multimodal.standard() input`,
        } as UnsupportedSchemaError)
      }
      a2a = {
        handler,
        accepts: [...(metadata.a2a.accepts ?? [])],
        produces: [...(metadata.a2a.produces ?? [])],
        skills: (metadata.a2a.skills ?? []).map((skill) => ({
          id: skill.id,
          name: skill.name,
          description: skill.description,
          tags: [...(skill.tags ?? [])],
          examples: [...(skill.examples ?? [])],
        })),
      }
    }

    const agentType: AgentCommon.AgentType = {
      typeName: metadata.name,
      kind: routerHttp ? "http-router" : "regular",
      description: metadata.description ?? "",
      sourceLanguage: "typescript",
      schema: encoder.finish(),
      constructor: {
        name: undefined,
        description: "",
        promptHint: metadata.promptHint,
        inputSchema: inputSchema(constructorCodec),
      },
      methods: agentMethods,
      dependencies: [...(metadata.dependencies ?? [])],
      mode: metadata.mode ?? "durable",
      serial: true,
      httpMount: compiledHttp.mount,
      snapshotting,
      config: [...configDeclarations],
      a2a,
    }

    registry.set(metadata.name, {
      name: metadata.name,
      metadata: metadata as unknown as AgentMetadata<
        MethodParams,
        Record<string, AnyMethodSpec>,
        AgentCommon.AgentMode,
        never,
        SnapshotDef
      >,
      impl: impl as unknown as AgentImpl<
        MethodParams,
        Record<string, AnyMethodSpec>,
        unknown,
        never,
        SnapshotDef
      >,
      constructorCodec: constructorCodec as CompiledInputCodec,
      methodCodecs,
      agentType,
      compiledConfig,
      compiledSnapshot,
    })
  })

const collectHttpQueryParams = (graph: SchemaGraph) => {
  const queryBindableParams = new Set<string>()
  const streamParams = new Set<string>()
  const bindable = (type: SchemaType, collections = true): boolean => {
    const shape = resolveShapeType(graph, type)
    if (!shape) return false
    switch (shape.tag) {
      case "bool":
      case "s8":
      case "s16":
      case "s32":
      case "s64":
      case "u8":
      case "u16":
      case "u32":
      case "u64":
      case "f32":
      case "f64":
      case "char":
      case "string":
      case "enum":
        return true
      case "option":
        return collections && bindable(shape.element)
      case "list":
        return collections && bindable(shape.element, false)
      case "map":
        return collections && bindable(shape.key, false) && bindable(shape.value, false)
      default:
        return false
    }
  }
  const root = resolveShapeType(graph, graph.root)
  if (root?.tag === "record") {
    for (const field of root.fields) {
      if (bindable(field.body)) queryBindableParams.add(field.name)
      if (resolveShapeType(graph, field.body)?.tag === "stream") streamParams.add(field.name)
    }
  }
  return { queryBindableParams, streamParams }
}

const collectNonStringBindableParams = (
  params: Readonly<Record<string, unknown>>,
): ReadonlySet<string> => {
  const out = new Set<string>()
  for (const [name, p] of Object.entries(params)) {
    if (isMultimodal(p) || isElementSpec(p)) {
      out.add(name)
    }
  }
  return out
}

const collectStringBindableParams = (
  params: Readonly<Record<string, unknown>>,
): ReadonlySet<string> => collectBindableParams(params, isStringBindableSchema)

const collectQueryOrHeaderBindableParams = (
  params: Readonly<Record<string, unknown>>,
): ReadonlySet<string> => collectBindableParams(params, isQueryOrHeaderBindableSchema)

const collectBindableParams = (
  params: Readonly<Record<string, unknown>>,
  isBindable: (schema: Schema.Top) => boolean,
): ReadonlySet<string> => {
  const out = new Set<string>()
  for (const [name, p] of Object.entries(params)) {
    if (isMultimodal(p) || isElementSpec(p)) continue
    // Only Schema.Top values can be string-bindable.
    if (Schema.isSchema(p)) {
      if (isBindable(p as Schema.Top)) {
        out.add(name)
      }
    }
  }
  return out
}

/** The currently-initialised agent in this container, if any. */
interface ActiveAgent {
  readonly name: string
  readonly scope: Scope.Closeable
  readonly handlers: Readonly<Record<string, Handler<AnyMethodSpec>>>
  /**
   * Captured per-instance snapshot binding when the agent declared a
   * `snapshot` field; `null` otherwise. Read by `dispatchSaveSnapshot`
   * and written-through by `dispatchLoadSnapshot`.
   */
  readonly snapshot: BoundSnapshot | null
  readonly state: unknown
}

let activeAgent: ActiveAgent | null = null

/**
 * Close the active agent's scope (if any) so the next test can call
 * `initialize` again. The registry of `defineAgent`-registered types
 * is left intact (those are populated at module import time).
 *
 * @internal
 * @since 1.5.0
 */
export const __resetAgents = async (): Promise<void> => {
  if (activeAgent !== null) {
    await Effect.runPromise(Scope.close(activeAgent.scope, Exit.void))
    activeAgent = null
  }
  pendingRegistrationErrors.length = 0
}

/** Decode an incoming constructor-input `DataValue` into a record of
 *  decoded parameter values, in the same way both `initialize` and
 *  `load` need to. */
const decodeConstructorInput = async (
  compiled: CompiledAgent,
  input: CoreTypes.SchemaValueTree,
): Promise<Record<string, unknown>> => {
  return await runUserPromise(compiled.constructorCodec.decode(input))
}

/**
 * Open a fresh scope, run `impl` with the invocation context and the config
 * service, and return the resulting handlers + (optional) bound
 * snapshot. Used by both `dispatchInitialize` and `dispatchLoadSnapshot`
 * so the two share a single code path for everything except how state
 * is restored after `impl` returns.
 */
const initAgentInstance = async (
  agentTypeName: string,
  compiled: CompiledAgent,
  constructorInput: Record<string, unknown>,
  restoration?: {
    readonly saved: unknown
    readonly restoreDatabases: (bound: BoundSnapshot) => void
  },
): Promise<{
  scope: Scope.Closeable
  handlers: Record<string, Handler<AnyMethodSpec>>
  snapshot: BoundSnapshot | null
  configShape: unknown
  state: unknown
}> => {
  let snapshot: BoundSnapshot | null = null

  const scope = await Effect.runPromise(Scope.make())
  let handlers: Record<string, Handler<AnyMethodSpec>>
  let state: unknown
  let configShape: unknown = undefined
  try {
    if (compiled.compiledConfig !== null) {
      configShape = await runUserPromise(compiled.compiledConfig.buildShape())
    }
    const stateProgram =
      restoration === undefined
        ? compiled.impl.init(constructorInput)
        : compiled.impl.snapshot === undefined
          ? Effect.succeed(restoration.saved)
          : compiled.impl.snapshot.restore(
              restoration.saved as never,
              nonEnumerableAliases(
                {
                  id: constructorInput,
                  agentId: await runUserPromise(SelfAgentId),
                  get actorId() {
                    return this.agentId
                  },
                  config: configShape as never,
                },
                "actorId",
              ),
            )
    let program = Effect.gen(function* () {
      const state = yield* stateProgram
      if (compiled.compiledSnapshot !== null) {
        snapshot = createSnapshot(
          agentTypeName,
          compiled.compiledSnapshot,
          compiled.impl.snapshot?.databases?.(state),
        )
        if (restoration !== undefined) {
          restoration.restoreDatabases(snapshot)
        }
      }
      const produced = compiled.impl.methods(state)
      const handlers = Effect.isEffect(produced) ? yield* produced : produced
      return { state, handlers }
    }).pipe(provideInvocationContext)
    if (compiled.compiledConfig !== null && compiled.metadata.config !== undefined) {
      program = program.pipe(
        // The config class is a Context.Service tag (Self/Identifier
        // resolved via the user's `defineConfig`-class declaration). We
        // erase the static generics here because the dispatcher works
        // generically over every registered agent.
        Effect.provideService(compiled.metadata.config as never, configShape as never),
      )
    }
    // Use `Scope.provide` (NOT `Scope.use`) — the latter auto-closes
    // the scope when `program` finishes, which would tear down any
    // resources `impl` opened (e.g. SqliteClient handles) before the
    // agent's first method invocation.
    const built = await runUserPromise(Scope.provide(program, scope))
    handlers = built.handlers
    state = built.state
  } catch (e) {
    // Initialization failed; close the scope to release anything that
    // managed to be acquired before the failure.
    await Effect.runPromise(Scope.close(scope, Exit.void))
    throw e
  }

  return { scope, handlers, snapshot, configShape, state: state! }
}

/**
 * Implementation of `agent-guest.guest.initialize`.
 *
 * @since 1.5.0
 * @category runtime hooks
 */
export const dispatchInitialize = async (
  agentTypeName: string,
  input: CoreTypes.SchemaValueTree,
): Promise<void> => {
  const compiled = registry.get(agentTypeName)
  if (!compiled) {
    throw new Error(
      `unknown agent: ${agentTypeName}; registered: ${[...registry.keys()].join(", ") || "<none>"}`,
    )
  }
  if (activeAgent !== null) {
    throw new Error(`agent already initialized in this container: ${activeAgent.name}`)
  }

  const constructorInput = await decodeConstructorInput(compiled, input)
  const { scope, handlers, snapshot, state } = await initAgentInstance(
    agentTypeName,
    compiled,
    constructorInput,
  )

  activeAgent = { name: agentTypeName, scope, handlers, snapshot, state }
}

/**
 * Implementation of `agent-guest.guest.invoke`.
 *
 * @since 1.5.0
 * @category runtime hooks
 */
export const dispatchInvoke = async (
  methodName: string,
  input: CoreTypes.SchemaValueTree,
): Promise<CoreTypes.SchemaValueTree | undefined> => {
  if (activeAgent === null) {
    throw new Error(`agent is not initialized; cannot invoke ${methodName}`)
  }
  const compiled = registry.get(activeAgent.name)!
  const mc = compiled.methodCodecs.get(methodName)
  if (!mc) {
    throw new Error(
      `unknown method '${methodName}' on agent '${activeAgent.name}'; available: ${[...compiled.methodCodecs.keys()].join(", ") || "<none>"}`,
    )
  }
  const handler = activeAgent.handlers[methodName]
  if (!handler) {
    throw new Error(
      `agent '${activeAgent.name}' did not provide an implementation for '${methodName}'`,
    )
  }
  // Provide the per-call invocation context as an Effect service so handler
  // bodies can read the *current* caller via `yield* InvocationContext` (which
  // may differ from the caller of `initialize`). The host is asked for the
  // caller only when a handler reads it. The optional config service is rebuilt fresh per
  // invocation: regular fields are memoized for the duration of THIS
  // call only; secret fields are never cached.
  let program = invokeWireValue(
    mc.inputCodec,
    mc.encodeOutput,
    {
      errorWrapped: mc.errorWrapped,
      successVoid: mc.successVoid,
    },
    (decoded) =>
      Effect.suspend(() => handler(decoded)).pipe(
        Effect.catchCause((cause) => {
          // Declared failures remain result values. Interruption stays separate
          // from application errors for cooperative cancellation.
          if (Cause.hasInterrupts(cause) || (mc.errorWrapped && !Cause.hasDies(cause))) {
            return Effect.failCause(cause)
          }
          return Effect.die({
            tag: "custom-error",
            val: typedSchemaValueToWit({
              graph: { defs: new Map(), root: t.string() },
              value: v.string(Cause.pretty(cause)),
            }),
          } satisfies CoreTypes.AgentError)
        }),
      ),
    input,
  ).pipe(provideInvocationContext)
  if (compiled.compiledConfig !== null && compiled.metadata.config !== undefined) {
    const shape = await runUserPromise(compiled.compiledConfig.buildShape())
    program = program.pipe(Effect.provideService(compiled.metadata.config as never, shape as never))
  }
  if (compiled.agentType.kind === "http-router") {
    const scope = Scope.makeUnsafe()
    const handler = compiled.agentType.methods.find((method) => method.name === methodName)
    const transfersScope = handler?.httpEndpoint.some(
      (endpoint) => endpoint.httpMethod.tag === "any",
    )
    return await runUserPromise(
      program.pipe(
        Scope.provide(scope),
        Effect.onExit((exit) =>
          !transfersScope || Exit.isFailure(exit) ? Scope.close(scope, exit) : Effect.void,
        ),
      ),
    )
  }
  return await runUserPromise(program)
}

/**
 * Implementation of `agent-guest.guest.discoverAgentTypes`.
 *
 * @since 1.5.0
 * @category runtime hooks
 */
export const dispatchDiscoverAgentTypes = (): Array<AgentCommon.AgentType> => {
  if (pendingRegistrationErrors.length > 0) {
    throw makeRegistrationAgentError(pendingRegistrationErrors)
  }
  return Array.from(registry.values()).map((c) => c.agentType)
}

/**
 * Render the stashed `defineAgent` registration failures as the
 * `invalid-type` variant of the WIT
 * `golem:core/types@2.0.0.agent-error` ADT — that's the closest
 * variant to "this component's declared agent types could not be
 * built". The `val` string concatenates one section per failing agent
 * (the agent name, plus `Cause.pretty` of its underlying Effect
 * cause), giving the Golem CLI / host a human-readable diagnostic
 * payload while staying within the host-defined `string`-typed
 * variant.
 */
const makeRegistrationAgentError = (
  errors: ReadonlyArray<{ readonly agentName: string; readonly cause: Cause.Cause<unknown> }>,
): CoreTypes.AgentError => {
  const sections = errors.map(
    ({ agentName, cause }) => `agent '${agentName}': ${Cause.pretty(cause)}`,
  )
  const header =
    errors.length === 1
      ? "effect-golem: 1 agent registration error"
      : `effect-golem: ${errors.length} agent registration errors`
  const message = `${header}\n${sections.join("\n")}`
  return { tag: "invalid-type", val: message }
}

/**
 * Implementation of `agent-guest.guest.getDefinition`.
 *
 * @since 1.5.0
 * @category runtime hooks
 */
export const dispatchGetDefinition = (): AgentCommon.AgentType => {
  if (activeAgent === null) {
    throw new Error("agent is not initialized; cannot get definition")
  }
  return registry.get(activeAgent.name)!.agentType
}

// ---------------------------------------------------------------------------
// Snapshotting dispatchers
// ---------------------------------------------------------------------------

/**
 * Resolve the `SqliteHostExtClient` impl out of the production
 * {@link userRuntimeLayer} synchronously. `userRuntime.runSync` is
 * safe here because the underlying layers (`SqliteHostExtLive` etc.)
 * are pure `Layer.succeed`s — no async work happens during resolution.
 */
const resolveSqliteHostExtSync = (): {
  serializeDatabaseSync: (db: DatabaseSync) => Uint8Array
  restoreDatabaseSync: (db: DatabaseSync, bytes: Uint8Array) => void
  isAutocommitDatabaseSync: (db: DatabaseSync) => boolean
} =>
  userRuntime.runSync(
    Effect.gen(function* () {
      const ext = yield* SqliteHostExtClient
      return {
        serializeDatabaseSync: ext.serializeDatabaseSync,
        restoreDatabaseSync: ext.restoreDatabaseSync,
        isAutocommitDatabaseSync: ext.isAutocommitDatabaseSync,
      }
    }),
  )

/** Validate the same managed-connection restrictions during save and restoration. */
const snapshotDatabaseLocation = (
  agentName: string,
  name: string,
  handle: DatabaseSync,
  sqliteExt: ReturnType<typeof resolveSqliteHostExtSync>,
): string | null => {
  if (!handle.isOpen)
    throw new SnapshotEnvelopeError(`agent '${agentName}' database '${name}' is closed`)
  if (!sqliteExt.isAutocommitDatabaseSync(handle))
    throw new SnapshotDatabaseNotInAutocommitError(agentName, name)
  const rows = handle.prepare("PRAGMA database_list").all()
  const extra = rows
    .map((row) => String(Array.isArray(row) ? row[1] : row.name))
    .filter((schema) => schema !== "main" && schema !== "temp")
  if (extra.length > 0) throw new SnapshotDatabaseHasAttachmentsError(agentName, name, extra)
  return handle.location()
}

/** Rebuild the connection cache before recorded suffix replay begins. */
const warmSnapshotDatabase = (
  handle: DatabaseSync,
  fileBacked: boolean,
  sqliteExt: ReturnType<typeof resolveSqliteHostExtSync>,
): void => {
  handle.prepare("SELECT count(*) FROM sqlite_master").get()
  if (!fileBacked) return
  const pragma = (name: string): number => {
    const row = handle.prepare(`PRAGMA ${name}`).get()
    return Number(Array.isArray(row) ? row[0] : row?.[name])
  }
  const pageCount = pragma("page_count")
  const pageSize = pragma("page_size")
  const cacheSize = pragma("cache_size")
  // wasm32 SQLite keeps 88 bytes of page metadata and recycles before the cache limit.
  const limit = cacheSize < 0 ? Math.floor((-cacheSize * 1024) / (pageSize + 88)) : cacheSize
  if (pageCount > 0 && pageCount <= limit - 1) {
    // Discarded read for cache warming, not a captured application snapshot image.
    sqliteExt.serializeDatabaseSync(handle)
  }
}

/**
 * Encode the schema-driven snapshot state and optional SQLite images.
 */
const encodeAutoSnapshot = async (
  agent: ActiveAgent,
  compiled: CompiledAgent,
  snap: Exclude<BoundSnapshot, { kind: "custom" }>,
): Promise<ApiHost.Snapshot> => {
  const saved =
    compiled.impl.snapshot === undefined ? agent.state : await saveSnapshotState(agent, compiled)
  const bundle =
    snap.kind === "multipart"
      ? (saved as import("../Snapshot.js").MultipartSnapshot<unknown>)
      : undefined
  if (snap.kind === "multipart" && !(bundle?.parts instanceof Map)) {
    throw new InvalidSnapshotError(
      `agent '${agent.name}' multipart save must return a state and a Map of parts`,
    )
  }
  const state = bundle === undefined ? saved : bundle.state
  const encoded = await runUserPromise(
    // Snapshot metadata erases schema services. This boundary supplies only HostServices,
    // not arbitrary schema dependencies; the public schema contract does not express that limit.
    // oxlint-disable-next-line effecttsgo/unsafe-effect-type-assertion
    Schema.encodeUnknownEffect(snap.schema)(state) as Effect.Effect<
      unknown,
      Schema.SchemaError,
      HostServices
    >,
  )
  const encodedState = encodeSnapshotState(encoded)
  if (snap.kind === "auto" && snap.declaredDatabases.length === 0) {
    return encodeJsonEnvelope(encodedState)
  }
  const sqliteExt = snap.declaredDatabases.length > 0 ? resolveSqliteHostExtSync() : undefined
  const dbParts: Array<{ name: string; bytes: Uint8Array }> = []
  const fileDatabases: Array<[string, string]> = []
  for (const dbName of snap.declaredDatabases) {
    const handle = snap.databases.get(dbName)
    if (handle === undefined) {
      throw new SnapshotDatabaseMissingPartError(agent.name, dbName, "save")
    }
    const location = snapshotDatabaseLocation(agent.name, dbName, handle, sqliteExt!)
    if (location === null)
      dbParts.push({ name: dbName, bytes: sqliteExt!.serializeDatabaseSync(handle) })
    else fileDatabases.push([dbName, location])
  }
  return encodeMultipartJsonEnvelope(
    encodedState,
    dbParts,
    bundle?.parts,
    snap.declaredDatabases.length > 0 ? Object.fromEntries(fileDatabases) : undefined,
  )
}

/**
 * Implementation of `golem:api/save-snapshot.save`. Reads the active
 * agent's bound snapshot state, encodes it according to the active
 * variant (auto → JSON envelope or multipart/mixed when SQLite databases
 * are declared; custom → binary v2 envelope), and returns the resulting
 * `Snapshot` to the host.
 *
 * @since 1.5.0
 * @category runtime hooks
 */
export const dispatchSaveSnapshot = async (): Promise<ApiHost.Snapshot> => {
  try {
    if (activeAgent === null) {
      throw new Error("agent is not initialized; cannot save snapshot")
    }
    const agent = activeAgent
    const compiled = registry.get(agent.name)!
    if (compiled.compiledSnapshot === null || agent.snapshot === null) {
      throw new Error(
        compiled.metadata.snapshotting?._tag === "RuntimeImageSnapshotDef"
          ? `agent type '${agent.name}' has no snapshot hooks, so it can only have runtime image snapshots`
          : `agent '${agent.name}' did not declare a snapshot definition; the host should not be calling save`,
      )
    }
    const snap = agent.snapshot
    if (snap.kind !== "custom") {
      return await encodeAutoSnapshot(agent, compiled, snap)
    }
    const bytes = await saveSnapshotState(agent, compiled)
    return encodeBinaryEnvelope(bytes as Uint8Array)
  } catch (error) {
    // Both failures and defects decline the save through the WIT result's string error arm.
    throw Predicate.hasProperty(error, "message") && Predicate.isString(error.message)
      ? error.message
      : String(error)
  }
}

/**
 * Run either strategy's save effect with the same services as initialization.
 */
const saveSnapshotState = async (agent: ActiveAgent, compiled: CompiledAgent): Promise<unknown> => {
  let saveProgram = Effect.suspend(() => compiled.impl.snapshot!.save(agent.state)).pipe(
    provideInvocationContext,
    Effect.scoped,
  )
  if (compiled.compiledConfig !== null && compiled.metadata.config !== undefined) {
    const shape = await runUserPromise(compiled.compiledConfig.buildShape())
    saveProgram = saveProgram.pipe(
      Effect.provideService(compiled.metadata.config as never, shape as never),
    )
  }
  return runUserPromise(saveProgram)
}

/**
 * Implementation of `golem:api/load-snapshot.load`. The host calls
 * this *instead of* `agent-guest.guest.initialize` when restoring an
 * agent from a snapshot. We:
 *
 * 1. Read the agent's type name from `GOLEM_AGENT_TYPE`.
 * 2. Decode the envelope to recover user-state bytes, and
 *    decode `constructor` against the constructor schema, as `initialize`
 *    decodes its input.
 * 3. Decode state or run the strategy's restore effect, skipping `init`.
 * 4. Restore SQLite images and construct the shared methods with that state.
 * 5. Mark the agent active so subsequent `invoke`s see the restored
 *    state.
 *
 * @since 1.5.0
 * @category runtime hooks
 */
export const dispatchLoadSnapshot = async (
  snapshot: ApiHost.Snapshot,
  constructor: CoreTypes.SchemaValueTree,
): Promise<void> => {
  if (activeAgent !== null) {
    throw new Error(`agent already initialized in this container: ${activeAgent.name}`)
  }

  // 1. Reading the WASI process env through the `EnvironmentClient` host
  //    service lets tests substitute fakes.
  const env = await runUserPromise(
    Effect.gen(function* () {
      const ec = yield* EnvironmentClient
      return yield* ec.getEnvironment
    }),
  )
  const agentTypeEntry = env.find(([k]) => k === "GOLEM_AGENT_TYPE")
  if (agentTypeEntry === undefined) {
    throw new Error(
      "load-snapshot: GOLEM_AGENT_TYPE is not readable: the agent's permission card must allow env(?agent) @ ?agent : read : GOLEM_AGENT_TYPE",
    )
  }
  const agentTypeName = agentTypeEntry[1]

  const compiled = registry.get(agentTypeName)
  if (!compiled) {
    throw new Error(
      `load-snapshot: unknown agent type '${agentTypeName}'; registered: ${[...registry.keys()].join(", ") || "<none>"}`,
    )
  }
  if (compiled.compiledSnapshot === null) {
    throw new Error(
      compiled.metadata.snapshotting?._tag === "RuntimeImageSnapshotDef"
        ? `load-snapshot: agent type '${agentTypeName}' has no snapshot hooks, so it can only have runtime image snapshots`
        : `load-snapshot: agent '${agentTypeName}' did not declare a snapshot definition`,
    )
  }

  // 2. Decode the envelope.
  const decoded = decodeEnvelope(snapshot)

  let saved: unknown
  if (compiled.compiledSnapshot.kind !== "custom") {
    if (decoded.kind !== "json" && decoded.kind !== "multipart") {
      throw new SnapshotEnvelopeError(
        `agent '${agentTypeName}' expects a JSON snapshot state but received ${snapshot.mimeType}`,
      )
    }
    const config = compiled.compiledSnapshot
    const expectsMultipart = config.kind === "multipart" || config.declaredDatabases.length > 0
    if ((decoded.kind === "multipart") !== expectsMultipart) {
      throw new SnapshotEnvelopeError(
        `agent '${agentTypeName}' expects ${expectsMultipart ? "multipart/mixed" : "JSON"} envelope`,
      )
    }
    if (decoded.kind === "multipart") {
      if (config.kind === "auto" && decoded.parts.size > 0) {
        throw new SnapshotEnvelopeError(
          `agent '${agentTypeName}' simple snapshot cannot restore user parts`,
        )
      }
      const declared = new Set(config.declaredDatabases)
      const received = new Set([
        ...decoded.databases.map((part) => part.name),
        ...Object.keys(decoded.fileDatabases ?? {}),
      ])
      for (const name of received) {
        if (!declared.has(name)) throw new SnapshotDatabaseUnknownPartError(agentTypeName, name)
      }
      for (const name of declared) {
        if (!received.has(name))
          throw new SnapshotDatabaseMissingPartError(agentTypeName, name, "load-envelope")
      }
      if (declared.size > 0 && decoded.fileDatabases === undefined)
        throw new SnapshotEnvelopeError(
          `agent '${agentTypeName}' managed snapshot missing 'fileDatabases'`,
        )
      for (const [name, location] of Object.entries(decoded.fileDatabases ?? {})) {
        if (!existsSync(location))
          throw new SnapshotEnvelopeError(
            `agent '${agentTypeName}' database '${name}' file does not exist at '${location}'`,
          )
      }
    }
    const decodeState = Schema.decodeUnknownEffect(compiled.compiledSnapshot.schema)(
      decodeSnapshotState(decoded.state),
    )
    const state = await runUserPromise(
      // Snapshot metadata erases schema services. Only the cached host context is available here.
      // oxlint-disable-next-line effecttsgo/unsafe-effect-type-assertion
      decodeState as Effect.Effect<unknown, Schema.SchemaError, HostServices>,
    )
    saved =
      config.kind === "multipart" && decoded.kind === "multipart"
        ? { state, parts: decoded.parts }
        : state
  } else {
    if (decoded.kind !== "binary") {
      throw new SnapshotEnvelopeError(
        `agent '${agentTypeName}' expects a binary envelope but received ${snapshot.mimeType}`,
      )
    }
    saved = decoded.userPayload
  }

  const restoreDatabases = (bound: BoundSnapshot): void => {
    if (bound.kind !== "custom") {
      const declared = bound.declaredDatabases
      if (declared.length === 0) {
        if (decoded.kind !== (bound.kind === "multipart" ? "multipart" : "json")) {
          throw new SnapshotEnvelopeError(
            `agent '${agentTypeName}' expects a JSON envelope but received ${snapshot.mimeType}`,
          )
        }
      } else {
        if (decoded.kind !== "multipart") {
          throw new SnapshotEnvelopeError(
            `agent '${agentTypeName}' expects a multipart/mixed envelope (declared databases: ${declared.join(", ")}) but received ${snapshot.mimeType}`,
          )
        }
        const sqliteExt = resolveSqliteHostExtSync()
        // Validate every handle before hydrating any image.
        for (const dbName of declared) {
          const handle = bound.databases.get(dbName)
          if (handle === undefined) {
            throw new SnapshotDatabaseMissingPartError(agentTypeName, dbName, "load-attach")
          }
          const location = snapshotDatabaseLocation(agentTypeName, dbName, handle, sqliteExt)
          const expected = Object.hasOwn(decoded.fileDatabases!, dbName)
            ? decoded.fileDatabases![dbName]
            : null
          if (location !== expected)
            throw new SnapshotEnvelopeError(
              `agent '${agentTypeName}' database '${dbName}' location '${location}' does not match snapshot location '${expected}'`,
            )
        }
        // Hydrate only memory/temp databases; files were restored by the host.
        for (const part of decoded.databases) {
          const handle = bound.databases.get(part.name)!
          sqliteExt.restoreDatabaseSync(handle, part.bytes)
        }
        for (const dbName of declared)
          warmSnapshotDatabase(
            bound.databases.get(dbName)!,
            Object.hasOwn(decoded.fileDatabases!, dbName),
            sqliteExt,
          )
      }
    } else {
      if (decoded.kind !== "binary") {
        throw new SnapshotEnvelopeError(
          `agent '${agentTypeName}' expects a binary envelope but received ${snapshot.mimeType}`,
        )
      }
      // The lifecycle strategy restored the custom state before methods were built.
    }
  }

  // Restore resources and database images before constructing shared methods.
  const constructorInput = await decodeConstructorInput(compiled, constructor)
  const {
    scope,
    handlers,
    snapshot: bound,
    state,
  } = await initAgentInstance(agentTypeName, compiled, constructorInput, {
    saved,
    restoreDatabases,
  })
  activeAgent = {
    name: agentTypeName,
    scope,
    handlers,
    snapshot: bound,
    state,
  }
}
