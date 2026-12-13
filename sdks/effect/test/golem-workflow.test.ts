import { describe, expect, it, beforeEach } from "@effect/vitest"
import { vi } from "vitest"
import { Deferred, Effect, Schedule, Schema, SchemaGetter } from "effect"
import { DurableQueue, Workflow } from "effect/workflow"
import { __resetAgents } from "../src/Agent.js"
import * as GolemWorkflow from "../src/GolemWorkflow.js"
import { guest } from "../src/internal/guest.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { v, type SchemaValue } from "../src/internal/schema-model/model.js"
import { anonymousPrincipal } from "./callers.js"
import {
  __failConstructorOnce,
  __getRecordedRpcCalls,
  __getRecordedRpcOpens,
  __resetRpc,
  __setRpcResponder,
} from "./mocks/golem-agent-host.js"
import { withCaller } from "./mocks/golem-agent-invocation-context.js"

const wire = (...fields: Array<SchemaValue>) => schemaValueToWit(v.record(fields))
const run = () =>
  withCaller(anonymousPrincipal, () =>
    guest.invoke("run", wire(v.string(JSON.stringify({ id: "a" })), v.option())),
  )
const resultTag = (value: Awaited<ReturnType<typeof run>>) => {
  const decoded = schemaValueFromWit(value!)
  if (decoded.tag !== "string") throw new Error(`Expected a string, got ${decoded.tag}`)
  return (JSON.parse(decoded.value) as { readonly _tag: string })._tag
}

describe("GolemWorkflow", () => {
  beforeEach(async () => {
    await __resetAgents()
    __resetRpc()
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
})
