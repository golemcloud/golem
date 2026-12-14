import { Config, Context, Effect, Layer, Option, Queue, Ref, Schema } from "effect"
import type { Row } from "../domain/Dashboard.ts"
import type { PrSource } from "../domain/Inputs.ts"
import { GitHub } from "../sources/GitHub.ts"
import { Store } from "../store/Store.ts"
import { Wakeups } from "../sync/Wakeups.ts"
import { AmpJob } from "./AmpJob.ts"
import {
  candidates,
  type JobSpec,
  parseOutput,
  selectJobs,
  summaryPrompt,
  threadsPrompt,
  ticketsPrompt
} from "./Jobs.ts"

// Runs the inference jobs that add notes to PRs, one at a time, through `amp -x`. A job runs once
// per key: its finished or failed result is stored, and a later plan skips it. Without the
// AMP_JOB_API_KEY secret the enricher does nothing.

class JobFailed
  extends Schema.TaggedError<JobFailed, { readonly brand: unique symbol }>()("JobFailed", {
    reason: Schema.String
  })
{}

const failed = (cause: { readonly message: string }) => new JobFailed({ reason: cause.message })

// What a job sends to the model, or an answer that needs no model, such as no candidate tickets.
type JobInput =
  | { readonly prompt: string; readonly allowed: ReadonlySet<string> }
  | { readonly answer: string }

export class Enricher extends Context.Service<Enricher, {
  // Queues the jobs that the rows need and that have no result yet, in the order of the rows.
  plan(rows: ReadonlyArray<Row>): Effect.Effect<void>
}>()("pr-dashboard/enrich/Enricher") {
  static readonly layer = Layer.unwrap(
    Effect.gen(function*() {
      const key = yield* Config.option(Config.Redacted("AMP_JOB_API_KEY"))
      if (Option.isNone(key)) {
        return Layer.succeed(Enricher, Enricher.of({ plan: () => Effect.void }))
      }
      return live.pipe(Layer.provide(AmpJob.layer))
    })
  )
}

// The prompt of a job, read from the stored PR and GitHub.
const jobInput =
  (github: GitHub["Service"], store: Store["Service"]) =>
  (job: JobSpec, row: Row, source: PrSource) =>
    Effect.gen(function*(): Effect.fn.Return<JobInput, JobFailed> {
      const [repo] = job.prKey.split("#")
      if (job.kind === "summary") {
        const diff = yield* github.diff(repo ?? "", row.num).pipe(
          Effect.orElseSucceed(() => "(GitHub did not return the diff; it may be too large.)")
        )
        return { prompt: summaryPrompt({ row, source, diff }), allowed: new Set() }
      }
      if (job.kind === "threads") {
        const threads = yield* github.openThreads(repo ?? "", row.num).pipe(
          Effect.mapError(failed)
        )
        if (threads.length === 0) return yield* new JobFailed({ reason: "no open threads" })
        return { prompt: threadsPrompt(row, threads), allowed: new Set() }
      }
      const issues = candidates((yield* store.linear.pipe(Effect.mapError(failed))) ?? {}, source)
      if (issues.length === 0) return { answer: JSON.stringify({ tickets: [] }) }
      return { prompt: ticketsPrompt(source, issues), allowed: new Set(issues.map((i) => i.id)) }
    })

// Asks the model, and once more when the run fails or the answer does not match the schema.
const askModel = (amp: AmpJob["Service"]) => (job: JobSpec, input: JobInput) => {
  if ("answer" in input) return Effect.succeed({ threadId: null, answer: input.answer })
  return amp.run(input.prompt).pipe(
    Effect.mapError(failed),
    Effect.flatMap((r) =>
      Option.match(parseOutput(job.kind, r.output, input.allowed), {
        onNone: () => Effect.fail(new JobFailed({ reason: `answer did not match: ${r.output}` })),
        onSome: (answer) => Effect.succeed({ threadId: r.threadId as string | null, answer })
      })
    ),
    Effect.retry({ times: 1 })
  )
}

// Whether today's jobs reached the cap. The first time each day, it says so; every time, it drops
// the queue, so the next day's passes plan the jobs again.
const dailyCap = (
  store: Store["Service"],
  cap: number,
  queue: Queue.Queue<JobSpec>,
  queued: Ref.Ref<ReadonlySet<string>>
) =>
  Effect.map(Ref.make<string | null>(null), (cappedDay) =>
    Effect.gen(function*() {
      const day = new Date().toISOString().slice(0, 10)
      if ((yield* store.jobsStartedSince(`${day}T00:00:00.000Z`)) < cap) return false
      if ((yield* Ref.getAndSet(cappedDay, day)) !== day) {
        yield* Effect.logWarning("daily inference cap reached; jobs wait for tomorrow", { cap })
      }
      yield* Queue.clear(queue)
      yield* Ref.set(queued, new Set())
      return true
    }))

const live = Layer.effect(
  Enricher,
  Effect.gen(function*() {
    const store = yield* Store
    const github = yield* GitHub
    const amp = yield* AmpJob
    const wakeups = yield* Wakeups
    const cap = yield* Config.Int("AMP_JOB_DAILY_CAP").pipe(Config.withDefault(200))
    const queue = yield* Queue.unbounded<JobSpec>()
    const queued = yield* Ref.make<ReadonlySet<string>>(new Set())
    const capReached = yield* dailyCap(store, cap, queue, queued)

    const inputOf = jobInput(github, store)
    const ask = askModel(amp)

    // The job's row and source, while the PR is open and still needs exactly this job.
    const current = (job: JobSpec) =>
      Effect.gen(function*() {
        const rows = (yield* store.dashboard)?.rows ?? []
        const row = rows.find((r) => r.n === job.prKey)
        const source = (yield* store.prs).find((p) => p.key === job.prKey)?.source
        if (row === undefined || source === undefined) return null
        const still = selectJobs([row], new Map([[row.n, source]]), new Set())
        return still.some((j) => j.key === job.key) ? { row, source } : null
      })

    const runOne = (job: JobSpec) =>
      Effect.gen(function*() {
        const found = yield* current(job)
        if (found === null) return
        if (yield* capReached) return
        const startedAt = new Date().toISOString()
        const outcome = yield* inputOf(job, found.row, found.source).pipe(
          Effect.flatMap((input) => ask(job, input)),
          Effect.result
        )
        const done = outcome._tag === "Success"
        yield* store.putJob({
          key: job.key,
          prKey: job.prKey,
          kind: job.kind,
          status: done ? "done" : "failed",
          result: done ? outcome.success.answer : outcome.failure.reason,
          threadId: done ? outcome.success.threadId : null,
          startedAt,
          finishedAt: new Date().toISOString()
        })
        if (!done) {
          return yield* Effect.logError("inference job failed", {
            pr: job.prKey,
            kind: job.kind,
            reason: outcome.failure.reason
          })
        }
        yield* Effect.logInfo("inference job done", { pr: job.prKey, kind: job.kind })
        yield* wakeups.wakeGitHub([])
      }).pipe(
        Effect.catch((e) =>
          Effect.logError("inference job broke", { job: job.key, reason: e.reason })
        ),
        Effect.ensuring(
          Ref.update(queued, (keys) => new Set([...keys].filter((k) => k !== job.key)))
        )
      )

    yield* Queue.take(queue).pipe(Effect.flatMap(runOne), Effect.forever, Effect.forkScoped)

    const plan = (rows: ReadonlyArray<Row>) =>
      Effect.gen(function*() {
        if (yield* capReached) return
        const known = yield* store.jobKeys
        const sources = new Map((yield* store.prs).map((p) => [p.key, p.source]))
        const inQueue = yield* Ref.get(queued)
        const jobs = selectJobs(rows, sources, known).filter((j) => !inQueue.has(j.key))
        if (jobs.length === 0) return
        yield* Ref.update(queued, (keys) => new Set([...keys, ...jobs.map((j) => j.key)]))
        yield* Queue.offerAll(queue, jobs)
        yield* Effect.logInfo("queued inference jobs", { count: jobs.length })
      }).pipe(Effect.catch((e) => Effect.logError("planning jobs failed", { reason: e.reason })))

    return Enricher.of({ plan })
  })
)
