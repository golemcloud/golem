import type { AppConfig } from "../domain/Config.ts"
import type { Dashboard, Sources } from "../domain/Dashboard.ts"
import type { LinearIssue, PrSource, Schedule } from "../domain/Inputs.ts"
import type { StoredNotes } from "../domain/Notes.ts"
import { makeContext } from "./Context.ts"
import { linkAll } from "./Links.ts"
import { phasesOf, reviewerLoadOf, rowOf, tracksOf } from "./Output.ts"
import { type Facts, rank } from "./Ranking.ts"
import { review } from "./Review.ts"

export { pathMatcher } from "./Review.ts"

// The whole ranking as one pure function of its inputs. It ports the prototype's gh_summary.mjs and
// build_data.mjs; ties always break on the PR key, so equal inputs give the same order.

export interface ComputeInput {
  readonly config: AppConfig
  readonly prs: ReadonlyArray<PrSource>
  readonly linear: Readonly<Record<string, LinearIssue>>
  readonly schedule: Schedule
  // Ticket links that people accepted, per PR key. They count like a ticket ID in the title.
  readonly links: Readonly<Record<string, ReadonlyArray<string>>>
  // Inference notes per PR key. Rows only carry them; the ranking never reads them.
  readonly notes: Readonly<Record<string, StoredNotes>>
  readonly computedAt: string
  readonly inputHash: string
  readonly sources: Sources
}

export const compute = (input: ComputeInput): Dashboard => {
  const { config } = input
  const ctx = makeContext(config, input.prs, input.linear, input.schedule, input.links)

  const links = linkAll(ctx)
  const facts = new Map(ctx.prs.map((p): [string, Facts] => [
    p.key,
    { links: links.get(p.key) as Facts["links"], review: review(ctx, p) }
  ]))
  const results = { t: rank(ctx, facts, "t"), d: rank(ctx, facts, "d") }
  const rows = results.t.order.map((n) =>
    rowOf(ctx, ctx.pr(n), facts.get(n) as Facts, results, {
      stored: input.notes[n] ?? {},
      linked: input.links[n] ?? []
    })
  )

  return {
    computedAt: input.computedAt,
    inputHash: input.inputHash,
    sources: input.sources,
    scheduleCheckedAt: input.schedule.checkedAt,
    tracks: tracksOf(ctx, facts, results),
    phases: phasesOf(ctx, rows),
    rules: config.reviewRules,
    repositories: config.repositories.map((r) => r.name),
    org: config.org,
    reviewerLoad: reviewerLoadOf(ctx, facts),
    modes: {
      t: { order: results.t.order, headline: results.t.headline },
      d: { order: results.d.order, headline: results.d.headline }
    },
    rows
  }
}
