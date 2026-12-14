import { Config, Context, Effect, Layer, Schema } from "effect"
import { FetchHttpClient, HttpClient } from "effect/http"
import { runInNewContext } from "node:vm"
import { Schedule } from "../domain/Inputs.ts"

export class PlanningError
  extends Schema.TaggedError<PlanningError, { readonly brand: unique symbol }>()("PlanningError", {
    reason: Schema.String
  })
{}

const Counts = Schema.Array(Schema.Int)
const Estimates = Schema.Record(
  Schema.String,
  Schema.Struct({
    phases: Schema.optional(Schema.Record(Schema.String, Schema.Finite)),
    source: Schema.optional(Schema.String)
  })
)
const Progress = Schema.Struct({
  checkedAt: Schema.String,
  // [spec ref, Linear project number, project slug, counts per phase]
  projects: Schema.Array(
    Schema.Tuple([Schema.String, Schema.Int, Schema.String, Schema.Record(Schema.String, Counts)])
  ),
  // A related project outside the timeline: [name, number, slug, counts]
  extra: Schema.optional(Schema.Tuple([Schema.String, Schema.Int, Schema.String, Counts])),
  // [spec ref, phase, issue number, title, status]
  issues: Schema.Array(
    Schema.Tuple([Schema.String, Schema.String, Schema.Int, Schema.String, Schema.String])
  )
})
// One work bar of the schedule page: [phase id, spec ref, title, start, end, track, label]
const Groups = Schema.Array(Schema.Struct({
  owner: Schema.String,
  work: Schema.Array(Schema.Array(Schema.Unknown))
}))
const Edges = Schema.Array(Schema.Array(Schema.Unknown))

const decode = <A>(schema: Schema.Codec<A, unknown>, value: unknown, what: string) =>
  Schema.decodeUnknownEffect(schema)(value).pipe(
    Effect.mapError((e) => new PlanningError({ reason: `${what}: ${e.message}` }))
  )

// The planning site publishes its data as scripts that assign plain objects to `window`, and the
// schedule page keeps its bars and edges in inline `const groups=[...]` and `const edges=[...]`.
// Both are evaluated in an empty context, which has no access to this process, then decoded.
const evaluate = (source: string, what: string) =>
  Effect.try({
    try: () => {
      const context: { window: Record<string, unknown> } = { window: {} }
      runInNewContext(source, context, { timeout: 1000 })
      return context.window
    },
    catch: (cause) => new PlanningError({ reason: `${what} did not evaluate: ${String(cause)}` })
  })

const inlineArray = (page: string, name: string) =>
  Effect.gen(function*() {
    const start = page.indexOf(`const ${name}=[`)
    if (start < 0) return yield* new PlanningError({ reason: `the schedule page has no ${name}` })
    const from = page.indexOf("[", start)
    let depth = 0
    let i = from
    for (; i < page.length; i++) {
      if (page[i] === "[") depth++
      else if (page[i] === "]" && --depth === 0) break
    }
    return yield* evaluate(`window.value = ${page.slice(from, i + 1)}`, name).pipe(
      Effect.map((w) => w.value)
    )
  })

export const toSchedule = (
  input: { readonly page: string; readonly progressJs: string; readonly estimatesJs: string }
) =>
  Effect.gen(function*() {
    const groups = yield* inlineArray(input.page, "groups").pipe(
      Effect.flatMap((v) => decode(Groups, v, "groups"))
    )
    const edges = yield* inlineArray(input.page, "edges").pipe(
      Effect.flatMap((v) => decode(Edges, v, "edges"))
    )
    const progress = yield* evaluate(input.progressJs, "progress").pipe(
      Effect.flatMap((w) => decode(Progress, w.golemProgress, "progress"))
    )
    const estimates = yield* evaluate(input.estimatesJs, "estimates").pipe(
      Effect.flatMap((w) => decode(Estimates, w.golemEstimates, "estimates"))
    )

    const phases: Record<string, Schedule["phases"][string]> = {}
    for (const g of groups) {
      for (const bar of g.work) {
        const [id, ref, title, start, , , label] = bar as [
          string,
          string,
          string,
          number,
          number,
          unknown,
          string | undefined
        ]
        // A bar's start floor is start/2 effort units and its width is the phase's estimated units.
        const units =
          Object.values(estimates).map((e) => e.phases?.[id]).find((u) => u !== undefined) ?? null
        phases[id] = { owner: g.owner, ref, title, label: label || null, from: start / 2, units }
      }
    }
    const projects: Record<string, Schedule["projects"][string]> = {}
    const sum = (counts: Record<string, ReadonlyArray<number>>) => {
      let total = 0, done = 0, closed = 0
      for (const c of Object.values(counts)) {
        total += c[0] ?? 0
        done += c[1] ?? 0
        closed += (c[6] ?? 0) + (c[7] ?? 0)
      }
      return { total, done, open: total - done - closed }
    }
    for (const [ref, num, slug, ph] of progress.projects) {
      projects[String(num)] = {
        ref,
        slug,
        phases: Object.keys(ph),
        ...sum(ph),
        plan: estimates[ref]?.source ?? null
      }
    }
    if (progress.extra !== undefined) {
      const [, num, slug, counts] = progress.extra
      projects[String(num)] = { ref: null, slug, phases: [], ...sum({ all: counts }), plan: null }
    }
    const issuePhase: Record<string, string> = {}
    for (const [, phase, n] of progress.issues) issuePhase[`GOL-${n}`] = phase
    const schedule: Schedule = {
      checkedAt: progress.checkedAt,
      phases,
      edges: edges.map(([from, to, label, , kind]) => ({
        from: String(from),
        to: String(to),
        label: String(label),
        hard: kind !== "integration"
      })),
      projects,
      issuePhase
    }
    return yield* decode(Schedule, schedule, "schedule")
  })

export class Planning extends Context.Service<Planning, {
  readonly load: Effect.Effect<Schedule, PlanningError>
}>()("pr-dashboard/sources/Planning") {
  static readonly layer = Layer.effect(
    Planning,
    Effect.gen(function*() {
      const baseUrl = yield* Config.String("PLANNING_URL").pipe(
        Config.withDefault("https://golem-2-planning--vigoo.onamp.dev")
      )
      const client = HttpClient.filterStatusOk(yield* HttpClient.HttpClient)
      const text = (file: string) =>
        client.get(`${baseUrl}/${file}`).pipe(
          Effect.flatMap((response) => response.text),
          Effect.mapError((cause) => new PlanningError({ reason: `${file}: ${cause.message}` }))
        )
      const load = Effect.gen(function*() {
        const page = yield* text("golem-2-work-schedule.html")
        const progressJs = yield* text("golem-2-progress.js")
        const estimatesJs = yield* text("golem-2-estimates.js")
        return yield* toSchedule({ page, progressJs, estimatesJs })
      })
      return Planning.of({ load })
    })
  ).pipe(Layer.provide(FetchHttpClient.layer))
}
