import { Schema } from "effect"
import { ReviewRule } from "./Config.ts"
import { RowNotes, withoutThreads } from "./Notes.ts"

export const Action = Schema.Literals([
  "merge",
  "merge-after-base",
  "ci-running",
  "conflicts",
  "re-review",
  "review",
  "author",
  "required",
  "draft"
])
export type Action = typeof Action.Type

export const RuleStatus = Schema.Literals(["author", "ok", "stale", "commented", "missing"])
export type RuleStatus = typeof RuleStatus.Type

// The two dependency modes: "t" follows Linear "blocks" links and PR stacks transitively, "d" counts
// only what depends on a PR directly.
export const Mode = Schema.Literals(["t", "d"])
export type Mode = typeof Mode.Type

const Count = Schema.Int

export const ModeStats = Schema.Struct({
  // Open Linear issues that wait on the PR, in total and per track key.
  n: Count,
  t: Schema.Record(Schema.String, Count),
  // Open PRs that wait on the PR.
  w: Schema.Array(Schema.String)
})
export type ModeStats = typeof ModeStats.Type

export const Row = Schema.Struct({
  n: Schema.String,
  num: Schema.Int,
  repo: Schema.String,
  title: Schema.String,
  author: Schema.String,
  draft: Schema.Boolean,
  base: Schema.String,
  created: Schema.String,
  add: Count,
  del: Count,
  ci: Schema.NullOr(Schema.String),
  merge: Schema.String,
  action: Action,
  approved: Schema.Boolean,
  maintenance: Schema.Boolean,
  note: Schema.NullOr(Schema.String),
  reviewers: Schema.Array(
    Schema.Struct({ who: Schema.String, state: Schema.NullOr(Schema.String) })
  ),
  lastReview: Schema.NullOr(Schema.String),
  newCommits: Schema.NullOr(Schema.Union([Count, Schema.Literal("rebased")])),
  rules: Schema.Array(
    Schema.Struct({
      id: Schema.String,
      reviewer: Schema.String,
      lines: Count,
      share: Count,
      status: RuleStatus
    })
  ),
  mismatches: Schema.Array(Schema.String),
  openThreads: Count,
  threads: Count,
  tickets: Schema.Array(
    Schema.Struct({
      id: Schema.String,
      title: Schema.String,
      status: Schema.String,
      statusType: Schema.String
    })
  ),
  ownTracks: Schema.Array(Schema.String),
  phase: Schema.NullOr(Schema.String),
  hardEdges: Schema.Array(Schema.String),
  after: Schema.Array(Schema.Struct({ n: Schema.String, why: Schema.String })),
  before: Schema.Array(Schema.String),
  m: Schema.Struct({ t: ModeStats, d: ModeStats }),
  // [issue, title, track key, startable on merge]
  direct: Schema.Array(Schema.Tuple([Schema.String, Schema.String, Schema.String, Schema.Boolean])),
  directCount: Count,
  readyCount: Count,
  blockers: Schema.Array(
    Schema.Struct({ id: Schema.String, status: Schema.String, prs: Schema.Array(Schema.String) })
  ),
  summary: Schema.String,
  notes: RowNotes
})
export type Row = typeof Row.Type

export const Track = Schema.Struct({
  key: Schema.String,
  ref: Schema.NullOr(Schema.String),
  name: Schema.String,
  g2: Schema.Boolean,
  open: Schema.NullOr(Count),
  slug: Schema.NullOr(Schema.String),
  prs: Schema.Array(Schema.String),
  unblocked: Schema.Struct({ t: Count, d: Count })
})
export type Track = typeof Track.Type

export const Phase = Schema.Struct({
  owner: Schema.String,
  title: Schema.String,
  label: Schema.NullOr(Schema.String),
  from: Schema.Finite,
  units: Schema.NullOr(Schema.Finite)
})
export type Phase = typeof Phase.Type

const Order = Schema.Struct({
  order: Schema.Array(Schema.String),
  headline: Schema.Struct({ prs: Count, ready: Count, downstream: Count, tracks: Count })
})

export const ReviewerLoad = Schema.Struct({
  people: Schema.Array(Schema.Struct({
    who: Schema.String,
    waiting: Schema.Array(Schema.String),
    required: Schema.Array(Schema.String),
    approved: Count,
    active: Count
  })),
  unassigned: Schema.Array(Schema.String)
})
export type ReviewerLoad = typeof ReviewerLoad.Type

export const Sources = Schema.Struct({
  github: Schema.NullOr(Schema.String),
  linear: Schema.NullOr(Schema.String),
  planning: Schema.NullOr(Schema.String)
})
export type Sources = typeof Sources.Type

export const Dashboard = Schema.Struct({
  computedAt: Schema.String,
  // A hash of every input of the computation: equal inputs always give the same dashboard.
  inputHash: Schema.String,
  sources: Sources,
  scheduleCheckedAt: Schema.String,
  tracks: Schema.Record(Schema.String, Track),
  phases: Schema.Record(Schema.String, Phase),
  rules: Schema.Array(ReviewRule),
  repositories: Schema.Array(Schema.String),
  org: Schema.String,
  reviewerLoad: ReviewerLoad,
  modes: Schema.Struct({ t: Order, d: Order }),
  rows: Schema.Array(Row)
})
export type Dashboard = typeof Dashboard.Type

// The dashboard as one viewer may see it: links to the note jobs' Amp threads only for the owner
// of the Amp key that runs them, because those threads are private to that person. The IDs are
// removed from the data, not only hidden on the page.
export const forViewer = (
  d: Dashboard,
  viewer: string | null,
  keyOwner: string | undefined
): Dashboard =>
  viewer !== null && viewer === keyOwner
    ? d
    : { ...d, rows: d.rows.map((r) => ({ ...r, notes: withoutThreads(r.notes) })) }
