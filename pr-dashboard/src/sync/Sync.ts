import { Cause, Config, Context, Effect, Layer, Queue, Ref, Schema } from "effect"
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
import { AppConfigRef, LiveConfig } from "./LiveConfig.ts"
import { Wakeups } from "./Wakeups.ts"

export class SyncError
  extends Schema.TaggedError<SyncError, { readonly brand: unique symbol }>()("SyncError", {
    reason: Schema.String
  })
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
const PLANNING_EVERY_MS = 60 * 60 * 1000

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

// GitHub bumps updatedAt on pushes, reviews, comments and edits, and the head covers force-pushes.
// CI results and the merge state change without either, so they are compared too. A merge state
// of UNKNOWN means GitHub has not computed it yet; the next list shows the computed one.
const current = (old: StoredPr | undefined, pr: OpenPr) => {
  if (old === undefined) return false
  const details = old.source.details
  const ci = (rollup: { readonly state: string } | null | undefined) => rollup?.state ?? null
  return old.updatedAt === pr.updatedAt && old.headOid === pr.headRefOid &&
    details.mergeStateStatus === pr.mergeStateStatus &&
    ci(details.commits.nodes.at(-1)?.commit.statusCheckRollup) ===
      ci(pr.commits.nodes.at(-1)?.commit.statusCheckRollup)
}

// Refetches the open PRs that changed or that a webhook marked stale, and drops closed ones. The
// pass takes the marks at its start, so a webhook that arrives meanwhile marks the PR for the next
// pass. A PR whose fetch fails keeps its mark and its stored copy, and the other PRs go on; if the
// pass stops, the marks it did not reach go back.
const syncOpenPrs = (
  config: AppConfig,
  github: GitHub["Service"],
  store: Store["Service"],
  wakeups: Wakeups["Service"],
  now: () => string
) => {
  const remark = (keys: Iterable<string>) =>
    Ref.update(wakeups.stalePrs, (marked) => new Set([...marked, ...keys]))
  return Effect.gen(function*() {
    const stale = yield* Ref.getAndSet(wakeups.stalePrs, new Set<string>())
    const unreached = new Set(stale)
    const stored = new Map((yield* store.prs).map((p) => [p.key, p]))
    const open = new Set<string>()
    const refetch = (repo: string, key: string, pr: OpenPr) =>
      fetchPr(github, repo, key, pr).pipe(
        Effect.flatMap((fetched) => store.putPr(fetched, now())),
        Effect.catch((error) =>
          Effect.andThen(
            remark([key]),
            Effect.logWarning("PR fetch failed, keeping the stored copy", {
              pr: key,
              reason: error.reason
            })
          )
        ),
        Effect.ensuring(Effect.sync(() => unreached.delete(key)))
      )
    // A repository that can't be listed, such as one the GitHub App can't read, keeps its stored
    // PRs and doesn't stop the others.
    const listed = (repo: string) =>
      github.listOpen(repo).pipe(
        Effect.catch((error) => {
          for (const k of stored.keys()) if (k.startsWith(`${repo}#`)) open.add(k)
          return Effect.as(
            Effect.logWarning("listing open PRs failed, keeping the stored ones", {
              repo,
              reason: error.reason
            }),
            []
          )
        })
      )
    yield* Effect.gen(function*() {
      for (const repo of config.repositories) {
        for (const pr of yield* listed(repo.name)) {
          const key = `${repo.name}#${pr.number}`
          open.add(key)
          if (current(stored.get(key), pr) && !stale.has(key)) continue
          yield* refetch(repo.name, key, pr)
        }
      }
    }).pipe(Effect.onError(() => remark(unreached)))
    yield* store.deletePrs([...stored.keys()].filter((k) => !open.has(k)))
    yield* store.markSynced("github", now())
  })
}

// A failed read keeps the stored copy, so fresh GitHub data still reaches the dashboard, and the
// source is tried again on the next pass. The page header shows its last read time.
const refreshOf = (
  config: AppConfig,
  linear: Linear["Service"],
  planning: Planning["Service"],
  store: Store["Service"],
  wakeups: Wakeups["Service"],
  now: () => string
) => {
  const due = (last: string | undefined, everyMs: number) =>
    last === undefined || Date.now() - Date.parse(last) >= everyMs
  const keepStored = (source: string) =>
    Effect.catch((error: { readonly _tag: string; readonly reason: string }) =>
      Effect.logWarning("source read failed, keeping the stored copy", {
        source,
        error: error._tag,
        reason: error.reason
      })
    )

  // Rereads Linear and the schedule when they are due, missing, or a webhook asked for it.
  return Effect.gen(function*() {
    const synced = yield* store.synced
    const linearAsked = yield* Ref.getAndSet(wakeups.linearDue, false)
    if (linearAsked || due(synced.linear, LINEAR_EVERY_MS) || (yield* store.linear) === null) {
      yield* linear.issues(config.linearTeam).pipe(
        Effect.flatMap((issues) => store.putLinear(issues, now())),
        Effect.andThen(store.markSynced("linear", now())),
        Effect.tapError(() => Ref.set(wakeups.linearDue, linearAsked)),
        keepStored("linear")
      )
    }
    if (due(synced.planning, PLANNING_EVERY_MS) || (yield* store.schedule) === null) {
      yield* planning.load.pipe(
        Effect.flatMap((schedule) => store.putSchedule(schedule, now())),
        Effect.andThen(store.markSynced("planning", now())),
        keepStored("planning")
      )
    }
  })
}

export class Sync extends Context.Service<Sync, {
  // One pass: refetch changed PRs, refresh Linear and the schedule when they are due, recompute.
  readonly run: Effect.Effect<Dashboard, SyncError>
}>()("pr-dashboard/sync/Sync") {
  static readonly layer = Layer.effect(
    Sync,
    Effect.gen(function*() {
      const fileConfig = yield* AppConfigRef
      const liveConfig = yield* LiveConfig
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

      // Linear's team is in config.json, which only a deploy changes.
      const refreshSources = refreshOf(fileConfig, linear, planning, store, wakeups, now)

      // The repositories and review rules come from the live config, so a save on the settings
      // page counts from the next pass on.
      const run = Effect.gen(function*() {
        const config = yield* liveConfig.config
        const syncGitHub = syncOpenPrs(config, github, store, wakeups, now)
        // A GitHub failure, such as a rate limit, keeps the stored PRs, so the pass still computes
        // with fresh Linear and schedule data; the page header shows when GitHub was last read.
        yield* syncGitHub.pipe(
          Effect.catch((error) =>
            Effect.logWarning("GitHub sync failed, keeping the stored PRs", {
              error: error._tag,
              reason: error.reason
            })
          )
        )
        yield* refreshSources
        const stored = yield* store.prs
        const prs = stored.map((p) => p.source)
        const issues = (yield* store.linear) ?? {}
        const schedule = yield* store.schedule
        if (schedule === null) return yield* new SyncError({ reason: "no schedule stored" })
        const links = yield* store.links
        const notes = yield* store.notes
        const inputHash = hashInputs({ config, prs, issues, schedule, links, notes })
        // A stored dashboard that no longer decodes, such as after a deploy that changed its
        // shape, is replaced by this compute instead of failing every pass.
        const previous = yield* store.dashboard.pipe(
          Effect.catch((error) =>
            Effect.as(
              Effect.logWarning("stored dashboard unreadable", { reason: error.reason }),
              null
            )
          )
        )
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
      // A defect is logged like a failure, so it cannot end the loop and freeze the dashboard.
      const pass = sync.run.pipe(
        Effect.catch((error) => Effect.logError("sync failed", { reason: error.reason })),
        Effect.catchCause((cause) => Effect.logError("sync broke", { cause: Cause.pretty(cause) }))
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
