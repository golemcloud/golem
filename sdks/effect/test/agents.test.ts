import { afterEach, beforeEach, describe, expect, it } from "@effect/vitest"
import { Cause, Deferred, Effect, Layer, Exit, Fiber, Stream } from "effect"
import * as Agents from "../src/Agents.js"
import { AgentHostClient, AgentHostLive } from "../src/host/AgentHostClient.js"
import { PromiseClient, PromiseLive } from "../src/host/PromiseClient.js"
import * as ApiHostMock from "./mocks/golem-api-host.js"
import { uuidToString } from "./mocks/golem-core-types.js"

/**
 * Layer-based replacement for the deleted `__setX/__resetX`
 * indirection in `src/agents.ts`. Production layers go through the
 * vitest-aliased mock modules, so seeded state in `ApiHostMock` is
 * visible to any effect that resolves these services.
 */
const HostLayer = Layer.mergeAll(AgentHostLive, PromiseLive)

const agentIdOf = (lowBits: bigint): Agents.AgentId => ({
  uuid: { highBits: 0x1n, lowBits: 0x8000000000000000n | lowBits },
})

beforeEach(() => {
  ApiHostMock.__resetAll()
})
afterEach(() => {
  ApiHostMock.__resetAll()
})

describe("Agents — metadata", () => {
  it.effect("getSelfMetadata returns the host's self metadata", () =>
    Effect.gen(function* () {
      const out = yield* Agents.getSelfMetadata
      expect(out.agentTypeName).toBe("Test")
      expect(out.agentId).toEqual({ uuid: { highBits: 0x1n, lowBits: 0x8000000000000001n } })
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("getAgentMetadata returns undefined for an unknown agent", () =>
    Effect.gen(function* () {
      const out = yield* Agents.getAgentMetadata(agentIdOf(0x10n))
      expect(out).toBeUndefined()
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("getAgentMetadata returns seeded metadata", () =>
    Effect.gen(function* () {
      const id = agentIdOf(0x10n)
      ApiHostMock.__setAgentMetadata(id, {
        agentId: id,
        fingerprint: { highBits: 0n, lowBits: 3n },
        args: [],
        env: [],
        config: [],
        status: "idle",
        componentRevision: 5n,
        retryCount: 0n,
        environmentId: { uuid: { highBits: 0n, lowBits: 1n } },
      })
      const out = yield* Agents.getAgentMetadata(id)
      expect(out?.componentRevision).toBe(5n)
      expect(out?.status).toBe("idle")
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("wraps host throws as AgentsHostError", () => {
    // Replaces the deleted `__setGetSelfMetadataForTest` indirection
    // with a Layer-level override of `AgentHostClient.getSelfMetadata`
    // that throws on call.
    const ThrowingAgentHost = Layer.succeed(
      AgentHostClient,
      AgentHostClient.of({
        getAgentType: (async () => undefined) as never,
        getAgentTypeByAgentId: (async () => undefined) as never,
        lookupAgentId: (async () => undefined) as never,
        getAllAgentTypes: (async () => []) as never,
        getSelfMetadata: async () => {
          throw new Error("nope")
        },
        createWebhook: (() => {
          throw new Error("not used by this test")
        }) as never,
        getAgentMetadata: (() => {
          throw new Error("not used by this test")
        }) as never,
        updateAgent: (() => {
          throw new Error("not used by this test")
        }) as never,
        forkAgent: (() => {
          throw new Error("not used by this test")
        }) as never,
        revertAgent: (() => {
          throw new Error("not used by this test")
        }) as never,
        fork: (() => {
          throw new Error("not used by this test")
        }) as never,
        resolveComponentId: (() => {
          throw new Error("not used by this test")
        }) as never,
        getAgentsCtor: (() => {
          throw new Error("not used by this test")
        }) as never,
        trap: (() => {
          throw new Error("not used by this test")
        }) as never,
      }),
    )
    return Effect.gen(function* () {
      const exit = yield* Effect.exit(Agents.getSelfMetadata)
      expect(Exit.isFailure(exit)).toBe(true)
      if (Exit.isFailure(exit)) {
        expect(JSON.stringify(exit.cause)).toMatch(/AgentsHostError/)
      }
    }).pipe(Effect.provide(ThrowingAgentHost))
  })
})

describe("Agents — lifecycle", () => {
  it.effect("updateAgent forwards target revision and mode", () =>
    Effect.gen(function* () {
      const id = agentIdOf(0x11n)
      yield* Agents.updateAgent({ agentId: id, targetRevision: 7n, mode: "automatic" })
      expect(ApiHostMock.__getUpdateCalls()).toEqual([
        { agentId: id, targetRevision: 7n, mode: "automatic" },
      ])
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("updateAgent rejects negative revisions", () =>
    Effect.gen(function* () {
      const exit = yield* Effect.exit(
        Agents.updateAgent({
          agentId: agentIdOf(0x11n),
          targetRevision: -1,
          mode: "automatic",
        }),
      )
      expect(Exit.isFailure(exit)).toBe(true)
      if (Exit.isFailure(exit)) {
        expect(JSON.stringify(exit.cause)).toMatch(/AgentsValidationError/)
      }
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("forkAgent records the call and returns the ID that Golem issued", () =>
    Effect.gen(function* () {
      const source = agentIdOf(0x20n)
      const forked = agentIdOf(0x21n)
      ApiHostMock.__setForkedAgentId(forked)
      const out = yield* Agents.forkAgent({ source, oplogIdxCutOff: 42n })
      expect(out).toEqual(forked)
      expect(ApiHostMock.__getForkCalls()).toEqual([{ source, oplogIdxCutOff: 42n }])
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("revertAgent supports both target variants", () =>
    Effect.gen(function* () {
      const id = agentIdOf(0x14n)
      yield* Agents.revertAgent(id, Agents.RevertTarget.toOplogIndex(99n))
      const target = yield* Agents.RevertTarget.lastInvocations(3)
      yield* Agents.revertAgent(id, target)

      expect(ApiHostMock.__getRevertCalls()).toEqual([
        { agentId: id, target: { tag: "revert-to-oplog-index", val: 99n } },
        { agentId: id, target: { tag: "revert-last-invocations", val: 3n } },
      ])
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("RevertTarget.lastInvocations rejects non-uint64 inputs", () =>
    Effect.gen(function* () {
      const exit = yield* Effect.exit(Agents.RevertTarget.lastInvocations(-1))
      expect(Exit.isFailure(exit)).toBe(true)
    }),
  )

  it.effect("fork returns the seeded ForkResult", () =>
    Effect.gen(function* () {
      ApiHostMock.__setForkResult({
        tag: "forked",
        val: { forkedAgentId: agentIdOf(99n) },
      })
      const out = yield* Agents.fork
      expect(out.tag).toBe("forked")
      if (out.tag === "forked") {
        expect(out.val.forkedAgentId).toEqual(agentIdOf(99n))
      }
    }).pipe(Effect.provide(HostLayer)),
  )
})

describe("Agents — resolution helpers", () => {
  it.effect("resolveComponentId returns seeded ids", () =>
    Effect.gen(function* () {
      ApiHostMock.__seedComponentId("acct/proj/comp", { uuid: { highBits: 0n, lowBits: 7n } })
      const out = yield* Agents.resolveComponentId("acct/proj/comp")
      expect(out?.uuid.lowBits).toBe(7n)
    }).pipe(Effect.provide(HostLayer)),
  )

  it("no longer exposes agent-name resolution", () => {
    expect("resolveAgentId" in Agents).toBe(false)
    expect("resolveAgentIdStrict" in Agents).toBe(false)
  })
})

describe("Agents — Filter DSL", () => {
  it("compiles a single leaf filter", () => {
    const f = Agents.Filter.key("equal", "Counter()")
    const raw = Agents.toRawFilter(f)
    expect(raw.filters).toEqual([
      { filters: [{ tag: "key", val: { comparator: "equal", value: "Counter()" } }] },
    ])
  })

  it("compiles AND chains into a single AllFilter", () => {
    const f = Agents.Filter.key("equal", "X")
      .and(Agents.Filter.status("equal", "running"))
      .and(Agents.Filter.version("greater-equal", 1n))
    const raw = Agents.toRawFilter(f)
    expect(raw.filters.length).toBe(1)
    expect(raw.filters[0].filters.length).toBe(3)
  })

  it("compiles OR chains into multiple AllFilters", () => {
    const f = Agents.Filter.status("equal", "running").or(Agents.Filter.status("equal", "idle"))
    const raw = Agents.toRawFilter(f)
    expect(raw.filters.length).toBe(2)
  })

  it("expands `(A or B) and C` into proper DNF", () => {
    // (name=A or name=B) and status=running
    // -> (name=A and status=running) or (name=B and status=running)
    const f = Agents.Filter.key("equal", "A")
      .or(Agents.Filter.key("equal", "B"))
      .and(Agents.Filter.status("equal", "running"))
    const raw = Agents.toRawFilter(f)
    expect(raw.filters.length).toBe(2)
    for (const conj of raw.filters) {
      expect(conj.filters.length).toBe(2)
      const tags = conj.filters.map((p) => p.tag).sort()
      expect(tags).toEqual(["key", "status"])
    }
  })

  it("expands `A and (B or C)` into proper DNF", () => {
    const f = Agents.Filter.status("equal", "running").and(
      Agents.Filter.key("equal", "A").or(Agents.Filter.key("equal", "B")),
    )
    const raw = Agents.toRawFilter(f)
    expect(raw.filters.length).toBe(2)
    for (const conj of raw.filters) {
      expect(conj.filters.length).toBe(2)
    }
  })

  it("expands `(A or B) and (C or D)` into 4 conjunctions", () => {
    const f = Agents.Filter.key("equal", "A")
      .or(Agents.Filter.key("equal", "B"))
      .and(Agents.Filter.status("equal", "running").or(Agents.Filter.status("equal", "idle")))
    const raw = Agents.toRawFilter(f)
    expect(raw.filters.length).toBe(4)
  })
})

describe("Agents — getAgents stream", () => {
  it.effect("collects paged metadata in order", () =>
    Effect.gen(function* () {
      const a: Agents.AgentMetadata = {
        agentId: agentIdOf(0x12n),
        agentTypeName: "Counter",
        fingerprint: { highBits: 0n, lowBits: 3n },
        args: [],
        env: [],
        config: [],
        status: "running",
        componentRevision: 0n,
        retryCount: 0n,
        environmentId: { uuid: { highBits: 0n, lowBits: 1n } },
      }
      const b: Agents.AgentMetadata = {
        ...a,
        agentId: agentIdOf(0x13n),
      }
      const c: Agents.AgentMetadata = {
        ...a,
        agentId: agentIdOf(0x16n),
      }
      ApiHostMock.__seedAgentsForType("Counter", [[a, b], [c]])

      const out = yield* Stream.runCollect(Agents.getAgents({ agentTypeName: "Counter" }))
      expect(out.map((m) => m.agentId)).toEqual([
        agentIdOf(0x12n),
        agentIdOf(0x13n),
        agentIdOf(0x16n),
      ])
      expect(ApiHostMock.__getGetAgentsDisposeCount()).toBe(1)
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("disposes the pager when downstream stops early", () =>
    Effect.gen(function* () {
      const metadata: Agents.AgentMetadata = {
        agentId: agentIdOf(0x12n),
        agentTypeName: "Counter",
        fingerprint: { highBits: 0n, lowBits: 3n },
        args: [],
        env: [],
        config: [],
        status: "running",
        componentRevision: 0n,
        retryCount: 0n,
        environmentId: { uuid: { highBits: 0n, lowBits: 1n } },
      }
      ApiHostMock.__seedAgentsForType("Counter", [[metadata], [metadata]])

      yield* Stream.runCollect(Agents.getAgents({ agentTypeName: "Counter" }).pipe(Stream.take(1)))
      expect(ApiHostMock.__getGetAgentsDisposeCount()).toBe(1)
    }).pipe(Effect.provide(HostLayer)),
  )
})

describe("Agents — Promises", () => {
  it.effect("completion waits for the host and preserves success, refusal and failure", () =>
    Effect.gen(function* () {
      for (const outcome of [true, false, new Error("completion failed")]) {
        const id = yield* Effect.promise(() => ApiHostMock.createPromise())
        const entered = yield* Deferred.make<void>()
        let release!: () => void
        let settled = false
        const host = Layer.succeed(PromiseClient, {
          createPromise: ApiHostMock.createPromise,
          getPromise: ApiHostMock.getPromise,
          completePromise: () => {
            Effect.runSync(Deferred.succeed(entered, undefined))
            return new Promise<boolean>((resolve, reject) => {
              release = () => (outcome instanceof Error ? reject(outcome) : resolve(outcome))
            })
          },
        })
        const completion = yield* Effect.forkChild(
          Effect.exit(Agents.Promises.complete(id, new Uint8Array([3, 255, 19]))).pipe(
            Effect.tap(() =>
              Effect.sync(() => {
                settled = true
              }),
            ),
            Effect.provide(host),
          ),
        )
        yield* Deferred.await(entered)
        yield* Effect.yieldNow
        expect(settled).toBe(false)
        release()
        const exit = yield* Fiber.join(completion)
        expect(settled).toBe(true)
        if (outcome === true) {
          expect(exit).toEqual(Exit.succeed(true))
        } else {
          expect(Exit.isFailure(exit)).toBe(true)
          if (Exit.isFailure(exit)) {
            expect(Cause.squash(exit.cause)).toBeInstanceOf(
              outcome === false ? Agents.PromiseAlreadyCompletedError : Agents.AgentsHostError,
            )
          }
        }
      }
    }),
  )

  it.effect("complete fails with PromiseAlreadyCompletedError on a second call", () =>
    Effect.gen(function* () {
      const id = yield* Agents.Promises.create
      yield* Agents.Promises.complete(id, new Uint8Array([0]))
      const exit = yield* Effect.exit(Agents.Promises.complete(id, new Uint8Array([1])))
      expect(Exit.isFailure(exit)).toBe(true)
      if (Exit.isFailure(exit)) {
        const failure = exit.cause
        expect(String((failure as { failure?: unknown }).failure ?? failure)).toMatch(
          /PromiseAlreadyCompletedError/,
        )
      }
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("await resolves once the promise is completed", () =>
    Effect.gen(function* () {
      const id = yield* Agents.Promises.create
      // Race: complete in a tick.
      queueMicrotask(() => {
        ApiHostMock.completePromise(id, new Uint8Array([7]))
      })
      const payload = yield* Agents.Promises.await(id)
      expect(Array.from(payload)).toEqual([7])
      expect(ApiHostMock.__getGetPromiseResultDisposeCount()).toBe(1)
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("await returns immediately when already completed", () =>
    Effect.gen(function* () {
      const id = yield* Agents.Promises.create
      ApiHostMock.completePromise(id, new Uint8Array([42]))
      const payload = yield* Agents.Promises.await(id)
      expect(Array.from(payload)).toEqual([42])
      expect(ApiHostMock.__getGetPromiseResultDisposeCount()).toBe(1)
    }).pipe(Effect.provide(HostLayer)),
  )

  it.effect("await disposes the result handle when get fails", () =>
    Effect.gen(function* () {
      const id = yield* Agents.Promises.create
      ApiHostMock.__setPromiseGetError(new Error("get failed"))

      const exit = yield* Effect.exit(Agents.Promises.await(id))
      expect(Exit.isFailure(exit)).toBe(true)
      expect(ApiHostMock.__getGetPromiseResultDisposeCount()).toBe(1)
    }).pipe(Effect.provide(HostLayer)),
  )

  it.live("await is interruptible while the host promise remains pending", () =>
    Effect.gen(function* () {
      const id = yield* Agents.Promises.create
      const entered = yield* Deferred.make<void>()
      const pendingHost = Layer.succeed(PromiseClient, {
        createPromise: ApiHostMock.createPromise,
        completePromise: ApiHostMock.completePromise,
        getPromise: (promiseId) => {
          const handle = ApiHostMock.getPromise(promiseId)
          Effect.runSync(Deferred.succeed(entered, undefined))
          return handle
        },
      })
      // The promise is never completed; the awaiting fiber is interrupted.
      const fiber = yield* Effect.forkChild(
        Agents.Promises.await(id).pipe(Effect.provide(pendingHost)),
      )
      yield* Deferred.await(entered)
      yield* Fiber.interrupt(fiber)
      const exit = yield* Fiber.await(fiber)
      expect(Exit.isFailure(exit)).toBe(true)
      if (!Exit.isFailure(exit)) return
      expect(Cause.hasInterrupts(exit.cause)).toBe(true)
      expect(ApiHostMock.__getGetPromiseResultDisposeCount()).toBe(1)
    }).pipe(Effect.provide(HostLayer)),
  )

  // Defensive sanity check: keep the unused import alive so a future refactor
  // removing it doesn't go unnoticed.
  it("agent ids are stringifiable for diagnostics", () => {
    const id = agentIdOf(0x14n)
    expect(uuidToString(id.uuid)).toMatch(/^[0-9a-f]{8}-/)
  })
})
