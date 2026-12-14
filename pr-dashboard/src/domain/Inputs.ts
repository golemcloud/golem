import { Schema } from "effect"

// GitHub: the fields of one pull request that the ranking reads, as the GraphQL API returns them.
// A deleted account appears as a null author.
const Actor = Schema.NullOr(Schema.Struct({ login: Schema.String }))

export const PullRequestDetails = Schema.Struct({
  number: Schema.Int,
  title: Schema.String,
  body: Schema.String,
  isDraft: Schema.Boolean,
  url: Schema.String,
  createdAt: Schema.String,
  updatedAt: Schema.String,
  baseRefName: Schema.String,
  headRefName: Schema.String,
  mergeStateStatus: Schema.String,
  additions: Schema.Int,
  deletions: Schema.Int,
  author: Actor,
  commits: Schema.Struct({
    totalCount: Schema.Int,
    nodes: Schema.Array(Schema.Struct({
      commit: Schema.Struct({
        oid: Schema.String,
        committedDate: Schema.String,
        statusCheckRollup: Schema.NullOr(Schema.Struct({ state: Schema.String }))
      })
    }))
  }),
  reviews: Schema.Struct({
    nodes: Schema.Array(Schema.Struct({
      author: Actor,
      state: Schema.String,
      submittedAt: Schema.NullOr(Schema.String),
      commit: Schema.NullOr(Schema.Struct({ oid: Schema.String }))
    }))
  }),
  reviewThreads: Schema.Struct({
    nodes: Schema.Array(Schema.Struct({
      isResolved: Schema.Boolean,
      isOutdated: Schema.Boolean,
      comments: Schema.Struct({
        nodes: Schema.Array(Schema.Struct({ author: Actor, createdAt: Schema.String }))
      })
    }))
  }),
  comments: Schema.Struct({
    nodes: Schema.Array(Schema.Struct({ author: Actor, createdAt: Schema.String }))
  })
})
export type PullRequestDetails = typeof PullRequestDetails.Type

export const PrFile = Schema.Struct({
  path: Schema.String,
  additions: Schema.Int,
  deletions: Schema.Int
})
export type PrFile = typeof PrFile.Type

export const PrSource = Schema.Struct({
  repo: Schema.String,
  details: PullRequestDetails,
  files: Schema.Array(PrFile)
})
export type PrSource = typeof PrSource.Type

// Linear: one issue with its "blocks" relations in both directions, as stored.
export const LinearIssue = Schema.Struct({
  id: Schema.String,
  title: Schema.String,
  status: Schema.String,
  statusType: Schema.String,
  project: Schema.NullOr(Schema.String),
  projectSlug: Schema.NullOr(Schema.String),
  blocks: Schema.Array(Schema.String),
  blockedBy: Schema.Array(Schema.String)
})
export type LinearIssue = typeof LinearIssue.Type

// The Golem 2 work schedule, read from the planning site.
export const SchedulePhase = Schema.Struct({
  owner: Schema.String,
  ref: Schema.String,
  title: Schema.String,
  label: Schema.NullOr(Schema.String),
  from: Schema.Finite,
  units: Schema.NullOr(Schema.Finite)
})
export type SchedulePhase = typeof SchedulePhase.Type

export const ScheduleProject = Schema.Struct({
  ref: Schema.NullOr(Schema.String),
  slug: Schema.String,
  phases: Schema.Array(Schema.String),
  open: Schema.Int,
  total: Schema.Int,
  done: Schema.Int,
  plan: Schema.NullOr(Schema.String)
})
export type ScheduleProject = typeof ScheduleProject.Type

export const Schedule = Schema.Struct({
  checkedAt: Schema.String,
  phases: Schema.Record(Schema.String, SchedulePhase),
  edges: Schema.Array(
    Schema.Struct({
      from: Schema.String,
      to: Schema.String,
      label: Schema.String,
      hard: Schema.Boolean
    })
  ),
  // Keyed by the Linear project number, such as "53".
  projects: Schema.Record(Schema.String, ScheduleProject),
  issuePhase: Schema.Record(Schema.String, Schema.String)
})
export type Schedule = typeof Schedule.Type
