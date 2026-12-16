import type { Context } from "./Context.ts"
import type { Pr } from "./PullRequest.ts"
import { byKey, reachable, uniq } from "./util.ts"

// How each PR links to Linear issues, schedule phases and other PRs.

export interface Blocker {
  readonly id: string
  readonly status: string
  // Other open PRs that carry the blocking ticket.
  readonly prs: Array<string>
}

export interface Links {
  // Open issues reachable through "blocks" from the PR's open tickets.
  readonly downstream: Array<string>
  // Open issues that the PR's open tickets block themselves.
  readonly direct: Array<string>
  // Direct issues whose other blockers are all closed.
  readonly ready: Array<string>
  readonly blockers: Array<Blocker>
  readonly ownTracks: Array<string>
  readonly phase: string | null
  // Phases that the PR's phase holds back.
  readonly hardEdges: Array<string>
  // PRs that must merge first, with the reason.
  readonly after: Array<{ n: string; why: string }>
  // PRs that list this PR in their "after".
  readonly before: Array<string>
  // PRs that wait on this one, directly or through other PRs.
  readonly waitingPRs: Array<string>
}

type IssueLinks = Omit<Links, "after" | "before" | "waitingPRs">

// The PR's phase: the first of its tickets' phases, or the only phase of its track.
const phaseOf = (ctx: Context, own: ReadonlyArray<string>): string | null => {
  const fromTicket = own.map((t) => ctx.schedule.issuePhase[t]).find((x) => x !== undefined)
  if (fromTicket !== undefined) return fromTicket
  const track = ctx.trackOf(ctx.issue(own[0] ?? "")?.project ?? null)
  const phases = track.g2 ? ctx.schedule.projects[track.key.slice(1)]?.phases : undefined
  return phases?.length === 1 ? phases[0] ?? null : null
}

const issueLinks = (ctx: Context, p: Pr): IssueLinks => {
  const { issue, isOpen } = ctx
  const own = ctx.ticketsOf(p)
  const mine = new Set(own)
  const openOwn = own.filter(isOpen)

  const downstream = [
    ...reachable(openOwn, (id) => issue(id)?.blocks ?? [], (id) => mine.has(id))
  ].filter(isOpen).sort(byKey)
  const direct = uniq(openOwn.flatMap((t) => issue(t)?.blocks ?? []))
    .filter((x) => !mine.has(x) && isOpen(x))
    .sort(byKey)
  const ready = direct.filter((x) =>
    (issue(x)?.blockedBy ?? []).every((b) => mine.has(b) || !isOpen(b))
  )
  const blockers = uniq(own.flatMap((t) => issue(t)?.blockedBy ?? []))
    .filter((b) => !mine.has(b) && isOpen(b))
    .sort(byKey)
    .map((b) => ({
      id: b,
      status: issue(b)?.status ?? "",
      prs: ctx.prsOfTicket(b).filter((n) => n !== p.key)
    }))
  const phase = phaseOf(ctx, own)
  const hardEdges = phase === null
    ? []
    : ctx.schedule.edges.filter((e) => e.from === phase && e.hard).map((e) => e.to)

  return {
    downstream,
    direct,
    ready,
    blockers,
    ownTracks: uniq(own.map(ctx.trackKey)),
    phase,
    hardEdges
  }
}

// PR-to-PR prerequisites: a stacked base branch, or a Linear "blocked by" ticket carried by another
// open PR.
const prerequisites = (ctx: Context, p: Pr, links: IssueLinks): Links["after"] => {
  const pre = new Map<string, string>()
  const base = ctx.baseOf(p)
  if (base !== undefined) pre.set(base, "stacked on its branch")
  for (const b of links.blockers) {
    const blocked = ctx.ticketsOf(p).find((t) => ctx.issue(t)?.blockedBy.includes(b.id)) ?? ""
    for (const n of b.prs) {
      if (!pre.has(n)) pre.set(n, `${b.id} blocks ${blocked}`)
    }
  }
  return [...pre].map(([n, why]) => ({ n, why }))
}

export const linkAll = (ctx: Context): Map<string, Links> => {
  const issues = new Map(ctx.prs.map((p) => [p.key, issueLinks(ctx, p)]))
  const after = new Map(
    ctx.prs.map((p) => [p.key, prerequisites(ctx, p, issues.get(p.key) as IssueLinks)])
  )
  const before = new Map(ctx.prs.map((p) => [
    p.key,
    ctx.prs.filter((o) => after.get(o.key)?.some((a) => a.n === p.key)).map((o) => o.key)
  ]))
  return new Map(ctx.prs.map((p) => [p.key, {
    ...(issues.get(p.key) as IssueLinks),
    after: after.get(p.key) ?? [],
    before: before.get(p.key) ?? [],
    waitingPRs: [...reachable([p.key], (n) => before.get(n) ?? [])].sort(byKey)
  }]))
}
