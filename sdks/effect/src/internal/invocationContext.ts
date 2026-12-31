import type * as AgentCommon from "golem:agent/common@2.0.0"
import { Cause, Effect, Exit, Fiber } from "effect"
import {
  AccountPrincipal,
  AgentPrincipal,
  AnonymousPrincipal,
  Caller,
  type Principal,
  TokenProvenance,
  ToolPrincipal,
  UserPrincipal,
} from "../InvocationContext.js"

/**
 * @internal
 * @since 2.0.0
 */
export const principalFromHost = (principal: AgentCommon.Principal): Principal => {
  switch (principal.tag) {
    case "user":
      return new UserPrincipal(principal.val)
    case "account":
      return new AccountPrincipal(principal.val)
    case "agent":
      return new AgentPrincipal(principal.val)
    case "tool":
      return new ToolPrincipal(principal.val)
    case "anonymous":
      return new AnonymousPrincipal()
  }
}

/**
 * Wrap the host's answer to `golem:agent/invocation-context.caller`.
 *
 * @internal
 * @since 2.0.0
 */
export const callerFromHost = (host: AgentCommon.Caller): Caller =>
  new Caller(
    principalFromHost(host.original),
    principalFromHost(host.immediate),
    host.tokens.map((token) => new TokenProvenance(token)),
  )

/** Interrupt and join only this execution; retain failures raised by its finalizers. */
export const interruptOnCancellation = <A, E, R>(
  self: Effect.Effect<A, E, R>,
  signal: AbortSignal | undefined,
  cancelled: unknown,
): Effect.Effect<A, E, R> =>
  Effect.gen(function* () {
    if (signal === undefined) return yield* self
    if (signal.aborted) return yield* Effect.die(cancelled)
    const fiber = yield* Effect.forkChild(Effect.interruptible(self))
    const delivery = Effect.callback<void>((resume) => {
      const onAbort = () => resume(Effect.void)
      if (signal.aborted) onAbort()
      else signal.addEventListener("abort", onAbort, { once: true })
      return Effect.sync(() => signal.removeEventListener("abort", onAbort))
    })
    const winner = yield* Effect.raceFirst(Fiber.await(fiber), Effect.as(delivery, undefined))
    if (winner !== undefined) return yield* winner
    yield* Fiber.interrupt(fiber)
    const exit = yield* Fiber.await(fiber)
    if (
      Exit.isFailure(exit) &&
      Cause.hasInterrupts(exit.cause) &&
      !Cause.hasDies(exit.cause) &&
      !Cause.hasFails(exit.cause)
    ) {
      return yield* Effect.die(cancelled)
    }
    return yield* exit
  })
