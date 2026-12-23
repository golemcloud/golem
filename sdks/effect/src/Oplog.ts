import { Effect, Option, Stream } from "effect"
import type * as OplogHost from "golem:api/oplog@1.5.0"
import { OplogClient } from "./host/OplogClient.js"

/**
 * Effect-idiomatic façade over `golem:api/oplog@1.5.0`.
 *
 * Exposes the agent's own oplog accessors:
 *
 * - {@link read} / {@link reader} — paged read of a specific agent's oplog
 * - {@link search} — paged full-text search of a specific agent's oplog
 * - {@link enrich} — resolve raw entries into public-shape entries
 *
 * Every public entry comes with its attribution: the agent itself, or the
 * entity invocation that executed it, with the entity invocations around it.
 *
 * Streaming variants (`read`, `search`) drive the host's pager classes
 * via `Stream.unfoldEffect` so callers can pipeline arbitrarily large
 * oplogs without buffering everything in memory.
 *
 * @since 1.5.0
 */

// ---------------------------------------------------------------------------
// Re-exported raw types
// ---------------------------------------------------------------------------

/**
 * Re-exported raw WIT types from `golem:api/oplog@1.5.0`.
 *
 * @since 1.5.0
 * @category re-exports
 */
export type {
  AgentId,
  AttributedPublicOplogEntry,
  ComponentRevision,
  EnvironmentId,
  OplogEntry,
  OplogIndex,
  PublicAgentEntity,
  PublicAgentEntityKind,
  PublicEntityCallMode,
  PublicEntityInvocation,
  PublicEntityInvocationContext,
  PublicEntityInvocationOperation,
  PublicOplogEntry,
  PublicOplogEntryAttribution,
  PublicToolInvocationOperation,
} from "golem:api/oplog@1.5.0"

type RawOplogIndex = OplogHost.OplogIndex
type RawAgentId = OplogHost.AgentId
type RawEnvironmentId = OplogHost.EnvironmentId
type RawComponentRevision = OplogHost.ComponentRevision
type RawAttributedPublicOplogEntry = OplogHost.AttributedPublicOplogEntry
type RawOplogEntry = OplogHost.OplogEntry

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/**
 * Raised when a `golem:api/oplog@1.5.0` (or oplog-index host call) throws.
 *
 * @since 1.5.0
 * @category errors
 */
export class OplogHostError {
  readonly _tag = "OplogHostError"
  readonly message: string
  constructor(readonly cause: unknown) {
    this.message = `OplogHostError: ${cause instanceof Error ? cause.message : String(cause)}`
  }
}

// ---------------------------------------------------------------------------
// Effect-typed host calls
// ---------------------------------------------------------------------------

/**
 * Resolve raw oplog entries into the public-shape entries by replaying
 * payload references and attaching component metadata.
 *
 * @since 1.5.0
 * @category operations
 */
export const enrich = (input: {
  readonly environmentId: RawEnvironmentId
  readonly agentId: RawAgentId
  readonly entries: ReadonlyArray<readonly [RawOplogIndex, RawOplogEntry]>
  readonly componentRevision: RawComponentRevision
}): Effect.Effect<ReadonlyArray<RawAttributedPublicOplogEntry>, OplogHostError, OplogClient> =>
  Effect.gen(function* () {
    const client = yield* OplogClient
    return yield* Effect.tryPromise({
      try: () =>
        client.enrichOplogEntries(
          input.environmentId,
          input.agentId,
          input.entries.map(([i, e]) => [i, e] as [RawOplogIndex, RawOplogEntry]),
          input.componentRevision,
        ),
      catch: (e) => new OplogHostError(e),
    })
  })

// ---------------------------------------------------------------------------
// Paged read (`GetOplog`)
// ---------------------------------------------------------------------------

/**
 * Low-level handle around the host's `GetOplog` pager. Useful when
 * callers want explicit control over batching; otherwise prefer
 * {@link read}.
 *
 * @since 1.5.0
 * @category models
 */
export interface OplogReader {
  /** Fetch the next chunk of entries, or `undefined` when exhausted. */
  readonly next: Effect.Effect<
    ReadonlyArray<RawAttributedPublicOplogEntry> | undefined,
    OplogHostError
  >
}

/**
 * Construct a `GetOplog` pager.
 *
 * @since 1.5.0
 * @category constructors
 */
export const reader = (input: {
  readonly agentId: RawAgentId
  readonly start: RawOplogIndex
}): Effect.Effect<OplogReader, OplogHostError, OplogClient> =>
  Effect.gen(function* () {
    const client = yield* OplogClient
    const handle = yield* Effect.try({
      try: () => client.newGetOplog(input.agentId, input.start),
      catch: (e) => new OplogHostError(e),
    })
    return {
      next: Effect.tryPromise({
        try: async () => {
          const out = await handle.getNext()
          return out === undefined
            ? undefined
            : ([...out] as ReadonlyArray<RawAttributedPublicOplogEntry>)
        },
        catch: (e) => new OplogHostError(e),
      }),
    }
  })

/**
 * Stream the agent's oplog starting from `start`. The host's pager
 * yields chunks until exhausted; this effect flattens them into a
 * single stream of entries.
 *
 * @since 1.5.0
 * @category operations
 */
export const read = (input: {
  readonly agentId: RawAgentId
  readonly start: RawOplogIndex
}): Stream.Stream<RawAttributedPublicOplogEntry, OplogHostError, OplogClient> =>
  Stream.unwrap(
    Effect.map(reader(input), (r) =>
      Stream.paginate<OplogReader, RawAttributedPublicOplogEntry, OplogHostError>(r, (state) =>
        Effect.map(state.next, (chunk) =>
          chunk === undefined
            ? ([[], Option.none()] as const)
            : chunk.length === 0
              ? ([[], Option.some(state)] as const)
              : ([Array.from(chunk), Option.some(state)] as const),
        ),
      ),
    ),
  )

// ---------------------------------------------------------------------------
// Paged search (`SearchOplog`)
// ---------------------------------------------------------------------------

/**
 * Low-level handle around the host's `SearchOplog` pager.
 *
 * @since 1.5.0
 * @category models
 */
export interface OplogSearchReader {
  readonly next: Effect.Effect<
    ReadonlyArray<readonly [RawOplogIndex, RawAttributedPublicOplogEntry]> | undefined,
    OplogHostError
  >
}

/**
 * Construct a `SearchOplog` pager.
 *
 * @since 1.5.0
 * @category constructors
 */
export const searchReader = (input: {
  readonly agentId: RawAgentId
  readonly text: string
}): Effect.Effect<OplogSearchReader, OplogHostError, OplogClient> =>
  Effect.gen(function* () {
    const client = yield* OplogClient
    const handle = yield* Effect.try({
      try: () => client.newSearchOplog(input.agentId, input.text),
      catch: (e) => new OplogHostError(e),
    })
    return {
      next: Effect.tryPromise({
        try: async () => {
          const out = await handle.getNext()
          return out === undefined
            ? undefined
            : (out.map(
                ([i, e]) => [i, e] as [RawOplogIndex, RawAttributedPublicOplogEntry],
              ) as ReadonlyArray<readonly [RawOplogIndex, RawAttributedPublicOplogEntry]>)
        },
        catch: (e) => new OplogHostError(e),
      }),
    }
  })

/**
 * Stream the host's full-text search results over the agent's oplog,
 * yielding `(index, entry)` tuples.
 *
 * @since 1.5.0
 * @category operations
 */
export const search = (input: {
  readonly agentId: RawAgentId
  readonly text: string
}): Stream.Stream<
  readonly [RawOplogIndex, RawAttributedPublicOplogEntry],
  OplogHostError,
  OplogClient
> =>
  Stream.unwrap(
    Effect.map(searchReader(input), (r) =>
      Stream.paginate<
        OplogSearchReader,
        readonly [RawOplogIndex, RawAttributedPublicOplogEntry],
        OplogHostError
      >(r, (state) =>
        Effect.map(state.next, (chunk) =>
          chunk === undefined
            ? ([[], Option.none()] as const)
            : chunk.length === 0
              ? ([[], Option.some(state)] as const)
              : ([Array.from(chunk), Option.some(state)] as const),
        ),
      ),
    ),
  )
/** Actor identifier value type. @since 1.6.0 @category models */
export type { AgentId as ActorId } from "./Oplog.js"
