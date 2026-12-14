import { Schema } from "effect"
import type { Dashboard, Mode, ModeStats, Row } from "../domain/Dashboard.ts"
import { RowNotes } from "../domain/Notes.ts"
import {
  ACTION,
  emptyFilters,
  FILTERS,
  groupOf,
  passFields,
  prUrl,
  ranks,
  trackName,
  trackShort,
  WORK
} from "../ui/logic.ts"

// The answers of the MCP tools, computed from the stored dashboard with the same helpers the page
// uses, so an agent sees the order and the task groups a person sees.

export const DependencyMode = Schema.Literals(["transitive", "direct"])
type DependencyMode = typeof DependencyMode.Type
const MODE: Record<DependencyMode, Mode> = { transitive: "t", direct: "d" }

export const PrBrief = Schema.Struct({
  rank: Schema.Int,
  pr: Schema.String,
  url: Schema.String,
  title: Schema.String,
  author: Schema.String,
  next: Schema.String,
  group: Schema.String,
  summary: Schema.String
})
type PrBrief = typeof PrBrief.Type

const brief = (d: Dashboard, rank: ReadonlyMap<string, number>, r: Row): PrBrief => ({
  rank: rank.get(r.n) ?? 0,
  pr: r.n,
  url: prUrl(d, r.n),
  title: r.title,
  author: r.author,
  next: ACTION[r.action][0],
  group: groupOf(r),
  summary: r.summary
})

const inOrder = (d: Dashboard, mode: Mode) => {
  const rank = ranks(d, mode)
  const rows = d.rows.filter((r) => rank.has(r.n))
  return { rank, rows: rows.toSorted((a, b) => (rank.get(a.n) ?? 0) - (rank.get(b.n) ?? 0)) }
}

// A track given by key, full name or short name.
const trackKey = (d: Dashboard, track: string) => {
  const wanted = track.toLowerCase()
  const keys = Object.keys(d.tracks)
  return keys.find((k) =>
    [k, d.tracks[k]?.name ?? "", trackShort(d, k)].some((x) => x.toLowerCase() === wanted)
  ) ?? track
}

export const OrderQuery = Schema.Struct({
  mode: Schema.optional(DependencyMode),
  filter: Schema.optional(Schema.String),
  repo: Schema.optional(Schema.String),
  author: Schema.optional(Schema.String),
  reviewer: Schema.optional(Schema.String),
  track: Schema.optional(Schema.String),
  text: Schema.optional(Schema.String),
  limit: Schema.optional(Schema.Int)
})
type OrderQuery = typeof OrderQuery.Type

export const OrderAnswer = Schema.Struct({
  computedAt: Schema.String,
  total: Schema.Int,
  prs: Schema.Array(PrBrief)
})

export const order = (d: Dashboard, q: OrderQuery): typeof OrderAnswer.Type => {
  const mode = MODE[q.mode ?? "transitive"]
  const { rank, rows } = inOrder(d, mode)
  const group = FILTERS(d).find(([key]) => key === (q.filter ?? "all"))?.[2] ?? (() => false)
  const fields = {
    ...emptyFilters,
    repo: q.repo ?? "",
    author: q.author ?? "",
    reviewer: q.reviewer ?? "",
    track: q.track === undefined ? "" : trackKey(d, q.track),
    q: q.text ?? ""
  }
  const matching = rows.filter(group).filter(passFields(d, d.computedAt, fields, mode))
  return {
    computedAt: d.computedAt,
    total: matching.length,
    prs: matching.slice(0, q.limit ?? 20).map((r) => brief(d, rank, r))
  }
}

// A PR given as "golem#123", "#123" or "123" (the first repository), or its GitHub URL.
export const findRow = (d: Dashboard, ref: string): Row | null => {
  const text = ref.trim().replace(/^#/, "")
  const url = text.match(/github\.com\/[^/]+\/([^/]+)\/pull\/(\d+)/)
  const plain = /^\d+$/.test(text) ? `${d.repositories[0] ?? ""}#${text}` : text
  const key = url === null ? plain : `${url[1]}#${url[2]}`
  return d.rows.find((r) => r.n === key) ?? null
}

const Unblocks = Schema.Struct({
  issues: Schema.Int,
  byTrack: Schema.Array(Schema.Struct({ track: Schema.String, issues: Schema.Int })),
  prs: Schema.Array(Schema.String)
})

const unblocks = (d: Dashboard, m: ModeStats): typeof Unblocks.Type => ({
  issues: m.n,
  byTrack: Object.entries(m.t)
    .map(([k, issues]) => ({ track: trackName(d, k), issues }))
    .toSorted((a, b) => b.issues - a.issues || a.track.localeCompare(b.track)),
  prs: m.w
})

export const PrDetail = Schema.Struct({
  ...PrBrief.fields,
  rankDirect: Schema.Int,
  draft: Schema.Boolean,
  base: Schema.String,
  ci: Schema.NullOr(Schema.String),
  mergeable: Schema.String,
  note: Schema.NullOr(Schema.String),
  reviewers: Schema.Array(
    Schema.Struct({ who: Schema.String, state: Schema.NullOr(Schema.String) })
  ),
  lastReview: Schema.NullOr(Schema.String),
  newCommitsSinceReview: Schema.NullOr(Schema.Union([Schema.Int, Schema.Literal("rebased")])),
  openThreads: Schema.Int,
  requiredReviewers: Schema.Array(
    Schema.Struct({ rule: Schema.String, reviewer: Schema.String, status: Schema.String })
  ),
  tickets: Schema.Array(
    Schema.Struct({ id: Schema.String, title: Schema.String, status: Schema.String })
  ),
  tracks: Schema.Array(Schema.String),
  mergeAfter: Schema.Array(Schema.Struct({ pr: Schema.String, why: Schema.String })),
  mergeBefore: Schema.Array(Schema.String),
  startableOnMerge: Schema.Array(
    Schema.Struct({ issue: Schema.String, title: Schema.String, track: Schema.String })
  ),
  unblocksTransitive: Unblocks,
  unblocksDirect: Unblocks,
  // Model notes: a summary, the open threads' verdict and suggested tickets. Not used in the rank.
  notes: RowNotes
})

export const detail = (d: Dashboard, r: Row): typeof PrDetail.Type => ({
  ...brief(d, ranks(d, "t"), r),
  rankDirect: ranks(d, "d").get(r.n) ?? 0,
  draft: r.draft,
  base: r.base,
  ci: r.ci,
  mergeable: r.merge,
  note: r.note,
  reviewers: r.reviewers,
  lastReview: r.lastReview,
  newCommitsSinceReview: r.newCommits,
  openThreads: r.openThreads,
  requiredReviewers: r.rules.map((x) => ({
    rule: d.rules.find((rule) => rule.id === x.id)?.name ?? x.id,
    reviewer: x.reviewer,
    status: x.status
  })),
  tickets: r.tickets.map(({ id, title, status }) => ({ id, title, status })),
  tracks: r.ownTracks.map((k) => trackName(d, k)),
  mergeAfter: r.after.map(({ n, why }) => ({ pr: n, why })),
  mergeBefore: r.before,
  startableOnMerge: r.direct
    .filter(([, , , startable]) => startable)
    .map(([issue, title, k]) => ({ issue, title, track: trackName(d, k) })),
  unblocksTransitive: unblocks(d, r.m.t),
  unblocksDirect: unblocks(d, r.m.d),
  notes: r.notes
})

export const WorkAnswer = Schema.Struct({
  person: Schema.String,
  groups: Schema.Array(
    Schema.Struct({ task: Schema.String, why: Schema.String, prs: Schema.Array(PrBrief) })
  )
})

// The person's tasks in the page's "My work" groups; a PR is in the first group it matches.
export const work = (d: Dashboard, person: string): typeof WorkAnswer.Type => {
  const { rank, rows } = inOrder(d, "t")
  const groupIndex = (r: Row) => WORK.findIndex(([, , test]) => test(r, person))
  const groups = WORK.map(([task, why], i) => ({
    task,
    why,
    prs: rows.filter((r) => groupIndex(r) === i).map((r) => brief(d, rank, r))
  }))
  return { person, groups: groups.filter((g) => g.prs.length > 0) }
}
