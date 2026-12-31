/**
 * Host service around `golem:agent/invocation-context@2.0.0`. The agent, tool, and middleware
 * export entry points build the per-invocation context from it.
 *
 * @internal — not re-exported from `src/index.ts`.
 */
import { Context, Effect, Layer } from "effect"
import type * as AgentCommon from "golem:agent/common@2.0.0"
import type * as CoreTypes from "golem:core/types@2.0.0"
import * as InvocationContext from "golem:agent/invocation-context@2.0.0"
import {
  InvocationContext as InvocationContextService,
  type InvocationContextShape,
} from "../InvocationContext.js"
import { callerFromHost, interruptOnCancellation } from "../internal/invocationContext.js"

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
 * Capture the caller on its invocation's task, before the context can be shared with a sibling.
 */
export const currentInvocationContext: Effect.Effect<
  InvocationContextShape,
  never,
  InvocationContextClient
> = Effect.gen(function* () {
  const client = yield* InvocationContextClient
  const controller = new AbortController()
  void client.cancelRequested().then(() => controller.abort())
  return { caller: callerFromHost(client.caller()), signal: controller.signal }
})

/** Runs an effect with the captured context, including work that continues after the result. */
export const provideInvocationContext = <A, E, R>(
  self: Effect.Effect<A, E, R>,
): Effect.Effect<A, E, Exclude<R, InvocationContextService> | InvocationContextClient> =>
  Effect.flatMap(currentInvocationContext, (context) =>
    interruptOnCancellation(
      Effect.provideService(self, InvocationContextService, context),
      context.signal,
      { tag: "cancelled" } satisfies CoreTypes.AgentError,
    ),
  )
