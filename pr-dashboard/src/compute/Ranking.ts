import type { Action, Dashboard, Mode, ModeStats } from "../domain/Dashboard.ts"
import type { Context } from "./Context.ts"
import type { Links } from "./Links.ts"
import type { Pr } from "./PullRequest.ts"
import type { ReviewState } from "./Review.ts"
import { byKey } from "./util.ts"

// The merge order in one dependency mode, and what each PR unblocks in it.

export interface Facts {
  readonly links: Links
  readonly review: ReviewState
}

export interface ModeResult {
  readonly order: Array<string>
  readonly headline: Dashboard["modes"]["t"]["headline"]
  readonly unblocked: Record<string, number>
  readonly perPR: Record<string, ModeStats>
}

interface Dependents {
  readonly issues: ReadonlyArray<string>
  readonly prs: ReadonlyArray<string>
}

// All downstream ("t") counts dependents through any number of steps; direct only ("d") one step.
const DEPENDENTS: Record<Mode, (f: Facts) => Dependents> = {
  t: (f) => ({ issues: f.links.downstream, prs: f.links.waitingPRs }),
  d: (f) => ({ issues: f.links.direct, prs: f.links.before })
}

const EFFORT: Record<Action, number> = {
  required: 0.8,
  merge: 1,
  "merge-after-base": 0.9,
  "ci-running": 0.9,
  conflicts: 0.7,
  "re-review": 0.8,
  review: 0.6,
  author: 0.3,
  draft: 0.12
}
const TIER: Record<Action, number> = {
  merge: 2000,
  "merge-after-base": 2000,
  "ci-running": 2000,
  conflicts: 1500,
  required: 1500,
  "re-review": 1500,
  review: 1500,
  author: 500,
  draft: 0
}
const ACTIONABLE: ReadonlyArray<Action> = [
  "merge",
  "merge-after-base",
  "ci-running",
  "re-review",
  "review",
  "conflicts",
  "required"
]

export const trackCounts = (ctx: Context, ids: Iterable<string>): Record<string, number> => {
  const out: Record<string, number> = {}
  for (const id of ids) {
    const k = ctx.trackKey(id)
    out[k] = (out[k] ?? 0) + 1
  }
  return out
}

// Priority is the tier of the next action plus the value the PR frees, scaled by how close it is to
// merging. A Main validation fix comes first.
const priority = (ctx: Context, p: Pr, f: Facts, dependents: Dependents): number => {
  const { links, review } = f
  const earliest = links.phase === null ? 8 : ctx.schedule.phases[links.phase]?.from ?? 8
  const value = 3 * links.ready.length + 4 * Math.log2(1 + dependents.issues.length) +
    6 * dependents.prs.length + 2 * links.hardEdges.length +
    (links.phase === null ? 0 : Math.max(0, 8 - earliest)) + (review.note === null ? 0 : 40)
  const effort = EFFORT[review.action]
  const tier = review.note === null ? TIER[review.action] : 3000
  const size = p.additions + p.deletions > 4000 ? 0.85 : 1
  return tier + (value + 2) * effort * size + (review.maintenance ? 3 * effort : 0)
}

// Highest priority first, but never before a prerequisite (Kahn's algorithm over "after"). A base PR
// inherits the priority of the most valuable PR waiting on it, so it rises with its stack.
const mergeOrder = (
  keys: ReadonlyArray<string>,
  after: (key: string) => ReadonlyArray<string>,
  waiting: (key: string) => ReadonlyArray<string>,
  prio: ReadonlyMap<string, number>
): Array<string> => {
  const effective = (n: string) =>
    Math.max(prio.get(n) ?? 0, ...waiting(n).map((w) => (prio.get(w) ?? 0) * 0.95))
  const order: Array<string> = []
  const remaining = new Set(keys)
  while (remaining.size > 0) {
    const available = [...remaining].filter((n) => after(n).every((a) => !remaining.has(a)))
    const pick = (available.length > 0 ? available : [...remaining])
      .sort((a, b) => effective(b) - effective(a) || byKey(a, b))[0] as string
    order.push(pick)
    remaining.delete(pick)
  }
  return order
}

export const rank = (ctx: Context, facts: ReadonlyMap<string, Facts>, mode: Mode): ModeResult => {
  const factsOf = (key: string) => facts.get(key) as Facts
  const dependentsOf = (key: string) => DEPENDENTS[mode](factsOf(key))
  const prio = new Map(
    ctx.prs.map((p) => [p.key, priority(ctx, p, factsOf(p.key), dependentsOf(p.key))])
  )
  const order = mergeOrder(
    ctx.prs.map((p) => p.key),
    (n) => factsOf(n).links.after.map((a) => a.n),
    (n) => dependentsOf(n).prs,
    prio
  )

  const top = order.filter((n) => ACTIONABLE.includes(factsOf(n).review.action)).slice(0, 10)
  const topIssues = new Set(top.flatMap((n) => dependentsOf(n).issues))
  return {
    order,
    headline: {
      prs: top.length,
      ready: new Set(top.flatMap((n) => factsOf(n).links.ready)).size,
      downstream: topIssues.size,
      tracks: Object.keys(trackCounts(ctx, topIssues)).length
    },
    unblocked: trackCounts(ctx, new Set(ctx.prs.flatMap((p) => dependentsOf(p.key).issues))),
    perPR: Object.fromEntries(ctx.prs.map((p) => {
      const { issues, prs } = dependentsOf(p.key)
      return [p.key, { n: issues.length, t: trackCounts(ctx, issues), w: [...prs] }]
    }))
  }
}
