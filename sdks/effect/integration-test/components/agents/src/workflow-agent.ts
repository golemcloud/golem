/**
 * Effect workflow on Golem durable agents.
 *
 * - `Order` is an `effect/workflow` workflow. `GolemWorkflow.implement` registers its runner
 *   (`OrderWorkflow`) and control (`OrderWorkflowControl`) agent types.
 * - `Ledger` records every activity and compensation, so the harness can check that a
 *   crash and replay do not run a completed activity again.
 * - `OrderDriver` starts, approves, polls and interrupts orders through `GolemWorkflow.layer`.
 */
import { Effect, Exit, Option, Schema } from "effect"
import { Activity, DurableClock, DurableDeferred, Workflow } from "effect/workflow"
import { defineAgent, GolemWorkflow, method } from "@golemcloud/effect-golem"

export const Ledger = defineAgent({
  name: "Ledger",
  description: "Records the side effects of an Order workflow",
  mode: "durable",
  id: { orderId: Schema.String },
  methods: {
    record: method({ input: { entry: Schema.String }, success: Schema.Void }),
    entries: method({ input: {}, success: Schema.Array(Schema.String) }),
  },
}).implement({
  init: () => Effect.succeed<Array<string>>([]),
  methods: (entries) => ({
    record: ({ entry }) =>
      Effect.sync(() => {
        entries.push(entry)
      }),
    entries: () => Effect.succeed([...entries]),
  }),
})

class OrderRejected extends Schema.TaggedError<OrderRejected>()("OrderRejected", {
  orderId: Schema.String,
}) {}

const Order = Workflow.make("Order", {
  payload: { orderId: Schema.String, cooldownSeconds: Schema.Number },
  success: Schema.String,
  error: OrderRejected,
  idempotencyKey: ({ orderId }) => orderId,
})

const Approval = DurableDeferred.make("Approval", { success: Schema.Boolean })

const record = (orderId: string, entry: string) =>
  Effect.scoped(
    Effect.flatMap(Ledger.client.get({ orderId }), (ledger) => ledger.record({ entry })),
  ).pipe(Effect.orDie)

GolemWorkflow.implement(Order, ({ orderId, cooldownSeconds }) =>
  Effect.gen(function* () {
    const reservation = yield* Activity.make({
      name: "reserve",
      success: Schema.String,
      execute: Effect.as(record(orderId, "reserve"), `res-${orderId}`),
    }).pipe(Order.withCompensation(() => record(orderId, "release")))

    const approved = yield* DurableDeferred.await(Approval)
    if (!approved) return yield* new OrderRejected({ orderId })

    yield* DurableClock.sleep({ name: "cooldown", duration: `${cooldownSeconds} seconds` })

    yield* Activity.make({ name: "charge", execute: record(orderId, `charge:${reservation}`) })
    return `done:${orderId}`
  }),
)

const describe = (result: Workflow.Result<string, OrderRejected>): string =>
  result._tag === "Suspended"
    ? "suspended"
    : Exit.match(result.exit, {
        onSuccess: (value) => `success:${value}`,
        onFailure: (cause) => {
          const failure = cause.reasons.find((reason) => reason._tag === "Fail")
          if (failure) return `failure:${(failure.error as OrderRejected)._tag}`
          return cause.reasons.some((reason) => reason._tag === "Interrupt")
            ? "interrupted"
            : "defect"
        },
      })

defineAgent({
  name: "OrderDriver",
  description: "Starts and controls Order workflows",
  mode: "durable",
  id: { name: Schema.String },
  methods: {
    start: method({
      input: { orderId: Schema.String, cooldownSeconds: Schema.Number },
      success: Schema.String,
    }),
    execute: method({
      input: { orderId: Schema.String, cooldownSeconds: Schema.Number },
      success: Schema.String,
    }),
    approve: method({
      input: { orderId: Schema.String, cooldownSeconds: Schema.Number, approved: Schema.Boolean },
      success: Schema.Void,
    }),
    poll: method({ input: { orderId: Schema.String }, success: Schema.String }),
    interrupt: method({ input: { orderId: Schema.String }, success: Schema.Void }),
    ledger: method({ input: { orderId: Schema.String }, success: Schema.Array(Schema.String) }),
  },
}).implement({
  init: () => Effect.void,
  methods: () => ({
    start: (payload) =>
      Order.execute(payload, { discard: true }).pipe(Effect.provide(GolemWorkflow.layer)),
    execute: (payload) =>
      Order.execute(payload).pipe(
        Effect.match({
          onSuccess: (value) => `success:${value}`,
          onFailure: (error) => `failure:${error._tag}`,
        }),
        Effect.provide(GolemWorkflow.layer),
      ),
    approve: ({ orderId, cooldownSeconds, approved }) =>
      Effect.gen(function* () {
        const token = yield* DurableDeferred.tokenFromPayload(Approval, {
          workflow: Order,
          payload: { orderId, cooldownSeconds },
        })
        yield* DurableDeferred.succeed(Approval, { token, value: approved })
      }).pipe(Effect.provide(GolemWorkflow.layer)),
    poll: ({ orderId }) =>
      Effect.gen(function* () {
        const executionId = yield* Order.executionId({ orderId, cooldownSeconds: 0 })
        const result = yield* Order.poll(executionId)
        return Option.match(result, { onNone: () => "pending", onSome: describe })
      }).pipe(Effect.provide(GolemWorkflow.layer)),
    interrupt: ({ orderId }) =>
      Effect.gen(function* () {
        const executionId = yield* Order.executionId({ orderId, cooldownSeconds: 0 })
        yield* Order.interrupt(executionId)
      }).pipe(Effect.provide(GolemWorkflow.layer)),
    ledger: ({ orderId }) =>
      Effect.scoped(Effect.flatMap(Ledger.client.get({ orderId }), (l) => l.entries({}))).pipe(
        Effect.orDie,
      ),
  }),
})
