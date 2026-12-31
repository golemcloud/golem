import { describe, expect, it, beforeEach } from "@effect/vitest"
import { vi } from "vitest"
import { Deferred, Effect, Exit, Fiber, Schedule, Scheduler, Schema, SchemaGetter } from "effect"
import { Activity, DurableDeferred, DurableQueue, Workflow } from "effect/workflow"
import { __resetAgents } from "../src/Agent.js"
import * as GolemWorkflow from "../src/GolemWorkflow.js"
import { HostLive } from "../src/host/HostLive.js"
import { guest } from "../src/internal/guest.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { v, type SchemaValue } from "../src/internal/schema-model/model.js"
import { anonymousPrincipal } from "./callers.js"
import {
  __failConstructorOnce,
  __getRecordedRpcCalls,
  __getRecordedRpcOpens,
  __resetRpc,
  __setLookupAgentIdImpl,
  __setRegisteredAgentTypes,
  __setRpcResponder,
  type RpcResponse,
} from "./mocks/golem-agent-host.js"
import { __getBeginCalls } from "./mocks/golem-durability.js"
import { withCaller } from "./mocks/golem-agent-invocation-context.js"

const wire = (...fields: Array<SchemaValue>) => schemaValueToWit(v.record(fields))
const run = () =>
  withCaller(anonymousPrincipal, () =>
    guest.invoke("run", wire(v.string(JSON.stringify({ id: "a" })), v.option())),
  )
const invoke = (method: string, ...fields: Array<SchemaValue>) =>
  withCaller(anonymousPrincipal, () => guest.invoke(method, wire(...fields)))
const initialize = (agentType: string) =>
  withCaller(anonymousPrincipal, () => guest.initialize(agentType, wire(v.string("execution"))))
const text = (value: Awaited<ReturnType<typeof run>>) => {
  const decoded = schemaValueFromWit(value!)
  if (decoded.tag === "string") return decoded.value
  return JSON.stringify(decoded)
}
/** The success value of a `Complete` run result. */
const completedWith = (value: Awaited<ReturnType<typeof run>>) => {
  const result = JSON.parse(text(value)) as {
    readonly _tag: string
    readonly exit?: { readonly _tag: string; readonly value?: unknown }
  }
  return result._tag === "Complete" && result.exit?._tag === "Success"
    ? result.exit.value
    : `not completed: ${JSON.stringify(result)}`
}
/** A void exit of a deferred, encoded as `DurableDeferred.done` sends it to the workflow agent. */
const encodedVoidExit = (deferred: DurableDeferred.DurableDeferred<typeof Schema.Void>) => {
  const exitSchema = deferred.exitSchema as unknown as Schema.Codec<Exit.Exit<void>, unknown>
  return JSON.stringify(
    Schema.encodeSync(
      Schema.toCodecJson(
        Schema.Exit(Schema.Union([Schema.Any, Schema.Void]), Schema.Any, Schema.Defect()),
      ),
    )(Schema.encodeSync(exitSchema)(Exit.void) as Exit.Exit<unknown, unknown>),
  )
}
/** The outcome of the workflow agent's `awaitComplete`. */
const outcome = (value: Awaited<ReturnType<typeof run>>) => {
  const decoded = schemaValueFromWit(value!)
  if (decoded.tag !== "enum") throw new Error(`Expected an enum, got ${decoded.tag}`)
  return ["complete", "timeout", "busy"][decoded.caseIndex]
}
/** Durability regions that the workflow engine opened. */
const engineRegions = () =>
  __getBeginCalls().filter(({ functionName }) => String(functionName).includes("effect-workflow"))

const resultTag = (value: Awaited<ReturnType<typeof run>>) => {
  const decoded = schemaValueFromWit(value!)
  if (decoded.tag !== "string") throw new Error(`Expected a string, got ${decoded.tag}`)
  return (JSON.parse(decoded.value) as { readonly _tag: string })._tag
}

describe("GolemWorkflow", () => {
  beforeEach(async () => {
    await __resetAgents()
    __resetRpc()
    __setRegisteredAgentTypes([])
  })

  it("does not start the body again while the finished run encodes its result", async () => {
    const encoding = Deferred.makeUnsafe<void>()
    const release = Deferred.makeUnsafe<void>()
    let bodyRuns = 0
    const GatedResult = Schema.String.pipe(
      Schema.decodeTo(Schema.String, {
        decode: SchemaGetter.passthrough(),
        encode: SchemaGetter.transformEffect((value: string) =>
          Deferred.succeed(encoding, undefined).pipe(
            Effect.andThen(Deferred.await(release)),
            Effect.as(value),
          ),
        ),
      }),
    )
    const Gated = Workflow.make("GatedEncode", {
      payload: { id: Schema.String },
      success: GatedResult,
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Gated, () =>
      Effect.sync(() => {
        bodyRuns++
        return `body run ${bodyRuns}`
      }),
    )
    await withCaller(anonymousPrincipal, () =>
      guest.initialize("GatedEncodeWorkflow", wire(v.string("execution"))),
    )

    const first = run()
    await Effect.runPromise(Deferred.await(encoding))
    // A second caller during the encoding gets `Suspended` at once, and does not wait in one of
    // the agent's running invocations.
    expect(resultTag(await run())).toBe("Suspended")
    Deferred.doneUnsafe(release, Effect.void)

    expect(resultTag(await first)).toBe("Complete")
    expect(resultTag(await run())).toBe("Complete")
    expect(bodyRuns).toBe(1)
  })

  it("retries a queue offer that fails with the caller's retry schedule", async () => {
    const queue = DurableQueue.make({
      name: "RetriedOffers",
      payload: { value: Schema.Number },
      idempotencyKey: ({ value }) => String(value),
    })
    GolemWorkflow.queueWorker(queue, ({ value }) => Effect.succeed(value))
    const Offering = Workflow.make("RetriedOffer", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Offering, () =>
      DurableQueue.process(queue, { value: 1 }, { retrySchedule: Schedule.recurs(1) }),
    )
    __setRpcResponder(() => ({ tag: "ok", val: undefined }))
    __failConstructorOnce((agentType) =>
      agentType === "RetriedOffersQueueWorker"
        ? { tag: "remote-internal-error", val: "transient" }
        : undefined,
    )
    await withCaller(anonymousPrincipal, () =>
      guest.initialize("RetriedOfferWorkflow", wire(v.string("execution"))),
    )

    let failure: unknown = undefined
    void run().catch((error: unknown) => (failure = error))
    await vi.waitFor(() =>
      expect(__getRecordedRpcCalls().map(({ methodName }) => methodName)).toEqual(["handle"]),
    )
    expect(
      __getRecordedRpcOpens().filter(
        ({ agentTypeName }) => agentTypeName === "RetriedOffersQueueWorker",
      ),
    ).toHaveLength(2)
    // The run waits for the worker to complete the item's deferred.
    expect(failure).toBeUndefined()
  })

  it("lets an activity read a deferred of its execution that it completed", async () => {
    const Ready = DurableDeferred.make("OwnReady", { success: Schema.String })
    const OwnDeferred = Workflow.make("OwnDeferred", {
      payload: { id: Schema.String },
      success: Schema.String,
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(OwnDeferred, () =>
      Activity.make({
        name: "complete-and-await",
        success: Schema.String,
        execute: Effect.gen(function* () {
          const token = yield* DurableDeferred.token(Ready)
          yield* DurableDeferred.succeed(Ready, { token, value: "ready" })
          return yield* DurableDeferred.await(Ready)
        }),
      }),
    )
    await initialize("OwnDeferredWorkflow")
    expect(completedWith(await run())).toBe("ready")
    expect(engineRegions()).toEqual([])
  })

  it("keeps a deferred that a nested activity completed, and the nested result", async () => {
    const Ready = DurableDeferred.make("NestedReady", { success: Schema.String })
    let innerRuns = 0
    const inner = Activity.make({
      name: "inner",
      success: Schema.Number,
      execute: Effect.gen(function* () {
        innerRuns++
        const token = yield* DurableDeferred.token(Ready)
        yield* DurableDeferred.succeed(Ready, { token, value: "ready" })
        return 7
      }),
    })
    const Nested = Workflow.make("NestedActivities", {
      payload: { id: Schema.String },
      success: Schema.String,
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Nested, () =>
      Effect.gen(function* () {
        const outer = yield* Activity.make({
          name: "outer",
          success: Schema.Number,
          execute: inner,
        })
        // The same name and attempt as the nested activity: the run reads its kept result.
        const again = yield* inner
        const ready = yield* DurableDeferred.await(Ready)
        return `${ready} ${outer} ${again}`
      }),
    )
    await initialize("NestedActivitiesWorkflow")
    expect(completedWith(await run())).toBe("ready 7 7")
    expect(innerRuns).toBe(1)
    expect(engineRegions()).toEqual([])
  })

  it("lets at most a few external callers wait in the workflow agent", async () => {
    const Gate = DurableDeferred.make("AwaitGate")
    const Gated = Workflow.make("AwaitWindow", {
      payload: { id: Schema.String },
      success: Schema.String,
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Gated, () => Effect.as(DurableDeferred.await(Gate), "done"))
    await initialize("AwaitWindowWorkflow")
    const first = run()
    const waiting = Array.from({ length: 4 }, () => invoke("awaitComplete"))
    // A fifth caller finds the cap reached, and does not wait in the agent.
    expect(outcome(await invoke("awaitComplete"))).toBe("busy")
    await invoke("deferredDone", v.string("AwaitGate"), v.string(encodedVoidExit(Gate)))
    expect(completedWith(await first)).toBe("done")
    expect((await Promise.all(waiting)).map(outcome)).toEqual(Array(4).fill("complete"))
    expect(outcome(await invoke("awaitComplete"))).toBe("complete")
  })

  it("gives the slot of a waiting caller back when its window ends", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
    try {
      const Gate = DurableDeferred.make("WindowGate")
      const Gated = Workflow.make("WindowEnd", {
        payload: { id: Schema.String },
        success: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      GolemWorkflow.implement(Gated, () => Effect.as(DurableDeferred.await(Gate), "done"))
      await initialize("WindowEndWorkflow")
      const first = run()
      const waiting = Array.from({ length: 4 }, () => invoke("awaitComplete"))
      expect(outcome(await invoke("awaitComplete"))).toBe("busy")

      await vi.advanceTimersByTimeAsync(30_000)
      expect((await Promise.all(waiting)).map(outcome)).toEqual(Array(4).fill("timeout"))
      // With the slots back, a new caller waits for the completion and does not get `busy`.
      const next = invoke("awaitComplete")
      await invoke("deferredDone", v.string("WindowGate"), v.string(encodedVoidExit(Gate)))
      expect(outcome(await next)).toBe("complete")
      expect(completedWith(await first)).toBe("done")
    } finally {
      vi.useRealTimers()
    }
  })

  it.effect("shares one remote wait between callers and ends their waits while it is queued", () =>
    Effect.gen(function* () {
      const Remote = Workflow.make("RemoteWait", {
        payload: { id: Schema.String },
        success: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      GolemWorkflow.implement(Remote, () => Effect.never)
      __setLookupAgentIdImpl(() => ({ uuid: { highBits: 0x2n, lowBits: 0x2n } }))
      let release: (response: RpcResponse) => void = () => {}
      const queued = new Promise<RpcResponse>((resolve) => (release = resolve))
      __setRpcResponder(({ methodName }) =>
        methodName === "run"
          ? { tag: "ok", val: schemaValueToWit(v.string(JSON.stringify({ _tag: "Suspended" }))) }
          : queued,
      )
      const remoteWaits = () =>
        __getRecordedRpcCalls().filter(({ methodName }) => methodName === "awaitComplete")

      const callers = yield* Effect.forEach([1, 2, 3], () =>
        Effect.forkChild(Remote.execute({ id: "a" })),
      )
      yield* Effect.promise(() =>
        vi.waitFor(() => {
          expect(
            __getRecordedRpcCalls().filter(({ methodName }) => methodName === "run"),
          ).toHaveLength(3)
          expect(remoteWaits()).toHaveLength(1)
        }),
      )
      // The remote call is still queued in the workflow agent, and the callers end at once.
      yield* Fiber.interruptAll(callers)

      release({ tag: "ok", val: schemaValueToWit(v.enum(1)) })
      yield* Effect.promise(() => new Promise((resolve) => setTimeout(resolve, 50)))
      // No caller waits any more, so the remote wait does not call again.
      expect(remoteWaits()).toHaveLength(1)
    }).pipe(Effect.provide(GolemWorkflow.layer), Effect.provide(HostLive)),
  )

  it.effect("stops a remote wait after a busy reply once its last caller left", () =>
    Effect.gen(function* () {
      const Remote = Workflow.make("RemoteBusy", {
        payload: { id: Schema.String },
        success: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      GolemWorkflow.implement(Remote, () => Effect.never)
      __setLookupAgentIdImpl(() => ({ uuid: { highBits: 0x2n, lowBits: 0x3n } }))
      const releases: Array<(response: RpcResponse) => void> = []
      __setRpcResponder(({ methodName }) =>
        methodName === "run"
          ? { tag: "ok", val: schemaValueToWit(v.string(JSON.stringify({ _tag: "Suspended" }))) }
          : new Promise<RpcResponse>((resolve) => releases.push(resolve)),
      )
      const remoteWaits = () =>
        __getRecordedRpcCalls().filter(({ methodName }) => methodName === "awaitComplete")

      const settle = Effect.promise(() => new Promise((resolve) => setTimeout(resolve, 50)))
      const busy: RpcResponse = { tag: "ok", val: schemaValueToWit(v.enum(2)) }
      const attach = (calls: number) =>
        Effect.gen(function* () {
          const caller = yield* Effect.forkChild(Remote.execute({ id: "a" }))
          yield* Effect.promise(() => vi.waitFor(() => expect(remoteWaits()).toHaveLength(calls)))
          return caller
        })

      // The last caller leaves while the call is queued, and then the call returns `busy`.
      const first = yield* attach(1)
      yield* Fiber.interrupt(first)
      releases[0]!(busy)
      yield* settle
      // The last caller leaves while the watch sleeps after a `busy` reply.
      const second = yield* attach(2)
      releases[1]!(busy)
      yield* settle
      yield* Fiber.interrupt(second)
      yield* settle
      // Each time the watch stopped instead of sleeping out a window, so a new caller waits at
      // once.
      const third = yield* attach(3)
      yield* Fiber.interrupt(third)
      releases[2]!(busy)
    }).pipe(Effect.provide(GolemWorkflow.layer), Effect.provide(HostLive)),
  )

  it.effect("keeps the watch of a new caller that attaches while an old watch stops", () =>
    Effect.gen(function* () {
      const Remote = Workflow.make("RemoteReplaced", {
        payload: { id: Schema.String },
        success: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      GolemWorkflow.implement(Remote, () => Effect.never)
      __setLookupAgentIdImpl(() => ({ uuid: { highBits: 0x2n, lowBits: 0x4n } }))
      const pending: Array<(response: RpcResponse) => void> = []
      __setRpcResponder(({ methodName }) =>
        methodName === "run"
          ? { tag: "ok", val: schemaValueToWit(v.string(JSON.stringify({ _tag: "Suspended" }))) }
          : new Promise<RpcResponse>((resolve) => pending.push(resolve)),
      )
      const tick = (ms = 5) =>
        Effect.promise(() => new Promise((resolve) => setTimeout(resolve, ms)))
      const busy: RpcResponse = { tag: "ok", val: schemaValueToWit(v.enum(2)) }
      const complete: RpcResponse = { tag: "ok", val: schemaValueToWit(v.enum(0)) }

      // A scheduler that holds the old watch after each step, so that the test chooses the step
      // after which a new caller attaches.
      const test = yield* Effect.fiber
      let stepping = false
      let capture = false
      const held: Array<() => void> = []
      const base = new Scheduler.MixedScheduler()
      const stepped: Scheduler.Scheduler = {
        executionMode: "async",
        shouldYield: (fiber) => {
          if (stepping && fiber !== test) return (capture = true)
          return base.shouldYield(fiber)
        },
        makeDispatcher: () => {
          const dispatcher = base.makeDispatcher()
          return {
            scheduleTask: (task, priority) => {
              if (!capture) return dispatcher.scheduleTask(task, priority)
              capture = false
              held.push(task)
            },
            flush: () => dispatcher.flush(),
          }
        },
      }

      const scenario = (steps: number) =>
        Effect.gen(function* () {
          const execute = Effect.forkChild(Remote.execute({ id: `a${steps}` }))
          const first = yield* execute
          yield* Effect.promise(() =>
            vi.waitFor(() => expect(pending).toHaveLength(1), { interval: 1 }),
          )
          yield* Fiber.interrupt(first)
          stepping = true
          pending.shift()!(busy)
          let taken = 0
          for (let wait = 0; taken < steps && wait < 20; ) {
            if (held.length === 0) {
              yield* tick(1)
              wait++
              continue
            }
            held.shift()!()
            taken++
          }
          stepping = false
          const second = yield* execute
          yield* tick()
          held.splice(0).forEach((task) => task())
          yield* tick()
          const third = yield* execute
          yield* tick()
          // The second and the third caller wait through one watch: at most one call is open.
          expect(pending.length, `after ${steps} steps`).toBeLessThanOrEqual(1)
          yield* Fiber.interruptAll([second, third])
          pending.splice(0).forEach((release) => release(complete))
          yield* tick()
          // The old watch ended before the chosen step, so every step was tried.
          return taken < steps
        }).pipe(Effect.provideService(Scheduler.Scheduler, stepped))

      for (let steps = 0; !(yield* scenario(steps)); steps++);
    }).pipe(Effect.provide(GolemWorkflow.layer), Effect.provide(HostLive)),
  )

  it("interrupts a parent that waits for its child, and the child with it", async () => {
    const Child = Workflow.make("HeldChild", {
      payload: { id: Schema.String },
      success: Schema.String,
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Child, () => Effect.never)
    const Parent = Workflow.make("HeldParent", {
      payload: { id: Schema.String },
      success: Schema.String,
      idempotencyKey: ({ id }) => id,
    })
    let compensations = 0
    GolemWorkflow.implement(Parent, () =>
      Effect.gen(function* () {
        yield* Activity.make({ name: "reserve", execute: Effect.void }).pipe(
          Workflow.withCompensation(() => Effect.sync(() => compensations++)),
        )
        yield* Child.execute({ id: "child" })
        return "child succeeded"
      }),
    )
    __setLookupAgentIdImpl(() => ({ uuid: { highBits: 0x3n, lowBits: 0x1n } }))
    let release: (response: RpcResponse) => void = () => {}
    const childRun = new Promise<RpcResponse>((resolve) => (release = resolve))
    __setRpcResponder(({ methodName }) =>
      methodName === "run" ? childRun : { tag: "ok", val: undefined },
    )
    const calls = (methodName: string) =>
      __getRecordedRpcCalls().filter((call) => call.methodName === methodName)
    await initialize("HeldParentWorkflow")

    const parent = run()
    await vi.waitFor(() => expect(calls("run")).toHaveLength(1))
    await invoke("interrupt", v.bool(false))
    const result = JSON.parse(text(await parent)) as {
      readonly _tag: string
      readonly exit: { readonly _tag: string }
    }
    expect(result._tag).toBe("Complete")
    expect(result.exit._tag).toBe("Failure")
    expect(compensations).toBe(1)
    expect(calls("interrupt").map(({ agentTypeName }) => agentTypeName)).toEqual([
      "HeldChildWorkflow",
    ])
    // The child's late success does not change the parent's outcome.
    release({
      tag: "ok",
      val: schemaValueToWit(
        v.string(JSON.stringify({ _tag: "Complete", exit: { _tag: "Success", value: "late" } })),
      ),
    })
    expect(JSON.parse(text(await run()))).toEqual(result)
  })

  it("does not start the body after an unsafe interrupt during the run's setup", async () => {
    const decoding = Deferred.makeUnsafe<void>()
    const release = Deferred.makeUnsafe<void>()
    const GatedId = Schema.String.pipe(
      Schema.decodeTo(Schema.String, {
        decode: SchemaGetter.transformEffect((value: string) =>
          Deferred.succeed(decoding, undefined).pipe(
            Effect.andThen(Deferred.await(release)),
            Effect.as(value),
          ),
        ),
        encode: SchemaGetter.passthrough(),
      }),
    )
    const Gated = Workflow.make("GatedDecode", {
      payload: { id: GatedId },
      idempotencyKey: ({ id }) => id,
    })
    let bodyRuns = 0
    GolemWorkflow.implement(Gated, () =>
      Effect.andThen(
        Effect.sync(() => bodyRuns++),
        Effect.never,
      ),
    )
    __setRpcResponder(() => ({ tag: "ok", val: undefined }))
    // The agent binds to itself to schedule its own resume.
    __setRegisteredAgentTypes([{ agentType: { typeName: "GatedDecodeWorkflow" } }])
    await initialize("GatedDecodeWorkflow")

    const first = run()
    await Effect.runPromise(Deferred.await(decoding))
    await invoke("interrupt", v.bool(true))
    Deferred.doneUnsafe(release, Exit.void)
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(bodyRuns).toBe(0)
    expect(resultTag(await first)).toBe("Suspended")
    // The execution runs again to record the interrupt.
    expect(
      __getRecordedRpcCalls().filter(
        ({ kind, methodName }) => kind === "schedule" && methodName === "resume",
      ),
    ).toHaveLength(1)
  })

  it("keeps a parent whose wake failed, and wakes it on the next run", async () => {
    const Gate = DurableDeferred.make("SharedGate")
    const Shared = Workflow.make("SharedWakes", {
      payload: { id: Schema.String },
      success: Schema.String,
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Shared, () => Effect.as(DurableDeferred.await(Gate), "done"))
    __setLookupAgentIdImpl(() => ({ uuid: { highBits: 0x3n, lowBits: 0x2n } }))
    __setRpcResponder(() => ({ tag: "ok", val: undefined }))
    const runFor = (parent: string) =>
      invoke(
        "run",
        v.string(JSON.stringify({ id: "a" })),
        v.option(v.record([v.string(parent), v.string("p")])),
      )
    const woken = () =>
      __getRecordedRpcCalls()
        .filter(({ methodName }) => methodName === "resume")
        .map(({ agentTypeName }) => agentTypeName)
    await initialize("SharedWakesWorkflow")

    const first = runFor("WakeFirst")
    expect(resultTag(await runFor("WakeSecond"))).toBe("Suspended")
    // The connection to the first parent fails once.
    __failConstructorOnce((agentType) =>
      agentType === "WakeFirstWorkflow"
        ? { tag: "remote-internal-error", val: "unreachable" }
        : undefined,
    )
    await invoke("deferredDone", v.string("SharedGate"), v.string(encodedVoidExit(Gate)))
    expect(completedWith(await first)).toBe("done")
    expect(woken()).toEqual(["WakeSecondWorkflow"])

    expect(completedWith(await run())).toBe("done")
    expect(woken()).toEqual(["WakeSecondWorkflow", "WakeFirstWorkflow"])
    expect(completedWith(await run())).toBe("done")
    expect(woken()).toEqual(["WakeSecondWorkflow", "WakeFirstWorkflow"])
  })

  it("answers a duplicate run of a died execution with its defect, and reruns it on a wake", async () => {
    const Dying = Workflow.make("DiesOnce", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.CaptureDefects, false)
    let bodyRuns = 0
    GolemWorkflow.implement(Dying, () =>
      Effect.suspend(() => {
        bodyRuns++
        return Effect.die(new Error("boom"))
      }),
    )
    await initialize("DiesOnceWorkflow")

    await expect(run()).rejects.toBeDefined()
    await expect(run()).rejects.toBeDefined()
    expect(bodyRuns).toBe(1)
    await expect(invoke("resume", v.enum(0))).rejects.toBeDefined()
    expect(bodyRuns).toBe(2)
  })

  it("wakes the parents of a completed execution when a finalizer dies", async () => {
    const Cleanup = Workflow.make("DyingCleanup", {
      payload: { id: Schema.String },
      success: Schema.String,
      error: Schema.String,
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    let bodyRuns = 0
    GolemWorkflow.implement(Cleanup, () =>
      Effect.gen(function* () {
        if (bodyRuns++ > 0) return "done"
        yield* Workflow.addFinalizer(() => Effect.die(new Error("cleanup failed")))
        return yield* Effect.fail("retry later")
      }),
    )
    __setLookupAgentIdImpl(() => ({ uuid: { highBits: 0x3n, lowBits: 0x3n } }))
    __setRpcResponder(() => ({ tag: "ok", val: undefined }))
    await initialize("DyingCleanupWorkflow")

    const parent = v.option(v.record([v.string("CleanupParent"), v.string("p")]))
    const first = await invoke("run", v.string(JSON.stringify({ id: "a" })), parent)
    expect(resultTag(first)).toBe("Suspended")
    // The resumed run completes, and the finalizer of the first run dies when the execution
    // scope closes. The invocation reports the failure.
    await expect(invoke("resume", v.enum(0))).rejects.toBeDefined()
    expect(
      __getRecordedRpcCalls()
        .filter(({ methodName }) => methodName === "resume")
        .map(({ agentTypeName }) => agentTypeName),
    ).toEqual(["CleanupParentWorkflow"])
    expect(outcome(await invoke("awaitComplete"))).toBe("complete")
    expect(completedWith(await run())).toBe("done")
  })
})
