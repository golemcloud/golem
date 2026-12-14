import type { Mode, ModeStats, Phase, ReviewerLoad, Row, Track } from "../domain/Dashboard.ts"
import type { RowNotes, StoredNotes } from "../domain/Notes.ts"
import type { Context } from "./Context.ts"
import type { Pr } from "./PullRequest.ts"
import type { Facts, ModeResult } from "./Ranking.ts"
import { byKey } from "./util.ts"

// The dashboard parts built from the computed facts: rows, tracks, phases and reviewer load.

type Results = Record<Mode, ModeResult>

// Every track that a PR belongs to or unblocks issues in, with its PRs and unblocked issue counts.
export const tracksOf = (
  ctx: Context,
  facts: ReadonlyMap<string, Facts>,
  results: Results
): Record<string, Track> => {
  const ownTracks = (p: Pr) => facts.get(p.key)?.links.ownTracks ?? []
  const tracks: Record<string, Track> = {}
  for (const p of ctx.prs) {
    for (const k of [...ownTracks(p), ...Object.keys(results.t.perPR[p.key]?.t ?? {})]) {
      if (tracks[k] !== undefined) continue
      const any = Object.values(ctx.linear).find((i) => ctx.trackOf(i.project).key === k)
      tracks[k] = {
        ...ctx.trackOf(any?.project ?? null),
        prs: ctx.prs.filter((o) => ownTracks(o).includes(k)).map((o) => o.key),
        unblocked: { t: results.t.unblocked[k] ?? 0, d: results.d.unblocked[k] ?? 0 }
      }
    }
  }
  return tracks
}

// The first ten directly blocked issues, startable ones first.
const directIssues = (ctx: Context, f: Facts): Row["direct"] =>
  f.links.direct
    .map((id): [string, string, string, boolean] => [
      id,
      ctx.issue(id)?.title ?? "",
      ctx.trackKey(id),
      f.links.ready.includes(id)
    ])
    .sort((a, b) => Number(b[3]) - Number(a[3]) || byKey(a[0], b[0]))
    .slice(0, 10)

// A row's notes. Ticket suggestions show only while the PR has no ticket, and only open issues.
const notesOf = (
  ctx: Context,
  p: Pr,
  notes: { readonly stored: StoredNotes; readonly linked: ReadonlyArray<string> }
): RowNotes => {
  const { summary, threads, tickets } = notes.stored
  const suggest = ctx.ticketsOf(p).length === 0 && tickets !== undefined
  const suggestions = suggest
    ? tickets.tickets.filter((t) => ctx.isOpen(t.id)).map((t) => ({
      id: t.id,
      title: ctx.issue(t.id)?.title ?? "",
      reason: t.reason
    }))
    : []
  return {
    summary: summary ?? null,
    threads: threads ?? null,
    suggestions,
    suggestionsThread: suggestions.length > 0 ? tickets?.thread ?? null : null,
    linked: notes.linked.filter((t) => ctx.issue(t) !== undefined)
  }
}

export const rowOf = (
  ctx: Context,
  p: Pr,
  f: Facts,
  results: Results,
  notes: { readonly stored: StoredNotes; readonly linked: ReadonlyArray<string> }
): Row => {
  const { links, review } = f
  return {
    n: p.key,
    num: p.num,
    repo: p.repo,
    title: p.title,
    author: p.author,
    draft: p.draft,
    base: p.base,
    created: p.createdAt.slice(0, 13),
    add: p.additions,
    del: p.deletions,
    ci: p.ci,
    merge: p.mergeState,
    action: review.action,
    approved: review.approved,
    maintenance: review.maintenance,
    note: review.note,
    reviewers: Object.entries(p.reviewers).map(([who, r]) => ({ who, state: r.state })),
    lastReview: p.lastReview?.slice(0, 13) ?? null,
    newCommits: review.newCommits,
    rules: review.rules,
    mismatches: review.mismatches,
    openThreads: p.openThreadsCurrent,
    threads: p.threads,
    tickets: ctx.ticketsOf(p).map((t) => ({
      id: t,
      title: ctx.issue(t)?.title ?? "",
      status: ctx.issue(t)?.status ?? "",
      statusType: ctx.issue(t)?.statusType ?? ""
    })),
    ownTracks: links.ownTracks,
    phase: links.phase,
    hardEdges: links.hardEdges,
    after: links.after,
    before: links.before,
    m: { t: results.t.perPR[p.key] as ModeStats, d: results.d.perPR[p.key] as ModeStats },
    direct: directIssues(ctx, f),
    directCount: links.direct.length,
    readyCount: links.ready.length,
    blockers: links.blockers,
    summary: p.summary,
    notes: notesOf(ctx, p, notes)
  }
}

// The schedule phases that some row is in or holds back.
export const phasesOf = (ctx: Context, rows: ReadonlyArray<Row>): Record<string, Phase> => {
  const used = new Set(
    rows.flatMap((r) => [r.phase, ...r.hardEdges]).filter((x): x is string => x !== null)
  )
  const phases: Record<string, Phase> = {}
  for (const [k, v] of Object.entries(ctx.schedule.phases)) {
    if (used.has(k)) {
      phases[k] = { owner: v.owner, title: v.title, label: v.label, from: v.from, units: v.units }
    }
  }
  return phases
}

type Person = ReviewerLoad["people"][number] & {
  waiting: Array<string>
  required: Array<string>
  approved: number
  active: number
}

const OWED: ReadonlyArray<string> = ["missing", "commented", "stale"]

export const reviewerLoadOf = (
  ctx: Context,
  facts: ReadonlyMap<string, Facts>
): ReviewerLoad => {
  const reviewOf = (p: Pr) => (facts.get(p.key) as Facts).review
  const load = new Map<string, Person>()
  const person = (who: string) => {
    const existing = load.get(who)
    if (existing !== undefined) return existing
    const fresh: Person = { who, waiting: [], required: [], approved: 0, active: 0 }
    load.set(who, fresh)
    return fresh
  }
  for (const p of ctx.prs) {
    for (const [who, r] of Object.entries(p.reviewers)) {
      const l = person(who)
      l.active++
      if (r.state === "APPROVED") l.approved++
      if (reviewOf(p).action === "re-review") l.waiting.push(p.key)
    }
    for (const r of reviewOf(p).rules) {
      if (!p.draft && OWED.includes(r.status)) person(r.reviewer).required.push(p.key)
    }
  }
  return {
    people: [...load.values()].sort((a, b) =>
      b.waiting.length + b.required.length - (a.waiting.length + a.required.length) ||
      b.active - a.active || byKey(a.who, b.who)
    ),
    unassigned: ctx.prs
      .filter((p) =>
        reviewOf(p).action === "review" && !reviewOf(p).rules.some((r) => r.status === "missing")
      )
      .map((p) => p.key)
  }
}
