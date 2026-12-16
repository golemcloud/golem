import type { PrSource } from "../domain/Inputs.ts"
import { byKey } from "./util.ts"

// The review facts of one PR, read from its GitHub details.

export interface ReviewerState {
  n: number
  state: string | null
}

export interface Pr {
  readonly key: string
  readonly num: number
  readonly repo: string
  readonly title: string
  readonly author: string
  readonly draft: boolean
  readonly base: string
  readonly head: string
  readonly createdAt: string
  readonly additions: number
  readonly deletions: number
  readonly mergeState: string
  readonly ci: string | null
  readonly reviewers: Readonly<Record<string, ReviewerState>>
  readonly reviewEvents: number
  readonly lastReview: string | null
  readonly commitsSince: number | null
  // Exact when the reviewed commit is still in history; null after a force push; undefined without a review.
  readonly commitsAfterReviewedHead: number | null | undefined
  readonly threads: number
  readonly openThreadsCurrent: number
  readonly summary: string
  readonly body: string
  readonly files: PrSource["files"]
}

type Details = PrSource["details"]

interface ReviewEvent {
  readonly who: string
  readonly at: string
  readonly kind: "review" | "comment" | "thread"
  readonly state?: string
}

const BOTS = new Set(["netlify", "github-actions", "blacksmith-sh", "coderabbitai", "dependabot"])

const isHuman = (login: string | undefined): login is string =>
  login !== undefined && !BOTS.has(login) && !login.endsWith("[bot]")

// Reviews, comments and review-thread comments by anyone but the author and bots, oldest first.
const reviewEvents = (p: Details, author: string): Array<ReviewEvent> => {
  const byOther = (who: string | undefined): who is string => isHuman(who) && who !== author

  const reviews = p.reviews.nodes.flatMap((r): Array<ReviewEvent> => {
    const who = r.author?.login
    return byOther(who) && r.submittedAt !== null
      ? [{ who, at: r.submittedAt, kind: "review", state: r.state }]
      : []
  })
  const comments = p.comments.nodes.flatMap((c): Array<ReviewEvent> => {
    const who = c.author?.login
    return byOther(who) ? [{ who, at: c.createdAt, kind: "comment" }] : []
  })
  const threads = p.reviewThreads.nodes.flatMap((t) =>
    t.comments.nodes.flatMap((c): Array<ReviewEvent> => {
      const who = c.author?.login
      return byOther(who) ? [{ who, at: c.createdAt, kind: "thread" }] : []
    })
  )

  return [...reviews, ...comments, ...threads].sort((a, b) =>
    byKey(a.at, b.at) || byKey(a.who, b.who)
  )
}

// A reviewer's state is that of their latest review that is more than a comment, or COMMENTED when
// all their reviews are comments.
const reviewerStates = (events: ReadonlyArray<ReviewEvent>): Record<string, ReviewerState> => {
  const reviewers: Record<string, ReviewerState> = {}
  for (const e of events) {
    const r = (reviewers[e.who] ??= { n: 0, state: null })
    r.n++
    if (e.kind !== "review") continue
    if (e.state !== "COMMENTED") r.state = e.state ?? null
    else if (r.state === null) r.state = "COMMENTED"
  }
  return reviewers
}

const commitsAfterReviewedHead = (
  p: Details,
  author: string,
  commits: ReadonlyArray<{ readonly oid: string }>
): number | null | undefined => {
  const reviewedOids = p.reviews.nodes
    .filter((r) =>
      isHuman(r.author?.login) && r.author?.login !== author && r.commit !== null &&
      r.submittedAt !== null
    )
    .sort((a, b) => byKey(a.submittedAt ?? "", b.submittedAt ?? ""))
    .map((r) => r.commit?.oid ?? "")
  const lastReviewedOid = reviewedOids.at(-1)
  if (lastReviewedOid === undefined) return undefined

  const idx = commits.findIndex((c) => c.oid === lastReviewedOid)
  return idx >= 0 ? commits.length - 1 - idx : null
}

// The first prose paragraph of the description, without HTML comments, headings, tables or ticket links.
const summaryOf = (body: string): string => {
  const summary = body
    .replace(/<!--[\s\S]*?-->/g, "")
    .split(/\n\s*\n/)
    .map((s) => s.trim())
    .find((s) =>
      s !== "" && !s.startsWith("#") && !s.startsWith("|") &&
      !/^(closes|fixes|resolves|linear)/i.test(s)
    ) ?? ""
  return summary.length > 400 ? `${summary.slice(0, 397).replace(/\s+\S*$/, "")}…` : summary
}

export const summarize = ({ repo, details: p, files }: PrSource): Pr => {
  const author = p.author?.login ?? "ghost"
  const events = reviewEvents(p, author)
  const lastReview = events.at(-1)?.at ?? null
  const commits = p.commits.nodes.map((n) => n.commit)

  return {
    key: `${repo}#${p.number}`,
    num: p.number,
    repo,
    title: p.title,
    author,
    draft: p.isDraft,
    base: p.baseRefName,
    head: p.headRefName,
    createdAt: p.createdAt,
    additions: p.additions,
    deletions: p.deletions,
    mergeState: p.mergeStateStatus,
    ci: commits.at(-1)?.statusCheckRollup?.state ?? null,
    reviewers: reviewerStates(events),
    reviewEvents: events.length,
    lastReview,
    commitsSince: lastReview === null
      ? null
      : commits.filter((c) => c.committedDate > lastReview).length,
    commitsAfterReviewedHead: commitsAfterReviewedHead(p, author, commits),
    threads: p.reviewThreads.nodes.length,
    openThreadsCurrent: p.reviewThreads.nodes.filter((t) => !t.isResolved && !t.isOutdated).length,
    summary: summaryOf(p.body),
    body: p.body,
    files
  }
}
