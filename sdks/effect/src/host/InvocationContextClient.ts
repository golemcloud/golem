/**
 * Host service around `golem:agent/invocation-context@2.0.0`. The agent, tool, and middleware
 * export entry points build the per-invocation context from it.
 *
 * @internal — not re-exported from `src/index.ts`.
 */
import { Context, Effect, Exit, Layer } from "effect"
import type * as AgentCommon from "golem:agent/common@2.0.0"
import type * as CoreTypes from "golem:core/types@2.0.0"
import * as InvocationContext from "golem:agent/invocation-context@2.0.0"
import { InvocationContext as InvocationContextService } from "../InvocationContext.js"
import {
  type EndableInvocationContext,
  interruptOnCancellation,
  lazyInvocationContext,
  returnsStream,
} from "../internal/invocationContext.js"

export interface InvocationContextClientShape {
  /** Mirrors `golem:agent/invocation-context.caller`. */
  readonly caller: () => AgentCommon.Caller
  /** An invocation-scoped weak read of cancellation delivery. */
  readonly cancelRequested: () => Promise<void>
}

export class InvocationContextClient extends Context.Service<
  InvocationContextClient,
  InvocationContextClientShape
>()("effect-golem/host/InvocationContext") {}

export const InvocationContextLive: Layer.Layer<InvocationContextClient> = Layer.succeed(
  InvocationContextClient,
  InvocationContextClient.of({
    caller: () => InvocationContext.caller(),
    cancelRequested: () => {
      const future = InvocationContext.cancelRequested() as Promise<void> & {
        weak(): Promise<void>
      }
      return future.weak()
    },
  }),
)

/**
 * The context of the running invocation. The host is asked for the caller on first use only.
 */
export const currentInvocationContext: Effect.Effect<
  EndableInvocationContext,
  never,
  InvocationContextClient
> = Effect.gen(function* () {
  const client = yield* InvocationContextClient
  const controller = new AbortController()
  void client.cancelRequested().then(() => controller.abort())
  return lazyInvocationContext(client.caller, controller.signal)
})

/**
 * Runs an effect with the context of the running call, and ends the context when the effect
 * returns, so that a context kept past its call refuses a first read of the caller.
 */
export const provideInvocationContext = <A, E, R>(
  self: Effect.Effect<A, E, R>,
): Effect.Effect<A, E, Exclude<R, InvocationContextService> | InvocationContextClient> =>
  Effect.acquireUseRelease(
    currentInvocationContext,
    (context) =>
      interruptOnCancellation(
        Effect.provideService(self, InvocationContextService, context),
        context.signal,
        { tag: "cancelled" } satisfies CoreTypes.AgentError,
      ),
    (context, exit) =>
      Effect.sync(() => context.end(Exit.isSuccess(exit) && returnsStream(exit.value))),
  )
