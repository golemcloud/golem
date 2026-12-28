/**
 * Typed IDs of agent and tool invocations. Agent owners use `<agent-id>.<uuid>`;
 * tool owners use `tool:<percent-encoded-name>.<uuid>`.
 *
 * @since 1.6.0
 */
import { Effect, Schema, Scope } from "effect"
import type * as AgentHost from "golem:agent/host@2.0.0"
import { parseUuid } from "golem:core/types@2.0.0"
import type { AgentId } from "./AgentId.js"
import { decodeMethodOutput, wireMethodOf, type RemoteCallError } from "./Client.js"
import { RpcClient } from "./host/RpcClient.js"
import type { Uuid } from "./Ids.js"
import { agentIdToWit } from "./internal/agentId.js"
import { makeInvocationId } from "./internal/invocationId.js"
import { scopedInvocation } from "./internal/rpc.js"
import type { MethodParams, MethodSpec, MethodSuccess, MethodSuccessType } from "./Method.js"
import type { UnsupportedSchemaError } from "./WitCodec.js"

/**
 * The host-issued owner and UUID of one invocation. The `toString` of an ID that the SDK
 * produces returns the same text as {@link format}.
 *
 * @since 1.6.0
 * @category models
 */
export type InvocationId = (
  | { readonly agentId: AgentId; readonly toolName?: never }
  | { readonly toolName: string; readonly agentId?: never }
) & {
  readonly uuid: Uuid
}

/**
 * A text is not a valid invocation ID.
 *
 * @since 1.6.0
 * @category errors
 */
export class InvocationIdParseError {
  readonly _tag = "InvocationIdParseError"
  constructor(
    readonly input: string,
    readonly reason: string,
  ) {}
}

const uuidPattern = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i

/**
 * Format the owner and UUID of an invocation.
 *
 * @since 1.6.0
 * @category conversions
 */
export const format = (id: InvocationId): string =>
  `${id.toolName === undefined ? id.agentId : `tool:${encodeURIComponent(id.toolName)}`}.${id.uuid}`

/**
 * Parse an agent-owned or tool-owned invocation ID. UUIDs use the hyphenated form;
 * upper-case hex is accepted and normalized to lower case.
 *
 * @since 1.6.0
 * @category conversions
 */
export const parse = (text: string): Effect.Effect<InvocationId, InvocationIdParseError> =>
  Effect.suspend(() => {
    const fail = (reason: string) => Effect.fail(new InvocationIdParseError(text, reason))
    if (text.startsWith("tool:")) {
      const separator = text.length - 37
      const uuid = text.slice(separator + 1)
      if (text[separator] !== "." || !uuidPattern.test(uuid))
        return fail("invalid tool invocation ID")
      return Effect.try({
        try: () => {
          const name = decodeURIComponent(text.slice(5, separator))
          if (!/^[a-z]/.test(name) || /[^a-z0-9-]|--|-$/.test(name)) {
            throw new Error("invalid tool owner")
          }
          return makeInvocationId({ tool: name }, uuid.toLowerCase() as Uuid)
        },
        catch: () => new InvocationIdParseError(text, "invalid tool owner"),
      })
    }
    const parts = text.split(".")
    if (parts.length !== 2) return fail("expected `<agent-id>.<uuid>`")
    const [agentId, uuid] = parts as [string, string]
    if (!uuidPattern.test(agentId)) return fail(`invalid agent ID '${agentId}'`)
    if (!uuidPattern.test(uuid)) return fail(`invalid UUID '${uuid}'`)
    return Effect.succeed(
      makeInvocationId(agentId.toLowerCase() as AgentId, uuid.toLowerCase() as Uuid),
    )
  })

/**
 * The lifecycle state of an accepted invocation: `pending`, `scheduled`, `running`, `waiting`,
 * `retrying`, `interrupted`, `completed`, `failed`, `cancelled` or `background-failed`.
 *
 * @since 1.6.0
 * @category models
 */
export type InvocationStatus = AgentHost.InvocationStatus

/**
 * The handle of accepted agent or tool work, which `trigger` and `schedule` return.
 * `A` is the result and `E` its typed error.
 *
 * The ID only locates the invocation; it is not authority. Only the caller that started the
 * invocation, or a caller with the applicable management permission, can observe or cancel it;
 * any other caller fails with an `RpcCallError` whose cause is `denied`. Store `id` to await the
 * invocation from a later invocation of the same agent, and rebuild the handle with {@link get}.
 * Closing the scope that owns the handle, or interrupting `awaitResult`, only detaches: the
 * invocation keeps running.
 *
 * Agent `trigger` and `schedule` reject methods with streams and never send a scope card. `cancel`
 * withdraws an invocation that has not started, and asks a running one to stop: its code
 * observes the request and decides when to return.
 *
 * @since 1.6.0
 * @category models
 */
export interface Invocation<A, E = never, R = never> {
  readonly id: InvocationId
  /**
   * The current lifecycle state. Fails with an `RpcCallError` whose cause is `not-found` when
   * the agent or the invocation no longer exists.
   */
  readonly status: Effect.Effect<InvocationStatus, RemoteCallError>
  /**
   * Awaits the result without starting, resuming or resubmitting the invocation. Fails with
   * `RpcCancelled` when the invocation was withdrawn before it started, or ended early because a
   * cancel request reached it. Interruption only detaches.
   */
  readonly awaitResult: Effect.Effect<A, RemoteCallError | E, R>
  /**
   * Withdraws the invocation if it has not started yet, and succeeds with `true`. When it has
   * started, records a cancel request, which the invocation's code observes, and succeeds with
   * `true`, also when a request was already recorded; the invocation keeps running until its code
   * returns. Succeeds with `false` when the invocation already finished and its background work
   * ended, or was already withdrawn.
   */
  readonly cancel: Effect.Effect<boolean, RemoteCallError>
}

/**
 * Rebuild the handle of the invocation with the given ID, without a remote call. `method` is the
 * spec of the invoked method, whose success and error schemas decode the result. The current
 * scope owns the handle.
 *
 * @since 1.6.0
 * @category constructors
 */
export const get = <P extends MethodParams, S extends MethodSuccess, E extends Schema.Top>(
  id: InvocationId,
  method: MethodSpec<P, S, E>,
): Effect.Effect<
  Invocation<MethodSuccessType<S>, E["Type"]>,
  RemoteCallError | UnsupportedSchemaError,
  RpcClient | Scope.Scope
> =>
  Effect.gen(function* () {
    const wire = yield* wireMethodOf(`Invocation ${format(id)}`, method)
    const raw = yield* Effect.try({
      try: () => ({
        owner:
          id.toolName === undefined
            ? { tag: "agent" as const, val: agentIdToWit(id.agentId) }
            : { tag: "tool" as const, val: id.toolName },
        id: parseUuid(id.uuid),
      }),
      catch: (cause): RemoteCallError => ({
        _tag: "InvalidUuidError",
        value: format(id),
        reason: String(cause),
      }),
    })
    const host = yield* RpcClient
    return yield* scopedInvocation(host.getInvocation(raw), (tree) =>
      decodeMethodOutput(wire, tree),
    ) as Effect.Effect<Invocation<MethodSuccessType<S>, E["Type"]>, RemoteCallError, Scope.Scope>
  })
