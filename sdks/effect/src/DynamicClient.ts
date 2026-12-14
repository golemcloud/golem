/** Schema-value RPC for callers that only have an environment-scoped agent ID. @since 1.6.0 */
import { Effect, Scope } from "effect"
import { nonEnumerableAliases } from "./internal/nonEnumerableAliases.js"
import type * as AgentHost from "golem:agent/host@2.0.0"
import type * as CoreTypes from "golem:core/types@2.0.0"
import type { Identity } from "./AgentIdentity.js"
import type { RemoteCallError } from "./Client.js"
import { RpcClient } from "./host/RpcClient.js"
import { AgentIdentityError } from "./internal/agentIdentityError.js"
import { rawPhantomId } from "./internal/agentIdentityState.js"
import { dynamicMethod } from "./internal/dynamicMethod.js"
import { wrapHostThrow } from "./internal/rpc.js"
import type { GuestScopeCard } from "./internal/scopeCard.js"

export { AgentIdentityError } from "./internal/agentIdentityError.js"

/** @since 1.6.0 @category models */
export interface DynamicInvocation {
  readonly metadata: AgentHost.InvocationMetadata
  readonly value?: CoreTypes.SchemaValueTree
}

/**
 * Per-call options of an awaited dynamic or reflected call. `scopeCard` is borrowed for the
 * call; see `GetOptions.scopeCard` for its validity rules.
 *
 * @since 1.6.0
 * @category models
 */
export interface InvokeOptions {
  readonly scopeCard?: GuestScopeCard | undefined
}

/**
 * Schema-value RPC for one method. `invoke` never changes the caller-supplied tree: when the call
 * fails before the host receives it, the caller still owns the resources in it.
 *
 * @since 1.6.0
 * @category models
 */
export interface DynamicMethod {
  readonly name: string
  readonly invoke: (
    input: CoreTypes.SchemaValueTree,
    options?: InvokeOptions,
  ) => Effect.Effect<DynamicInvocation, RemoteCallError>
  readonly trigger: (
    input: CoreTypes.SchemaValueTree,
  ) => Effect.Effect<AgentHost.InvocationMetadata, RemoteCallError>
  readonly schedule: (
    at: AgentHost.Datetime,
    input: CoreTypes.SchemaValueTree,
  ) => Effect.Effect<
    { readonly metadata: AgentHost.InvocationMetadata; readonly cancel: Effect.Effect<void> },
    RemoteCallError,
    Scope.Scope
  >
}

/** @since 1.6.0 @category models */
export interface DynamicAgentClient {
  readonly agentId: string
  readonly method: (name: string) => DynamicMethod
}

/** SDK-produced dynamic client with forwarding actor aliases. @since 1.6.0 @category models */
export interface DynamicAgentClientView extends DynamicAgentClient {
  readonly actorId: string
}

/**
 * Bind directly to an agent ID without a reflection lookup. Inputs and outputs
 * are schema-value trees, so the caller owns the independent method definitions.
 * @since 1.6.0
 * @category constructors
 */
export const bind = (
  identity: Identity,
): Effect.Effect<
  DynamicAgentClientView,
  RemoteCallError | AgentIdentityError,
  RpcClient | Scope.Scope
> =>
  Effect.gen(function* () {
    const phantom = yield* Effect.try({
      try: () => rawPhantomId(identity),
      catch: (cause) => new AgentIdentityError(cause),
    })
    const rpcHost = yield* RpcClient
    const rpc = yield* Effect.acquireRelease(
      Effect.mapError(
        rpcHost.connect(identity.typeName, identity.constructorValue, phantom, []),
        (error) => wrapHostThrow(error.cause),
      ),
      (connection) => Effect.sync(() => connection.drop()),
    )
    return Object.freeze(
      nonEnumerableAliases(
        {
          agentId: identity.encoded,
          get actorId() {
            return this.agentId
          },
          method: (name: string) => dynamicMethod(rpc, name),
        },
        "actorId",
      ),
    )
  })
/** Actor identity failure; retains its original tag. @since 1.6.0 @category errors */
export { AgentIdentityError as ActorIdentityError } from "./internal/agentIdentityError.js"
/** Schema-native actor client. @since 1.6.0 @category models */
export type {
  DynamicAgentClient as DynamicActorClient,
  DynamicAgentClientView as DynamicActorClientView,
} from "./DynamicClient.js"
