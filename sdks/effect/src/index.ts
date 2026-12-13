/**
 * @since 1.5.0
 */

// ---------------------------------------------------------------------------
// Public namespace exports.
//
// Every public module is surfaced under its PascalCase name as a namespace —
// `Quota.acquireQuotaToken`, `Snapshot.define`, `Http.mount`, etc. This mirrors
// the convention used by the official `effect` / `@effect/*` packages
// (`Effect.map`, `Layer.provide`, `SqlClient.make`, …).
//
// See also `AGENTS.md` ("Module organisation conventions") for the rules every
// new module must follow.
// ---------------------------------------------------------------------------

/** Actor definition machinery. @since 1.6.0 @category modules */
export * as Actor from "./Actor.js"
/** Actor management. @since 1.6.0 @category modules */
export * as Actors from "./Actors.js"

/**
 * Agent definition machinery. Public surface includes `defineAgent` (also
 * re-exported as a flat alias below), `registerAgent`, and the dispatcher
 * entry points consumed by the generated `agent-guest` shim.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Agent from "./Agent.js"

/** Typed agent IDs: UUIDs that Golem issues. @since 1.6.0 @category modules */
export * as AgentId from "./AgentId.js"

/**
 * Effect-typed wrappers around the agent-management subset of
 * `golem:api/host@1.5.0` (metadata, fork/revert/update, the `GetAgents`
 * pager, and the promise rendezvous).
 *
 * @since 1.5.0
 * @category modules
 */
export * as Agents from "./Agents.js"

/**
 * Effect-typed wrappers around `wasi:blobstore/*` — container CRUD, object
 * I/O, listing as a `Stream`, and a `forSchema` typed view per container.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Blobstore from "./Blobstore.js"

/**
 * Runtime and schema model consumed by generated Effect guest bridges.
 *
 * @since 1.6.0
 * @category modules
 */
export * as Bridge from "./Bridge.js"

/** Generated function client runtime. @since 1.6.0 @category modules */
export * as BridgeFunction from "./BridgeFunction.js"

/**
 * Effect runtime for canonical generated tool clients.
 * @since 1.6.0
 * @category modules
 */
export * as BridgeTool from "./BridgeTool.js"

/**
 * Agent and tool capability declarations.
 *
 * @since 1.6.0
 * @category modules
 */
export * as Capability from "./Capability.js"

/**
 * Typed RPC client proxies attached to each `defineAgent` result.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Client from "./Client.js"

/**
 * `defineConfig` (also re-exported as a flat alias below) plus the
 * `ConfigError` plumbing it produces.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Config from "./Config.js"

/**
 * Canonical WIT datetime schema and lossless conversions to and from JavaScript
 * `Date`, Effect `DateTime`, and epoch milliseconds.
 *
 * @since 1.5.1
 * @category modules
 */
export * as Datetime from "./Datetime.js"

/**
 * Effect-typed wrappers around the execution-mode controls on
 * `golem:api/host@1.5.0` (oplog commit and idempotency-key generation), plus the high-level
 * `wrap` / `wrapInfallible` durable-function combinator.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Durability from "./Durability.js"

/** External Durable Streams readers and producers. @since 1.6.0 @category modules */
export * as DurableStreams from "./DurableStreams.js"

/** Schema-value RPC for callers that only have an agent ID. @since 1.6.0 @category modules */
export * as DynamicClient from "./DynamicClient.js"

/**
 * `Element` schema for tagged primitives inside `Unstructured` payloads.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Element from "./Element.js"

/** Function definitions and clients. @since 1.6.0 @category modules */
export * as Function from "./Function.js"
/** Function reflection. @since 1.6.0 @category modules */
export * as FunctionReflection from "./FunctionReflection.js"
/** Effect workflows (`effect/workflow`) on Golem durable agents. @since 2.0.0 @category modules */
export * as GolemWorkflow from "./GolemWorkflow.js"

/**
 * Declarative HTTP routing metadata exposed via `Http.mount` /
 * `Http.endpoint` / verb shorthands (`Http.get` / `Http.post` / …).
 *
 * @since 1.5.0
 * @category modules
 */
export * as Http from "./Http.js"

/** Real Effect HTTP applications on Golem mounts. @since 1.6.0 @category modules */
export * as HttpRouter from "./HttpRouter.js"

/**
 * Canonical Effect Schema codecs for Golem identifiers such as `Uuid`,
 * `ComponentId`, `AgentId`, `AccountId`, `EnvironmentId`, and `PromiseId`.
 *
 * @since 1.5.1
 * @category modules
 */
export * as Ids from "./Ids.js"

/**
 * The caller of an invocation: `InvocationContext`, `Caller`, `Principal` and `PrincipalRef`.
 *
 * @since 2.0.0
 * @category modules
 */
export * as InvocationContext from "./InvocationContext.js"

/** Typed IDs of agent invocations in the `<agent-id>.<uuid>` text form. @since 1.6.0 @category modules */
export * as InvocationId from "./InvocationId.js"

/**
 * Effect-typed wrappers around the eventually-consistent subset of
 * `wasi:keyvalue@0.1.0` (`eventual` + `eventual-batch`).
 *
 * @since 1.5.0
 * @category modules
 */
export * as KeyValue from "./KeyValue.js"

/**
 * Effect `Logger` backed by `wasi:logging/logging`. The dispatcher installs
 * `Logging.layer` automatically; this module is re-exported for users that
 * want to replace or augment the default wiring.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Logging from "./Logging.js"

/**
 * `method` factory (also re-exported as a flat alias below) plus the
 * method-definition models consumed by `defineAgent`.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Method from "./Method.js"

/**
 * Effect-native tool middleware definitions and runtime hooks.
 *
 * @since 1.6.0
 * @category modules
 */
export * as Middleware from "./Middleware.js"

/**
 * Multipart payloads (text + binary parts) for agent inputs and outputs.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Multimodal from "./Multimodal.js"

/**
 * Effect-typed read and search wrappers around `golem:api/oplog@1.5.0`.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Oplog from "./Oplog.js"

/** Define an oplog processor guest with typed installation config. @since 1.6.0 @category modules */
export * as OplogProcessor from "./OplogProcessor.js"

/**
 * Effect-typed permission-card management over `golem:permissions@0.1.0`:
 * inspection, derivation, scope cards, revocation, installation, the wallet,
 * and kernel introspection.
 *
 * @since 1.6.0
 * @category modules
 */
export * as Permissions from "./Permissions.js"

/** Runtime agent-type discovery. @since 1.6.0 @category modules */
export * as Reflection from "./Reflection.js"

/**
 * Effect-typed wrappers around `golem:quota/types@1.5.0` (`acquireQuotaToken`,
 * `reserve`, `commit`, `withReservation`, `split`, `merge`) plus the Schema
 * codec for sending a `QuotaToken` across an RPC boundary.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Quota from "./Quota.js"

/**
 * Retry-policy DSL — builders for `Predicate` / `Policy` / `NamedPolicy`
 * plus Effect-typed wrappers around `golem:api/retry@1.5.0`.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Retry from "./Retry.js"

/** Opaque secret revelation through an explicit payload schema. @since 1.6.0 @category modules */
export * as Secrets from "./Secrets.js"

/**
 * Effect-idiomatic multi-step transactions on top of the Golem oplog
 * (`withCompensation`, `withFallibleCompensation`, `operation`,
 * `fallibleTransaction`, `infallibleTransaction`).
 *
 * @since 1.5.0
 * @category modules
 */
export * as Saga from "./Saga.js"

/**
 * Golem schema-model constructors and helpers.
 *
 * @since 1.6.0
 * @category modules
 */
export * as Schema from "./Schema.js"

/** Runtime schema references used by reflection. @since 1.6.0 @category modules */
export * as SchemaRef from "./SchemaRef.js"

/** Running actor identity. @since 1.6.0 @category modules */
export * as SelfActorId from "./SelfActorId.js"

/**
 * Accessors for the running agent's own identity (`SelfAgentId`).
 *
 * @since 1.5.0
 * @category modules
 */
export * as SelfAgentId from "./SelfAgentId.js"

/**
 * Snapshot opt-in (`Snapshot.define` / `Snapshot.custom`) and supporting
 * binding / policy / attachable-database types.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Snapshot from "./Snapshot.js"

/**
 * Effect `Tracer` backed by `golem:api/context@1.5.0`. The dispatcher
 * installs `Tracing.layer` automatically; this module is re-exported for
 * users that want to replace or augment the default wiring.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Tracing from "./Tracing.js"

/**
 * Progress and artifact updates that an A2A handler streams.
 *
 * @since 2.0.0
 * @category modules
 */
export * as TaskUpdate from "./TaskUpdate.js"

/**
 * Effect-native tool definitions, clients, and guest runtime.
 *
 * @since 1.6.0
 * @category modules
 */
export * as Tool from "./Tool.js"

/**
 * Heterogeneous, JSON-like data payloads carried alongside structured agent
 * inputs.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Unstructured from "./Unstructured.js"

/**
 * Effect-typed wrapper around `golem:agent/host@2.0.0.create-webhook`.
 * Bundles `Promises.create` with the host's URL minting and exposes a
 * `Webhook` handle whose `await` Effect resumes when the URL is POSTed to.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Webhook from "./Webhook.js"

/**
 * Effect-typed bridge from the host `golem:websocket/client@1.5.0` resource
 * to the canonical `effect/socket` `Socket` abstraction.
 *
 * @since 1.5.0
 * @category modules
 */
export * as Websocket from "./Websocket.js"

/**
 * Schema ↔ WIT `wit-value` codec machinery (encoders / decoders / errors).
 *
 * @since 1.5.0
 * @category modules
 */
export * as WitCodec from "./WitCodec.js"

/**
 * Schema ↔ WIT `wit-type` lowering helpers (`Uint8`, `Int32`, …) used to
 * publish agent metadata.
 *
 * @since 1.5.0
 * @category modules
 */
export * as WitTypes from "./WitTypes.js"

// ---------------------------------------------------------------------------
// Flat DSL aliases.
//
// The user-facing constructors that every agent declaration uses are
// re-exported at the package root. Keeping these flat matches the precedent
// set by `effect`'s `pipe` / `flow` re-exports (kept un-namespaced because
// they are the canonical building blocks) — and matches every existing
// `defineAgent({...})` call site.
//
// This is the *only* exception to the "namespace-only" rule. Every other
// public symbol must be reached through its module namespace.
// ---------------------------------------------------------------------------

/**
 * Declare an agent type. See {@link Agent} for the full surface.
 *
 * @since 1.5.0
 * @category dsl
 */
export { defineAgent } from "./Agent.js"

/** Define a method-only or full client without registering an agent. @since 1.6.0 @category dsl */
export { defineAgentClient } from "./Client.js"

/** Declare an actor type. @since 1.6.0 @category dsl */
export { defineActor } from "./Actor.js"
/** Declare an actor client without registration. @since 1.6.0 @category dsl */
export { defineActorClient } from "./Client.js"

/**
 * Declare an agent's host-managed configuration. See {@link Config} for the
 * full surface.
 *
 * @since 1.5.0
 * @category dsl
 */
export { defineConfig } from "./Config.js"

/**
 * Declare a method on an agent type. See {@link Method} for the full surface.
 *
 * @since 1.5.0
 * @category dsl
 */
export { method } from "./Method.js"

// ---------------------------------------------------------------------------
// Mandatory `agent-guest` host hooks. These are protocol bindings the
// generated WASM shim imports by name; users should not touch them. Wired up
// automatically by `registerAgent`.
// ---------------------------------------------------------------------------

/**
 * @since 1.5.0
 * @category internal
 */
export { guest as golemAgent200Guest, saveSnapshot, loadSnapshot } from "./internal/guest.js"

/**
 * @since 1.6.0
 * @category internal
 */
export { toolGuest as golemTool010Guest } from "./internal/tool/runtime.js"

/**
 * @since 1.6.0
 * @category internal
 */
export { toolMiddlewareGuest } from "./internal/tool/middleware.js"

/** Function middleware runtime hooks. @since 1.6.0 @category internal */
export { toolMiddlewareGuest as functionMiddlewareGuest } from "./internal/tool/middleware.js"
