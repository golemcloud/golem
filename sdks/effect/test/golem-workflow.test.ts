/**
 * Runs the runner agent of `GolemWorkflow` against a mocked control agent. The
 * `workflowConformance` integration case covers both agents on a Golem server.
 */
import { beforeEach, describe, expect, it } from "@effect/vitest"
import { Effect, Schema } from "effect"
import { Activity, Workflow } from "effect/workflow"
import { __resetAgents } from "../src/Agent.js"
import * as GolemWorkflow from "../src/GolemWorkflow.js"
import { guest } from "../src/internal/guest.js"
import { v, type SchemaValue } from "../src/internal/schema-model/model.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { __getRecordedRpcCalls, __resetRpc, __setRpcResponder } from "./mocks/golem-agent-host.js"

const anonymous = { tag: "anonymous" } as const
const wire = (...fields: Array<SchemaValue>) => schemaValueToWit(v.record(fields))

/** Whether the mocked control agent took an interrupt of the execution. */
let interrupted = false
let interruptedUnsafely = false

/** The first field of a control agent call: the deferred's name or the encoded result. */
const textInput = (input: Parameters<typeof schemaValueFromWit>[0]) => {
  const fields = schemaValueFromWit(input)
  if (fields.tag !== "record" || fields.fields[0]?.tag !== "string")
    throw new Error("Expected a record that starts with a string")
  return fields.fields[0].value
}

/** Whether the mocked control agent has the deferred that records `interruptUnsafe`. */
const hasDeferred = (name: string) =>
  interruptedUnsafely && name === "GolemWorkflow/InterruptUnsafe"

const isSuccess = (encoded: string) => {
  const result = JSON.parse(encoded)
  return result._tag === "Complete" && result.exit._tag === "Success"
}

beforeEach(async () => {
  await __resetAgents()
  __resetRpc()
  interrupted = false
  interruptedUnsafely = false
  __setRpcResponder(({ methodName, input }) => ({
    tag: "ok",
    val:
      methodName === "begin"
        ? schemaValueToWit(v.bool(interrupted))
        : methodName === "deferredExit"
          ? schemaValueToWit(
              v.ok(v.option(hasDeferred(textInput(input)) ? v.string("interrupt") : undefined)),
            )
          : methodName === "reportResult"
            ? schemaValueToWit(
                interruptedUnsafely && isSuccess(textInput(input))
                  ? v.err(v.string("interrupt"))
                  : v.ok(v.record([])),
              )
            : undefined,
  }))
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

const resume = () => guest.invoke("resume", wire(), anonymous)

/** The calls that wake a parent execution. */
const parentWakes = () =>
  __getRecordedRpcCalls()
    .filter(({ agentTypeName }) => agentTypeName === "ParentTagWorkflow")
    .map(({ methodName }) => methodName)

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

    interrupted = true
    await resume()
    expect((await run())._tag).toBe("Complete")
    expect(compensations).toEqual(["refund"])
  })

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
    interrupted = true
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
            interrupted = true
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
          interrupted = true
          interruptedUnsafely = kind === "unsafe"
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
    interrupted = true
    interruptedUnsafely = kind === "unsafe"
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
            interrupted = true
            interruptedUnsafely = true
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
    expect(parentWakes()).toEqual(["childCompleted"])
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
    expect(parentWakes()).toEqual(["childCompleted", "childCompleted"])
  })

  it("resumes a failed execution only on an explicit resume", async () => {
    let attempts = 0
    const Parked = Workflow.make("Parked", {
      payload: { id: Schema.String },
      idempotencyKey: ({ id }) => id,
    }).annotate(Workflow.SuspendOnFailure, true)
    GolemWorkflow.implement(Parked, () =>
      Effect.suspend(() => (++attempts === 1 ? Effect.die("boom") : Effect.void)),
    )
    await start("Parked")
    expect(await run()).toMatchObject({ _tag: "Suspended", failed: true })

    await guest.invoke("childCompleted", wire(), anonymous)
    expect(attempts).toBe(1)

    await resume()
    expect(attempts).toBe(2)
    expect((await run())._tag).toBe("Complete")
  })
})
