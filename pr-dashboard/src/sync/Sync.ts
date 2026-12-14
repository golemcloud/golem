import { Config, Context, Effect, Layer, Queue, Ref, Schema } from "effect"
import { createHash } from "node:crypto"
import { compute } from "../compute/Compute.ts"
import type { AppConfig } from "../domain/Config.ts"
import type { Dashboard } from "../domain/Dashboard.ts"
import { Enricher } from "../enrich/Enricher.ts"
import { Notifier } from "../notify/Slack.ts"
import { GitHub, type OpenPr } from "../sources/GitHub.ts"
import { Linear } from "../sources/Linear.ts"
import { Planning } from "../sources/Planning.ts"
import { Store, type StoredPr } from "../store/Store.ts"
import { Wakeups } from "./Wakeups.ts"

export class SyncError
  extends Schema.TaggedError<SyncError, { readonly brand: unique symbol }>()("SyncError", {
    reason: Schema.String
  })
{}

export class AppConfigRef
  extends Context.Service<AppConfigRef, AppConfig>()("pr-dashboard/sync/AppConfigRef")
{}

// Stable JSON: object keys sorted, so equal inputs always hash the same.
const stable = (value: unknown): string => {
  if (Array.isArray(value)) return `[${value.map(stable).join(",")}]`
  if (value === null || typeof value !== "object") return JSON.stringify(value)
  const entries = Object.keys(value).sort().map((k) =>
    `${JSON.stringify(k)}:${stable((value as Record<string, unknown>)[k])}`
  )
  return `{${entries.join(",")}}`
}

// When each source was last read, for the page header.
const sourcesOf = (synced: Record<string, string>) => ({
  github: synced.github ?? null,
  linear: synced.linear ?? null,
  planning: synced.planning ?? null
})

// The first 16 hex digits of the SHA-256 of the stable JSON of every compute input.
const hashInputs = (inputs: unknown) =>
  createHash("sha256").update(stable(inputs)).digest("hex").slice(0, 16)

const LINEAR_EVERY_MS = 60 * 60 * 1000
const PLANNING_EVERY_MS = 6 * 60 * 60 * 1000

const fetchPr = (github: GitHub["Service"], repo: string, key: string, pr: OpenPr) =>
  Effect.gen(function*() {
    const details = yield* github.details(repo, pr.number)
    const files = yield* github.files(repo, pr.number)
    return {
      key,
      updatedAt: pr.updatedAt,
      headOid: pr.headRefOid,
      source: { repo, details, files }
    } satisfies StoredPr
  })

// Refetches the open PRs that changed or that a webhook marked stale, and drops closed ones.
const syncOpenPrs = (
  config: AppConfig,
  github: GitHub["Service"],
  store: Store["Service"],
  wakeups: Wakeups["Service"],
  now: () => string
) =>
  Effect.gen(function*() {
    const stale = yield* Ref.getAndSet(wakeups.stalePrs, new Set<string>())
    const stored = new Map((yield* store.prs).map((p) => [p.key, p]))
    const open = new Set<string>()
    for (const repo of config.repositories) {
      for (const pr of yield* github.listOpen(repo.name)) {
        const key = `${repo.name}#${pr.number}`
        open.add(key)
        const old = stored.get(key)
        // GitHub bumps updatedAt on pushes, reviews, comments and edits; the head covers the rest.
        if (
          old !== undefined && old.updatedAt === pr.updatedAt &&
          old.headOid === pr.headRefOid && !stale.has(key)
        ) continue
        yield* store.putPr(yield* fetchPr(github, repo.name, key, pr), now())
      }
    }
    yield* store.deletePrs([...stored.keys()].filter((k) => !open.has(k)))
    yield* store.markSynced("github", now())
  })

export class Sync extends Context.Service<Sync, {
  // One pass: refetch changed PRs, refresh Linear and the schedule when they are due, recompute.
  readonly run: Effect.Effect<Dashboard, SyncError>
}>()("pr-dashboard/sync/Sync") {
  static readonly layer = Layer.effect(
    Sync,
    Effect.gen(function*() {
      const config = yield* AppConfigRef
      const github = yield* GitHub
      const linear = yield* Linear
      const planning = yield* Planning
      const store = yield* Store
      const wakeups = yield* Wakeups
      const notifier = yield* Notifier
      const enricher = yield* Enricher
      const toError = (cause: { readonly reason: string; readonly _tag: string }) =>
        new SyncError({ reason: `${cause._tag}: ${cause.reason}` })
      const now = () => new Date().toISOString()
      const due = (last: string | undefined, everyMs: number) =>
        last === undefined || Date.now() - Date.parse(last) >= everyMs

      const syncGitHub = syncOpenPrs(config, github, store, wakeups, now)

      // Rereads Linear and the schedule when they are due, missing, or a webhook asked for it.
      const refreshSources = Effect.gen(function*() {
        const synced = yield* store.synced
        const linearAsked = yield* Ref.getAndSet(wakeups.linearDue, false)
        if (linearAsked || due(synced.linear, LINEAR_EVERY_MS) || (yield* store.linear) === null) {
          yield* store.putLinear(yield* linear.issues(config.linearTeam), now())
          yield* store.markSynced("linear", now())
        }
        if (due(synced.planning, PLANNING_EVERY_MS) || (yield* store.schedule) === null) {
          yield* store.putSchedule(yield* planning.load, now())
          yield* store.markSynced("planning", now())
        }
      })

      const run = Effect.gen(function*() {
        yield* syncGitHub
        yield* refreshSources
        const stored = yield* store.prs
        const prs = stored.map((p) => p.source)
        const issues = (yield* store.linear) ?? {}
        const schedule = yield* store.schedule
        if (schedule === null) return yield* new SyncError({ reason: "no schedule stored" })
        const links = yield* store.links
        const notes = yield* store.notes
        const inputHash = hashInputs({ config, prs, issues, schedule, links, notes })
        const previous = yield* store.dashboard
        const sources = sourcesOf(yield* store.synced)
        // Equal inputs give the same dashboard, so only the source times change.
        if (previous !== null && previous.inputHash === inputHash) {
          const kept = { ...previous, sources }
          yield* store.putDashboard(kept)
          yield* enricher.plan(kept.rows)
          return kept
        }
        const dashboard = compute({
          config,
          prs,
          linear: issues,
          schedule,
          links,
          notes,
          computedAt: now(),
          inputHash,
          sources
        })
        yield* store.putDashboard(dashboard)
        yield* Effect.logInfo("computed dashboard", { rows: dashboard.rows.length, inputHash })
        yield* notifier.notify(previous, dashboard, new Map(stored.map((p) => [p.key, p.headOid])))
        yield* enricher.plan(dashboard.rows)
        return dashboard
      }).pipe(Effect.mapError(toError), Effect.withSpan("Sync.run"))

      return Sync.of({ run })
    })
  )

  // Runs a pass at start-up, then after each wake-up and at least every POLL_MINUTES. Wake-ups
  // that arrive during a pass, or within a few seconds of each other, cause one more pass.
  static readonly loop = Layer.effectDiscard(
    Effect.gen(function*() {
      const sync = yield* Sync
      const wakeups = yield* Wakeups
      const minutes = yield* Config.Int("POLL_MINUTES").pipe(Config.withDefault(5))
      const pass = sync.run.pipe(
        Effect.tapError((error) => Effect.logError("sync failed", { reason: error.reason })),
        Effect.ignore
      )
      const nextWakeup = Queue.take(wakeups.queue).pipe(
        Effect.andThen(Effect.sleep("3 seconds")),
        Effect.andThen(Queue.clear(wakeups.queue))
      )
      yield* pass.pipe(
        Effect.andThen(
          Effect.timeoutOrElse(nextWakeup, {
            duration: `${minutes} minutes`,
            orElse: () => Effect.void
          })
        ),
        Effect.forever,
        Effect.forkScoped
      )
    })
  )
}
