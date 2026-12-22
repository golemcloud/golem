/**
 * Public `Agent` namespace barrel.
 *
 * The implementation lives in `src/internal/agent.ts` (the dispatcher,
 * the registry, and the `userRuntimeLayer` host-services seam — see
 * the "Host injection seam" section in `AGENTS.md`); this facade
 * re-exports the public symbols that consumers — the package barrel,
 * the generated `agent-guest` shim in `internal/guest.ts`, the typed
 * RPC client builder in {@link Client}, and user agent code — reach
 * for.
 *
 * Mirrors the {@link Durability} facade pattern (see also the
 * "Module organisation conventions" section in `AGENTS.md`).
 *
 * @since 1.5.0
 * @category modules
 */
export * from "./internal/agent.js"

/** Actor definition synonyms sharing the agent registry. @since 1.6.0 @category models */
export {
  type AgentImpl as ActorImpl,
  type AgentMetadata as ActorMetadata,
  type AgentSpec as ActorSpec,
  type ImplementedAgent as ImplementedActor,
  defineAgent as defineActor,
  DuplicateAgentNameError as DuplicateActorNameError,
  registerAgent as registerActor,
  __resetAgents as __resetActors,
  dispatchDiscoverAgentTypes as dispatchDiscoverActorTypes,
} from "./internal/agent.js"
