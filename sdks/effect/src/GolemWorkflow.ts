/**
 * Runs Effect workflows (`effect/workflow`) on Golem durable agents.
 *
 * {@link implement} turns one `Workflow` into one durable agent type, `<Tag>Workflow`, keyed by
 * the execution ID. The agent is not serial: while the workflow body waits for a durable
 * deferred or a long durable clock, the same agent takes the calls that complete the deferred,
 * poll the result, interrupt or resume the execution. The agent keeps the execution state in
 * memory, and Golem's oplog makes it durable: after a crash, Golem replays the agent's
 * invocations in their recorded order, which rebuilds the state.
 *
 * - A waiting body waits on an in-memory Effect `Deferred`, so a waiting execution costs no
 *   resources and the body runs once.
 * - Each activity runs in `Durability.wrap`. Golem records the activity's result, and a replay
 *   returns it without running the activity body again.
 * - A long durable clock is an invocation of the agent's own `deferredDone` method, scheduled for
 *   the wake-up time.
 *
 * As in Effect's own engines, an interrupt takes effect when the run suspends: when it next
 * waits for a deferred or a clock, or starts an activity, or at once when it already waits.
 * `interruptUnsafe` interrupts the running body at once.
 *
 * {@link layer} provides the `WorkflowEngine` that starts, polls, interrupts and resumes
 * workflows from any agent, and that completes their deferreds by token. With it,
 * `WorkflowProxyServer.layerHttpApi` serves workflows from an `HttpRouter` agent. Such an API
 * lets its callers start, interrupt and resume executions and complete their deferreds, so the
 * router must authorize its callers, for example with middleware. Polling, interrupting and
 * resuming an execution do not create its agent; starting it and completing its deferreds do,
 * because a deferred can complete before the execution starts.
 *
 * `DurableQueue.process` works unchanged in a workflow. {@link queueWorker} registers the
 * queue's worker agents in place of `DurableQueue.worker`.
 *
 * Agent type names come from the workflow tag or queue name. A PascalCase name stays as it is,
 * and other characters are escaped as `Zx` and four hex digits, so that names stay distinct
 * after the registry turns them into kebab case: the workflow `OrderCheckout` runs on
 * `OrderCheckoutWorkflow`, `Orders/Checkout` on `OrdersZx002fCheckoutWorkflow`, `orders` on
 * `Zx006frdersWorkflow`, and the queue `Emails` on `EmailsQueueWorker`.
 *
 * @since 2.0.0
 */
import {
  Cause,
  Clock,
  Context,
  Deferred,
  Duration,
  Effect,
  Exit,
  Fiber,
  Layer,
  Option,
  Schema,
  Scope,
} from "effect"
import type { PersistedQueue } from "effect/persistence"
import { DurableDeferred, type DurableQueue, Workflow, WorkflowEngine } from "effect/workflow"
import { defineAgent } from "./Agent.js"
import { Promises } from "./Agents.js"
import type { AgentHostClient } from "./host/AgentHostClient.js"
import type { HostServices } from "./host/HostLive.js"
import type { PromiseClient } from "./host/PromiseClient.js"
import type { RpcClient } from "./host/RpcClient.js"
import { FunctionType, wrap } from "./internal/durableFunction.js"
import { method } from "./Method.js"

type AnyWorkflow = Workflow.Workflow<string, Workflow.AnyStructSchema, Schema.Top, Schema.Top>
type AnyResult = Workflow.Result<unknown, unknown>
type EngineServices = RpcClient | AgentHostClient | PromiseClient

const AnyOrVoid = Schema.Union([Schema.Any, Schema.Void])
const ExitJson = Schema.toCodecJson(Schema.Exit(AnyOrVoid, AnyOrVoid, Schema.Defect()))
const encodeExitJson = Schema.encodeSync(ExitJson)
const decodeExitJson = Schema.decodeUnknownSync(ExitJson)
const encodeExit = (exit: Exit.Exit<unknown, unknown>): string =>
  JSON.stringify(encodeExitJson(exit))
const decodeExit = (text: string): Exit.Exit<unknown, unknown> =>
  decodeExitJson(JSON.parse(text)) as Exit.Exit<unknown, unknown>

/** The host's `promise-id`, which travels between agents as JSON text. */
const HostUuid = Schema.Struct({ highBits: Schema.BigInt, lowBits: Schema.BigInt })
const PromiseIdJson = Schema.toCodecJson(
  Schema.Struct({
    agentId: Schema.Struct({ uuid: HostUuid }),
    fingerprint: HostUuid,
    oplogIdx: Schema.BigInt,
  }),
)
const encodePromiseId = (id: typeof PromiseIdJson.Type): string =>
  JSON.stringify(Schema.encodeSync(PromiseIdJson)(id))
const decodePromiseId = (text: string): typeof PromiseIdJson.Type =>
  Schema.decodeUnknownSync(PromiseIdJson)(JSON.parse(text))

/** An activity result, with its values already encoded by the activity's own JSON schemas. */
const ActivityResultJson = Schema.toCodecJson(
  Workflow.Result({ success: AnyOrVoid, error: AnyOrVoid }),
)
const encodeActivityResult = Schema.encodeSync(ActivityResultJson)
const decodeActivityResult = Schema.decodeUnknownSync(ActivityResultJson)

/**
 * Completions of the execution's own deferreds that the current activity body made, as
 * deferred name and encoded exit, or `undefined` outside an activity body. A replay of a
 * completed activity does not run its body, so the activity records them with its result, and
 * the engine applies them after the activity, in the live run and in a replay.
 */
const ActivityCompletions = Context.Reference<Array<readonly [string, string]> | undefined>(
  "effect-golem/GolemWorkflow/ActivityCompletions",
  { defaultValue: () => undefined },
)

/** What an activity records: its result, and the deferreds of its execution that it completed. */
const RecordedActivityJson = Schema.toCodecJson(
  Schema.Struct({
    result: Schema.Unknown,
    completions: Schema.Array(Schema.Tuple([Schema.String, Schema.String])),
  }),
)

/** What a waiting body receives when an interrupt wakes it instead of a completion. */
const InterruptSignal = "interrupt"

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

/** The tag and `failed` flag of an encoded workflow result. */
const resultInfo = (text: string) =>
  JSON.parse(text) as { readonly _tag: "Complete" | "Suspended"; readonly failed?: boolean }

/**
 * `explicit` wakes come from `resume` and interrupts, `automatic` wakes from a child that
 * completed or a deferred that completed. As in Effect's engines, an automatic wake does not
 * resume an execution that `SuspendOnFailure` suspended.
 */
const WakeMode = Schema.Literals(["explicit", "automatic"])
type WakeMode = typeof WakeMode.Type

const isUnwakeable = (result: string, mode: WakeMode) => {
  const info = resultInfo(result)
  return info._tag === "Complete" || (mode === "automatic" && info.failed === true)
}

/**
 * Turns a workflow tag or queue name into an agent type name prefix that stays distinct after
 * the registry turns agent type names into kebab case.
 *
 * The prefix is a sequence of words. A word is an uppercase letter and then lowercase letters
 * and digits, with at least one lowercase letter, so kebab case puts a hyphen exactly before
 * each word and only lowercases its first letter. An uppercase letter of the name that is
 * followed by a lowercase letter starts a word, and lowercase letters and digits continue the
 * current word. Every other UTF-16 code unit, and an uppercase letter that cannot start a word,
 * becomes the word `Zx` and four lowercase hex digits. So `OrderCheckout` stays
 * `OrderCheckout`, `Orders/Checkout` becomes `OrdersZx002fCheckout`, and `orders` becomes
 * `Zx006frders`.
 */
const agentName = (name: string) => {
  const escape = (index: number) => `Zx${name.charCodeAt(index).toString(16).padStart(4, "0")}`
  let prefix = ""
  for (let i = 0; i < name.length; i++) {
    const char = name[i]!
    if (/[a-z0-9]/.test(char)) prefix += prefix === "" ? escape(i) : char
    else if (/[A-Y]/.test(char) && /[a-z]/.test(name[i + 1] ?? "")) prefix += char
    else prefix += escape(i)
  }
  return prefix
}

/** A workflow execution that waits for this execution's result. */
const Parent = Schema.Struct({ workflow: Schema.String, executionId: Schema.String })
type Parent = typeof Parent.Type

const makeSpec = (tag: string) =>
  defineAgent({
    name: `${agentName(tag)}Workflow`,
    description: `Runs executions of the ${tag} Effect workflow`,
    mode: "durable",
    serial: false,
    id: { executionId: Schema.String },
    methods: {
      run: method({
        input: { payload: Schema.String, parent: Schema.NullOr(Parent) },
        success: Schema.String,
      }),
      resume: method({ input: { mode: WakeMode }, success: Schema.Void }),
      deferredDone: method({
        input: { name: Schema.String, exit: Schema.String },
        success: Schema.Void,
      }),
      interrupt: method({ input: { unsafe: Schema.Boolean }, success: Schema.Void }),
      poll: method({ input: {}, success: Schema.NullOr(Schema.String) }),
      awaitComplete: method({ input: { promise: Schema.String }, success: Schema.Void }),
    },
  })

const specs = new Map<string, ReturnType<typeof makeSpec>>()

/** Tags of the workflows that {@link implement} registered in this component. */
const implemented = new Set<string>()

const specOf = (tag: string) => {
  let spec = specs.get(tag)
  if (!spec) {
    spec = makeSpec(tag)
    specs.set(tag, spec)
  }
  return spec
}

/** The agent of an execution, created when it is missing, for `execute` and `deferredDone`. */
const agentOf = (tag: string, executionId: string) => specOf(tag).client.upsert({ executionId })

/**
 * Runs `f` with the agent of an execution when the agent exists, and gives `orElse` otherwise.
 * Operations that only observe or control an execution do not create its agent.
 */
const withExistingAgent = <A, E, R>(
  tag: string,
  executionId: string,
  f: (agent: Effect.Success<ReturnType<typeof agentOf>>) => Effect.Effect<A, E, R>,
  orElse: Effect.Effect<A, E, R>,
) =>
  Effect.flatMap(
    specOf(tag).client.lookup({ executionId }),
    Option.match({ onNone: () => orElse, onSome: f }),
  )

/** The state of one execution, kept by its agent. */
interface Execution {
  readonly workflow: AnyWorkflow
  readonly executionId: string
  readonly body: (
    payload: unknown,
    executionId: string,
  ) => Effect.Effect<unknown, unknown, HostServices>
  payload: string | undefined
  /** Executions that wait for this one, by `<tag>/<executionId>`. They resume when it completes. */
  readonly parents: Map<string, Parent>
  /** Exits of finished activities, by `name/attempt`, kept for later runs of the execution. */
  readonly activities: Map<string, Exit.Exit<AnyResult>>
  /** Durable clocks that already have a scheduled wake-up. */
  readonly clocks: Set<string>
  /** Encoded exits of completed deferreds. The first completion wins. */
  readonly deferreds: Map<string, string>
  /** Waits of the current run for deferreds that are not complete yet, by deferred name. */
  readonly waiters: Map<string, Set<Deferred.Deferred<string>>>
  /**
   * The parent of every run's scope. The scopes of suspended runs stay open under it, so their
   * finalizers and compensations last until the execution completes.
   */
  scope: Scope.Closeable
  /** The instance of the latest run. */
  instance: WorkflowEngine.WorkflowInstance["Service"] | undefined
  /** Whether `execute` started the execution. An interrupt before that does nothing. */
  started: boolean
  interrupted: boolean
  interruptedUnsafe: boolean
  /** The encoded result of the latest run that finished. */
  result: string | undefined
  /** The run that runs now, and the fiber of its body once it started. */
  current:
    | {
        readonly done: Deferred.Deferred<string>
        fiber: Fiber.Fiber<AnyResult> | undefined
      }
    | undefined
  /** The strongest wake that arrived while a run was running. */
  resumeRequested: WakeMode | undefined
  /** Completed when a run completes the execution. */
  readonly done: Deferred.Deferred<void>
  /**
   * Golem promises of callers that wait in their own agents for the execution to complete, by
   * encoded promise ID. Waiting there keeps them out of this agent's running invocations.
   */
  readonly completionPromises: Set<string>
}

const executionKey = (tag: string, executionId: string) => `${tag}/${executionId}`

const notInRunner = (operation: string) =>
  Effect.die(new Error(`GolemWorkflow: ${operation} can only run inside a workflow execution`))

/** Reuses `previous` while it is an empty child of `parent`, as Effect's memory engine does. */
const reuseOrForkScope = (previous: Scope.Closeable | undefined, parent: Scope.Scope) =>
  previous !== undefined && previous.parent === parent && previous.state._tag === "Empty"
    ? previous
    : Scope.forkUnsafe(parent)

const completeWaiters = (waiters: Iterable<Deferred.Deferred<string>>, payload: string) =>
  Effect.forEach(waiters, (waiter) => Deferred.succeed(waiter, payload), { discard: true })

/** Runs `resume` on the agent of another execution as a separate invocation. */
const triggerResume = (tag: string, executionId: string, mode: WakeMode) =>
  Effect.scoped(
    withExistingAgent(
      tag,
      executionId,
      (agent) => Effect.asVoid(agent.resume.trigger({ mode })),
      Effect.void,
    ),
  ).pipe(Effect.orDie)

/**
 * Runs `resume` on this execution's own agent as a separate invocation. An agent can only
 * schedule an invocation on itself, so the wake is scheduled for now.
 */
const scheduleOwnResume = (state: Execution, mode: WakeMode) =>
  Effect.scoped(
    Effect.flatMap(specOf(state.workflow._tag).client.bindSelf(), (self) =>
      Effect.flatMap(Clock.currentTimeMillis, (now) => self.resume.schedule(now, { mode })),
    ),
  ).pipe(Effect.orDie, Effect.asVoid)

/** Wakes a suspended execution, or records the wake when a run runs now. */
const wake = (state: Execution, mode: WakeMode) =>
  Effect.suspend(() => {
    if (state.current !== undefined) {
      state.resumeRequested = mode === "explicit" ? mode : (state.resumeRequested ?? mode)
      return Effect.void
    }
    if (state.result === undefined || isUnwakeable(state.result, mode)) return Effect.void
    return scheduleOwnResume(state, mode)
  })

/** The operations of an execution that its agent's methods and its own run share. */
const operations = (state: Execution) => ({
  deferredDone: (name: string, exit: string) =>
    Effect.suspend(() => {
      if (state.deferreds.has(name)) return Effect.void
      state.deferreds.set(name, exit)
      const waiters = state.waiters.get(name) ?? []
      state.waiters.delete(name)
      return completeWaiters(waiters, exit).pipe(Effect.andThen(wake(state, "automatic")))
    }),

  // As in Effect's engines, an interrupt of an execution that was never started, or that
  // completed, does nothing. A suspended execution runs again, so that it can record the
  // interrupt. `unsafe` also interrupts the running body at once.
  interrupt: (unsafe: boolean) =>
    Effect.suspend(() => {
      if (!state.started) return Effect.void
      if (
        state.current === undefined &&
        state.result !== undefined &&
        resultInfo(state.result)._tag === "Complete"
      )
        return Effect.void
      state.interrupted = true
      if (unsafe) state.interruptedUnsafe = true
      const waiters = Array.from(state.waiters.values(), (set) => Array.from(set)).flat()
      state.waiters.clear()
      const fiber = unsafe ? state.current?.fiber : undefined
      return completeWaiters(waiters, InterruptSignal).pipe(
        Effect.andThen(fiber === undefined ? Effect.void : Fiber.interrupt(fiber)),
        Effect.andThen(wake(state, "explicit")),
      )
    }),

  poll: Effect.sync(() => (state.current === undefined ? (state.result ?? null) : null)),

  awaitComplete: Deferred.await(state.done),

  /** Completes `promise` when the execution completes, or now when it already completed. */
  completeOnDone: (promise: string) =>
    Effect.suspend(() => {
      if (!Deferred.isDoneUnsafe(state.done)) {
        state.completionPromises.add(promise)
        return Effect.void
      }
      return completePromise(promise)
    }),
})

/** A caller that no longer exists, or a promise already completed, needs no completion. */
const completePromise = (promise: string) =>
  Effect.ignore(Promises.complete(decodePromiseId(promise), new Uint8Array()))

const makeEngine = (
  local: Execution | undefined,
): Effect.Effect<WorkflowEngine.WorkflowEngine["Service"], never, EngineServices> =>
  Effect.gen(function* () {
    // The services under the caller's own context, so that the fiber keeps its workflow
    // instance and its custom durability scope.
    const services = yield* Effect.context<EngineServices>()
    const withServices = <A, E, R>(effect: Effect.Effect<A, E, R>) =>
      Effect.updateContext(
        // oxlint-disable-next-line effecttsgo/unsafe-effect-type-assertion
        effect as Effect.Effect<A, E>,
        (context: Context.Context<never>) =>
          Context.merge(services, context) as unknown as Context.Context<never>,
      ) as Effect.Effect<A, E, Exclude<R, EngineServices>>
    const remote = <A, E>(effect: Effect.Effect<A, E, EngineServices | Scope.Scope>) =>
      withServices(Effect.orDie(Effect.scoped(effect)))
    /** The execution's state when this agent runs it, so that it does not call itself. */
    const localOf = (tag: string, executionId: string) =>
      local !== undefined && local.workflow._tag === tag && local.executionId === executionId
        ? local
        : undefined
    const runnerOf = (operation: string) =>
      Effect.flatMap(Effect.service(WorkflowEngine.WorkflowInstance), (instance) => {
        const state = localOf(instance.workflow._tag, instance.executionId)
        return state === undefined ? notInRunner(operation) : Effect.succeed({ state, instance })
      })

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
        remote(
          Effect.gen(function* () {
            const input = {
              payload: yield* encodeWith(codecsOf(workflow).payload, payload),
              parent:
                parent === undefined || detached === true
                  ? null
                  : { workflow: parent.workflow._tag, executionId: parent.executionId },
            }
            const agent = yield* agentOf(workflow._tag, executionId)
            if (discard) {
              yield* agent.run.trigger(input)
              return undefined
            }
            return yield* decodeWith<AnyResult>(codecsOf(workflow).result, yield* agent.run(input))
          }),
        ) as never,

      poll: (workflow, executionId) =>
        Effect.gen(function* () {
          const state = localOf(workflow._tag, executionId)
          const result =
            state === undefined
              ? yield* remote(
                  withExistingAgent(
                    workflow._tag,
                    executionId,
                    (a) => a.poll({}),
                    Effect.succeed(null),
                  ),
                )
              : yield* operations(state).poll
          if (result === null) return Option.none()
          return Option.some(yield* decodeWith<AnyResult>(codecsOf(workflow).result, result))
        }),

      interrupt: (workflow, executionId) => {
        const state = localOf(workflow._tag, executionId)
        return state === undefined
          ? remote(
              withExistingAgent(
                workflow._tag,
                executionId,
                (a) => a.interrupt({ unsafe: false }),
                Effect.void,
              ),
            )
          : operations(state).interrupt(false).pipe(withServices)
      },

      interruptUnsafe: (workflow, executionId) => {
        const state = localOf(workflow._tag, executionId)
        return state === undefined
          ? remote(
              withExistingAgent(
                workflow._tag,
                executionId,
                (a) => a.interrupt({ unsafe: true }),
                Effect.void,
              ),
            )
          : operations(state).interrupt(true).pipe(withServices)
      },

      resume: (workflow, executionId) => {
        const state = localOf(workflow._tag, executionId)
        return withServices(
          state === undefined
            ? triggerResume(workflow._tag, executionId, "explicit")
            : wake(state, "explicit"),
        )
      },

      // A caller waits on a Golem promise in its own agent, so that waiting callers do not fill
      // the workflow agent's bound of running invocations and hold back the invocations that
      // complete the execution.
      awaitComplete: (workflow, executionId) => {
        const state = localOf(workflow._tag, executionId)
        if (state !== undefined) return operations(state).awaitComplete
        return Effect.gen(function* () {
          // An execution without an agent was never started, so it never completes.
          const promise = yield* remote(
            withExistingAgent(
              workflow._tag,
              executionId,
              (a) =>
                Effect.gen(function* () {
                  const promise = yield* Promises.create
                  yield* a.awaitComplete({ promise: encodePromiseId(promise) })
                  return promise
                }),
              Effect.succeed(undefined),
            ),
          )
          if (promise === undefined) return yield* Effect.never
          yield* Effect.orDie(Promises.await(promise))
        }).pipe(withServices)
      },

      // An activity runs once in `Durability.wrap`: Golem records its result, and a replay
      // returns the record without running the activity body. Later runs of the execution read
      // the result from memory.
      activityExecute: (activity, attempt) =>
        Effect.gen(function* () {
          const { state, instance } = yield* runnerOf("Activity")
          const key = `${activity.name}/${attempt}`
          const cached = state.activities.get(key)
          if (cached !== undefined) return yield* cached
          // A pending interrupt replays only to rebuild compensations, so it does not run new
          // activities.
          if (state.interrupted && !instance.interrupted) return new Workflow.Suspended({})
          const activityInstance = WorkflowEngine.WorkflowInstance.initial(
            instance.workflow,
            instance.executionId,
          )
          activityInstance.interrupted = instance.interrupted
          const completions: Array<readonly [string, string]> = []
          const exit = yield* Effect.exit(
            wrap(
              {
                iface: "effect-workflow",
                function: "activity",
                functionType: FunctionType.writeRemote,
                requestSchema: Schema.String,
                success: Schema.String,
              },
              key,
              activity.executeEncoded.pipe(
                Workflow.intoResult,
                Effect.map((result) =>
                  JSON.stringify(
                    Schema.encodeSync(RecordedActivityJson)({
                      result: encodeActivityResult(result),
                      completions,
                    }),
                  ),
                ),
                Effect.provideService(WorkflowEngine.WorkflowInstance, activityInstance),
                Effect.provideService(ActivityCompletions, completions),
              ),
            ).pipe(
              Effect.flatMap((text) => {
                const recorded = Schema.decodeUnknownSync(RecordedActivityJson)(JSON.parse(text))
                return Effect.as(
                  Effect.forEach(
                    recorded.completions,
                    ([name, exit]) => operations(state).deferredDone(name, exit),
                    { discard: true },
                  ),
                  decodeActivityResult(recorded.result) as AnyResult,
                )
              }),
            ),
          )
          // A preempted or suspended activity runs again in a later run.
          const preempted = Exit.isFailure(exit) && Cause.hasInterruptsOnly(exit.cause)
          const suspended = Exit.isSuccess(exit) && exit.value._tag === "Suspended"
          if (!preempted && !suspended) state.activities.set(key, exit)
          return yield* exit
        }).pipe(withServices) as never,

      // `DurableDeferred.await` registers the deferred as awaited before it asks for the result,
      // and the run waits until the result exists. Other callers, such as
      // `DurableDeferred.raceAll` reading a race's recorded winner, only read the result.
      deferredResult: (deferred) =>
        Effect.gen(function* () {
          const { state, instance } = yield* runnerOf("DurableDeferred.await")
          const exit = state.deferreds.get(deferred.name)
          if (exit !== undefined) return Option.some(decodeExit(exit))
          if (!instance.awaitedDeferreds.has(deferred.name) || state.interrupted)
            return Option.none()
          const waiter = Deferred.makeUnsafe<string>()
          const waiters = state.waiters.get(deferred.name) ?? new Set()
          waiters.add(waiter)
          state.waiters.set(deferred.name, waiters)
          const payload = yield* Deferred.await(waiter).pipe(
            Effect.ensuring(Effect.sync(() => waiters.delete(waiter))),
          )
          // An interrupt wakes the wait; `DurableDeferred.await` then suspends the run, and the
          // run records the interrupt.
          return payload === InterruptSignal ? Option.none() : Option.some(decodeExit(payload))
        }),

      // An activity body that completes a deferred of its own execution adds the completion to
      // the activity's record, because a replay of the completed activity does not run the body.
      deferredDone: ({ workflowName, executionId, deferredName, exit }) =>
        Effect.gen(function* () {
          const encoded = encodeExit(exit)
          const state = localOf(workflowName, executionId)
          if (state === undefined)
            return yield* remote(
              Effect.flatMap(agentOf(workflowName, executionId), (agent) =>
                agent.deferredDone({ name: deferredName, exit: encoded }),
              ),
            )
          const completions = yield* ActivityCompletions
          if (completions !== undefined) {
            completions.push([deferredName, encoded])
            return
          }
          yield* operations(state).deferredDone(deferredName, encoded).pipe(withServices)
        }),

      // A long clock is an invocation of the agent's own `deferredDone`, scheduled for the
      // wake-up time.
      scheduleClock: (_workflow, { clock }) =>
        Effect.gen(function* () {
          const { state } = yield* runnerOf("DurableClock.sleep")
          if (state.clocks.has(clock.name)) return
          state.clocks.add(clock.name)
          const now = yield* Clock.currentTimeMillis
          const exit = yield* Effect.orDie(
            Schema.encodeEffect(clock.deferred.exitSchema)(Exit.void),
          )
          yield* remote(
            Effect.flatMap(specOf(state.workflow._tag).client.bindSelf(), (self) =>
              self.deferredDone.schedule(now + Duration.toMillis(clock.duration), {
                name: clock.deferred.name,
                exit: encodeExit(exit),
              }),
            ),
          )
        }).pipe(withServices) as never,
    })
  })

/**
 * Provides the `WorkflowEngine` for agents that start, poll, interrupt or resume workflows, or
 * that complete their deferreds with `DurableDeferred.done` and its variants.
 *
 * @since 2.0.0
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

const PersistedQueueErrorTypeId = "~effect/persistence/PersistedQueue/PersistedQueueError"

/**
 * Effect's `PersistedQueueError`, with its tag, fields and type ID. `DurableQueue.process`
 * retries an offer that fails with it. The shared Effect runtime does not export
 * `effect/persistence`, and a bundled copy would duplicate Effect's core modules.
 */
class OfferError extends Schema.TaggedError<OfferError, { readonly brand: unique symbol }>()(
  "PersistedQueueError",
  {
    message: Schema.String,
    cause: Schema.optional(Schema.Defect()),
  },
) {
  readonly [PersistedQueueErrorTypeId] = PersistedQueueErrorTypeId
}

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
                worker.spec.client.upsert({ shard: shardOf(id, worker.concurrency) }),
                (agent) => agent.handle.trigger({ id, item: JSON.stringify(element) }),
              ),
            ).pipe(
              Effect.mapError(
                (cause) => new OfferError({ message: `Cannot offer to ${options.name}`, cause }),
              ),
              Effect.updateContext((context: Context.Context<never>) =>
                Context.merge(services, context),
              ),
            )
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
 * @since 2.0.0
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

/**
 * Runs the workflow body once in the current invocation and records its result. Follows
 * `layerMemory` of Effect's `WorkflowEngine`: the run's scope is a child of the execution scope,
 * an interrupt takes effect when the run would suspend, and a completed execution wakes the
 * executions that wait for it.
 */
const runOnce = (state: Execution) => {
  const done = Deferred.makeUnsafe<string>()
  state.current = { done, fiber: undefined }
  state.result = undefined
  return runBody(state, done).pipe(
    // A run that fails before it records a result still ends, so that later runs can start.
    Effect.onExit((exit) =>
      Effect.suspend(() => {
        if (state.current?.done === done) state.current = undefined
        return Exit.isFailure(exit) ? Deferred.failCause(done, exit.cause) : Effect.void
      }),
    ),
  )
}

const runBody = (state: Execution, done: Deferred.Deferred<string>) =>
  Effect.gen(function* () {
    const services = yield* Effect.context<HostServices>()
    const engine = yield* makeEngine(state)

    // A run that ended without suspending closed the execution scope; a resumed execution then
    // starts a fresh one.
    if (state.scope.state._tag === "Closed") state.scope = Scope.makeUnsafe()
    const executionScope = state.scope
    state.instance?.awaitedDeferreds.clear()
    const instance = WorkflowEngine.WorkflowInstance.initial(state.workflow, state.executionId, {
      scope: reuseOrForkScope(state.instance?.scope, executionScope),
    })
    state.instance = instance

    const payload = yield* decodeWith(codecsOf(state.workflow).payload, state.payload!)
    const fiber = yield* state.body(payload, state.executionId).pipe(
      Effect.onExit((exit) => {
        // A safe interrupt takes effect only when the run would suspend; an unsafe interrupt
        // also takes effect when the run completes.
        if (
          !state.interrupted ||
          (!state.interruptedUnsafe &&
            !instance.suspended &&
            !instance.abandoned &&
            !(
              Context.get(instance.workflow.annotations, Workflow.SuspendOnFailure) &&
              Exit.isFailure(exit)
            ))
        )
          return Effect.void
        instance.interrupted = true
        instance.suspended = false
        return Effect.withFiber((self) => Effect.interruptible(Fiber.interrupt(self)))
      }),
      Workflow.intoResult,
      Effect.provideService(WorkflowEngine.WorkflowInstance, instance),
      Effect.provideService(WorkflowEngine.WorkflowEngine, engine),
      Effect.provideService(QueueFactory, queueFactory(services)),
      Effect.forkChild({ startImmediately: true }),
    )
    state.current!.fiber = fiber
    // The run stays current until it publishes its result, so that a `run` or wake that arrives
    // while the result is encoded does not start the body again.
    const exit = yield* Fiber.await(fiber)

    if (Exit.isFailure(exit) && state.interruptedUnsafe && Cause.hasInterruptsOnly(exit.cause)) {
      // An unsafe interrupt stopped the run. The execution runs again to record the interrupt,
      // and a caller that waits for this run sees it suspended, as `layerMemory` reports a
      // preempted run. An agent method must not end with an interrupt.
      yield* Scope.close(executionScope, Exit.void)
      const encoded = yield* encodeWith(codecsOf(state.workflow).result, new Workflow.Suspended({}))
      state.result = encoded
      yield* Deferred.succeed(done, encoded)
      state.resumeRequested = "explicit"
    } else if (Exit.isFailure(exit)) {
      // The run ended with a defect, without `CaptureDefects`.
      yield* Scope.close(executionScope, Exit.void)
      yield* Deferred.failCause(done, exit.cause)
    } else {
      const encoded = yield* encodeWith(codecsOf(state.workflow).result, exit.value)
      state.result = encoded
      yield* Deferred.succeed(done, encoded)
      if (exit.value._tag === "Complete") yield* Scope.close(executionScope, Exit.void)
    }

    state.current = undefined
    // A parent that called `run` while this run was current is in `parents` now, and a later
    // caller reads the result.
    if (state.result !== undefined && resultInfo(state.result)._tag === "Complete") {
      yield* Deferred.succeed(state.done, undefined)
      yield* Effect.forEach(state.completionPromises, completePromise, { discard: true })
      state.completionPromises.clear()
      yield* Effect.forEach(
        state.parents.values(),
        (parent) => triggerResume(parent.workflow, parent.executionId, "automatic"),
        { discard: true },
      )
    }
    const requested = state.resumeRequested
    state.resumeRequested = undefined
    if (
      requested !== undefined &&
      (state.result === undefined || !isUnwakeable(state.result, requested))
    )
      yield* scheduleOwnResume(state, requested)
    return yield* Deferred.await(done)
  })

/**
 * Registers the agent type of a workflow in this component, with the workflow body as the
 * handler. It replaces `workflow.toLayer(handler)`: Golem needs every agent type when the
 * component is built.
 *
 * After `implement`, building `workflow.toLayer(...)` with {@link layer} succeeds and does
 * nothing, so layers written for Effect's other engines still build. The handler given to
 * `implement` runs, and the handler given to `toLayer` does not. For a workflow that `implement`
 * did not register, `toLayer` dies with an error.
 *
 * The handler runs with the `WorkflowEngine` and `WorkflowInstance` provided, and may use the
 * Golem host services that agent methods use.
 *
 * @since 2.0.0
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
  implemented.add(workflow._tag)
  specOf(workflow._tag).implement({
    init: ({ executionId }) =>
      Effect.succeed<Execution>({
        workflow: workflow as unknown as AnyWorkflow,
        executionId,
        body: execute as unknown as Execution["body"],
        payload: undefined,
        parents: new Map(),
        activities: new Map(),
        clocks: new Set(),
        deferreds: new Map(),
        waiters: new Map(),
        scope: Scope.makeUnsafe(),
        instance: undefined,
        started: false,
        interrupted: false,
        interruptedUnsafe: false,
        result: undefined,
        current: undefined,
        resumeRequested: undefined,
        done: Deferred.makeUnsafe(),
        completionPromises: new Set(),
      }),
    methods: (state) => {
      const ops = operations(state)
      return {
        run: ({ payload, parent }) =>
          Effect.suspend(() => {
            state.started = true
            state.payload ??= payload
            if (parent !== null)
              state.parents.set(executionKey(parent.workflow, parent.executionId), parent)
            // A caller of a running execution gets `Suspended` at once and waits with
            // `awaitComplete`, so that it does not hold one of the agent's running invocations.
            if (state.current !== undefined)
              return encodeWith(codecsOf(state.workflow).result, new Workflow.Suspended({}))
            if (state.result !== undefined) return Effect.succeed(state.result)
            return runOnce(state)
          }),
        resume: ({ mode }) =>
          Effect.suspend(() => {
            if (state.current !== undefined) return wake(state, mode)
            if (state.result === undefined || isUnwakeable(state.result, mode)) return Effect.void
            return Effect.asVoid(runOnce(state))
          }),
        deferredDone: ({ name, exit }) => ops.deferredDone(name, exit),
        interrupt: ({ unsafe }) => ops.interrupt(unsafe),
        poll: () => ops.poll,
        awaitComplete: ({ promise }) => ops.completeOnDone(promise),
      }
    },
  })
}
