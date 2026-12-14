import { Config, Context, Effect, Layer, Schedule as EffectSchedule, Schema } from "effect"
import { createHash } from "node:crypto"
import { compute } from "../compute/Compute.ts"
import type { AppConfig } from "../domain/Config.ts"
import type { Dashboard } from "../domain/Dashboard.ts"
import { GitHub } from "../sources/GitHub.ts"
import { Linear } from "../sources/Linear.ts"
import { Planning } from "../sources/Planning.ts"
import { Store, type StoredPr } from "../store/Store.ts"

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

const LINEAR_EVERY_MS = 60 * 60 * 1000
const PLANNING_EVERY_MS = 6 * 60 * 60 * 1000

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
      const toError = (cause: { readonly reason: string; readonly _tag: string }) =>
        new SyncError({ reason: `${cause._tag}: ${cause.reason}` })
      const now = () => new Date().toISOString()
      const due = (last: string | undefined, everyMs: number) =>
        last === undefined || Date.now() - Date.parse(last) >= everyMs

      const syncGitHub = Effect.gen(function*() {
        const stored = new Map((yield* store.prs).map((p) => [p.key, p]))
        const open = new Set<string>()
        for (const repo of config.repositories) {
          for (const pr of yield* github.listOpen(repo.name)) {
            const key = `${repo.name}#${pr.number}`
            open.add(key)
            const old = stored.get(key)
            // GitHub bumps updatedAt on pushes, reviews, comments and edits; the head covers the rest.
            if (
              old !== undefined && old.updatedAt === pr.updatedAt && old.headOid === pr.headRefOid
            ) continue
            const details = yield* github.details(repo.name, pr.number)
            const files = yield* github.files(repo.name, pr.number)
            const next: StoredPr = {
              key,
              updatedAt: pr.updatedAt,
              headOid: pr.headRefOid,
              source: { repo: repo.name, details: { ...details, body: details.body }, files }
            }
            yield* store.putPr(next, now())
          }
        }
        yield* store.deletePrs([...stored.keys()].filter((k) => !open.has(k)))
        yield* store.markSynced("github", now())
      })

      const run = Effect.gen(function*() {
        const synced = yield* store.synced
        yield* syncGitHub
        if (due(synced.linear, LINEAR_EVERY_MS) || (yield* store.linear) === null) {
          yield* store.putLinear(yield* linear.issues(config.linearTeam), now())
          yield* store.markSynced("linear", now())
        }
        if (due(synced.planning, PLANNING_EVERY_MS) || (yield* store.schedule) === null) {
          yield* store.putSchedule(yield* planning.load, now())
          yield* store.markSynced("planning", now())
        }
        const prs = (yield* store.prs).map((p) => p.source)
        const issues = (yield* store.linear) ?? {}
        const schedule = yield* store.schedule
        if (schedule === null) return yield* new SyncError({ reason: "no schedule stored" })
        const inputHash = createHash("sha256").update(stable({ config, prs, issues, schedule }))
          .digest("hex").slice(0, 16)
        const previous = yield* store.dashboard
        const after = yield* store.synced
        const sources = {
          github: after.github ?? null,
          linear: after.linear ?? null,
          planning: after.planning ?? null
        }
        // Equal inputs give the same dashboard, so only the source times change.
        if (previous !== null && previous.inputHash === inputHash) {
          const kept = { ...previous, sources }
          yield* store.putDashboard(kept)
          return kept
        }
        const dashboard = compute({
          config,
          prs,
          linear: issues,
          schedule,
          computedAt: now(),
          inputHash,
          sources
        })
        yield* store.putDashboard(dashboard)
        yield* Effect.logInfo("computed dashboard", { rows: dashboard.rows.length, inputHash })
        return dashboard
      }).pipe(Effect.mapError(toError), Effect.withSpan("Sync.run"))

      return Sync.of({ run })
    })
  )

  // Runs a pass at start-up and then every POLL_MINUTES; a failed pass is logged and retried next time.
  static readonly loop = Layer.effectDiscard(
    Effect.gen(function*() {
      const sync = yield* Sync
      const minutes = yield* Config.Int("POLL_MINUTES").pipe(Config.withDefault(5))
      yield* sync.run.pipe(
        Effect.tapError((error) => Effect.logError("sync failed", { reason: error.reason })),
        Effect.ignore,
        Effect.repeat(EffectSchedule.spaced(`${minutes} minutes`)),
        Effect.forkScoped
      )
    })
  )
}
