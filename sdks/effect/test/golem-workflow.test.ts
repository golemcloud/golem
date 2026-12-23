/**
 * Runs the runner agent of `GolemWorkflow` against a mocked control agent, and the control agent
 * alone. The `workflowConformance` integration case covers both agents on a Golem server.
 */
import { afterEach, beforeEach, describe, expect, it } from "@effect/vitest"
import { Effect, Schema, type Scope } from "effect"
import { Activity, DurableDeferred, Workflow, WorkflowEngine } from "effect/workflow"
import { __resetAgents } from "../src/Agent.js"
import * as GolemWorkflow from "../src/GolemWorkflow.js"
import { guest } from "../src/internal/guest.js"
import { v, type SchemaValue } from "../src/internal/schema-model/model.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import {
  __getRecordedRpcCalls,
  __resetMakeAgentIdImpl,
  __resetParseAgentIdImpl,
  __resetRpc,
  __setMakeAgentIdImpl,
  __setParseAgentIdImpl,
  __setRpcResponder,
} from "./mocks/golem-agent-host.js"
import { completePromise, getSelfMetadata } from "./mocks/golem-api-host.js"

const anonymous = { tag: "anonymous" } as const
const wire = (...fields: Array<SchemaValue>) => schemaValueToWit(v.record(fields))

const interruptKinds = ["safe", "unsafe"] as const
type InterruptKind = (typeof interruptKinds)[number]
const interruptValue = (kind: InterruptKind | undefined) =>
  v.option(kind === undefined ? undefined : v.enum(interruptKinds.indexOf(kind)))

const wakeModes = ["explicit", "automatic"] as const
type WakeMode = (typeof wakeModes)[number]

/** The interrupt that the mocked control agent took. */
let interrupted: InterruptKind | undefined
/** The values of the completed deferreds on the mocked control agent, by name. */
const deferreds = new Map<string, string>()
/** Completes the promise of a deferred that the runner starts to wait for, or leaves it open. */
let onWait: (complete: (payload: string) => void) => void = () => {}
/** Whether the next `resume` call fails before Golem takes it. */
let failResume = false

const fieldsOf = (input: Parameters<typeof schemaValueFromWit>[0]) => {
  const value = schemaValueFromWit(input)
  if (value.tag !== "record") throw new Error("Expected a record")
  return value.fields
}
const textOf = (value: SchemaValue | undefined) => {
  if (value?.tag !== "string") throw new Error("Expected a string")
  return value.value
}
const optionalText = (text: string | undefined) =>
  v.option(text === undefined ? undefined : v.string(text))

const isSuccess = (encoded: string) => {
  const result = JSON.parse(encoded)
  return result._tag === "Complete" && result.exit._tag === "Success"
}

const completeWait = (encodedId: string, payload: string) => {
  const { high, low, agentId, oplogIdx } = JSON.parse(encodedId)
  completePromise(
    {
      agentId: {
        componentId: { uuid: { highBits: BigInt(high), lowBits: BigInt(low) } },
        agentId,
      },
      oplogIdx: BigInt(oplogIdx),
    },
    new TextEncoder().encode(payload),
  )
}

/** Answers the calls that the runner makes to its control agent. */
const controlAgent = (
  methodName: string,
  fields: ReadonlyArray<SchemaValue>,
): SchemaValue | undefined => {
  switch (methodName) {
    case "begin":
      return interruptValue(interrupted)
    case "deferredDone":
      deferreds.set(textOf(fields[0]), textOf(fields[1]))
      return undefined
    case "deferredExit":
      return v.ok(optionalText(deferreds.get(textOf(fields[0]))))
    case "awaitDeferred": {
      const cleanup = fields[2]?.tag === "bool" && fields[2].value
      if (interrupted !== undefined && !cleanup) return v.ok(optionalText("interrupt"))
      onWait((payload) => completeWait(textOf(fields[1]), payload))
      return v.ok(optionalText(undefined))
    }
    case "reportResult":
      return v.ok(v.bool(interrupted !== "unsafe" || !isSuccess(textOf(fields[0]))))
    default:
      return undefined
  }
}

beforeEach(async () => {
  await __resetAgents()
  __resetRpc()
  interrupted = undefined
  deferreds.clear()
  onWait = () => {}
  failResume = false
  __setRpcResponder(({ methodName, input }) => {
    if (methodName === "resume" && failResume) {
      failResume = false
      return { tag: "throw", error: { tag: "remote-internal-error", val: "not sent" } }
    }
    const value = controlAgent(methodName, fieldsOf(input))
    return { tag: "ok", val: value === undefined ? undefined : schemaValueToWit(value) }
  })
})

const start = (tag: string) =>
  guest.initialize(`${tag}Workflow`, wire(v.string("execution")), anonymous)

const parentValue = (executionId: string) =>
  v.record([v.string("ParentTag"), v.string(executionId)])

/** Calls `run`, as a parent execution when `parent` is given, and returns the run's result. */
const run = async (parent?: string) => {
  const value = await guest.invoke(
    "run",
    wire(
      v.string(JSON.stringify({ id: "a" })),
      v.option(parent === undefined ? undefined : parentValue(parent)),
    ),
    anonymous,
  )
  const decoded = schemaValueFromWit(value!)
  if (decoded.tag !== "string") throw new Error(`Expected a string, got ${decoded.tag}`)
  return JSON.parse(decoded.value) as { readonly _tag: string; readonly failed?: boolean }
}

const resume = (mode: WakeMode = "explicit") =>
  guest.invoke("resume", wire(v.enum(wakeModes.indexOf(mode))), anonymous)

/** The attempts to resume an execution of a workflow, as `<execution ID>:<mode>`. */
const wakes = (tag: string) =>
  __getRecordedRpcCalls()
    .filter((call) => call.agentTypeName === `${tag}Workflow` && call.methodName === "resume")
    .map(({ constructorValue, input }) => {
      const mode = fieldsOf(input)[0]
      return `${textOf(fieldsOf(constructorValue)[0])}:${mode?.tag === "enum" ? wakeModes[mode.caseIndex] : "?"}`
    })

const parentWakes = () => wakes("ParentTag")

/** The results that the runner reported to the control agent. */
const reportedResults = () =>
  __getRecordedRpcCalls()
    .filter(({ methodName }) => methodName === "reportResult")
    .map(({ input }) => textOf(fieldsOf(input)[0]))

describe("GolemWorkflow runner", () => {
  it("compensates once when an interrupt completes an execution that ran twice", async () => {
    const compensations: Array<string> = []
    const Refund = Workflow.make("Refund", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    GolemWorkflow.implement(Refund, () =>
      Effect.gen(function* () {
        yield* Activity.make({ name: "charge", execute: Effect.void }).pipe(
          Refund.withCompensation(() => Effect.sync(() => void compensations.push("refund"))),
        )
        yield* Activity.make({ name: "ship", execute: Effect.die("boom") })
      }),
    )
    await start("Refund")

    expect(await run()).toMatchObject({ _tag: "Suspended", failed: true })
    expect(compensations).toEqual([])

    interrupted = "safe"
    await resume()
    expect((await run())._tag).toBe("Complete")
    expect(compensations).toEqual(["refund"])
  })

  it("keeps one empty scope across suspended runs, and every scope with a finalizer", async () => {
    const scopes: Array<Scope.Closeable> = []
    const finalized: Array<number> = []
    const Retried = Workflow.make("RetriedScopes", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    GolemWorkflow.implement(Retried, () =>
      Effect.gen(function* () {
        const attempt = scopes.push((yield* WorkflowEngine.WorkflowInstance).scope)
        if (attempt === 5 || attempt === 6)
          yield* Workflow.addFinalizer(() => Effect.sync(() => void finalized.push(attempt)))
        if (attempt < 10) return yield* Effect.die("boom")
      }),
    )
    await start("RetriedScopes")
    await run()
    for (let i = 0; i < 9; i++) await resume()
    expect(scopes).toHaveLength(10)
    // Runs 1 to 5 share one scope until run 5 fills it. Run 6 fills its own, and 7 to 10 share one.
    expect(scopes.map((scope) => Array.from(new Set(scopes)).indexOf(scope))).toEqual([
      0, 0, 0, 0, 0, 1, 2, 2, 2, 2,
    ])
    expect(await run()).toMatchObject({ _tag: "Complete", exit: { _tag: "Success" } })
    expect(finalized).toEqual([6, 5])
  })

  it.each([
    [1, "Success"],
    [2, "Success"],
    [1, "Failure"],
    [2, "Failure"],
  ] as const)(
    "reports a defect of a finalizer that run %s added to a %s",
    async (addedBy, outcome) => {
      const finalized: Array<string> = []
      const tag = `DyingFinalizer${addedBy}${outcome}`
      const Dying = Workflow.make(tag, {
        payload: { id: Schema.String },
        error: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      let attempts = 0
      GolemWorkflow.implement(Dying, () =>
        Effect.gen(function* () {
          const attempt = ++attempts
          yield* Workflow.addFinalizer(() =>
            Effect.sync(() => void finalized.push(`other:${attempt}`)),
          )
          if (attempt === addedBy)
            yield* Workflow.addFinalizer(() => Effect.die(new Error("cleanup failed")))
          if (attempt === 1) yield* Workflow.suspend(yield* WorkflowEngine.WorkflowInstance)
          if (outcome === "Failure") return yield* Effect.fail("rejected")
        }),
      )
      await start(tag)
      expect((await run("parent"))._tag).toBe("Suspended")
      await resume()

      const result = await run()
      expect(result).toMatchObject({ _tag: "Complete", exit: { _tag: "Failure" } })
      expect(JSON.stringify(result)).toContain("cleanup failed")
      expect(JSON.stringify(result).includes("rejected")).toBe(outcome === "Failure")
      expect(reportedResults().map((reported) => JSON.parse(reported)._tag)).toEqual([
        "Suspended",
        "Complete",
      ])
      expect(parentWakes()).toEqual(["parent:automatic"])
      expect(finalized).toEqual(["other:2", "other:1"])
    },
  )

  it.each([1, 2])(
    "without CaptureDefects, a defect of a finalizer that run %s added fails the runner",
    async (addedBy) => {
      const tag = `UncapturedDefect${addedBy}`
      const Uncaptured = Workflow.make(tag, {
        payload: { id: Schema.String },
        idempotencyKey: ({ id }) => id,
      }).annotate(Workflow.CaptureDefects, false)
      let attempts = 0
      GolemWorkflow.implement(Uncaptured, () =>
        Effect.gen(function* () {
          const attempt = ++attempts
          if (attempt === addedBy)
            yield* Workflow.addFinalizer(() => Effect.die(new Error("cleanup failed")))
          if (attempt === 1) yield* Workflow.suspend(yield* WorkflowEngine.WorkflowInstance)
        }),
      )
      await start(tag)
      expect((await run())._tag).toBe("Suspended")
      await expect(resume()).rejects.toThrow("cleanup failed")
    },
  )

  it("starts no new activity once an interrupt is pending", async () => {
    const steps: Array<string> = []
    const Cancelled = Workflow.make("Cancelled", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    let recovered = false
    GolemWorkflow.implement(Cancelled, () =>
      Effect.gen(function* () {
        yield* Activity.make({
          name: "reserve",
          execute: Effect.sync(() => void steps.push("reserve")),
        }).pipe(
          Cancelled.withCompensation(() =>
            Activity.make({
              name: "release",
              execute: Effect.sync(() => void steps.push("release")),
            }),
          ),
        )
        if (!recovered) return yield* Effect.die("boom")
        yield* Activity.make({
          name: "charge",
          execute: Effect.sync(() => void steps.push("charge")),
        })
      }),
    )
    await start("Cancelled")
    expect((await run())._tag).toBe("Suspended")

    recovered = true
    interrupted = "safe"
    await resume()
    expect((await run())._tag).toBe("Complete")
    expect(steps).toEqual(["reserve", "release"])
  })

  it("starts no new activity after an interrupt that arrives during an activity", async () => {
    const steps: Array<string> = []
    const Interrupted = Workflow.make("InterruptedDuringActivity", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Interrupted, () =>
      Effect.gen(function* () {
        yield* Activity.make({
          name: "reserve",
          execute: Effect.sync(() => {
            steps.push("reserve")
            interrupted = "safe"
          }),
        }).pipe(Interrupted.withCompensation(() => Effect.sync(() => void steps.push("release"))))
        yield* Activity.make({
          name: "charge",
          execute: Effect.sync(() => void steps.push("charge")),
        })
      }),
    )
    await start("InterruptedDuringActivity")
    expect(await run()).toMatchObject({ _tag: "Complete", exit: { _tag: "Failure" } })
    expect(steps).toEqual(["reserve", "release"])
  })

  it.each([
    ["safe", ["reserve"]],
    ["unsafe", ["reserve", "release"]],
  ] as const)("a %s interrupt that arrives during the last activity", async (kind, expected) => {
    const steps: Array<string> = []
    const tag = `LastActivity${kind}`
    const LastActivity = Workflow.make(tag, {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(LastActivity, () =>
      Activity.make({
        name: "reserve",
        execute: Effect.sync(() => {
          steps.push("reserve")
          interrupted = kind
        }),
      }).pipe(LastActivity.withCompensation(() => Effect.sync(() => void steps.push("release")))),
    )
    await start(tag)
    expect(await run()).toMatchObject({
      _tag: "Complete",
      exit: { _tag: kind === "safe" ? "Success" : "Failure" },
    })
    expect(steps).toEqual(expected)
  })

  it.each([
    ["safe", []],
    ["unsafe", ["release"]],
  ] as const)("a pending %s interrupt of a run that completes", async (kind, compensations) => {
    const steps: Array<string> = []
    // Agent specs are cached by workflow tag, so each case needs its own.
    const tag = `Finishing${kind}`
    const Finishing = Workflow.make(tag, {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    let recovered = false
    GolemWorkflow.implement(Finishing, () =>
      Effect.gen(function* () {
        yield* Activity.make({ name: "reserve", execute: Effect.void }).pipe(
          Finishing.withCompensation(() => Effect.sync(() => void steps.push("release"))),
        )
        if (!recovered) return yield* Effect.die("boom")
      }),
    )
    await start(tag)
    expect((await run())._tag).toBe("Suspended")

    recovered = true
    interrupted = kind
    await resume()
    expect(await run()).toMatchObject({
      _tag: "Complete",
      exit: { _tag: kind === "safe" ? "Success" : "Failure" },
    })
    expect(steps).toEqual(compensations)
  })

  it("runs again when interruptUnsafe arrives while its finalizers run", async () => {
    const steps: Array<string> = []
    const Finalizing = Workflow.make("InterruptedFinalizer", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Finalizing, () =>
      Effect.gen(function* () {
        yield* Workflow.addFinalizer((exit) =>
          Effect.sync(() => {
            steps.push(`finalizer:${exit._tag}`)
            interrupted = "unsafe"
          }),
        )
        yield* Activity.make({
          name: "reserve",
          execute: Effect.sync(() => void steps.push("reserve")),
        }).pipe(Finalizing.withCompensation(() => Effect.sync(() => void steps.push("release"))))
      }),
    )
    await start("InterruptedFinalizer")
    const result = await run("parent")
    expect(result).toMatchObject({ _tag: "Complete", exit: { _tag: "Failure" } })
    expect(JSON.stringify(result)).toContain('"Interrupt"')
    expect(steps).toEqual(["reserve", "finalizer:Success", "release", "finalizer:Failure"])
    expect(parentWakes()).toEqual(["parent:automatic"])
  })

  it.each(interruptKinds)(
    "compensates fully when a %s interrupt arrives during a compensation",
    async (kind) => {
      const steps: Array<string> = []
      const tag = `Compensating${kind}`
      const Compensating = Workflow.make(tag, {
        payload: { id: Schema.String },
        error: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      const step = (name: string, then: () => void = () => {}) =>
        Activity.make({
          name,
          execute: Effect.sync(() => {
            steps.push(name)
            then()
          }),
        })
      GolemWorkflow.implement(Compensating, () =>
        Effect.gen(function* () {
          yield* step("charge").pipe(Compensating.withCompensation(() => step("refund")))
          yield* step("reserve").pipe(
            Compensating.withCompensation(() => step("release", () => void (interrupted = kind))),
          )
          return yield* Effect.fail("rejected")
        }),
      )
      await start(tag)
      await run()
      expect(steps).toEqual(["charge", "reserve", "release", "refund"])
      const reported = reportedResults()
      expect(reported).toHaveLength(1)
      expect(JSON.parse(reported[0]!)).toMatchObject({
        _tag: "Complete",
        exit: { _tag: "Failure", cause: [{ _tag: "Fail", error: "rejected" }] },
      })
    },
  )

  it.each(["before", "during"] as const)(
    "a compensation keeps waiting when an interrupt arrives %s the wait",
    async (when) => {
      const steps: Array<string> = []
      const tag = `WaitingCompensation${when}`
      const Waiting = Workflow.make(tag, {
        payload: { id: Schema.String },
        error: Schema.String,
        idempotencyKey: ({ id }) => id,
      })
      const Refunded = DurableDeferred.make("Refunded")
      let waits = 0
      onWait = (complete) => {
        if (++waits === 1 && when === "during") {
          interrupted = "safe"
          complete("interrupt")
        } else complete(JSON.stringify({ _tag: "Success", value: null }))
      }
      GolemWorkflow.implement(Waiting, () =>
        Effect.gen(function* () {
          yield* Activity.make({ name: "charge", execute: Effect.void }).pipe(
            Waiting.withCompensation(() =>
              Effect.gen(function* () {
                if (when === "before") interrupted = "safe"
                yield* DurableDeferred.await(Refunded)
                steps.push("refunded")
              }).pipe(Effect.orDie),
            ),
          )
          return yield* Effect.fail("rejected")
        }),
      )
      await start(tag)
      expect(JSON.stringify(await run())).toContain("rejected")
      expect(steps).toEqual(["refunded"])
      expect(waits).toBe(when === "during" ? 2 : 1)
    },
  )

  it("completes when the workflow completes a deferred with any name", async () => {
    const Named = Workflow.make("NamedDeferred", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    const deferred = DurableDeferred.make("GolemWorkflow/InterruptUnsafe")
    GolemWorkflow.implement(Named, () =>
      Effect.gen(function* () {
        const token = yield* DurableDeferred.token(deferred)
        yield* DurableDeferred.succeed(deferred, { token, value: undefined })
      }),
    )
    await start("NamedDeferred")
    expect(await run()).toMatchObject({ _tag: "Complete", exit: { _tag: "Success" } })
    expect(Array.from(deferreds.keys())).toEqual(["GolemWorkflow/InterruptUnsafe"])
  })

  it("does not wake a parent that started it detached", async () => {
    const Child = Workflow.make("DetachedChild", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    const Starter = Workflow.make("Starter", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Child, () => Effect.void)
    GolemWorkflow.implement(Starter, ({ id }) =>
      Effect.gen(function* () {
        yield* Child.execute({ id: `${id}-linked` }, { discard: true })
        yield* Child.execute({ id: `${id}-detached` }, { discard: true, detached: true })
      }),
    )
    await start("Starter")
    expect((await run())._tag).toBe("Complete")

    const parents = __getRecordedRpcCalls()
      .filter(({ methodName }) => methodName === "run")
      .map(({ input }) => {
        const decoded = schemaValueFromWit(input)
        return decoded.tag === "record" ? decoded.fields[1] : decoded
      })
    expect(parents).toEqual([
      v.option(v.record([v.string("Starter"), v.string("execution")])),
      v.option(),
    ])
  })

  it("wakes every parent, also one that attached while the execution was suspended", async () => {
    let attempts = 0
    const Shared = Workflow.make("Shared", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    GolemWorkflow.implement(Shared, () =>
      Effect.suspend(() => (++attempts === 1 ? Effect.die("boom") : Effect.void)),
    )
    await start("Shared")
    expect((await run("first"))._tag).toBe("Suspended")
    expect((await run("second"))._tag).toBe("Suspended")
    expect(parentWakes()).toEqual([])

    await resume()
    expect(parentWakes()).toEqual(["first:automatic", "second:automatic"])
  })

  it.each(["resume", "run"] as const)(
    "wakes the other parents when one wake fails, and tries it again on the next %s",
    async (next) => {
      let attempts = 0
      const tag = `FailedWake${next}`
      const Shared = Workflow.make(tag, {
        payload: { id: Schema.String },
        idempotencyKey: ({ id }) => id,
      }).annotate(Workflow.SuspendOnFailure, true)
      GolemWorkflow.implement(Shared, () =>
        Effect.suspend(() => (++attempts === 1 ? Effect.die("boom") : Effect.void)),
      )
      await start(tag)
      await run("first")
      await run("second")

      failResume = true
      await resume()
      expect(parentWakes()).toEqual(["first:automatic", "second:automatic"])

      const again = () => (next === "resume" ? resume() : run("third"))
      await again()
      expect(parentWakes().slice(2)).toEqual(["first:automatic"])
      await again()
      expect(parentWakes()).toHaveLength(3)
      expect(await run()).toMatchObject({ _tag: "Complete", exit: { _tag: "Success" } })
      expect(attempts).toBe(2)
    },
  )

  it("tells an explicit resume of a parent from the wake at its own completion", async () => {
    const Parent = Workflow.make("ParentTag", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    const Child = Workflow.make("ResumingChild", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Child, () => Parent.resume("parent"))
    await start("ResumingChild")
    await run("parent")
    expect(parentWakes()).toEqual(["parent:explicit", "parent:automatic"])
  })

  it("runs a failed execution again on an explicit resume only", async () => {
    let attempts = 0
    const Failing = Workflow.make("FailingParent", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    GolemWorkflow.implement(Failing, () =>
      Effect.suspend(() => {
        attempts++
        return Effect.die("boom")
      }),
    )
    await start("FailingParent")
    // A resume that arrives before the first run has no effect.
    await resume()
    expect(attempts).toBe(0)
    expect(await run()).toMatchObject({ _tag: "Suspended", failed: true })
    await resume("automatic")
    expect(attempts).toBe(1)
    await resume("explicit")
    expect(attempts).toBe(2)
  })

  it("runs a waiting execution again on an automatic resume", async () => {
    let attempts = 0
    const Waiting = Workflow.make("WaitingParent", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    })
    GolemWorkflow.implement(Waiting, () =>
      Effect.gen(function* () {
        if (++attempts === 1) yield* Workflow.suspend(yield* WorkflowEngine.WorkflowInstance)
      }),
    )
    await start("WaitingParent")
    expect((await run())._tag).toBe("Suspended")
    await resume("automatic")
    expect(attempts).toBe(2)
    expect((await run())._tag).toBe("Complete")
  })
})

describe("GolemWorkflow control agent", () => {
  const success = JSON.stringify({ _tag: "Complete", exit: { _tag: "Success", value: null } })
  const failure = JSON.stringify({
    _tag: "Complete",
    exit: { _tag: "Failure", cause: [{ _tag: "Fail", error: "rejected" }] },
  })
  const suspended = JSON.stringify({ _tag: "Suspended" })

  const startControl = async (tag: string) => {
    GolemWorkflow.implement(
      Workflow.make(tag, {
        payload: { id: Schema.String },
        idempotencyKey: ({ id }) => id,
      }),
      () => Effect.void,
    )
    const input = wire(v.string("execution"))
    __setMakeAgentIdImpl((name) => `${name}("execution")`)
    __setParseAgentIdImpl(() => [`${tag}WorkflowControl`, { value: input }, undefined])
    await guest.initialize(`${tag}WorkflowControl`, input, anonymous)
    const runner = {
      tag: "agent",
      val: {
        agentId: { ...getSelfMetadata().agentId, agentId: `${tag}Workflow("execution")` },
      },
    } as const
    return async (method: string, ...fields: Array<SchemaValue>) => {
      const value = await guest.invoke(method, wire(...fields), runner)
      return value === undefined ? undefined : schemaValueFromWit(value)
    }
  }

  afterEach(() => {
    __resetMakeAgentIdImpl()
    __resetParseAgentIdImpl()
  })

  it("does not take a completed deferred for an interrupt", async () => {
    const call = await startControl("ControlDeferred")
    await call("begin")
    await call("deferredDone", v.string("GolemWorkflow/InterruptUnsafe"), v.string("exit"))
    expect(await call("begin")).toEqual(interruptValue(undefined))
    expect(await call("reportResult", v.string(success))).toEqual(v.ok(v.bool(true)))
    expect(await call("poll")).toEqual(optionalText(success))
  })

  it.each([
    ["safe", success, true],
    ["unsafe", success, false],
    ["unsafe", failure, true],
    ["unsafe", suspended, true],
  ] as const)("after a %s interrupt, a run reports %s: accepted %s", async (kind, result, ok) => {
    const tag = `Control${kind}${ok}${result.length}`
    const call = await startControl(tag)
    // An interrupt before the execution starts has no effect.
    await call("interrupt", v.bool(true))
    expect(await call("begin")).toEqual(interruptValue(undefined))
    await call("interrupt", v.bool(false))
    if (kind === "unsafe") await call("interrupt", v.bool(true))
    // A later safe interrupt does not weaken an unsafe one.
    await call("interrupt", v.bool(false))
    expect(await call("begin")).toEqual(interruptValue(kind))
    expect(await call("reportResult", v.string(result))).toEqual(v.ok(v.bool(ok)))
    expect(await call("poll")).toEqual(optionalText(ok ? result : undefined))
    expect(__getRecordedRpcCalls()).toHaveLength(1)
    expect(wakes(tag)).toEqual(["execution:explicit"])
  })

  it("signals an interrupt to a wait of the body, and not to a wait of the cleanup", async () => {
    const call = await startControl("ControlWaits")
    const wait = (cleanup: boolean) =>
      call("awaitDeferred", v.string("gate"), v.string("promise"), v.bool(cleanup))
    await call("begin")
    await call("interrupt", v.bool(false))
    expect(await wait(false)).toEqual(v.ok(optionalText("interrupt")))
    expect(await wait(true)).toEqual(v.ok(optionalText(undefined)))
  })
})
