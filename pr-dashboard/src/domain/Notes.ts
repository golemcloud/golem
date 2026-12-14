import { Schema } from "effect"

// Notes that inference jobs add to a PR. They are only shown; the ranking never reads them. Only a
// ticket link that a person accepts counts, and it is stored separately as a link, not as a note.

export const JobKind = Schema.Literals(["summary", "threads", "tickets"])
export type JobKind = typeof JobKind.Type

// What the model must answer for each kind of job.
export const SummaryOutput = Schema.Struct({ text: Schema.String })
export const ThreadsOutput = Schema.Struct({
  verdict: Schema.Literals(["changes", "minor"]),
  text: Schema.String
})
export const TicketsOutput = Schema.Struct({
  tickets: Schema.Array(Schema.Struct({ id: Schema.String, reason: Schema.String }))
})

// The latest finished note of each kind of one PR, with the Amp thread that produced it.
export const StoredNotes = Schema.Struct({
  summary: Schema.optional(Schema.Struct({ ...SummaryOutput.fields, thread: Schema.String })),
  threads: Schema.optional(Schema.Struct({ ...ThreadsOutput.fields, thread: Schema.String })),
  tickets: Schema.optional(Schema.Struct({ ...TicketsOutput.fields, thread: Schema.String }))
})
export type StoredNotes = typeof StoredNotes.Type

// The notes as a dashboard row shows them.
export const RowNotes = Schema.Struct({
  summary: Schema.NullOr(Schema.Struct({ text: Schema.String, thread: Schema.String })),
  threads: Schema.NullOr(
    Schema.Struct({
      verdict: Schema.Literals(["changes", "minor"]),
      text: Schema.String,
      thread: Schema.String
    })
  ),
  // Suggested tickets, shown only while the PR has no ticket.
  suggestions: Schema.Array(
    Schema.Struct({ id: Schema.String, title: Schema.String, reason: Schema.String })
  ),
  suggestionsThread: Schema.NullOr(Schema.String),
  // Tickets that a person linked to the PR on the dashboard.
  linked: Schema.Array(Schema.String)
})
export type RowNotes = typeof RowNotes.Type

// The notes without their Amp thread IDs, for a viewer who cannot open those threads.
export const withoutThreads = (n: RowNotes): RowNotes => ({
  ...n,
  summary: n.summary === null ? null : { ...n.summary, thread: "" },
  threads: n.threads === null ? null : { ...n.threads, thread: "" },
  suggestionsThread: null
})
