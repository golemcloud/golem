/**
 * Effect workflow conformance scenarios on Golem.
 *
 * The workflows are the engine-neutral workflows of Effect 4.2.1's
 * `packages/effect/test/cluster/ClusterWorkflowEngine.test.ts` and
 * `packages/effect/test/workflow/WorkflowEngine.test.ts`, with their bodies unchanged except:
 *
 * - The tests' in-memory `Flags` map is the `ConformanceFlags` agent, because each execution runs
 *   in its own agent. Its scope is the execution's `id` (or `scope`) payload field.
 * - `TestClock` steps are real waits, and a few in-memory sleeps are longer, so that a deferred
 *   completed by `ConformanceDriver` reliably arrives while the other branch still runs.
 *
 * `ConformanceDriver.run` runs one scenario and returns `ok`, or the first difference from the
 * expected result. Where Golem's result differs from the cluster engine's on purpose, the
 * scenario says why: Golem runs a waiting execution to the end instead of suspending and
 * replaying it, so run counters that count replays are 1.
 */
import {
  Cause,
  DateTime,
  Duration,
  Effect,
  Exit,
  Fiber,
  FileSystem,
  Layer,
  Option,
  Path,
  Result,
  Schedule,
  Schema,
} from "effect"
import * as EffectRoot from "effect"
import { Etag, HttpPlatform, HttpRouter as Routes } from "effect/http"
import { HttpApi, HttpApiBuilder } from "effect/http-api"
import {
  Activity,
  DurableClock,
  DurableDeferred,
  DurableQueue,
  Workflow,
  WorkflowEngine,
  WorkflowProxy,
  WorkflowProxyServer,
} from "effect/workflow"
import { defineAgent, GolemWorkflow, Http, HttpRouter, method } from "@golemcloud/effect-golem"

// ---------------------------------------------------------------------------
// Flags
// ---------------------------------------------------------------------------

const Flags = defineAgent({
  name: "ConformanceFlags",
  description: "Records what conformance workflows observed",
  mode: "durable",
  id: { scope: Schema.String },
  methods: {
    set: method({ input: { key: Schema.String, value: Schema.String }, success: Schema.Void }),
    get: method({ input: { key: Schema.String }, success: Schema.NullOr(Schema.String) }),
    increment: method({ input: { key: Schema.String }, success: Schema.Number }),
  },
}).implement({
  init: () => Effect.succeed(new Map<string, string>()),
  methods: (flags) => ({
    set: ({ key, value }) =>
      Effect.sync(() => {
        flags.set(key, value)
      }),
    get: ({ key }) => Effect.sync(() => flags.get(key) ?? null),
    increment: ({ key }) =>
      Effect.sync(() => {
        const next = Number(flags.get(key) ?? 0) + 1
        flags.set(key, String(next))
        return next
      }),
  }),
})

const flagsOf = (scope: string) => {
  const call = <A, E, R>(f: (client: FlagsClient) => Effect.Effect<A, E, R>) =>
    Effect.scoped(Effect.flatMap(Flags.client.upsert({ scope }), f)).pipe(Effect.orDie)
  return {
    set: (key: string, value: string | number | boolean) =>
      call((f) => f.set({ key, value: String(value) })),
    get: (key: string) => call((f) => f.get({ key })),
    increment: (key: string) => call((f) => f.increment({ key })),
  }
}
type FlagsClient = Effect.Success<ReturnType<typeof Flags.client.upsert>>

// ---------------------------------------------------------------------------
// ClusterWorkflowEngine.test.ts workflows
// ---------------------------------------------------------------------------

class SendEmailError extends Schema.TaggedError<SendEmailError>()("SendEmailError", {
  message: Schema.String,
}) {}

const EmailWorkflow = Workflow.make("ConfEmail", {
  payload: { to: Schema.String, id: Schema.String },
  error: SendEmailError,
  idempotencyKey: (payload) => payload.id,
})

const EmailTrigger = DurableDeferred.make("EmailTrigger", { success: Schema.String })

GolemWorkflow.implement(EmailWorkflow, (payload) =>
  Effect.gen(function* () {
    const flags = flagsOf(payload.id)
    yield* Effect.addFinalizer(() => flags.set("finalizer", true))

    yield* Activity.make({
      name: "SendEmail",
      error: SendEmailError,
      execute: Effect.gen(function* () {
        const attempt = yield* Activity.CurrentAttempt
        yield* flags.increment("send-attempts")
        if (attempt !== 5) {
          return yield* new SendEmailError({
            message: `Failed to send email for ${payload.id} on attempt ${attempt}`,
          })
        }
      }),
    }).pipe(
      EmailWorkflow.withCompensation(() => flags.set("compensation", true)),
      Activity.retry({ times: 5 }),
    )

    if (payload.to === "compensation") {
      return yield* new SendEmailError({ message: `Compensation triggered` })
    }

    const result = yield* Activity.make({
      name: "Sleep",
      success: Schema.DateTimeUtc,
      execute: Effect.gen(function* () {
        yield* DurableClock.sleep({
          name: "Some sleep",
          duration: "10 seconds",
          inMemoryThreshold: Duration.zero,
        })
        return yield* DateTime.now
      }),
    })
    yield* flags.set("sleep-result-utc", DateTime.isUtc(result))

    yield* flags.set("token", yield* DurableDeferred.token(EmailTrigger))
    yield* DurableDeferred.await(EmailTrigger).pipe(
      Effect.catchCause(() => flags.set("catchCause", true)),
      Effect.ensuring(flags.set("ensuring", true)),
    )
  }),
)

const RaceWorkflow = Workflow.make("ConfRace", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(RaceWorkflow, ({ id }) => {
  const flags = flagsOf(id)
  const racer = (name: string, delay: number, flag: string) =>
    Activity.make({
      name,
      success: Schema.String,
      error: Schema.Never,
      execute: Effect.onInterrupt(Effect.delay(Effect.succeed(name), delay), () =>
        flags.set(flag, true),
      ),
    })
  return Activity.raceAll("race", [
    racer("Activity1", 1000, "interrupt1"),
    racer("Activity2", 500, "interrupt2"),
    racer("Activity3", 100, "interrupt3"),
  ])
})

const FailureRaceWorkflow = Workflow.make("ConfFailureRace", {
  payload: { id: Schema.String },
  success: Schema.String,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(FailureRaceWorkflow, () =>
  Activity.raceAll("failure-race", [
    Activity.make({
      name: "failure-race-fast",
      success: Schema.String,
      error: Schema.String,
      execute: Effect.fail("boom"),
    }),
    Activity.make({
      name: "failure-race-slow",
      success: Schema.String,
      error: Schema.String,
      execute: Effect.sleep("1 second").pipe(Effect.as("slow")),
    }),
  ]),
)

const DurableRaceWorkflow = Workflow.make("ConfDurableRace", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

const DurableRaceGate = DurableDeferred.make("DurableRaceGate")

GolemWorkflow.implement(DurableRaceWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const clockActivity = (name: string, duration: number) =>
      Activity.make({
        name,
        success: Schema.String,
        error: Schema.Never,
        execute: DurableClock.sleep({ name, duration, inMemoryThreshold: Duration.zero }).pipe(
          Effect.as(name),
        ),
      })
    const result = yield* Activity.raceAll("race", [
      clockActivity("Activity1", 50000),
      clockActivity("Activity2", 10000),
      clockActivity("Activity3", 1000),
    ])
    yield* flagsOf(id).set("durable-race-token", yield* DurableDeferred.token(DurableRaceGate))
    yield* DurableDeferred.await(DurableRaceGate)
    return result
  }),
)

const MixedRaceWorkflow = Workflow.make("ConfMixedRace", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

const MixedRaceGate = DurableDeferred.make("MixedRaceGate", { success: Schema.String })

GolemWorkflow.implement(MixedRaceWorkflow, () =>
  DurableDeferred.raceAll({
    name: "mixed-race",
    success: Schema.String,
    error: Schema.Never,
    effects: [
      DurableDeferred.await(MixedRaceGate),
      Activity.make({
        name: "mixed-race-activity",
        success: Schema.String,
        execute: Effect.sleep("10 seconds").pipe(Effect.as("activity")),
      }),
    ],
  }),
)

const LosingDeferredWorkflow = Workflow.make("ConfLosingDeferred", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

const LosingDeferredGate = DurableDeferred.make("LosingDeferredGate", { success: Schema.String })

GolemWorkflow.implement(LosingDeferredWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const flags = flagsOf(id)
    const winner = yield* DurableDeferred.raceAll({
      name: "losing-deferred",
      success: Schema.String,
      error: Schema.Never,
      effects: [
        DurableDeferred.await(LosingDeferredGate),
        Activity.make({
          name: "losing-deferred-activity",
          success: Schema.String,
          execute: Effect.sleep("1 second").pipe(Effect.as("activity")),
        }),
      ],
    })
    const tail = yield* Activity.make({
      name: "losing-deferred-tail",
      success: Schema.String,
      execute: flags
        .increment("losing-deferred-tail-runs")
        .pipe(Effect.andThen(Effect.sleep("10 seconds")), Effect.as("tail")),
    })
    return `${winner}:${tail}`
  }),
)

/** Races a deferred branch against an activity that sleeps for `seconds`. */
const gateRace = (
  tag: string,
  gate: DurableDeferred.DurableDeferred<typeof Schema.String>,
  branch: (
    await_: Effect.Effect<
      string,
      never,
      WorkflowEngine.WorkflowEngine | WorkflowEngine.WorkflowInstance
    >,
  ) => Effect.Effect<
    string,
    never,
    WorkflowEngine.WorkflowEngine | WorkflowEngine.WorkflowInstance
  >,
  seconds: number,
) => {
  const workflow = Workflow.make(tag, {
    payload: { id: Schema.String },
    success: Schema.String,
    idempotencyKey: ({ id }) => id,
  })
  GolemWorkflow.implement(workflow, ({ id }) =>
    Effect.gen(function* () {
      yield* flagsOf(id).increment("runs")
      return yield* DurableDeferred.raceAll({
        name: tag,
        success: Schema.String,
        error: Schema.Never,
        effects: [
          branch(DurableDeferred.await(gate)),
          Activity.make({
            name: `${tag}-activity`,
            success: Schema.String,
            execute: Effect.sleep(Duration.seconds(seconds)).pipe(Effect.as("activity")),
          }),
        ],
      })
    }),
  )
  return workflow
}

const InPlaceWakeGate = DurableDeferred.make("InPlaceWakeGate", { success: Schema.String })
const InPlaceWakeWorkflow = gateRace("ConfInPlaceWake", InPlaceWakeGate, (a) => a, 15)

const IntoWrapGate = DurableDeferred.make("IntoWrapGate", { success: Schema.String })
const IntoWrapAux = DurableDeferred.make("IntoWrapAux", { success: Schema.String })
const IntoWrapWorkflow = gateRace(
  "ConfIntoWrap",
  IntoWrapGate,
  (a) => DurableDeferred.into(a, IntoWrapAux),
  30,
)

const MappedGate = DurableDeferred.make("MappedGate", { success: Schema.String })
const MappedGateWorkflow = gateRace(
  "ConfMappedGate",
  MappedGate,
  (a) => Effect.map(a, (s) => `${s}!`),
  30,
)

const PreGate = DurableDeferred.make("PreGate", { success: Schema.String })
const PreGateWorkflow = gateRace(
  "ConfPreGate",
  PreGate,
  (a) =>
    Effect.gen(function* () {
      const act = yield* Activity.make({
        name: "pre-gate-activity",
        success: Schema.String,
        execute: Effect.succeed("act"),
      })
      return `${act}:${yield* a}`
    }),
  30,
)

const ClockCaptureWorkflow = Workflow.make("ConfClockCapture", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(ClockCaptureWorkflow, () =>
  Activity.raceAll("clock-capture", [
    Activity.make({
      name: "clock-capture-durable",
      success: Schema.String,
      execute: DurableClock.sleep({
        name: "clock-capture-durable",
        duration: 5000,
        inMemoryThreshold: Duration.zero,
      }).pipe(Effect.as("clock")),
    }),
    Activity.make({
      name: "clock-capture-slow",
      success: Schema.String,
      execute: Effect.sleep("30 seconds").pipe(Effect.as("slow")),
    }),
  ]),
)

const BareClockWorkflow = Workflow.make("ConfBareClock", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(BareClockWorkflow, () =>
  DurableDeferred.raceAll({
    name: "bare-clock",
    success: Schema.String,
    error: Schema.Never,
    effects: [
      DurableClock.sleep({
        name: "bare-clock-timer",
        duration: 5000,
        inMemoryThreshold: Duration.zero,
      }).pipe(Effect.as("clock")),
      Activity.make({
        name: "bare-clock-slow",
        success: Schema.String,
        execute: Effect.sleep("30 seconds").pipe(Effect.as("slow")),
      }),
    ],
  }),
)

const TwoStepWorkflow = Workflow.make("ConfTwoStep", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
const TwoStepGateA = DurableDeferred.make("TwoStepGateA", { success: Schema.String })
const TwoStepGateB = DurableDeferred.make("TwoStepGateB", { success: Schema.String })

GolemWorkflow.implement(TwoStepWorkflow, ({ id }) =>
  DurableDeferred.raceAll({
    name: "two-step",
    success: Schema.String,
    error: Schema.Never,
    effects: [
      Effect.gen(function* () {
        yield* flagsOf(id).increment("two-step-branch-runs")
        const a = yield* DurableDeferred.await(TwoStepGateA)
        const b = yield* DurableDeferred.await(TwoStepGateB)
        return `${a}:${b}`
      }),
      Effect.never,
    ],
  }),
)

const SlowUnwindWorkflow = Workflow.make("ConfSlowUnwind", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
const SlowUnwindGateA = DurableDeferred.make("SlowUnwindGateA", { success: Schema.String })
const SlowUnwindGateB = DurableDeferred.make("SlowUnwindGateB", { success: Schema.String })

GolemWorkflow.implement(SlowUnwindWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const flags = flagsOf(id)
    yield* flags.increment("slow-unwind-runs")
    return yield* DurableDeferred.raceAll({
      name: "slow-unwind",
      success: Schema.String,
      error: Schema.Never,
      effects: [DurableDeferred.await(SlowUnwindGateA), DurableDeferred.await(SlowUnwindGateB)],
    }).pipe(
      Effect.ensuring(
        flags.set("slow-unwind-started", true).pipe(Effect.andThen(Effect.sleep("10 seconds"))),
      ),
    )
  }),
)

const TwoGateWorkflow = Workflow.make("ConfTwoGate", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
const TwoGateA = DurableDeferred.make("TwoGateA", { success: Schema.String })
const TwoGateB = DurableDeferred.make("TwoGateB", { success: Schema.String })

GolemWorkflow.implement(TwoGateWorkflow, () =>
  DurableDeferred.raceAll({
    name: "two-gates",
    success: Schema.String,
    error: Schema.Never,
    effects: [DurableDeferred.await(TwoGateA), DurableDeferred.await(TwoGateB)],
  }),
)

const ParentWorkflow = Workflow.make("ConfParent", {
  payload: { id: Schema.String },
  idempotencyKey: (payload) => payload.id,
})
const ChildWorkflow = Workflow.make("ConfChild", {
  payload: { id: Schema.String },
  idempotencyKey: (payload) => payload.id,
})
const ChildDeferred = DurableDeferred.make("ChildDeferred")

GolemWorkflow.implement(ParentWorkflow, ({ id }) =>
  Effect.gen(function* () {
    yield* ChildWorkflow.execute({ id })
    yield* flagsOf(id).set("parent-end", true)
  }),
)

GolemWorkflow.implement(ChildWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const flags = flagsOf(id)
    yield* flags.set("child-token", yield* DurableDeferred.token(ChildDeferred))
    yield* DurableDeferred.await(ChildDeferred)
    yield* flags.set("child-end", true)
  }),
)

const ParallelParentWorkflow = Workflow.make("ConfParallelParent", {
  payload: {
    id: Schema.String,
    childCount: Schema.Number,
    concurrency: Schema.Number,
    sleep: Schema.Number,
  },
  success: Schema.Array(Schema.String),
  idempotencyKey: (payload) => payload.id,
})
const ParallelDirectWorkflow = Workflow.make("ConfParallelDirect", {
  payload: { id: Schema.String, childCount: Schema.Number },
  success: Schema.Array(Schema.String),
  idempotencyKey: (payload) => payload.id,
})
const ParallelChildWorkflow = Workflow.make("ConfParallelChild", {
  payload: { scope: Schema.String, id: Schema.String, index: Schema.Number, sleep: Schema.Number },
  success: Schema.String,
  idempotencyKey: (payload) => payload.id,
})

GolemWorkflow.implement(ParallelParentWorkflow, (payload) =>
  Effect.gen(function* () {
    const flags = flagsOf(payload.id)
    yield* flags.increment("parallel-runs")
    const indices = Array.from({ length: payload.childCount }, (_, i) => i)
    return yield* Activity.make({
      name: "parallel-children",
      success: Schema.Array(Schema.String),
      error: Schema.Never,
      execute: flags.increment("parallel-activity-runs").pipe(
        Effect.andThen(
          Effect.forEach(
            indices,
            (index) =>
              ParallelChildWorkflow.execute({
                scope: payload.id,
                id: `${payload.id}-child-${index}`,
                index,
                sleep: payload.sleep,
              }),
            { concurrency: payload.concurrency },
          ),
        ),
        Effect.ensuring(flags.increment("parallel-activity-releases")),
      ),
    })
  }),
)

GolemWorkflow.implement(ParallelDirectWorkflow, (payload) =>
  Effect.gen(function* () {
    yield* flagsOf(payload.id).increment("parallel-runs")
    const indices = Array.from({ length: payload.childCount }, (_, i) => i)
    return yield* Effect.forEach(
      indices,
      (index) =>
        ParallelChildWorkflow.execute({
          scope: payload.id,
          id: `${payload.id}-child-${index}`,
          index,
          sleep: 2000,
        }),
      { concurrency: "unbounded" },
    )
  }),
)

GolemWorkflow.implement(ParallelChildWorkflow, (payload) =>
  Effect.gen(function* () {
    yield* flagsOf(payload.scope).set(`parallel-child-start-${payload.index}`, true)
    yield* DurableClock.sleep({
      name: "parallel-child",
      duration: payload.sleep,
      inMemoryThreshold: Duration.zero,
    })
    return `done-${payload.index}`
  }),
)

const SuspendOnFailureWorkflow = Workflow.make("ConfSuspendOnFailure", {
  payload: { id: Schema.String },
  idempotencyKey: (payload) => payload.id,
}).annotate(Workflow.SuspendOnFailure, true)

GolemWorkflow.implement(SuspendOnFailureWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const flags = flagsOf(id)
    const instance = yield* WorkflowEngine.WorkflowInstance
    yield* Effect.addFinalizer(() =>
      flags
        .increment("runs")
        .pipe(Effect.andThen(flags.set("suspended", instance.suspended)))
        .pipe(
          Effect.andThen(
            flags.set("cause", instance.cause ? Cause.pretty(instance.cause) : "none"),
          ),
        ),
    )
    yield* Activity.make({ name: "fail", execute: Effect.die("boom") })
  }),
)

const CatchWorkflow = Workflow.make("ConfCatch", {
  payload: { id: Schema.String },
  idempotencyKey: (payload) => payload.id,
})

GolemWorkflow.implement(CatchWorkflow, ({ id }) =>
  Activity.make({ name: "fail", execute: Effect.die("boom") }).pipe(
    Effect.catchCause((cause) =>
      Activity.make({
        name: "log",
        execute: flagsOf(id)
          .set("catch", true)
          .pipe(Effect.andThen(Effect.log(cause))),
      }),
    ),
  ),
)

const ErrorDefectWorkflow = Workflow.make("ConfErrorDefect", {
  payload: { id: Schema.String },
  idempotencyKey: (payload) => payload.id,
})

GolemWorkflow.implement(ErrorDefectWorkflow, () =>
  Activity.make({
    name: "raw-error-defect",
    execute: Effect.die(
      Object.defineProperty(new Error("Batch request error: Request timed out"), "nonJson", {
        enumerable: true,
        value: 1n,
      }),
    ),
  }),
)

const CleanupParent = Workflow.make("ConfCleanupParent", {
  payload: { id: Schema.String },
  success: Schema.Array(Schema.Number),
  idempotencyKey: ({ id }) => id,
})
const CleanupChild = Workflow.make("ConfCleanupChild", {
  payload: { id: Schema.String, index: Schema.Number },
  success: Schema.Number,
  idempotencyKey: ({ id, index }) => `${id}-${index}`,
})

GolemWorkflow.implement(CleanupParent, ({ id }) =>
  Activity.make({
    name: "children",
    success: Schema.Array(Schema.Number),
    execute: Effect.forEach([0, 1], (index) => CleanupChild.execute({ id, index }), {
      concurrency: "unbounded",
    }).pipe(Effect.ensuring(Effect.sleep("3 seconds"))),
  }),
)

GolemWorkflow.implement(CleanupChild, ({ index }) =>
  DurableClock.sleep({
    name: "wait",
    duration: "2 seconds",
    inMemoryThreshold: Duration.zero,
  }).pipe(Effect.as(index)),
)

// ---------------------------------------------------------------------------
// WorkflowEngine.test.ts workflows
// ---------------------------------------------------------------------------

const IncrementWorkflow = Workflow.make("ConfIncrement", {
  payload: { value: Schema.Number },
  success: Schema.Number,
  idempotencyKey: ({ value }) => String(value),
})

GolemWorkflow.implement(IncrementWorkflow, ({ value }) => Effect.succeed(value + 1))

const NotImplementedWorkflow = Workflow.make("ConfNotImplemented", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})

class ClassWorkflow extends Workflow.make("ConfClass", {
  payload: { value: Schema.Number },
  success: Schema.Number,
  idempotencyKey: ({ value }) => String(value),
}) {}

GolemWorkflow.implement(ClassWorkflow, ({ value }) => Effect.succeed(value + 1))

const DeferredRaceGate = DurableDeferred.make("DeferredRaceGate", { success: Schema.String })
const DeferredRaceWorkflow = Workflow.make("ConfDeferredRace", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(DeferredRaceWorkflow, () =>
  DurableDeferred.raceAll({
    name: "memory-deferred-race",
    success: Schema.String,
    error: Schema.Never,
    effects: [
      DurableDeferred.await(DeferredRaceGate),
      Effect.sleep("20 seconds").pipe(Effect.as("activity")),
    ],
  }),
)

const InterruptGate = DurableDeferred.make("InterruptGate")
const InterruptBodyFinalizer = Workflow.make("ConfInterruptBodyFinalizer", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(InterruptBodyFinalizer, ({ id }) =>
  Effect.gen(function* () {
    const instance = yield* WorkflowEngine.WorkflowInstance
    return yield* DurableDeferred.await(InterruptGate).pipe(
      Effect.onExit(() => flagsOf(id).set("observed", instance.interrupted)),
    )
  }),
)

const InterruptWorkflowFinalizer = Workflow.make("ConfInterruptWorkflowFinalizer", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(InterruptWorkflowFinalizer, ({ id }) =>
  Effect.gen(function* () {
    const instance = yield* WorkflowEngine.WorkflowInstance
    yield* Workflow.addFinalizer(() => flagsOf(id).set("observed", instance.interrupted))
    return yield* DurableDeferred.await(InterruptGate)
  }),
)

const InterruptUnsafeWorkflow = Workflow.make("ConfInterruptUnsafe", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(InterruptUnsafeWorkflow, () => DurableDeferred.await(InterruptGate))

// ---------------------------------------------------------------------------
// DurableQueue.test.ts workflows (tags with "/" also check the agent type names)
// ---------------------------------------------------------------------------

const SuccessQueue = DurableQueue.make({
  name: "ConfQueue/SuccessQueue",
  payload: { id: Schema.String, value: Schema.Number },
  success: Schema.Number,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
})

const SuccessQueueWorkflow = Workflow.make("ConfQueue/SuccessWorkflow", {
  payload: { id: Schema.String, value: Schema.Number },
  success: Schema.Number,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(SuccessQueueWorkflow, ({ id, value }) =>
  DurableQueue.process(SuccessQueue, { id, value }),
)
GolemWorkflow.queueWorker(SuccessQueue, ({ value }) => Effect.succeed(value + 1), {
  concurrency: 2,
})

const FailureQueue = DurableQueue.make({
  name: "ConfQueue/FailureQueue",
  payload: { id: Schema.String },
  success: Schema.Void,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
})

const FailureQueueWorkflow = Workflow.make("ConfQueue/FailureWorkflow", {
  payload: { id: Schema.String },
  success: Schema.Void,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(FailureQueueWorkflow, ({ id }) =>
  DurableQueue.process(FailureQueue, { id }),
)
GolemWorkflow.queueWorker(FailureQueue, () => Effect.fail("boom"))

// ---------------------------------------------------------------------------
// Golem: concurrent activities across a crash
// ---------------------------------------------------------------------------

const FanOutWorkflow = Workflow.make("ConfFanOut", {
  payload: { id: Schema.String },
  success: Schema.Array(Schema.Number),
  idempotencyKey: ({ id }) => id,
})

// The activities wait for the harness to set the `release` flag, which it does only after the
// crash, so the crash always lands while all three run.
GolemWorkflow.implement(FanOutWorkflow, ({ id }) => {
  const flags = flagsOf(id)
  return Effect.forEach(
    [0, 1, 2],
    (index) =>
      Activity.make({
        name: `step-${index}`,
        success: Schema.Number,
        execute: flags
          .increment(`start-${index}`)
          .pipe(
            Effect.andThen(Effect.orDie(waitFlag(id, "release", 300))),
            Effect.andThen(flags.increment(`end-${index}`)),
            Effect.as(index * 10),
          ),
      }),
    { concurrency: "unbounded" },
  )
})

// ---------------------------------------------------------------------------
// WorkflowEngine.test.ts (Effect 4.2.1) workflows
// ---------------------------------------------------------------------------

// does not interrupt a detached child with its parent
const DetachedParentGate = DurableDeferred.make("DetachedParentGate")
const DetachedChildGate = DurableDeferred.make("DetachedChildGate")

const DetachedChild = Workflow.make("ConfDetachedChild", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(DetachedChild, () => DurableDeferred.await(DetachedChildGate))

const DetachedParent = Workflow.make("ConfDetachedParent", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(DetachedParent, ({ id }) =>
  Effect.gen(function* () {
    yield* DetachedChild.execute({ id }, { discard: true, detached: true })
    yield* DurableDeferred.await(DetachedParentGate)
  }),
)

// wakes every parent awaiting a shared child workflow
const SharedChildGate = DurableDeferred.make("SharedChildGate", { success: Schema.String })

const SharedChild = Workflow.make("ConfSharedChild", {
  payload: { key: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ key }) => key,
})
GolemWorkflow.implement(SharedChild, ({ key }) =>
  Effect.andThen(flagsOf(key).set("child-started", true), DurableDeferred.await(SharedChildGate)),
)

const SharedChildParent = Workflow.make("ConfSharedChildParent", {
  payload: { key: Schema.String, name: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ key, name }) => `${key}-${name}`,
})
GolemWorkflow.implement(SharedChildParent, ({ key, name }) =>
  Effect.map(SharedChild.execute({ key }), (value) => `${name}:${value}`),
)

// Golem: interrupts a parent that waits in the first run of its child
const HeldChildGate = DurableDeferred.make("HeldChildGate")

const HeldChild = Workflow.make("ConfHeldChild", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(HeldChild, ({ id }) =>
  Effect.gen(function* () {
    const instance = yield* WorkflowEngine.WorkflowInstance
    yield* Workflow.addFinalizer(() => flagsOf(id).set("child-interrupted", instance.interrupted))
    yield* flagsOf(id).set("child-started", true)
    return yield* DurableDeferred.await(HeldChildGate)
  }),
)

const HeldParent = Workflow.make("ConfHeldParent", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(HeldParent, ({ id }) =>
  Effect.gen(function* () {
    yield* Activity.make({ name: "reserve", execute: Effect.void }).pipe(
      Workflow.withCompensation(() => flagsOf(id).set("compensated", true)),
    )
    yield* HeldChild.execute({ id })
    return "child succeeded"
  }),
)

// keeps a failure-suspended workflow parked when a discarded child completes
const ParkedChildGate = DurableDeferred.make("ParkedChildGate")

const ParkedChild = Workflow.make("ConfParkedChild", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(ParkedChild, () => DurableDeferred.await(ParkedChildGate))

const ParkedParent = Workflow.make("ConfParkedParent", {
  payload: { id: Schema.String },
  idempotencyKey: ({ id }) => id,
}).annotate(Workflow.SuspendOnFailure, true)
GolemWorkflow.implement(ParkedParent, ({ id }) =>
  Effect.gen(function* () {
    yield* ParkedChild.execute({ id }, { discard: true })
    yield* Activity.make({
      name: "fail",
      execute: flagsOf(id)
        .increment("failures")
        .pipe(Effect.andThen(Effect.die("boom"))),
    })
  }),
)

// wakes a suspended caller when its workflow completes. The first run fails and suspends the
// execution; the caller's retry schedule is too slow to deliver within the scenario, so only
// `awaitComplete` can wake it after the resume.
const CompletionWake = Workflow.make("ConfCompletionWake", {
  payload: { id: Schema.String },
  success: Schema.String,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
  suspendedRetrySchedule: Schedule.spaced("1 hour"),
}).annotate(Workflow.SuspendOnFailure, true)
GolemWorkflow.implement(CompletionWake, ({ id }) =>
  Effect.gen(function* () {
    if ((yield* flagsOf(id).increment("attempt")) === 1) return yield* Effect.fail("first")
    return "done"
  }),
)

// wakes a parent when its failure-suspended child is resumed. The parent awaits the child in an
// activity, so its own result does not inherit the child's failure.
const InheritedChild = Workflow.make("ConfInheritedChild", {
  payload: { id: Schema.String },
  success: Schema.Number,
  idempotencyKey: ({ id }) => id,
}).annotate(Workflow.SuspendOnFailure, true)
GolemWorkflow.implement(InheritedChild, ({ id }) =>
  Activity.make({
    name: "flaky",
    success: Schema.Number,
    execute: Effect.flatMap(flagsOf(id).increment("flaky"), (attempt) =>
      attempt === 1 ? Effect.die("boom") : Effect.succeed(attempt),
    ),
  }),
)

const InheritedParent = Workflow.make("ConfInheritedParent", {
  payload: { id: Schema.String },
  success: Schema.Number,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(InheritedParent, ({ id }) =>
  Activity.make({ name: "child", success: Schema.Number, execute: InheritedChild.execute({ id }) }),
)

// ---------------------------------------------------------------------------
// Golem: engine regressions
// ---------------------------------------------------------------------------

// Two concurrent awaits of one deferred, completed after both wait.
const SharedGate = DurableDeferred.make("SharedGate", { success: Schema.String })

const ConcurrentAwaitWorkflow = Workflow.make("ConfConcurrentAwait", {
  payload: { id: Schema.String },
  success: Schema.Array(Schema.String),
  idempotencyKey: ({ id }) => id,
})

// The third fiber sets the `waiting` flag through an awaited agent call. The two awaits register
// their waits before that call returns, because each runs until it waits.
GolemWorkflow.implement(ConcurrentAwaitWorkflow, ({ id }) =>
  Effect.all(
    [
      DurableDeferred.await(SharedGate),
      DurableDeferred.await(SharedGate),
      Effect.as(flagsOf(id).set("waiting", true), "flagged"),
    ],
    { concurrency: 3 },
  ),
)

// A workflow finalizer that the first run adds and the second run, after a resume, does not.
const ScopeAcrossResumeWorkflow = Workflow.make("ConfScopeAcrossResume", {
  payload: { id: Schema.String },
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
}).annotate(Workflow.SuspendOnFailure, true)

GolemWorkflow.implement(ScopeAcrossResumeWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const flags = flagsOf(id)
    if ((yield* flags.increment("attempt")) > 1) return
    yield* Workflow.addFinalizer(() => Effect.asVoid(flags.increment("finalizer")))
    return yield* Effect.fail("first attempt fails")
  }),
)

// A child that suspends on its first run and completes after a resume.
const ResumedChildWorkflow = Workflow.make("ConfResumedChild", {
  payload: { id: Schema.String },
  success: Schema.String,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
}).annotate(Workflow.SuspendOnFailure, true)

GolemWorkflow.implement(ResumedChildWorkflow, ({ id }) =>
  Effect.gen(function* () {
    if ((yield* flagsOf(id).increment("child-attempt")) === 1)
      return yield* Effect.fail("first attempt fails")
    return "child-done"
  }),
)

const ResumedParentWorkflow = Workflow.make("ConfResumedParent", {
  payload: { id: Schema.String },
  success: Schema.String,
  error: Schema.String,
  idempotencyKey: ({ id }) => id,
})

GolemWorkflow.implement(ResumedParentWorkflow, ({ id }) => ResumedChildWorkflow.execute({ id }))

// Tags that differ only in characters other than letters and digits run on distinct agents.
const SlashNameWorkflow = Workflow.make("ConfName/Collide", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(SlashNameWorkflow, () => Effect.succeed("slash"))

const PlainNameWorkflow = Workflow.make("ConfNameCollide", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(PlainNameWorkflow, () => Effect.succeed("plain"))

// Tags that differ only in letter case run on distinct agents, also after the registry turns the
// agent type names into kebab case.
const UpperNameWorkflow = Workflow.make("ConfNameCase", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(UpperNameWorkflow, () => Effect.succeed("upper"))

const LowerNameWorkflow = Workflow.make("confNameCase", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(LowerNameWorkflow, () => Effect.succeed("lower"))

// ---------------------------------------------------------------------------
// Golem: more callers of one execution than the agent's bound of running invocations
// ---------------------------------------------------------------------------

const ManyCallersGate = DurableDeferred.make("ManyCallersGate")

const ManyCallersWorkflow = Workflow.make("ConfManyCallers", {
  payload: { id: Schema.String },
  success: Schema.String,
  idempotencyKey: ({ id }) => id,
})
GolemWorkflow.implement(ManyCallersWorkflow, () =>
  Effect.as(DurableDeferred.await(ManyCallersGate), "done"),
)

// ---------------------------------------------------------------------------
// Golem: crash scenarios. Each workflow marks `activity-done` and then waits for the harness to
// set `release`, so the harness can crash the workflow agent while the run still runs.
// ---------------------------------------------------------------------------

const waitForRelease = (id: string) =>
  flagsOf(id)
    .set("activity-done", true)
    .pipe(Effect.andThen(Effect.orDie(waitFlag(id, "release", 300))))

/** A workflow of the crash scenarios: a string ID payload and a string result. */
const crashWorkflow = (tag: string) =>
  Workflow.make(tag, {
    payload: { id: Schema.String },
    success: Schema.String,
    idempotencyKey: ({ id }) => id,
  })

// An activity that completes a deferred of its own execution.
const SelfReady = DurableDeferred.make("SelfReady", { success: Schema.String })
const SelfDeferredWorkflow = crashWorkflow("ConfSelfDeferred")
GolemWorkflow.implement(SelfDeferredWorkflow, ({ id }) =>
  Effect.gen(function* () {
    yield* Activity.make({
      name: "complete-own-deferred",
      execute: Effect.gen(function* () {
        const token = yield* DurableDeferred.token(SelfReady)
        yield* DurableDeferred.succeed(SelfReady, { token, value: "ready" })
      }),
    })
    yield* waitForRelease(id)
    return yield* DurableDeferred.await(SelfReady)
  }),
)

// A nested activity that completes a deferred of its own execution.
const NestedReady = DurableDeferred.make("NestedReady", { success: Schema.String })
const NestedDeferredWorkflow = crashWorkflow("ConfNestedDeferred")
GolemWorkflow.implement(NestedDeferredWorkflow, ({ id }) =>
  Effect.gen(function* () {
    yield* Activity.make({
      name: "outer",
      execute: Activity.make({
        name: "inner",
        execute: Effect.gen(function* () {
          const token = yield* DurableDeferred.token(NestedReady)
          yield* DurableDeferred.succeed(NestedReady, { token, value: "nested" })
        }),
      }),
    })
    yield* waitForRelease(id)
    return yield* DurableDeferred.await(NestedReady)
  }),
)

// An activity that completes a deferred of its own execution and awaits it.
const OwnAwaitReady = DurableDeferred.make("OwnAwaitReady", { success: Schema.String })
const OwnAwaitWorkflow = crashWorkflow("ConfOwnAwait")
GolemWorkflow.implement(OwnAwaitWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const value = yield* Activity.make({
      name: "complete-and-await",
      success: Schema.String,
      execute: Effect.gen(function* () {
        const token = yield* DurableDeferred.token(OwnAwaitReady)
        yield* DurableDeferred.succeed(OwnAwaitReady, { token, value: "own" })
        return yield* DurableDeferred.await(OwnAwaitReady)
      }),
    })
    yield* waitForRelease(id)
    return value
  }),
)

// An activity that interrupts its own execution; the run then waits for a deferred that never
// completes, and the interrupt ends it.
const NeverGate = DurableDeferred.make("SelfInterruptNever")
const SelfInterruptWorkflow = crashWorkflow("ConfSelfInterrupt")
GolemWorkflow.implement(SelfInterruptWorkflow, ({ id }, executionId) =>
  Effect.gen(function* () {
    yield* Activity.make({
      name: "interrupt-self",
      execute: SelfInterruptWorkflow.interrupt(executionId),
    })
    yield* waitForRelease(id)
    yield* DurableDeferred.await(NeverGate)
    return "not interrupted"
  }),
)

// A nested activity whose name and attempt the run executes again outside its outer activity.
const NestedMemoWorkflow = crashWorkflow("ConfNestedMemo")
GolemWorkflow.implement(NestedMemoWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const inner = Activity.make({
      name: "inner",
      success: Schema.Number,
      execute: Effect.as(flagsOf(id).increment("inner-runs"), 7),
    })
    const outer = yield* Activity.make({ name: "outer", success: Schema.Number, execute: inner })
    const again = yield* inner
    yield* waitForRelease(id)
    return `${outer} ${again}`
  }),
)

// An activity race whose loser is interrupted while it makes host calls.
const RaceLoserWorkflow = crashWorkflow("ConfRaceLoser")
GolemWorkflow.implement(RaceLoserWorkflow, ({ id }) =>
  Effect.gen(function* () {
    const winner = yield* Activity.raceAll("race", [
      Activity.make({
        name: "fast",
        success: Schema.String,
        execute: Effect.as(Effect.sleep("2 seconds"), "fast"),
      }),
      Activity.make({
        name: "slow",
        success: Schema.String,
        execute: Effect.as(Effect.orDie(waitFlag(id, "never", 300)), "slow"),
      }),
    ])
    yield* waitForRelease(id)
    return winner
  }),
)

// Two callers wait for one execution; the harness deletes one of them before it completes.
const DeletedCallerGate = DurableDeferred.make("DeletedCallerGate")
const DeletedCallerWorkflow = crashWorkflow("ConfDeletedCaller")
GolemWorkflow.implement(DeletedCallerWorkflow, () =>
  Effect.as(DurableDeferred.await(DeletedCallerGate), "done"),
)

const ConfWaiter = defineAgent({
  name: "ConfWaiter",
  description: "Executes a workflow and records its result",
  mode: "durable",
  id: { name: Schema.String },
  methods: {
    wait: method({ input: { id: Schema.String }, success: Schema.Void }),
  },
})
ConfWaiter.implement({
  init: ({ name }) => Effect.succeed(name),
  methods: (name) => ({
    wait: ({ id }) =>
      DeletedCallerWorkflow.execute({ id }).pipe(
        Effect.flatMap((result) => flagsOf(id).set(`result-${name}`, result)),
        Effect.orDie,
        Effect.provide(GolemWorkflow.layer),
      ),
  }),
})

// ---------------------------------------------------------------------------
// WorkflowProxy: the workflows as an Effect HttpApi group, served by a Golem HTTP router
// ---------------------------------------------------------------------------

const ProxyWorkflows = [IncrementWorkflow, SuccessQueueWorkflow] as const
const ProxyApi = HttpApi.make("WorkflowProxy").add(
  WorkflowProxy.toHttpApiGroup("workflows", ProxyWorkflows),
)
const Platform = Layer.mergeAll(
  Path.layer,
  Etag.layerWeak,
  FileSystem.layerNoop({}),
  HttpPlatform.layer.pipe(Layer.provide(FileSystem.layerNoop({}))),
)

HttpRouter.define("WorkflowProxyRouter", { mount: Http.mount("/workflow-proxy") }).implement(
  Routes.toHttpEffect(
    HttpApiBuilder.layer(ProxyApi).pipe(
      Layer.provide(WorkflowProxyServer.layerHttpApi(ProxyApi, "workflows", ProxyWorkflows)),
      Layer.provide(GolemWorkflow.layer),
      Layer.provide(Platform),
    ),
  ),
)

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

const check = (condition: boolean, message: string) =>
  condition ? Effect.void : Effect.fail(message)

const expectEqual = (actual: unknown, expected: unknown, what: string) =>
  check(
    JSON.stringify(actual) === JSON.stringify(expected),
    `${what}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
  )

const describeResult = (result: Option.Option<Workflow.Result<unknown, unknown>>) =>
  Option.match(result, {
    onNone: () => "none",
    onSome: (r) => (r._tag === "Suspended" ? "Suspended" : `Complete(${String(r.exit)})`),
  })

interface Pollable {
  readonly _tag: string
  readonly poll: (
    executionId: string,
  ) => Effect.Effect<
    Option.Option<Workflow.Result<unknown, unknown>>,
    never,
    WorkflowEngine.WorkflowEngine
  >
}

const pollUntil = (
  workflow: Pollable,
  executionId: string,
  tag: "Complete" | "Suspended",
  seconds = 90,
) =>
  Effect.gen(function* () {
    let result = Option.none<Workflow.Result<unknown, unknown>>()
    for (let i = 0; i < seconds * 2; i++) {
      result = yield* workflow.poll(executionId)
      if (Option.isSome(result) && result.value._tag === tag) return result.value
      yield* Effect.sleep("500 millis")
    }
    return yield* Effect.fail(
      `${workflow._tag} ${executionId} did not reach ${tag}: ${describeResult(result)}`,
    )
  })

const waitFlag = (scope: string, key: string, seconds = 90) =>
  Effect.gen(function* () {
    for (let i = 0; i < seconds * 2; i++) {
      const value = yield* flagsOf(scope).get(key)
      if (value !== null) return value
      yield* Effect.sleep("500 millis")
    }
    return yield* Effect.fail(`flag ${key} of ${scope} was not set in ${seconds}s`)
  })

const waitFlagValue = (scope: string, key: string, expected: string, seconds = 90) =>
  Effect.gen(function* () {
    let value: string | null = null
    for (let i = 0; i < seconds * 2 && value !== expected; i++) {
      if (i > 0) yield* Effect.sleep("500 millis")
      value = yield* flagsOf(scope).get(key)
    }
    if (value !== expected)
      return yield* Effect.fail(`flag ${key} of ${scope} is ${value}, expected ${expected}`)
  })

/** Starts a crash scenario's execution, and returns once its activities are done. */
const crashStart = (workflow: ReturnType<typeof crashWorkflow>, id: string) =>
  Effect.gen(function* () {
    const executionId = yield* workflow.execute({ id }, { discard: true })
    yield* waitFlag(id, "activity-done")
    return executionId
  })

/** Lets a crash scenario's run continue after the crash, and returns its result. */
const crashCheck = (workflow: ReturnType<typeof crashWorkflow>, id: string) =>
  Effect.gen(function* () {
    yield* flagsOf(id).set("release", true)
    return yield* pollUntil(workflow, yield* workflow.executionId({ id }), "Complete", 60)
  })

const succeedGate = (
  gate: DurableDeferred.DurableDeferred<typeof Schema.String>,
  workflow: Workflow.Any,
  executionId: string,
  value: string,
) =>
  DurableDeferred.succeed(gate, {
    token: DurableDeferred.tokenFromExecutionId(gate, { workflow, executionId }),
    value,
  })

const expectComplete = (result: Workflow.Result<unknown, unknown>, value: unknown) =>
  result._tag === "Complete" && Exit.isSuccess(result.exit)
    ? expectEqual(result.exit.value, value, "result")
    : Effect.fail(
        `expected Complete(${JSON.stringify(value)}), got ${describeResult(Option.some(result))}`,
      )

const expectInterrupted = (result: Workflow.Result<unknown, unknown>) =>
  check(
    result._tag === "Complete" && Exit.isFailure(result.exit) && Exit.hasInterrupts(result.exit),
    `expected an interrupted result, got ${describeResult(Option.some(result))}`,
  )

/** Starts a gate race, completes its gate after `delay`, and expects `expected`. */
const gateScenario = (
  workflow: ReturnType<typeof gateRace>,
  gate: DurableDeferred.DurableDeferred<typeof Schema.String>,
  id: string,
  expected: string,
) =>
  Effect.gen(function* () {
    const executionId = yield* workflow.execute({ id }, { discard: true })
    yield* Effect.sleep("2 seconds")
    yield* succeedGate(gate, workflow, executionId, "signal")
    yield* expectComplete(yield* pollUntil(workflow, executionId, "Complete"), expected)
    yield* expectEqual(yield* flagsOf(id).get("runs"), "1", "runs")
  })

const scenarios = {
  // executes, resumes, deduplicates, and polls a suspended workflow
  email: (id: string) =>
    Effect.gen(function* () {
      const flags = flagsOf(id)
      const payload = { id, to: "bob@example.com" }
      const executionId = yield* EmailWorkflow.execute(payload, { discard: true })
      const token = yield* waitFlag(id, "token")
      yield* check(
        (yield* flags.get("finalizer")) === null,
        "the finalizer must not run while the run waits",
      )
      yield* DurableDeferred.done(EmailTrigger, {
        token: DurableDeferred.Token.make(token),
        exit: Exit.succeed("done"),
      })
      yield* expectComplete(yield* pollUntil(EmailWorkflow, executionId, "Complete"), undefined)
      yield* expectEqual(yield* flags.get("send-attempts"), "5", "send attempts")
      yield* expectEqual(yield* flags.get("sleep-result-utc"), "true", "activity DateTime")
      yield* expectEqual(yield* flags.get("finalizer"), "true", "finalizer")
      yield* expectEqual(yield* flags.get("ensuring"), "true", "ensuring")
      yield* expectEqual(yield* flags.get("compensation"), null, "compensation")
      yield* expectEqual(yield* flags.get("catchCause"), null, "catchCause")
      // deduplication
      yield* EmailWorkflow.execute(payload).pipe(Effect.mapError((e) => e.message))
      yield* expectEqual(yield* flags.get("send-attempts"), "5", "send attempts after dedupe")
    }),

  // interrupts a suspended workflow and runs compensation
  "email-interrupt": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* EmailWorkflow.execute(
        { id, to: "bob@example.com" },
        { discard: true },
      )
      yield* waitFlag(id, "token")
      yield* Effect.sleep("1 second")
      yield* EmailWorkflow.interrupt(executionId)
      yield* expectInterrupted(yield* pollUntil(EmailWorkflow, executionId, "Complete"))
      yield* expectEqual(yield* flagsOf(id).get("compensation"), "true", "compensation")
    }),

  // Workflow.withCompensation runs compensation when the workflow fails
  "email-compensation": (id: string) =>
    Effect.gen(function* () {
      const error = yield* EmailWorkflow.execute({ id, to: "compensation" }).pipe(
        Effect.flip,
        Effect.mapError(() => "the workflow must fail"),
      )
      yield* check(error instanceof SendEmailError, `expected SendEmailError, got ${String(error)}`)
      yield* expectEqual(yield* flagsOf(id).get("compensation"), "true", "compensation")
    }),

  // Activity.raceAll returns the first activity and interrupts losers
  race: (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* RaceWorkflow.execute({ id }), "Activity3", "result")
      const flags = flagsOf(id)
      yield* expectEqual(yield* flags.get("interrupt1"), "true", "interrupt1")
      yield* expectEqual(yield* flags.get("interrupt2"), "true", "interrupt2")
      yield* expectEqual(yield* flags.get("interrupt3"), null, "interrupt3")
    }),

  // Activity.raceAll ignores a failure when another activity can succeed
  "failure-race": (id: string) =>
    Effect.gen(function* () {
      const result = yield* FailureRaceWorkflow.execute({ id }).pipe(
        Effect.mapError((e) => `failed with ${e}`),
      )
      yield* expectEqual(result, "slow", "result")
    }),

  // Activity.raceAll replays the first durable activity
  "durable-race": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* DurableRaceWorkflow.execute({ id }, { discard: true })
      const token = yield* waitFlag(id, "durable-race-token")
      yield* DurableDeferred.done(DurableRaceGate, {
        token: DurableDeferred.Token.make(token),
        exit: Exit.void,
      })
      yield* expectComplete(
        yield* pollUntil(DurableRaceWorkflow, executionId, "Complete"),
        "Activity3",
      )
    }),

  // DurableDeferred.raceAll lets a deferred win while another branch is active
  "mixed-race": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* MixedRaceWorkflow.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* succeedGate(MixedRaceGate, MixedRaceWorkflow, executionId, "signal")
      yield* expectComplete(yield* pollUntil(MixedRaceWorkflow, executionId, "Complete"), "signal")
    }),

  // DurableDeferred.raceAll lets an active branch win while the deferred stays pending
  "mixed-race-activity": (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* MixedRaceWorkflow.execute({ id }), "activity", "result")
    }),

  // DurableDeferred.raceAll replays the run when a losing deferred completes late. The cluster
  // engine re-runs the tail after the late completion preempts it (2 runs); Golem's run is not
  // preempted, so the tail runs once.
  "losing-deferred": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* LosingDeferredWorkflow.execute({ id }, { discard: true })
      yield* waitFlag(id, "losing-deferred-tail-runs")
      yield* succeedGate(LosingDeferredGate, LosingDeferredWorkflow, executionId, "signal")
      yield* expectComplete(
        yield* pollUntil(LosingDeferredWorkflow, executionId, "Complete"),
        "activity:tail",
      )
      yield* expectEqual(yield* flagsOf(id).get("losing-deferred-tail-runs"), "1", "tail runs")
    }),

  // DurableDeferred.raceAll wakes the active run by replaying it
  "in-place-wake": (id: string) => gateScenario(InPlaceWakeWorkflow, InPlaceWakeGate, id, "signal"),
  // DurableDeferred.raceAll wakes a branch wrapped in DurableDeferred.into
  "into-wrap": (id: string) => gateScenario(IntoWrapWorkflow, IntoWrapGate, id, "signal"),
  // DurableDeferred.raceAll runs a branch's transformations on a deferred wake
  "mapped-gate": (id: string) => gateScenario(MappedGateWorkflow, MappedGate, id, "signal!"),
  // DurableDeferred.raceAll wakes a branch that ran an activity before its await
  "pre-gate": (id: string) => gateScenario(PreGateWorkflow, PreGate, id, "act:signal"),

  // DurableDeferred.raceAll does not preempt for deferreds awaited inside activity bodies. On the
  // cluster engine the clock inside the activity suspends that branch, so the 30-second branch
  // wins. On Golem an activity blocks on its clock, so the 5-second clock wins.
  "clock-capture": (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* ClockCaptureWorkflow.execute({ id }), "clock", "result")
    }),

  // DurableDeferred.raceAll lets a bare durable clock branch win while another branch is active
  "bare-clock": (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* BareClockWorkflow.execute({ id }), "clock", "result")
    }),

  // DurableDeferred.raceAll re-runs a multi-await branch once per completion. The cluster engine
  // replays the branch for each completion; on Golem the branch runs once.
  "two-step": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* TwoStepWorkflow.execute({ id }, { discard: true })
      yield* waitFlag(id, "two-step-branch-runs")
      yield* succeedGate(TwoStepGateA, TwoStepWorkflow, executionId, "a")
      yield* Effect.sleep("2 seconds")
      yield* succeedGate(TwoStepGateB, TwoStepWorkflow, executionId, "b")
      yield* expectComplete(yield* pollUntil(TwoStepWorkflow, executionId, "Complete"), "a:b")
      yield* expectEqual(yield* flagsOf(id).get("two-step-branch-runs"), "1", "branch runs")
    }),

  // DurableDeferred.raceAll delivers a completion that lands while a suspension commits
  "slow-unwind": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* SlowUnwindWorkflow.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* succeedGate(SlowUnwindGateB, SlowUnwindWorkflow, executionId, "signal-b")
      yield* expectComplete(
        yield* pollUntil(SlowUnwindWorkflow, executionId, "Complete"),
        "signal-b",
      )
      yield* expectEqual(yield* flagsOf(id).get("slow-unwind-runs"), "1", "runs")
    }),

  // DurableDeferred.raceAll suspends when every branch is pending and resumes with the winner
  "two-gates": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* TwoGateWorkflow.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* succeedGate(TwoGateB, TwoGateWorkflow, executionId, "signal-b")
      yield* expectComplete(yield* pollUntil(TwoGateWorkflow, executionId, "Complete"), "signal-b")
    }),

  // nested workflows
  nested: (id: string) =>
    Effect.gen(function* () {
      const flags = flagsOf(id)
      const executionId = yield* ParentWorkflow.execute({ id }, { discard: true })
      const token = yield* waitFlag(id, "child-token")
      yield* expectEqual(yield* flags.get("parent-end"), null, "parent-end before completion")
      yield* expectEqual(yield* flags.get("child-end"), null, "child-end before completion")
      yield* DurableDeferred.done(ChildDeferred, {
        token: DurableDeferred.Token.make(token),
        exit: Exit.void,
      })
      yield* expectComplete(yield* pollUntil(ParentWorkflow, executionId, "Complete"), undefined)
      yield* expectEqual(yield* flags.get("parent-end"), "true", "parent-end")
      yield* expectEqual(yield* flags.get("child-end"), "true", "child-end")
    }),

  // parallel child workflows inside an activity
  "parallel-activity": (id: string) =>
    Effect.gen(function* () {
      const result = yield* ParallelParentWorkflow.execute({
        id,
        childCount: 3,
        concurrency: 3,
        sleep: 2000,
      })
      yield* expectEqual(result, ["done-0", "done-1", "done-2"], "result")
      const flags = flagsOf(id)
      yield* expectEqual(yield* flags.get("parallel-activity-runs"), "1", "activity runs")
      yield* expectEqual(yield* flags.get("parallel-activity-releases"), "1", "activity releases")
    }),

  // bounded child concurrency progresses
  "parallel-bounded": (id: string) =>
    Effect.gen(function* () {
      const result = yield* ParallelParentWorkflow.execute({
        id,
        childCount: 5,
        concurrency: 2,
        sleep: 2000,
      })
      yield* expectEqual(result, ["done-0", "done-1", "done-2", "done-3", "done-4"], "result")
    }),

  // parallel child workflows in the workflow body
  "parallel-direct": (id: string) =>
    Effect.gen(function* () {
      const result = yield* ParallelDirectWorkflow.execute({ id, childCount: 3 })
      yield* expectEqual(result, ["done-0", "done-1", "done-2"], "result")
      const flags = flagsOf(id)
      for (const index of [0, 1, 2])
        yield* expectEqual(
          yield* flags.get(`parallel-child-start-${index}`),
          "true",
          `child ${index}`,
        )
    }),

  // resumes when children complete during activity cleanup
  "cleanup-children": (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* CleanupParent.execute({ id }), [0, 1], "result")
    }),

  // SuspendOnFailure, and "interrupts a failure-suspended workflow" of Effect 4.2.1's
  // ClusterWorkflowEngine.test.ts: an interrupt runs the suspended execution again, which reads
  // the stored activity failure and completes as interrupted.
  "suspend-on-failure": (id: string) =>
    Effect.gen(function* () {
      const flags = flagsOf(id)
      const executionId = yield* SuspendOnFailureWorkflow.execute({ id }, { discard: true })
      yield* pollUntil(SuspendOnFailureWorkflow, executionId, "Suspended")
      yield* expectEqual(yield* flags.get("suspended"), "true", "suspended")
      const cause = yield* flags.get("cause")
      yield* check(cause?.includes("boom") === true, `cause must include boom: ${cause}`)
      yield* expectEqual(yield* flags.get("runs"), "1", "runs before the interrupt")
      yield* SuspendOnFailureWorkflow.interrupt(executionId)
      yield* expectInterrupted(yield* pollUntil(SuspendOnFailureWorkflow, executionId, "Complete"))
      yield* expectEqual(yield* flags.get("runs"), "2", "runs after the interrupt")
    }),

  // catchCause activity
  "catch-cause": (id: string) =>
    Effect.gen(function* () {
      yield* CatchWorkflow.execute({ id })
      yield* expectEqual(yield* flagsOf(id).get("catch"), "true", "catch")
    }),

  // can serialize workflow defects
  "error-defect": (id: string) =>
    Effect.gen(function* () {
      const exit = yield* Effect.exit(ErrorDefectWorkflow.execute({ id }))
      yield* check(Exit.isFailure(exit), "the workflow must fail")
      if (Exit.isFailure(exit)) {
        const defect = Cause.findDefect(exit.cause)
        yield* check(
          Result.isSuccess(defect) && defect.success instanceof Error,
          "defect must be an Error",
        )
        if (Result.isSuccess(defect))
          yield* expectEqual(
            (defect.success as Error).message,
            "Batch request error: Request timed out",
            "defect message",
          )
      }
    }),

  // layer executes and polls workflows
  "execute-poll": (id: string) =>
    Effect.gen(function* () {
      const value = Number(id.replace(/\D/g, "").slice(0, 9) || "1")
      const executionId = yield* IncrementWorkflow.execute({ value }, { discard: true })
      yield* expectEqual(yield* IncrementWorkflow.execute({ value }), value + 1, "result")
      yield* expectComplete(yield* pollUntil(IncrementWorkflow, executionId, "Complete"), value + 1)
    }),

  // Workflow.toLayer builds for an implemented workflow, and the handler given to
  // GolemWorkflow.implement runs, not the one given to toLayer.
  "to-layer-implemented": (id: string) =>
    Effect.gen(function* () {
      const value = Number(id.replace(/\D/g, "").slice(0, 9) || "1") + 3
      const result = yield* IncrementWorkflow.execute({ value }).pipe(
        Effect.provide(IncrementWorkflow.toLayer(({ value }) => Effect.succeed(value + 100))),
      )
      yield* expectEqual(result, value + 1, "result")
    }),

  // Workflow.toLayer dies for a workflow that GolemWorkflow.implement did not register.
  "to-layer-unimplemented": () =>
    Effect.gen(function* () {
      const exit = yield* Effect.exit(
        Layer.build(NotImplementedWorkflow.toLayer(() => Effect.void)).pipe(Effect.scoped),
      )
      const defect = Exit.isFailure(exit) ? Cause.findDefect(exit.cause) : undefined
      yield* check(
        defect !== undefined &&
          Result.isSuccess(defect) &&
          String(defect.success).includes("GolemWorkflow.implement"),
        `expected a defect that names GolemWorkflow.implement, got ${String(exit)}`,
      )
    }),

  // discard returns the deterministic execution ID
  "discard-id": (id: string) =>
    Effect.gen(function* () {
      const value = Number(id.replace(/\D/g, "").slice(0, 9) || "1") + 1
      const executionId = yield* IncrementWorkflow.executionId({ value })
      const discarded = yield* IncrementWorkflow.execute({ value }, { discard: true })
      yield* expectEqual(discarded, executionId, "execution ID")
    }),

  // supports class extension
  "class-extension": (id: string) =>
    Effect.gen(function* () {
      const value = Number(id.replace(/\D/g, "").slice(0, 9) || "1")
      yield* expectEqual(yield* ClassWorkflow.execute({ value }), value + 1, "result")
    }),

  // wakes an active workflow when a durable deferred completes
  "memory-deferred-race": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* DeferredRaceWorkflow.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* succeedGate(DeferredRaceGate, DeferredRaceWorkflow, executionId, "signal")
      yield* expectComplete(
        yield* pollUntil(DeferredRaceWorkflow, executionId, "Complete"),
        "signal",
      )
    }),

  // hides deposited interrupts from body finalizers
  "interrupt-body-finalizer": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* InterruptBodyFinalizer.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* InterruptBodyFinalizer.interrupt(executionId)
      yield* expectInterrupted(yield* pollUntil(InterruptBodyFinalizer, executionId, "Complete"))
      yield* expectEqual(yield* flagsOf(id).get("observed"), "false", "body finalizer interrupted")
    }),

  // exposes deposited interrupts to workflow finalizers
  "interrupt-workflow-finalizer": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* InterruptWorkflowFinalizer.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* InterruptWorkflowFinalizer.interrupt(executionId)
      yield* expectInterrupted(
        yield* pollUntil(InterruptWorkflowFinalizer, executionId, "Complete"),
      )
      yield* expectEqual(
        yield* flagsOf(id).get("observed"),
        "true",
        "workflow finalizer interrupted",
      )
    }),

  // does not interrupt a detached child with its parent
  "detached-child": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* DetachedParent.execute({ id }, { discard: true })
      const childId = yield* DetachedChild.executionId({ id })
      yield* Effect.sleep("3 seconds")
      yield* DetachedParent.interrupt(executionId)
      yield* expectInterrupted(yield* pollUntil(DetachedParent, executionId, "Complete"))
      yield* DurableDeferred.succeed(DetachedChildGate, {
        token: DurableDeferred.tokenFromExecutionId(DetachedChildGate, {
          workflow: DetachedChild,
          executionId: childId,
        }),
        value: void 0,
      })
      yield* expectComplete(yield* pollUntil(DetachedChild, childId, "Complete"), undefined)
    }),

  // wakes every parent awaiting a shared child workflow. Golem: a parent that calls a running
  // child gets `Suspended`, so the scenario opens the gate only after the child runs and both
  // parents suspended. Each parent then completes only when the child wakes it.
  "shared-child": (id: string) =>
    Effect.gen(function* () {
      const childId = yield* SharedChild.execute({ key: id }, { discard: true })
      yield* waitFlag(id, "child-started")
      const parentA = yield* SharedChildParent.execute({ key: id, name: "A" }, { discard: true })
      const parentB = yield* SharedChildParent.execute({ key: id, name: "B" }, { discard: true })
      yield* pollUntil(SharedChildParent, parentA, "Suspended")
      yield* pollUntil(SharedChildParent, parentB, "Suspended")
      yield* succeedGate(SharedChildGate, SharedChild, childId, "done")
      yield* expectComplete(yield* pollUntil(SharedChild, childId, "Complete"), "done")
      yield* expectComplete(yield* pollUntil(SharedChildParent, parentA, "Complete"), "A:done")
      yield* expectComplete(yield* pollUntil(SharedChildParent, parentB, "Complete"), "B:done")
    }),

  // Golem: a parent waits in the first run of its child, which waits for a deferred. An
  // interrupt of the parent ends the wait, runs the parent's compensation and interrupts the
  // child.
  "interrupt-child-wait": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* HeldParent.execute({ id }, { discard: true })
      const childId = yield* HeldChild.executionId({ id })
      yield* waitFlag(id, "child-started")
      yield* HeldParent.interrupt(executionId)
      yield* expectInterrupted(yield* pollUntil(HeldParent, executionId, "Complete"))
      yield* expectEqual(yield* flagsOf(id).get("compensated"), "true", "parent compensation")
      yield* expectInterrupted(yield* pollUntil(HeldChild, childId, "Complete"))
      yield* expectEqual(
        yield* flagsOf(id).get("child-interrupted"),
        "true",
        "child workflow finalizer interrupted",
      )
    }),

  // keeps a failure-suspended workflow parked when a discarded child completes
  "failure-parked": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* ParkedParent.execute({ id }, { discard: true })
      const childId = yield* ParkedChild.executionId({ id })
      yield* pollUntil(ParkedParent, executionId, "Suspended")
      yield* DurableDeferred.succeed(ParkedChildGate, {
        token: DurableDeferred.tokenFromExecutionId(ParkedChildGate, {
          workflow: ParkedChild,
          executionId: childId,
        }),
        value: void 0,
      })
      yield* expectComplete(yield* pollUntil(ParkedChild, childId, "Complete"), undefined)
      yield* Effect.sleep("3 seconds")
      yield* expectEqual(
        yield* flagsOf(id).get("failures"),
        "1",
        "only an explicit resume may replay the failed activity",
      )
      yield* ParkedParent.resume(executionId)
      yield* waitFlagValue(id, "failures", "2")
    }),

  // wakes a suspended caller when its workflow completes
  "await-complete": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* CompletionWake.executionId({ id })
      const caller = yield* Effect.forkChild(CompletionWake.execute({ id }), {
        startImmediately: true,
      })
      yield* pollUntil(CompletionWake, executionId, "Suspended")
      yield* Effect.sleep("2 seconds")
      yield* CompletionWake.resume(executionId)
      const result = yield* Fiber.join(caller).pipe(
        Effect.timeoutOption("60 seconds"),
        Effect.orElseSucceed(() => Option.none<string>()),
      )
      yield* expectEqual(Option.getOrNull(result), "done", "the caller's result")
    }),

  // wakes a parent when its failure-suspended child is resumed
  "inherited-cause-parent": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* InheritedParent.execute({ id }, { discard: true })
      const childId = yield* InheritedChild.executionId({ id })
      yield* pollUntil(InheritedChild, childId, "Suspended")
      yield* pollUntil(InheritedParent, executionId, "Suspended")
      yield* InheritedChild.resume(childId)
      yield* expectComplete(yield* pollUntil(InheritedParent, executionId, "Complete"), 2)
    }),

  // Golem: concurrent awaits of one deferred all wake when it completes after both wait.
  "concurrent-await": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* ConcurrentAwaitWorkflow.execute({ id }, { discard: true })
      yield* waitFlag(id, "waiting")
      yield* succeedGate(SharedGate, ConcurrentAwaitWorkflow, executionId, "go")
      yield* expectComplete(
        yield* pollUntil(ConcurrentAwaitWorkflow, executionId, "Complete", 30),
        ["go", "go", "flagged"],
      )
    }),

  // Golem: a workflow finalizer added before a suspension runs when a later run completes.
  "scope-across-resume": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* ScopeAcrossResumeWorkflow.execute({ id }, { discard: true })
      yield* pollUntil(ScopeAcrossResumeWorkflow, executionId, "Suspended")
      yield* expectEqual(yield* flagsOf(id).get("finalizer"), null, "finalizer before resume")
      yield* ScopeAcrossResumeWorkflow.resume(executionId)
      yield* expectComplete(
        yield* pollUntil(ScopeAcrossResumeWorkflow, executionId, "Complete"),
        undefined,
      )
      yield* expectEqual(yield* flagsOf(id).get("finalizer"), "1", "finalizer runs")
    }),

  // Golem: a parent suspended on a child resumes when the resumed child completes.
  "parent-wakes-on-child": (id: string) =>
    Effect.gen(function* () {
      const parentId = yield* ResumedParentWorkflow.execute({ id }, { discard: true })
      const childId = yield* ResumedChildWorkflow.executionId({ id })
      yield* pollUntil(ResumedChildWorkflow, childId, "Suspended")
      yield* pollUntil(ResumedParentWorkflow, parentId, "Suspended")
      yield* ResumedChildWorkflow.resume(childId)
      yield* expectComplete(
        yield* pollUntil(ResumedParentWorkflow, parentId, "Complete", 30),
        "child-done",
      )
    }),

  // Golem: `ConfNameCase` and `confNameCase` run on distinct agents.
  "distinct-case-names": (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* UpperNameWorkflow.execute({ id }), "upper", "ConfNameCase")
      yield* expectEqual(yield* LowerNameWorkflow.execute({ id }), "lower", "confNameCase")
    }),

  // Golem: 40 callers execute one waiting execution, more than the agent's default bound of 32
  // running invocations. At most a few of them wait in the workflow agent at a time, so the
  // deferred still completes the execution, and every caller gets its result.
  "many-callers": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* ManyCallersWorkflow.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      // Forked one by one from this fiber, so that they live until this scenario ends.
      const callers = yield* Effect.forEach(Array.from({ length: 40 }), () =>
        Effect.forkChild(ManyCallersWorkflow.execute({ id })),
      )
      yield* Effect.sleep("3 seconds")
      yield* DurableDeferred.succeed(ManyCallersGate, {
        token: DurableDeferred.tokenFromExecutionId(ManyCallersGate, {
          workflow: ManyCallersWorkflow,
          executionId,
        }),
        value: void 0,
      })
      const results = yield* Effect.forEach(callers, Fiber.join, { concurrency: "unbounded" }).pipe(
        Effect.timeout("90 seconds"),
      )
      yield* expectEqual(
        results.filter((result) => result === "done").length,
        40,
        "callers with the result",
      )
    }),

  // Golem: `ConfName/Collide` and `ConfNameCollide` run on distinct agents.
  "distinct-agent-names": (id: string) =>
    Effect.gen(function* () {
      yield* expectEqual(yield* SlashNameWorkflow.execute({ id }), "slash", "ConfName/Collide")
      yield* expectEqual(yield* PlainNameWorkflow.execute({ id }), "plain", "ConfNameCollide")
    }),

  // Golem: this module imports `effect/workflow` by name, and the runtime resolves it to the
  // embedded facade over Effect's shared `GolemWorkflow` namespace.
  "embedded-workflow-module": () =>
    check(
      (EffectRoot as unknown as { readonly GolemWorkflow: { readonly Workflow: unknown } })
        .GolemWorkflow.Workflow === Workflow,
      "effect/workflow is not the embedded GolemWorkflow namespace",
    ),

  // Golem: starts three concurrent activities, returns once all of them run, and polls the
  // execution while they run. They wait for the `release` flag, so the harness can crash the
  // workflow agent in the middle of them.
  "fan-out-start": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* FanOutWorkflow.execute({ id }, { discard: true })
      for (const index of [0, 1, 2]) yield* waitFlag(id, `start-${index}`)
      for (let i = 0; i < 3; i++) yield* FanOutWorkflow.poll(executionId)
      return executionId
    }),

  // Golem: after the crash, the run completes with the results of all three activities. Golem
  // replays each activity body with its recorded host calls, so the `start` and the `end` of
  // each activity happened once.
  "fan-out-check": (id: string) =>
    Effect.gen(function* () {
      const flags = flagsOf(id)
      yield* flags.set("release", true)
      const executionId = yield* FanOutWorkflow.executionId({ id })
      yield* expectComplete(yield* pollUntil(FanOutWorkflow, executionId, "Complete"), [0, 10, 20])
      for (const index of [0, 1, 2]) {
        yield* expectEqual(yield* flags.get(`start-${index}`), "1", `start-${index}`)
        yield* expectEqual(yield* flags.get(`end-${index}`), "1", `end-${index}`)
      }
    }),

  // Golem: the activity's completion of its own deferred comes back with the replay.
  "self-deferred-start": (id: string) => crashStart(SelfDeferredWorkflow, id),
  "self-deferred-check": (id: string) =>
    Effect.flatMap(crashCheck(SelfDeferredWorkflow, id), (result) =>
      expectComplete(result, "ready"),
    ),

  // Golem: a nested activity's completion of its own deferred comes back with the replay.
  "nested-deferred-start": (id: string) => crashStart(NestedDeferredWorkflow, id),
  "nested-deferred-check": (id: string) =>
    Effect.flatMap(crashCheck(NestedDeferredWorkflow, id), (result) =>
      expectComplete(result, "nested"),
    ),

  // Golem: an activity reads a deferred that it completed, live and in the replay.
  "own-await-start": (id: string) => crashStart(OwnAwaitWorkflow, id),
  "own-await-check": (id: string) =>
    Effect.flatMap(crashCheck(OwnAwaitWorkflow, id), (result) => expectComplete(result, "own")),

  // Golem: an activity's interrupt of its own execution comes back with the replay.
  "self-interrupt-start": (id: string) => crashStart(SelfInterruptWorkflow, id),
  "self-interrupt-check": (id: string) =>
    Effect.flatMap(crashCheck(SelfInterruptWorkflow, id), expectInterrupted),

  // Golem: the replay of `outer` keeps the result of its nested `inner`, so the later `inner`
  // with the same name and attempt does not run its body again.
  "nested-memo-start": (id: string) => crashStart(NestedMemoWorkflow, id),
  "nested-memo-check": (id: string) =>
    Effect.gen(function* () {
      yield* expectComplete(yield* crashCheck(NestedMemoWorkflow, id), "7 7")
      yield* expectEqual(yield* flagsOf(id).get("inner-runs"), "1", "inner runs")
    }),

  // Golem: the replay interrupts the losing activity of a race where the live run did.
  "race-loser-start": (id: string) => crashStart(RaceLoserWorkflow, id),
  "race-loser-check": (id: string) =>
    Effect.flatMap(crashCheck(RaceLoserWorkflow, id), (result) => expectComplete(result, "fast")),

  // Golem: two callers wait for one execution, `<id>-a` and `<id>-b`. The harness deletes
  // `<id>-a` before the execution completes, and `<id>-b` still gets the result.
  "deleted-caller-start": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* DeletedCallerWorkflow.execute({ id }, { discard: true })
      for (const name of [`${id}-a`, `${id}-b`])
        yield* Effect.scoped(
          Effect.flatMap(ConfWaiter.client.upsert({ name }), (waiter) =>
            waiter.wait.trigger({ id }),
          ),
        ).pipe(Effect.orDie)
      yield* Effect.sleep("3 seconds")
      return executionId
    }),
  "deleted-caller-check": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* DeletedCallerWorkflow.executionId({ id })
      yield* DurableDeferred.succeed(DeletedCallerGate, {
        token: DurableDeferred.tokenFromExecutionId(DeletedCallerGate, {
          workflow: DeletedCallerWorkflow,
          executionId,
        }),
        value: void 0,
      })
      yield* expectComplete(
        yield* pollUntil(DeletedCallerWorkflow, executionId, "Complete"),
        "done",
      )
      yield* waitFlagValue(id, `result-${id}-b`, "done", 60)
    }),

  // processes queued items and resumes the workflow
  "queue-success": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* SuccessQueueWorkflow.execute({ id, value: 41 }, { discard: true })
      yield* expectComplete(yield* pollUntil(SuccessQueueWorkflow, executionId, "Complete"), 42)
    }),

  // propagates worker failures to the workflow
  "queue-failure": (id: string) =>
    Effect.gen(function* () {
      const executionId = yield* FailureQueueWorkflow.execute({ id }, { discard: true })
      const result = yield* pollUntil(FailureQueueWorkflow, executionId, "Complete")
      const failure =
        result._tag === "Complete" && Exit.isFailure(result.exit)
          ? result.exit.cause.reasons.find(Cause.isFailReason)
          : undefined
      yield* expectEqual(failure?.error, "boom", "worker failure")
    }),

  // preserves interruptUnsafe when the deferred completes afterwards
  "interrupt-unsafe": (id: string) =>
    Effect.gen(function* () {
      const engine = yield* WorkflowEngine.WorkflowEngine
      const executionId = yield* InterruptUnsafeWorkflow.execute({ id }, { discard: true })
      yield* Effect.sleep("2 seconds")
      yield* engine.interruptUnsafe(InterruptUnsafeWorkflow, executionId)
      yield* DurableDeferred.succeed(InterruptGate, {
        token: DurableDeferred.tokenFromExecutionId(InterruptGate, {
          workflow: InterruptUnsafeWorkflow,
          executionId,
        }),
        value: void 0,
      })
      yield* expectInterrupted(yield* pollUntil(InterruptUnsafeWorkflow, executionId, "Complete"))
    }),
}

defineAgent({
  name: "ConformanceDriver",
  description: "Runs Effect workflow conformance scenarios",
  mode: "durable",
  id: { name: Schema.String },
  methods: {
    scenarios: method({ input: {}, success: Schema.Array(Schema.String) }),
    run: method({ input: { scenario: Schema.String, id: Schema.String }, success: Schema.String }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    scenarios: () =>
      Effect.succeed(
        // The harness runs the `-start` and `-check` steps of the crash scenarios itself.
        Object.keys(scenarios).filter((name) => !/-(start|check)$/.test(name)),
      ),
    run: ({ scenario, id }) => {
      const body = (scenarios as Record<string, (typeof scenarios)[keyof typeof scenarios]>)[
        scenario
      ]
      if (!body) return Effect.succeed(`unknown scenario ${scenario}`)
      return body(id).pipe(
        Effect.map((value) => (typeof value === "string" ? `ok:${value}` : "ok")),
        Effect.catchCause((cause) => Effect.succeed(`fail: ${Cause.pretty(cause)}`)),
        Effect.provide(GolemWorkflow.layer),
      )
    },
  }),
})
