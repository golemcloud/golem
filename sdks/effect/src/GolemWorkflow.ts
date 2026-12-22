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
 * As in Effect's own engines, an interrupt takes effect when the run suspends: when it next waits
 * for a deferred or a clock or starts an activity, or at once when it already waits. An activity
 * that runs when the interrupt arrives finishes first, and a run that completes without suspending
 * keeps its result. `interruptUnsafe` also interrupts a run that would complete.
 *
 * A Golem 1.6 agent runs one invocation at a time, so the two agents follow one call rule: the
 * runner may await the control agent, and the control agent never awaits the runner.
 *
 * {@link layer} provides the `WorkflowEngine` that starts, polls, interrupts and resumes
 * workflows from any agent, and that completes their deferreds by token. With it,
 * `WorkflowProxyServer.layerHttpApi` serves workflows from an `HttpRouter` agent.
 *
 * `DurableQueue.process` works unchanged in a workflow. {@link queueWorker} registers the
 * queue's worker agents in place of `DurableQueue.worker`.
 *
 * Agent type names come from the workflow tag or queue name, with each character other than a
 * letter or digit, and each `Z`, escaped as `Z` and four hex digits: the workflow
 * `Orders/Checkout` runs on `OrdersZ002FCheckoutWorkflow`, and the queue `emails` on
 * `emailsQueueWorker`.
 *
 * Only the execution's runner may call the control agent's runner methods (`awaitDeferred`,
 * `deferredExit` and `reportResult`); the control agent rejects other callers.
 *
 * @since 1.6.0
 */
import { Clock, Context, Duration, Effect, Exit, Fiber, Layer, Option, Schema, Scope } from "effect"
import type { PersistedQueue } from "effect/persistence"
import { DurableDeferred, type DurableQueue, Workflow, WorkflowEngine } from "effect/workflow"
import type * as ApiHost from "golem:api/host@1.5.0"
import { defineAgent } from "./Agent.js"
import { Promises } from "./Agents.js"
import { AgentHostClient } from "./host/AgentHostClient.js"
import type { HostServices } from "./host/HostLive.js"
import type { PromiseClient } from "./host/PromiseClient.js"
import type { RpcClient } from "./host/RpcClient.js"
import { strictTextDecoder } from "./internal/textDecoder.js"
import { method } from "./Method.js"
import { Principal } from "./Principal.js"
import { SelfAgentId } from "./SelfAgentId.js"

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

/**
 * Promise payloads that are not encoded exits. `InterruptSignal` is also the value of the
 * {@link InterruptUnsafe} deferred, and the error of a `reportResult` that refuses the result.
 */
const InterruptSignal = "interrupt"
const DrainSignal = "drain"

/** The deferred that records `interruptUnsafe`. Effect's cluster engine records interrupts alike. */
const InterruptUnsafe = "GolemWorkflow/InterruptUnsafe"

/**
 * The deferred, on the parent's control agent, that records the completion of a child. Its value is
 * the number of explicit resumes that the child sent to the parent before. A child that completes
 * wakes its parent with the same `resume` method, and the number tells which call is that wake.
 */
const childCompletion = ({ componentId: { uuid }, agentId }: ApiHost.AgentId) =>
  `GolemWorkflow/ChildCompletion/${uuid.highBits}/${uuid.lowBits}/${agentId}`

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

/**
 * Turns a workflow tag or queue name into an agent type name prefix. Letters and digits stay,
 * and every other UTF-16 code unit, and the escape letter `Z`, becomes `Z` and four hex digits,
 * so that distinct names stay distinct: `Orders/Checkout` becomes `OrdersZ002FCheckout`.
 */
const agentName = (name: string) =>
  name.replace(
    /[^A-Ya-z0-9]/g,
    (char) => `Z${char.charCodeAt(0).toString(16).toUpperCase().padStart(4, "0")}`,
  )

/** The workflow that started an execution and waits for its result. */
const Parent = Schema.Struct({ workflow: Schema.String, executionId: Schema.String })
type Parent = typeof Parent.Type

const makeSpecs = (tag: string) => ({
  runner: defineAgent({
    name: `${agentName(tag)}Workflow`,
    description: `Runs executions of the ${tag} Effect workflow`,
    mode: "durable",
    id: { executionId: Schema.String },
    methods: {
      run: method({
        input: { payload: Schema.String, parent: Schema.NullOr(Parent) },
        success: Schema.String,
      }),
      resume: method({ input: {}, success: Schema.Void }),
    },
  }),
  control: defineAgent({
    name: `${agentName(tag)}WorkflowControl`,
    description: `Takes deferred completions, interrupts and polls for the ${tag} Effect workflow`,
    mode: "durable",
    id: { executionId: Schema.String },
    methods: {
      // Only the execution's runner may call `awaitDeferred`, `deferredExit` and `reportResult`.
      awaitDeferred: method({
        input: { name: Schema.String, promiseId: Schema.String },
        success: Schema.NullOr(Schema.String),
        error: Schema.String,
      }),
      deferredExit: method({
        input: { name: Schema.String },
        success: Schema.NullOr(Schema.String),
        error: Schema.String,
      }),
      deferredDone: method({
        input: { name: Schema.String, exit: Schema.String },
        success: Schema.Void,
      }),
      // Marks the execution started, and returns whether an interrupt is pending.
      begin: method({ input: {}, success: Schema.Boolean }),
      interrupt: method({ input: {}, success: Schema.Void }),
      // Fails with `InterruptSignal` when `interruptUnsafe` refuses the result. The refusal is an
      // error so that the method keeps the signature that existing control agents have.
      reportResult: method({
        input: { result: Schema.String },
        success: Schema.Void,
        error: Schema.String,
      }),
      poll: method({ input: {}, success: Schema.NullOr(Schema.String) }),
    },
  }),
})

const specs = new Map<string, ReturnType<typeof makeSpecs>>()

/** Tags of the workflows that {@link implement} registered in this component. */
const implemented = new Set<string>()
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

/** Identifies an execution. An agent type name has no `/`, so distinct executions stay distinct. */
const executionKey = (tag: string, executionId: string) =>
  `${specsOf(tag).runner.name}/${executionId}`

/**
 * The number of explicit resumes that this agent sent, by target execution. Golem runs each agent
 * in its own instance, so the module holds the state of one agent.
 */
const resumesSent = new Map<string, number>()

interface RunnerState {
  readonly executionId: string
  /** Completed activity results, by `name/attempt`, kept across runs of the execution. */
  readonly activities: Map<string, Workflow.Result<unknown, unknown>>
  /** Durable clocks that already have a scheduled wake-up. */
  readonly clocks: Set<string>
  /** Promises of the current run that nobody completed yet, by encoded promise ID. */
  readonly outstanding: Map<string, ApiHost.PromiseId>
  /**
   * The parent of every run's scope. The scope of a run that suspended stays open under it, so
   * that a finalizer that one run added runs when a later run completes the execution. Only the
   * completing run's scope closes with the execution's exit, so a compensation that several runs
   * added runs once. A completing run closes it, and a refused result replaces it for the next run.
   */
  scope: Scope.Closeable
  payload: string | undefined
  /** The parent workflows, which resume when this execution completes. */
  readonly parents: Map<string, Parent>
  /** The number of `resume` calls that this runner received, by {@link childCompletion} name. */
  readonly resumesReceived: Map<string, number>
  result: string | undefined
  /** Set when the run learns of an interrupt, which takes effect when the run suspends. */
  interruptRequested: boolean
}

interface ControlState {
  readonly executionId: string
  /** Encoded exits of completed deferreds. The first completion wins. */
  readonly deferreds: Map<string, string>
  /**
   * Encoded promise IDs on which the runner waits for a deferred, by deferred name. Concurrent
   * awaits of one deferred each wait on their own promise.
   */
  readonly waiters: Map<string, Set<string>>
  /** Whether the execution was started. An interrupt before `execute` does nothing. */
  started: boolean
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
      // Golem reads a component's agent types when it loads the component, before any layer is
      // built, so `Workflow.toLayer` cannot add a workflow. A workflow that `implement` already
      // registered keeps the handler given to `implement`, and the `toLayer` handler is ignored.
      register: (workflow) =>
        implemented.has(workflow._tag)
          ? Effect.void
          : Effect.die(
              new Error(
                `GolemWorkflow: Workflow.toLayer cannot register workflow "${workflow._tag}" on Golem; register it at module level with GolemWorkflow.implement(workflow, handler)`,
              ),
            ),

      execute: (workflow, { executionId, payload, discard, parent, detached }) =>
        run(
          Effect.gen(function* () {
            const encoded = yield* encodeWith(codecsOf(workflow).payload, payload)
            // The execution exists once `execute` returns, so a later interrupt takes effect even
            // when the runner has not started the run yet.
            const control = yield* controlOf(workflow._tag, executionId)
            yield* control.begin({})
            const target = yield* runnerOf(workflow._tag, executionId)
            const input = {
              payload: encoded,
              parent:
                parent === undefined || detached === true
                  ? null
                  : { workflow: parent.workflow._tag, executionId: parent.executionId },
            }
            if (discard) {
              yield* target.run.trigger(input)
              return undefined
            }
            const result = yield* target.run(input)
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
        run(
          Effect.flatMap(controlOf(workflow._tag, executionId), (control) =>
            Effect.andThen(
              control.deferredDone({ name: InterruptUnsafe, exit: InterruptSignal }),
              control.interrupt({}),
            ),
          ),
        ),

      resume: (workflow, executionId) =>
        run(
          Effect.gen(function* () {
            const target = yield* runnerOf(workflow._tag, executionId)
            yield* target.resume.trigger({})
            // Only a resume that Golem took counts, because the target counts what it receives.
            const key = executionKey(workflow._tag, executionId)
            resumesSent.set(key, (resumesSent.get(key) ?? 0) + 1)
          }),
        ).pipe(Effect.uninterruptible),

      activityExecute: (activity, attempt) =>
        Effect.gen(function* () {
          if (!runner) return yield* notInRunner("Activity")
          const key = `${activity.name}/${attempt}`
          const cached = runner.activities.get(key)
          if (cached) return cached
          const instance = yield* WorkflowEngine.WorkflowInstance
          // As in Effect's engines, no new activity starts while an interrupt is pending: the body
          // runs only to rebuild its compensations, which themselves run with `interrupted` set.
          // The interrupt may have arrived during this run, so ask the control agent.
          if (!instance.interrupted) {
            if (!runner.interruptRequested) {
              const interrupted = yield* run(
                Effect.flatMap(controlOf(instance.workflow._tag, instance.executionId), (control) =>
                  control.begin({}),
                ),
              )
              if (interrupted) runner.interruptRequested = true
            }
            if (runner.interruptRequested) return new Workflow.Suspended({})
          }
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

      // `DurableDeferred.await` registers the deferred as awaited before it asks for the
      // result, and the runner waits until the result exists. Other callers, such as
      // `DurableDeferred.raceAll` reading a race's recorded winner, only read the result.
      deferredResult: (deferred) =>
        Effect.gen(function* () {
          if (!runner) return yield* notInRunner("DurableDeferred.await")
          const instance = yield* WorkflowEngine.WorkflowInstance
          const awaited = instance.awaitedDeferreds.has(deferred.name)
          const exit = yield* run(
            Effect.gen(function* () {
              const control = yield* controlOf(instance.workflow._tag, instance.executionId)
              if (!awaited) return yield* control.deferredExit({ name: deferred.name })
              const id = yield* Promises.create
              const key = encodePromiseId(id)
              const done = yield* control.awaitDeferred({ name: deferred.name, promiseId: key })
              if (done !== null) return done
              runner.outstanding.set(key, id)
              const payload = fromBytes(yield* Promises.await(id))
              runner.outstanding.delete(key)
              return payload
            }),
          )
          if (exit === null) return Option.none()
          if (exit === InterruptSignal) {
            // `DurableDeferred.await` suspends the run, and the run then records the interrupt.
            runner.interruptRequested = true
            return Option.none()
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

const QueueFactory = Context.Service<
  PersistedQueue.PersistedQueueFactory,
  PersistedQueue.PersistedQueueFactory["Service"]
>("effect/persistence/PersistedQueue/PersistedQueueFactory")

const makeQueueWorkerSpec = (name: string) =>
  defineAgent({
    name: `${agentName(name)}QueueWorker`,
    description: `Handles the items of the ${name} Effect durable queue`,
    mode: "durable",
    id: { shard: Schema.Number },
    methods: {
      handle: method({ input: { id: Schema.String, item: Schema.String }, success: Schema.Void }),
    },
  })

/** Queue workers of this component, by persisted queue name (`DurableQueue/<name>`). */
const queueWorkers = new Map<
  string,
  { readonly concurrency: number; readonly spec: ReturnType<typeof makeQueueWorkerSpec> }
>()

const shardOf = (id: string, shards: number) => {
  let hash = 0
  for (let i = 0; i < id.length; i++) hash = (Math.imul(hash, 31) + id.charCodeAt(i)) | 0
  return Math.abs(hash) % shards
}

/**
 * The `PersistedQueueFactory` of a workflow run, so that `DurableQueue.process` works unchanged.
 * An offer triggers the queue's worker agent, which completes the item's deferred.
 */
const queueFactory = (services: Context.Context<EngineServices>) =>
  QueueFactory.of({
    make: (options) =>
      Effect.succeed({
        "~effect/persistence/PersistedQueue": "~effect/persistence/PersistedQueue",
        offer: (value, offerOptions) =>
          Effect.gen(function* () {
            const worker = queueWorkers.get(options.name)
            if (!worker)
              return yield* Effect.die(
                new Error(
                  `GolemWorkflow: ${options.name} has no worker; register one with GolemWorkflow.queueWorker in this component`,
                ),
              )
            const element = yield* Schema.encodeUnknownEffect(Schema.toCodecJson(options.schema))(
              value,
            )
            const id = offerOptions?.id ?? crypto.randomUUID()
            yield* Effect.scoped(
              Effect.flatMap(
                worker.spec.client.get({ shard: shardOf(id, worker.concurrency) }),
                (agent) => agent.handle.trigger({ id, item: JSON.stringify(element) }),
              ),
            ).pipe(Effect.orDie, Effect.provideContext(services))
            return id
          }),
        take: () =>
          Effect.die(
            new Error(
              `GolemWorkflow: workers of ${options.name} run through GolemWorkflow.queueWorker`,
            ),
          ),
      }),
  })

/**
 * Registers the worker agent type of an Effect `DurableQueue` in this component. It replaces
 * `DurableQueue.worker`: `DurableQueue.process` in a workflow triggers the worker agent, and the
 * worker completes the workflow's deferred with the handler's exit.
 *
 * `concurrency` is the number of worker agents (default 1). An item goes to the agent that its
 * idempotency key selects, and each agent handles one item at a time. The workflows that offer
 * items must run in the same component.
 *
 * @since 1.6.0
 * @category constructors
 */
export const queueWorker = <
  Payload extends Schema.Top,
  Success extends Schema.Top,
  Error extends Schema.Top,
  R extends HostServices | WorkflowEngine.WorkflowEngine,
>(
  queue: DurableQueue.DurableQueue<Payload, Success, Error>,
  handler: (payload: Payload["Type"]) => Effect.Effect<Success["Type"], Error["Type"], R>,
  options?: { readonly concurrency?: number | undefined },
): void => {
  const name = `DurableQueue/${queue.name}`
  const spec = makeQueueWorkerSpec(queue.name)
  queueWorkers.set(name, { concurrency: Math.max(1, options?.concurrency ?? 1), spec })
  const item = Schema.toCodecJson(
    Schema.Struct({ token: DurableDeferred.Token, payload: queue.payloadSchema }),
  ) as unknown as Schema.Codec<{ readonly token: DurableDeferred.Token; readonly payload: unknown }>
  const handle = handler as (payload: unknown) => Effect.Effect<unknown, unknown, HostServices>

  spec.implement({
    init: () => Effect.succeed(new Set<string>()),
    methods: (handled) => ({
      handle: ({ id, item: json }) =>
        Effect.gen(function* () {
          // `DurableQueue.process` offers again when a suspended execution resumes.
          if (handled.has(id)) return
          const { token, payload } = yield* Effect.orDie(
            Schema.decodeUnknownEffect(item)(JSON.parse(json)),
          )
          const exit = yield* Effect.exit(handle(payload))
          yield* DurableDeferred.done(
            queue.deferred as unknown as DurableDeferred.DurableDeferred<Schema.Any, Schema.Any>,
            { token, exit },
          )
          handled.add(id)
        }).pipe(Effect.provide(layer)),
    }),
  })
}

/** Completes every promise that the run left without a waiter, so no host wait stays open. */
const drain = (runner: RunnerState) =>
  Effect.forEach(
    Array.from(runner.outstanding.values()),
    (id) => Effect.ignore(Promises.complete(id, toBytes(DrainSignal))),
    { discard: true },
  ).pipe(Effect.ensuring(Effect.sync(() => runner.outstanding.clear())))

const runOnce = (
  workflow: AnyWorkflow,
  execute: (payload: unknown, executionId: string) => Effect.Effect<unknown, unknown, HostServices>,
  runner: RunnerState,
): Effect.Effect<string, never, HostServices> =>
  Effect.scoped(
    Effect.gen(function* () {
      const engine = yield* makeEngine(runner)
      const control = yield* Effect.orDie(controlOf(workflow._tag, runner.executionId))
      const instance = WorkflowEngine.WorkflowInstance.initial(workflow, runner.executionId, {
        scope: Scope.forkUnsafe(runner.scope),
      })
      if (yield* Effect.orDie(control.begin({}))) runner.interruptRequested = true

      const payload = yield* decodeWith(codecsOf(workflow).payload, runner.payload!)
      const result = yield* execute(payload, runner.executionId).pipe(
        // As in Effect's engines, an interrupt takes effect when the body exits: body
        // finalizers see a suspension, and workflow finalizers and compensations see the
        // interrupt that `Workflow.intoResult` records. A run that completes keeps its result,
        // unless `interruptUnsafe` sent the interrupt.
        Effect.onExit((exit) =>
          Effect.gen(function* () {
            const suspends =
              instance.suspended ||
              (Exit.isFailure(exit) && Context.get(workflow.annotations, Workflow.SuspendOnFailure))
            const interrupts = suspends
              ? runner.interruptRequested
              : (yield* Effect.orDie(control.deferredExit({ name: InterruptUnsafe }))) !== null
            if (!interrupts) return
            instance.interrupted = true
            instance.suspended = false
            yield* Effect.withFiber((fiber) => Effect.interruptible(Fiber.interrupt(fiber)))
          }),
        ),
        Workflow.intoResult,
        // `intoResult` closed this run's scope with the execution's exit. The scopes of earlier
        // runs close with success, which skips their compensations.
        Effect.onExit((exit) =>
          Exit.isSuccess(exit) && exit.value._tag === "Suspended"
            ? Effect.void
            : Scope.close(runner.scope, Exit.void),
        ),
        Effect.provideService(WorkflowEngine.WorkflowInstance, instance),
        Effect.provideService(WorkflowEngine.WorkflowEngine, engine),
        Effect.provideService(QueueFactory, queueFactory(yield* Effect.context<EngineServices>())),
      )
      yield* drain(runner)

      const encoded = yield* encodeWith(codecsOf(workflow).result, result)
      const refused = yield* control.reportResult({ result: encoded }).pipe(
        Effect.as(false),
        Effect.catch((error) =>
          error === InterruptSignal ? Effect.succeed(true) : Effect.die(error),
        ),
      )
      if (refused) {
        // As in Effect's in-memory engine, the body runs again to rebuild its compensations, and
        // the interrupt completes that run.
        runner.interruptRequested = true
        runner.scope = Scope.makeUnsafe()
        return yield* runOnce(workflow, execute, runner)
      }
      runner.result = encoded
      // A parent that waited for this execution suspended when it saw it suspended. Golem runs
      // the parent's `resume` after the parent's current invocation, so the wake also works while
      // the parent still records its suspension.
      if (result._tag === "Complete")
        yield* Effect.forEach(
          runner.parents.values(),
          (parent) =>
            Effect.gen(function* () {
              const sent = resumesSent.get(executionKey(parent.workflow, parent.executionId)) ?? 0
              const parentControl = yield* controlOf(parent.workflow, parent.executionId)
              yield* parentControl.deferredDone({
                name: childCompletion(yield* SelfAgentId),
                exit: String(sent),
              })
              const target = yield* runnerOf(parent.workflow, parent.executionId)
              yield* target.resume.trigger({})
            }).pipe(Effect.orDie),
          { discard: true },
        )
      return encoded
    }),
  )

/**
 * Registers the runner and control agent types of a workflow in this component, with the
 * workflow body as the handler. It replaces `workflow.toLayer(handler)`: Golem needs every agent
 * type when the component is built.
 *
 * After `implement`, building `workflow.toLayer(...)` with {@link layer} succeeds and does
 * nothing, so layers written for Effect's other engines still build. The handler given to
 * `implement` runs, and the handler given to `toLayer` does not. For a workflow that `implement`
 * did not register, `toLayer` dies with an error.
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
    | PersistedQueue.PersistedQueueFactory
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
  implemented.add(workflow._tag)

  runner.implement({
    init: ({ executionId }) =>
      Effect.succeed<RunnerState>({
        executionId,
        activities: new Map(),
        clocks: new Set(),
        outstanding: new Map(),
        scope: Scope.makeUnsafe(),
        payload: undefined,
        parents: new Map(),
        resumesReceived: new Map(),
        result: undefined,
        interruptRequested: false,
      }),
    methods: (state) => {
      // Whether resume number `index` from a caller is the wake of a child that completed.
      const isChildCompletion = (name: string, index: number) =>
        Effect.gen(function* () {
          const control = yield* controlOf(workflow._tag, state.executionId)
          return (yield* control.deferredExit({ name })) === String(index)
        }).pipe(Effect.scoped, Effect.orDie)
      return {
        run: ({ payload, parent }) =>
          Effect.suspend(() => {
            if (parent !== null)
              state.parents.set(executionKey(parent.workflow, parent.executionId), parent)
            if (state.result !== undefined) return Effect.succeed(state.result)
            state.payload ??= payload
            return runOnce(self, run, state)
          }),
        // A child that completes, an interrupt and an explicit resume all call this method.
        resume: () =>
          Effect.gen(function* () {
            const caller = yield* Principal
            const name = caller.tag === "agent" ? childCompletion(caller.val.agentId) : undefined
            const index = name === undefined ? 0 : (state.resumesReceived.get(name) ?? 0)
            // A call that has no effect counts too, because the sender counted it.
            if (name !== undefined) state.resumesReceived.set(name, index + 1)
            if (state.payload === undefined || state.result === undefined) return
            const result = JSON.parse(state.result) as { _tag: string; failed?: boolean }
            if (result._tag === "Complete") return
            // As in Effect's engines, a child that completes does not run an execution again that
            // `Workflow.SuspendOnFailure` suspended.
            if (result.failed === true && name !== undefined) {
              if (yield* isChildCompletion(name, index)) return
            }
            state.result = undefined
            yield* runOnce(self, run, state)
          }),
      }
    },
  })

  const complete = (waiters: Iterable<string>, payload: string) =>
    Effect.forEach(
      waiters,
      (waiter) => Effect.ignore(Promises.complete(decodePromiseId(waiter), toBytes(payload))),
      { discard: true },
    )

  control.implement({
    init: ({ executionId }) =>
      Effect.gen(function* () {
        // The runner has the same constructor value as its control agent, in the same component.
        const host = yield* AgentHostClient
        const self = host.getSelfMetadata().agentId
        const [, constructor] = host.parseAgentId(self.agentId)
        const owner: ApiHost.AgentId = {
          componentId: self.componentId,
          agentId: host.makeAgentId(runner.name, constructor.value, undefined),
        }
        const state: ControlState = {
          executionId,
          deferreds: new Map(),
          waiters: new Map(),
          started: false,
          interrupted: false,
          result: undefined,
        }
        return { owner, state }
      }),
    methods: ({ owner, state }) => {
      const fromRunner = <A>(operation: string, f: () => Effect.Effect<A, string>) =>
        Effect.flatMap(Principal, (caller) =>
          caller.tag === "agent" &&
          caller.val.agentId.agentId === owner.agentId &&
          caller.val.agentId.componentId.uuid.highBits === owner.componentId.uuid.highBits &&
          caller.val.agentId.componentId.uuid.lowBits === owner.componentId.uuid.lowBits
            ? f()
            : Effect.fail(
                `GolemWorkflow: only the runner of execution ${state.executionId} may call ${operation}`,
              ),
        )
      // As in Effect's engines, an interrupt of an execution that was never started, or that
      // completed, does nothing. Golem runs `resume` after the runner's current invocation, so a
      // run that suspends without learning of the interrupt runs again and records it.
      const interrupt = () =>
        Effect.suspend(() => {
          if (!state.started || state.interrupted) return Effect.void
          if (state.result !== undefined && JSON.parse(state.result)._tag === "Complete")
            return Effect.void
          state.interrupted = true
          const waiters = Array.from(state.waiters.values(), (set) => Array.from(set)).flat()
          state.waiters.clear()
          return complete(waiters, InterruptSignal).pipe(
            Effect.andThen(
              Effect.scoped(
                Effect.flatMap(runnerOf(workflow._tag, state.executionId), (r) =>
                  r.resume.trigger({}),
                ),
              ).pipe(Effect.orDie),
            ),
          )
        })
      return {
        awaitDeferred: ({ name, promiseId }) =>
          fromRunner("awaitDeferred", () =>
            Effect.sync(() => {
              const exit = state.deferreds.get(name)
              if (exit !== undefined) return exit
              if (state.interrupted) return InterruptSignal
              const waiters = state.waiters.get(name) ?? new Set<string>()
              waiters.add(promiseId)
              state.waiters.set(name, waiters)
              return null
            }),
          ),
        deferredExit: ({ name }) =>
          fromRunner("deferredExit", () => Effect.sync(() => state.deferreds.get(name) ?? null)),
        deferredDone: ({ name, exit }) =>
          Effect.suspend(() => {
            if (state.deferreds.has(name)) return Effect.void
            // An interrupt of an execution that was never started does nothing.
            if (name === InterruptUnsafe && !state.started) return Effect.void
            state.deferreds.set(name, exit)
            const waiters = state.waiters.get(name)
            if (waiters === undefined) return Effect.void
            state.waiters.delete(name)
            return complete(waiters, exit)
          }),
        begin: () =>
          Effect.sync(() => {
            state.started = true
            return state.interrupted
          }),
        interrupt,
        reportResult: ({ result }) =>
          fromRunner("reportResult", () =>
            Effect.suspend(() => {
              // `interruptUnsafe` arrived after the body completed, while the run's finalizers ran.
              // A failed run keeps its result, because its compensations already ran.
              const { _tag, exit } = JSON.parse(result)
              if (
                _tag === "Complete" &&
                exit._tag === "Success" &&
                state.deferreds.has(InterruptUnsafe)
              )
                return Effect.fail(InterruptSignal)
              state.result = result
              return Effect.void
            }),
          ),
        poll: () => Effect.sync(() => state.result ?? null),
      }
    },
  })
}
