import { Config, Context, Effect, Layer, Schema } from "effect"
import { FetchHttpClient, HttpClient } from "effect/http"
import { runInNewContext } from "node:vm"

export class PlanningDataError extends Schema.TaggedError<PlanningDataError, { readonly brand: unique symbol }>()("PlanningDataError", {
  reason: Schema.String
}) {}

const Estimate = Schema.Struct({
  units: Schema.Finite,
  phases: Schema.Record(Schema.String, Schema.Finite),
  source: Schema.optional(Schema.String)
})

const Progress = Schema.Struct({
  checkedAt: Schema.String,
  projects: Schema.Array(Schema.Tuple([Schema.String, Schema.Int, Schema.String, Schema.Record(Schema.String, Schema.Array(Schema.Int))])),
  issues: Schema.Array(Schema.Tuple([Schema.String, Schema.String, Schema.Int, Schema.String, Schema.String]))
})

export const PlanningData = Schema.Struct({
  checkedAt: Schema.String,
  estimates: Schema.Record(Schema.String, Estimate),
  projects: Schema.Array(Schema.Tuple([Schema.String, Schema.Int, Schema.String, Schema.Record(Schema.String, Schema.Array(Schema.Int))])),
  issues: Schema.Array(Schema.Tuple([Schema.String, Schema.String, Schema.Int, Schema.String, Schema.String]))
})
export type PlanningData = typeof PlanningData.Type

const decodeEstimates = Schema.decodeUnknownEffect(Schema.Record(Schema.String, Estimate))
const decodeProgress = Schema.decodeUnknownEffect(Progress)

// The planning site publishes its data as scripts that assign plain objects to `window`. They are
// evaluated in an empty context, which has no access to this process, and the result is decoded
// with a Schema.
const evaluate = (source: string, name: string) =>
  Effect.try({
    try: () => {
      const context: { window: Record<string, unknown> } = { window: {} }
      runInNewContext(source, context, { timeout: 1000 })
      return context.window[name]
    },
    catch: (cause) => new PlanningDataError({ reason: `${name} did not evaluate: ${String(cause)}` })
  })

export class Planning extends Context.Service<Planning, {
  readonly load: Effect.Effect<PlanningData, PlanningDataError>
}>()("pr-dashboard/spike/Planning") {
  static readonly layer = Layer.effect(
    Planning,
    Effect.gen(function*() {
      const baseUrl = yield* Config.String("PLANNING_URL").pipe(Config.withDefault("https://golem-2-planning--vigoo.onamp.dev"))
      const client = HttpClient.filterStatusOk(yield* HttpClient.HttpClient)
      const fetchText = (file: string) =>
        client.get(`${baseUrl}/${file}`).pipe(Effect.flatMap((response) => response.text))

      const load = Effect.gen(function*() {
        const estimates = yield* fetchText("golem-2-estimates.js").pipe(
          Effect.flatMap((source) => evaluate(source, "golemEstimates")),
          Effect.flatMap(decodeEstimates)
        )
        const progress = yield* fetchText("golem-2-progress.js").pipe(
          Effect.flatMap((source) => evaluate(source, "golemProgress")),
          Effect.flatMap(decodeProgress)
        )
        return { checkedAt: progress.checkedAt, estimates, projects: progress.projects, issues: progress.issues }
      }).pipe(
        Effect.mapError((cause) => cause._tag === "PlanningDataError" ? cause : new PlanningDataError({ reason: cause.message }))
      )

      return Planning.of({ load })
    })
  ).pipe(Layer.provide(FetchHttpClient.layer))
}
