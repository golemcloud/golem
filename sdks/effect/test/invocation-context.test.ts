import { describe, it, expect } from "@effect/vitest"
import { Cause, Effect, Exit } from "effect"
import {
  AccountPrincipal,
  AgentPrincipal,
  AnonymousPrincipal,
  Caller,
  InvocationContext,
  PrincipalRef,
  TokenProvenance,
  ToolPrincipal,
  UserPrincipal,
} from "../src/InvocationContext.js"
import {
  callerFromHost,
  lazyInvocationContext,
  returnsStream,
} from "../src/internal/invocationContext.js"
import {
  InvocationContextClient,
  provideInvocationContext,
} from "../src/host/InvocationContextClient.js"
import {
  accountPrincipal,
  agentPrincipal,
  anonymousPrincipal,
  toolPrincipal,
  userPrincipal,
} from "./callers.js"
import { agentIdFor } from "./invocation-metadata.js"

const host = {
  original: userPrincipal("root"),
  immediate: agentPrincipal("worker"),
  tokens: [
    { id: { highBits: 1n, lowBits: 2n }, maker: { issuer: "golem", subject: "account:1" } },
    { id: { highBits: 3n, lowBits: 4n } },
  ],
}

describe("Caller", () => {
  it("wraps each of the five kinds of principal", () => {
    const kinds = [
      userPrincipal("alice"),
      accountPrincipal(5n),
      agentPrincipal("a"),
      toolPrincipal("t"),
      anonymousPrincipal,
    ].map((principal) => callerFromHost({ original: principal, immediate: principal, tokens: [] }))
    expect(kinds.map((caller) => caller.immediate.kind)).toEqual([
      "user",
      "account",
      "agent",
      "tool",
      "anonymous",
    ])
    expect(kinds[0]!.immediate).toBeInstanceOf(UserPrincipal)
    expect(kinds[1]!.immediate).toBeInstanceOf(AccountPrincipal)
    expect(kinds[2]!.immediate).toBeInstanceOf(AgentPrincipal)
    expect(kinds[3]!.immediate).toBeInstanceOf(ToolPrincipal)
    expect(kinds[4]!.immediate).toBeInstanceOf(AnonymousPrincipal)
  })

  it("keeps both roles and the token provenance", () => {
    const caller = callerFromHost(host)
    expect(caller.original.kind).toBe("user")
    expect(caller.immediate.kind).toBe("agent")
    if (caller.immediate.kind === "agent")
      expect(caller.immediate.agentId).toBe(agentIdFor("worker"))
    expect(caller.tokens).toHaveLength(2)
    expect(caller.tokens[0]).toBeInstanceOf(TokenProvenance)
    expect(caller.tokens[0]!.maker?.toString()).toBe('("golem","account:1")')
    expect(caller.tokens[1]!.maker).toBeUndefined()
  })

  it("prints '<kind> <ref text>' and never the claims", () => {
    const caller = callerFromHost(host)
    expect(caller.original.toString()).toBe('user ("https://example.test","root")')
    expect(caller.immediate.toString()).toBe('agent ("golem","agent:worker")')
    expect(Caller.anonymous().immediate.toString()).toBe("anonymous")
  })

  it("compares a principal with a principal or a reference; anonymous equals nothing", () => {
    const caller = callerFromHost(host)
    const root = new PrincipalRef("https://example.test", "root")
    expect(caller.original.equals(root)).toBe(true)
    expect(caller.original.equals(caller.original)).toBe(true)
    expect(caller.original.equals(caller.immediate)).toBe(false)
    expect(Caller.anonymous().immediate.equals(Caller.anonymous().immediate)).toBe(false)
    expect(caller.original.equals(Caller.anonymous().immediate)).toBe(false)
  })

  it("parses the user claims lazily and reports the sign-in time", () => {
    const caller = callerFromHost({
      original: {
        tag: "user",
        val: {
          pair: { issuer: "https://example.test", subject: "alice" },
          claims: '{"email":"a@example.test"}',
          authenticatedAt: { seconds: 1_700_000_000n, nanoseconds: 500_000_000 },
        },
      },
      immediate: anonymousPrincipal,
      tokens: [],
    })
    const user = caller.original as UserPrincipal
    expect(user.claims).toEqual({ email: "a@example.test" })
    expect(user.authenticatedAt.getTime()).toBe(1_700_000_000_500)
    expect(user.issuer).toBe("https://example.test")
    expect(user.subject).toBe("alice")
  })
})

describe("InvocationContext", () => {
  it("asks the host for the caller on first use only and keeps the answer", () => {
    let reads = 0
    const context = lazyInvocationContext(() => {
      reads += 1
      return host
    }, new AbortController().signal)
    expect(reads).toBe(0)
    const first = context.caller
    const second = context.caller
    expect(reads).toBe(1)
    expect(second).toBe(first)
  })

  it("refuses a first read after the call has ended and keeps a value read during the call", () => {
    let reads = 0
    const context = lazyInvocationContext(() => {
      reads += 1
      return host
    }, new AbortController().signal)
    const first = context.caller
    context.end()
    expect(context.caller).toBe(first)
    expect(reads).toBe(1)

    const late = lazyInvocationContext(() => host, new AbortController().signal)
    late.end()
    expect(() => late.caller).toThrow(/belongs to a call that has ended/)
  })

  it.effect("ends the context when the call that provided it returns", () =>
    Effect.gen(function* () {
      let kept: unknown
      let reads = 0
      const client = InvocationContextClient.of({
        cancelRequested: () => new Promise<void>(() => undefined),
        caller: () => {
          reads += 1
          return host
        },
      })
      yield* Effect.gen(function* () {
        kept = yield* InvocationContext
      }).pipe(provideInvocationContext, Effect.provideService(InvocationContextClient, client))
      expect(reads).toBe(0)
      expect(() => (kept as { caller: unknown }).caller).toThrow(/belongs to a call that has ended/)
      const during = yield* Effect.gen(function* () {
        const ctx = yield* InvocationContext
        return ctx.caller.original.kind
      }).pipe(provideInvocationContext, Effect.provideService(InvocationContextClient, client))
      expect(during).toBe("user")
    }),
  )

  it.effect("is a service that a test can provide", () =>
    Effect.gen(function* () {
      const context = yield* InvocationContext
      expect(context.caller.immediate.kind).toBe("anonymous")
    }).pipe(
      Effect.provideService(InvocationContext, {
        caller: Caller.anonymous(),
        signal: new AbortController().signal,
      }),
    ),
  )

  it.effect("reads the caller when a call that returns a stream ends, for its producer", () =>
    Effect.gen(function* () {
      let kept: { readonly caller: Caller } | undefined
      let current: typeof host = host
      const client = InvocationContextClient.of({
        caller: () => current,
        cancelRequested: () => new Promise<void>(() => undefined),
      })
      const tree = yield* Effect.gen(function* () {
        kept = yield* InvocationContext
        return { root: 0, valueNodes: [{ tag: "stream-value" as const, val: {} }] }
      }).pipe(provideInvocationContext, Effect.provideService(InvocationContextClient, client))
      current = { ...host, original: accountPrincipal() }
      expect(tree.valueNodes[0]!.tag).toBe("stream-value")
      expect(kept!.caller.original.kind).toBe("user")
    }),
  )

  it("finds a stream in a method result and in a tool result, and nothing else", () => {
    const streamTree = { root: 0, valueNodes: [{ tag: "stream-value", val: {} }] }
    const plainTree = { root: 0, valueNodes: [{ tag: "string-value", val: "x" }] }
    expect(returnsStream(streamTree)).toBe(true)
    expect(returnsStream({ result: { graph: {}, value: streamTree } })).toBe(true)
    expect(returnsStream(plainTree)).toBe(false)
    expect(returnsStream({ result: { graph: {}, value: plainTree } })).toBe(false)
    expect(returnsStream(undefined)).toBe(false)
  })

  it.each([false, true])(
    "joins cancellation finalizers and retains their defects: %s",
    async (defect) => {
      let deliver!: () => void
      let started!: () => void
      let finalizing!: () => void
      let release!: () => void
      const entered = new Promise<void>((resolve) => (started = resolve))
      const finalizerEntered = new Promise<void>((resolve) => (finalizing = resolve))
      const allowed = new Promise<void>((resolve) => (release = resolve))
      const cancellation = new Promise<void>((resolve) => (deliver = resolve))
      const client = InvocationContextClient.of({
        caller: () => host,
        cancelRequested: () => cancellation,
      })
      let finalized = false
      const failure = new Error("finalizer failed")
      const program = Effect.sync(started).pipe(
        Effect.andThen(Effect.never),
        Effect.ensuring(
          Effect.promise(async () => {
            finalizing()
            await allowed
            finalized = true
            if (defect) throw failure
          }),
        ),
        provideInvocationContext,
        Effect.provideService(InvocationContextClient, client),
      )
      let finished = false
      const result = Effect.runPromiseExit(program).then((exit) => {
        finished = true
        return exit
      })
      await entered
      deliver()
      await finalizerEntered
      expect(finished).toBe(false)
      release()
      const exit = await result
      expect(finalized).toBe(true)
      expect(Exit.isFailure(exit)).toBe(true)
      if (Exit.isFailure(exit)) {
        expect(Cause.squash(exit.cause)).toEqual(defect ? failure : { tag: "cancelled" })
      }
    },
  )

  it("preserves ordinary outcomes and unrelated interruption", async () => {
    const client = InvocationContextClient.of({
      caller: () => host,
      cancelRequested: () => new Promise<void>(() => undefined),
    })
    const run = <A, E>(program: Effect.Effect<A, E>) =>
      Effect.runPromiseExit(
        program.pipe(
          provideInvocationContext,
          Effect.provideService(InvocationContextClient, client),
        ),
      )
    expect(await run(Effect.succeed("completed"))).toEqual(Exit.succeed("completed"))
    const failure = await run(Effect.fail("application error"))
    expect(Exit.isFailure(failure) && Cause.squash(failure.cause)).toBe("application error")
    const interrupted = await run(Effect.interrupt)
    expect(Exit.isFailure(interrupted) && Cause.hasInterrupts(interrupted.cause)).toBe(true)
  })
})
