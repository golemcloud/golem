/**
 * @since 1.5.0
 */
import { Effect } from "effect"
import type { AgentId } from "./AgentId.js"
import { AgentHostClient } from "./host/AgentHostClient.js"
import { agentIdFromWit } from "./internal/agentId.js"

/**
 * Read the running agent's own typed {@link AgentId}.
 *
 * Each execution reads durable host metadata without caching. During
 * replay it reproduces the identity observed at that point in history;
 * new live reads after a fork identify the child, even within the same
 * invocation. Use `yield* SelfAgentId.SelfAgentId` in initialization,
 * methods, or snapshot effects. Values explicitly saved in application
 * state are ordinary state and are not rebound after a fork.
 *
 * For richer fields (component revision, status, retry count, env,
 * config), use `Agents.getSelfMetadata` directly.
 *
 * Requires view permission on the running agent because it reads full
 * self metadata before extracting the identity. Pure agent initialization
 * does not execute this effect. Restoration with an explicit snapshot
 * strategy, including `Snapshot.ref()`, does, to populate the restoration
 * context's `agentId`. Plain schema-state restoration without a strategy
 * does not execute this effect.
 *
 * Outside the dispatcher (e.g. unit tests), provide `AgentHostClient`
 * with a host implementation. Host failures become Effect defects.
 *
 * @since 1.5.0
 * @category host services
 */
export const SelfAgentId: Effect.Effect<AgentId, never, AgentHostClient> = Effect.gen(function* () {
  const host = yield* AgentHostClient
  const metadata = yield* Effect.promise(() => host.getSelfMetadata())
  return agentIdFromWit(metadata.agentId)
})
/** Running actor identity effect. @since 1.6.0 @category host services */
export { SelfAgentId as SelfActorId } from "./SelfAgentId.js"
