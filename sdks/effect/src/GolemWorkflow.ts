/**
 * Runs Effect workflows (`effect/workflow`) on Golem durable agents.
 *
 * {@link implement} turns one `Workflow` into two durable agent types, both keyed by the
 * execution ID:
 *
 * - `<Tag>Workflow`, the runner, runs the workflow body. It waits for durable deferreds and
 *   long durable clocks on Golem promises, so a waiting execution costs no resources. Golem's
 *   oplog makes the run durable: an activity body runs as plain Effect code, and replay returns
 *   the recorded results of its host calls.
 * - `<Tag>WorkflowControl` takes every call from outside the run: deferred completions,
 *   interrupts and polls. Its methods never wait, so it answers while the runner waits.
 *
 * An interrupt takes effect when the run next waits for a deferred or a clock, or at once when
 * it already waits. An activity that runs when the interrupt arrives finishes first.
 *
 * A Golem 1.6 agent runs one invocation at a time, so the two agents follow one call rule: the
 * runner may await the control agent, and the control agent never awaits the runner.
 *
 * {@link layer} provides the `WorkflowEngine` that starts, polls, interrupts and resumes
 * workflows from any agent, and that completes their deferreds by token.
 *
 * @since 1.6.0
 */
import { Clock, Duration, Effect, Exit, Layer, Option, Schema, type Scope } from "effect"
import { Workflow, WorkflowEngine } from "effect/workflow"
import type * as ApiHost from "golem:api/host@1.5.0"
import { defineAgent } from "./Agent.js"
import { Promises } from "./Agents.js"
import type { HostServices } from "./host/HostLive.js"
import type { PromiseClient } from "./host/PromiseClient.js"
import type { RpcClient } from "./host/RpcClient.js"
import { strictTextDecoder } from "./internal/textDecoder.js"
import { method } from "./Method.js"

type AnyWorkflow = Workflow.Workflow<string, Workflow.AnyStructSchema, Schema.Top, Schema.Top>
type EngineServices = RpcClient | PromiseClient

const AnyOrVoid = Schema.Union([Schema.Any, Schema.Void])
const ExitJson = Schema.toCodecJson(Schema.Exit(AnyOrVoid, AnyOrVoid, Schema.Defect()))
const encodeExitJson = Schema.encodeSync(ExitJson)
const decodeExitJson = Schema.decodeUnknownSync(ExitJson)

const textEncoder = new TextEncoder()
const textDecoder = strictTextDecoder()
const toBytes = (text: string) => textEncoder.encode(text)
const fromBytes = (bytes: Uint8Array) => textDecoder.decode(bytes)

/** Promise payloads that are not encoded exits. */
const InterruptSignal = "interrupt"
const DrainSignal = "drain"

const encodePromiseId = (id: ApiHost.PromiseId): string =>
  JSON.stringify({
    high: id.agentId.componentId.uuid.highBits.toString(),
    low: id.agentId.componentId.uuid.lowBits.toString(),
    agentId: id.agentId.agentId,
    oplogIdx: id.oplogIdx.toString(),
  })

const decodePromiseId = (text: string): ApiHost.PromiseId => {
  const parsed = JSON.parse(text) as {
    readonly high: string
    readonly low: string
    readonly agentId: string
    readonly oplogIdx: string
  }
  return {
    agentId: {
      componentId: { uuid: { highBits: BigInt(parsed.high), lowBits: BigInt(parsed.low) } },
      agentId: parsed.agentId,
    },
    oplogIdx: BigInt(parsed.oplogIdx),
  }
}

const encodeExit = (exit: Exit.Exit<unknown, unknown>): string =>
  JSON.stringify(encodeExitJson(exit))
const decodeExit = (text: string): Exit.Exit<unknown, unknown> =>
  decodeExitJson(JSON.parse(text)) as Exit.Exit<unknown, unknown>

const codecs = new WeakMap<
  object,
  {
    readonly payload: Schema.Codec<unknown, unknown>
    readonly result: Schema.Codec<unknown, unknown>
  }
>()
const codecsOf = (workflow: Workflow.Any) => {
  let entry = codecs.get(workflow)
  if (!entry) {
    entry = {
      payload: Schema.toCodecJson(workflow.payloadSchema) as unknown as Schema.Codec<
        unknown,
        unknown
      >,
      result: Schema.toCodecJson(
        Workflow.Result({ success: workflow.successSchema, error: workflow.errorSchema }),
      ) as unknown as Schema.Codec<unknown, unknown>,
    }
    codecs.set(workflow, entry)
  }
  return entry
}

const encodeWith = (codec: Schema.Codec<unknown, unknown>, value: unknown) =>
  Effect.map(Effect.orDie(Schema.encodeEffect(codec)(value)), (json) => JSON.stringify(json))
const decodeWith = <A>(codec: Schema.Codec<unknown, unknown>, text: string) =>
  Effect.orDie(Schema.decodeUnknownEffect(codec)(JSON.parse(text))) as Effect.Effect<A>

const makeSpecs = (tag: string) => ({
  runner: defineAgent({
    name: `${tag}Workflow`,
    description: `Runs executions of the ${tag} Effect workflow`,
    mode: "durable",
    id: { executionId: Schema.String },
    methods: {
      run: method({ input: { payload: Schema.String }, success: Schema.String }),
      resume: method({ input: {}, success: Schema.Void }),
    },
  }),
  control: defineAgent({
    name: `${tag}WorkflowControl`,
    description: `Takes deferred completions, interrupts and polls for the ${tag} Effect workflow`,
    mode: "durable",
    id: { executionId: Schema.String },
    methods: {
      awaitDeferred: method({
        input: { name: Schema.String, promiseId: Schema.String },
        success: Schema.NullOr(Schema.String),
      }),
      deferredDone: method({
        input: { name: Schema.String, exit: Schema.String },
        success: Schema.Void,
      }),
      isInterrupted: method({ input: {}, success: Schema.Boolean }),
      interrupt: method({ input: {}, success: Schema.Void }),
      reportResult: method({ input: { result: Schema.String }, success: Schema.Void }),
      poll: method({ input: {}, success: Schema.NullOr(Schema.String) }),
    },
  }),
})

const specs = new Map<string, ReturnType<typeof makeSpecs>>()
const specsOf = (tag: string) => {
  let entry = specs.get(tag)
  if (!entry) {
    entry = makeSpecs(tag)
    specs.set(tag, entry)
  }
  return entry
}

const runnerOf = (tag: string, executionId: string) =>
  specsOf(tag).runner.client.get({ executionId })
const controlOf = (tag: string, executionId: string) =>
  specsOf(tag).control.client.get({ executionId })

interface RunnerState {
  readonly executionId: string
  /** Completed activity results, by `name/attempt`, kept across runs of the execution. */
  readonly activities: Map<string, Workflow.Result<unknown, unknown>>
  /** Durable clocks that already have a scheduled wake-up. */
  readonly clocks: Set<string>
  /** Promises of the current run that nobody completed yet, by encoded promise ID. */
  readonly outstanding: Map<string, ApiHost.PromiseId>
  payload: string | undefined
  result: string | undefined
}

interface ControlState {
  /** Encoded exits of completed deferreds. The first completion wins. */
  readonly deferreds: Map<string, string>
  /** Encoded promise IDs on which the runner waits for a deferred. */
  readonly waiters: Map<string, string>
  interrupted: boolean
  result: string | undefined
}

const notInRunner = (operation: string) =>
  Effect.die(new Error(`GolemWorkflow: ${operation} can only run inside a workflow execution`))

const makeEngine = (
  runner: RunnerState | undefined,
): Effect.Effect<WorkflowEngine.WorkflowEngine["Service"], never, EngineServices> =>
  Effect.gen(function* () {
    const services = yield* Effect.context<EngineServices>()
    const run = <A, E>(effect: Effect.Effect<A, E, EngineServices | Scope.Scope>) =>
      effect.pipe(Effect.scoped, Effect.orDie, Effect.provideContext(services))

    return WorkflowEngine.makeUnsafe({
      register: (workflow) =>
        Effect.die(
          new Error(
            `GolemWorkflow: workflow ${workflow._tag} is registered with GolemWorkflow.implement, not toLayer`,
          ),
        ),

      execute: (workflow, { executionId, payload, discard }) =>
        run(
          Effect.gen(function* () {
            const encoded = yield* encodeWith(codecsOf(workflow).payload, payload)
            const target = yield* runnerOf(workflow._tag, executionId)
            if (discard) {
              yield* target.run.trigger({ payload: encoded })
              return undefined
            }
            const result = yield* target.run({ payload: encoded })
            return yield* decodeWith<Workflow.Result<unknown, unknown>>(
              codecsOf(workflow).result,
              result,
            )
          }),
        ) as never,

      poll: (workflow, executionId) =>
        run(
          Effect.gen(function* () {
            const control = yield* controlOf(workflow._tag, executionId)
            const result = yield* control.poll({})
            if (result === null) return Option.none()
            return Option.some(
              yield* decodeWith<Workflow.Result<unknown, unknown>>(
                codecsOf(workflow).result,
                result,
              ),
            )
          }),
        ),

      interrupt: (workflow, executionId) =>
        run(Effect.flatMap(controlOf(workflow._tag, executionId), (c) => c.interrupt({}))),

      interruptUnsafe: (workflow, executionId) =>
        run(Effect.flatMap(controlOf(workflow._tag, executionId), (c) => c.interrupt({}))),

      resume: (workflow, executionId) =>
        run(Effect.flatMap(runnerOf(workflow._tag, executionId), (r) => r.resume.trigger({}))),

      activityExecute: (activity, attempt) =>
        Effect.gen(function* () {
          if (!runner) return yield* notInRunner("Activity")
          const key = `${activity.name}/${attempt}`
          const cached = runner.activities.get(key)
          if (cached) return cached
          const instance = yield* WorkflowEngine.WorkflowInstance
          const activityInstance = WorkflowEngine.WorkflowInstance.initial(
            instance.workflow,
            instance.executionId,
          )
          activityInstance.interrupted = instance.interrupted
          const result = yield* activity.executeEncoded.pipe(
            Workflow.intoResult,
            Effect.provideService(WorkflowEngine.WorkflowInstance, activityInstance),
          )
          if (result._tag === "Complete") runner.activities.set(key, result)
          return result
        }) as never,

      deferredResult: (deferred) =>
        Effect.gen(function* () {
          if (!runner) return yield* notInRunner("DurableDeferred.await")
          const instance = yield* WorkflowEngine.WorkflowInstance
          const exit = yield* run(
            Effect.gen(function* () {
              const id = yield* Promises.create
              const key = encodePromiseId(id)
              const control = yield* controlOf(instance.workflow._tag, instance.executionId)
              const done = yield* control.awaitDeferred({ name: deferred.name, promiseId: key })
              if (done !== null) return done
              runner.outstanding.set(key, id)
              const payload = fromBytes(yield* Promises.await(id))
              runner.outstanding.delete(key)
              return payload
            }),
          )
          if (exit === InterruptSignal) {
            // The run interrupts itself, so `Workflow.intoResult` records an interrupted result.
            instance.interrupted = true
            instance.suspended = false
            return yield* Effect.interrupt
          }
          return Option.some(decodeExit(exit))
        }),

      deferredDone: ({ workflowName, executionId, deferredName, exit }) =>
        run(
          Effect.flatMap(controlOf(workflowName, executionId), (control) =>
            control.deferredDone({ name: deferredName, exit: encodeExit(exit) }),
          ),
        ),

      scheduleClock: (workflow, { executionId, clock }) =>
        Effect.gen(function* () {
          if (!runner) return yield* notInRunner("DurableClock.sleep")
          if (runner.clocks.has(clock.name)) return
          runner.clocks.add(clock.name)
          const now = yield* Clock.currentTimeMillis
          const exit = yield* Effect.orDie(
            Schema.encodeEffect(clock.deferred.exitSchema)(Exit.void),
          ) as Effect.Effect<Exit.Exit<unknown, unknown>>
          yield* run(
            Effect.flatMap(controlOf(workflow._tag, executionId), (control) =>
              control.deferredDone.schedule(now + Duration.toMillis(clock.duration), {
                name: clock.deferred.name,
                exit: encodeExit(exit),
              }),
            ),
          )
        }),
    })
  })

/**
 * Provides the `WorkflowEngine` for agents that start, poll, interrupt or resume workflows, or
 * that complete their deferreds with `DurableDeferred.done` and its variants.
 *
 * @since 1.6.0
 * @category layers
 */
export const layer: Layer.Layer<WorkflowEngine.WorkflowEngine, never, EngineServices> =
  Layer.effect(WorkflowEngine.WorkflowEngine)(makeEngine(undefined))

/** Completes every promise that the run left without a waiter, so no host wait stays open. */
const drain = (runner: RunnerState) =>
  Effect.forEach(
    Array.from(runner.outstanding.values()),
    (id) => Effect.ignore(Promises.complete(id, toBytes(DrainSignal))),
    { discard: true },
  ).pipe(Effect.ensuring(Effect.sync(() => runner.outstanding.clear())))

const runOnce = <R>(
  workflow: AnyWorkflow,
  execute: (payload: unknown, executionId: string) => Effect.Effect<unknown, unknown, R>,
  runner: RunnerState,
) =>
  Effect.scoped(
    Effect.gen(function* () {
      const engine = yield* makeEngine(runner)
      const control = yield* Effect.orDie(controlOf(workflow._tag, runner.executionId))
      const instance = WorkflowEngine.WorkflowInstance.initial(workflow, runner.executionId)
      if (yield* Effect.orDie(control.isInterrupted({}))) instance.interrupted = true

      const payload = yield* decodeWith(codecsOf(workflow).payload, runner.payload!)
      const result = yield* Effect.suspend(() =>
        instance.interrupted ? Effect.interrupt : execute(payload, runner.executionId),
      ).pipe(
        Workflow.intoResult,
        Effect.provideService(WorkflowEngine.WorkflowInstance, instance),
        Effect.provideService(WorkflowEngine.WorkflowEngine, engine),
      )
      yield* drain(runner)

      const encoded = yield* encodeWith(codecsOf(workflow).result, result)
      runner.result = encoded
      yield* Effect.orDie(control.reportResult({ result: encoded }))
      return encoded
    }),
  )

/**
 * Registers the runner and control agent types of a workflow in this component, with the
 * workflow body as the handler. It replaces `workflow.toLayer(handler)`: Golem needs every agent
 * type when the component is built.
 *
 * The handler runs with the `WorkflowEngine` and `WorkflowInstance` provided, and may use the
 * Golem host services that agent methods use.
 *
 * Limits on Golem 1.6: when the handler returns, it must not leave fibers or timers running,
 * because pending work in an invocation holds back the invocation's result.
 *
 * @since 1.6.0
 * @category constructors
 */
export const implement = <
  Tag extends string,
  Payload extends Workflow.AnyStructSchema,
  Success extends Schema.Top,
  Error extends Schema.Top,
  R extends
    | HostServices
    | Scope.Scope
    | WorkflowEngine.WorkflowEngine
    | WorkflowEngine.WorkflowInstance
    | Workflow.Execution<Tag>,
>(
  workflow: Workflow.Workflow<Tag, Payload, Success, Error>,
  execute: (
    payload: Payload["Type"],
    executionId: string,
  ) => Effect.Effect<Success["Type"], Error["Type"], R>,
): void => {
  const self = workflow as unknown as AnyWorkflow
  const run = execute as unknown as (
    payload: unknown,
    executionId: string,
  ) => Effect.Effect<unknown, unknown, HostServices>
  const { runner, control } = specsOf(workflow._tag)

  runner.implement({
    init: ({ executionId }) =>
      Effect.succeed<RunnerState>({
        executionId,
        activities: new Map(),
        clocks: new Set(),
        outstanding: new Map(),
        payload: undefined,
        result: undefined,
      }),
    methods: (state) => ({
      run: ({ payload }) =>
        Effect.suspend(() => {
          if (state.result !== undefined) return Effect.succeed(state.result)
          state.payload ??= payload
          return runOnce(self, run, state)
        }),
      resume: () =>
        Effect.suspend(() => {
          if (state.payload === undefined || state.result === undefined) return Effect.void
          if (JSON.parse(state.result)._tag === "Complete") return Effect.void
          state.result = undefined
          return Effect.asVoid(runOnce(self, run, state))
        }),
    }),
  })

  control.implement({
    init: () =>
      Effect.succeed<ControlState>({
        deferreds: new Map(),
        waiters: new Map(),
        interrupted: false,
        result: undefined,
      }),
    methods: (state) => ({
      awaitDeferred: ({ name, promiseId }) =>
        Effect.sync(() => {
          const exit = state.deferreds.get(name)
          if (exit !== undefined) return exit
          if (state.interrupted) return InterruptSignal
          state.waiters.set(name, promiseId)
          return null
        }),
      deferredDone: ({ name, exit }) =>
        Effect.suspend(() => {
          if (state.deferreds.has(name)) return Effect.void
          state.deferreds.set(name, exit)
          const waiter = state.waiters.get(name)
          if (waiter === undefined) return Effect.void
          state.waiters.delete(name)
          return Effect.ignore(Promises.complete(decodePromiseId(waiter), toBytes(exit)))
        }),
      isInterrupted: () => Effect.sync(() => state.interrupted),
      interrupt: () =>
        Effect.suspend(() => {
          if (state.interrupted || state.result !== undefined) return Effect.void
          state.interrupted = true
          const waiters = Array.from(state.waiters.values())
          state.waiters.clear()
          return Effect.forEach(
            waiters,
            (waiter) =>
              Effect.ignore(Promises.complete(decodePromiseId(waiter), toBytes(InterruptSignal))),
            { discard: true },
          )
        }),
      reportResult: ({ result }) =>
        Effect.sync(() => {
          state.result = result
        }),
      poll: () => Effect.sync(() => state.result ?? null),
    }),
  })
}
