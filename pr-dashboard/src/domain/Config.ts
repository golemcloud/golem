import { Schema } from "effect"

export const ReviewRule = Schema.Struct({
  id: Schema.String,
  name: Schema.String,
  reviewer: Schema.String,
  repos: Schema.optional(Schema.Array(Schema.String)),
  // Each path is a prefix ("cli/") or a glob ("**/Cargo.toml"). A rule without paths covers every file.
  paths: Schema.optional(Schema.Array(Schema.String)),
  authors: Schema.optional(Schema.Array(Schema.String)),
  titlePattern: Schema.optional(Schema.String),
  minLines: Schema.Int,
  minShare: Schema.Finite,
  why: Schema.optional(Schema.String)
})
export type ReviewRule = typeof ReviewRule.Type

export const Repository = Schema.Struct({
  name: Schema.String,
  maintenanceBranches: Schema.Array(Schema.String)
})
export type Repository = typeof Repository.Type

export const AppConfig = Schema.Struct({
  org: Schema.String,
  linearTeam: Schema.String,
  repositories: Schema.Array(Repository),
  // Linear projects that count as Golem 2 tracks but are not on the work schedule, by name.
  extraProjects: Schema.Record(Schema.String, Schema.Int),
  reviewRules: Schema.Array(ReviewRule),
  // The GitHub login of the person whose Amp key (AMP_JOB_API_KEY) runs the note jobs. The jobs'
  // threads are private to that person, so only they see links to them.
  ampKeyOwner: Schema.optional(Schema.String)
})
export type AppConfig = typeof AppConfig.Type
