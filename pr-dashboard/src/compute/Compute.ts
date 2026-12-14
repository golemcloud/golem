import type { AppConfig } from "../domain/Config.ts"
import type {
  Action,
  Dashboard,
  Mode,
  ModeStats,
  Phase,
  ReviewerLoad,
  Row,
  RuleStatus,
  Sources,
  Track
} from "../domain/Dashboard.ts"
import type { LinearIssue, PrSource, Schedule } from "../domain/Inputs.ts"

// The whole ranking as one pure function of its inputs. It ports the prototype's gh_summary.mjs and
// build_data.mjs; ties always break on the PR key, so equal inputs give the same order.

export interface ComputeInput {
  readonly config: AppConfig
  readonly prs: ReadonlyArray<PrSource>
  readonly linear: Readonly<Record<string, LinearIssue>>
  readonly schedule: Schedule
  readonly computedAt: string
  readonly inputHash: string
  readonly sources: Sources
}

const BOTS = new Set(["netlify", "github-actions", "blacksmith-sh", "coderabbitai", "dependabot"])
const isHuman = (login: string | undefined): login is string =>
  login !== undefined && !BOTS.has(login) && !login.endsWith("[bot]")
const byKey = (a: string, b: string) => (a < b ? -1 : a > b ? 1 : 0)
const uniq = <A>(xs: Iterable<A>): Array<A> => [...new Set(xs)]

// A rule path is a prefix ("cli/") or a glob ("**/Cargo.toml", "sdks/*/src/**").
export const pathMatcher = (glob: string): (file: string) => boolean => {
  if (!/[*?]/.test(glob)) return (file) => file.startsWith(glob)
  // "**/" matches any number of directories, "**" anything, "*" within one segment, "?" one character.
  const source = glob.split(/(\*\*\/|\*\*|\*|\?)/).map((part) =>
    part === "**/"
      ? "(?:.*/)?"
      : part === "**"
      ? ".*"
      : part === "*"
      ? "[^/]*"
      : part === "?"
      ? "[^/]"
      : part.replace(/[.+^${}()|[\]\\]/g, "\\$&")
  ).join("")
  const re = new RegExp(`^${source}$`)
  return (file) => re.test(file)
}

const ticketIds = (text: string): Array<string> =>
  uniq([...text.matchAll(/gol[-_ ]?(\d{2,5})/gi)].map((m) => `GOL-${m[1]}`))

interface ReviewerState {
  n: number
  state: string | null
}

interface Pr {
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
  readonly commitsAfterReviewedHead: number | null | undefined
  readonly threads: number
  readonly openThreadsCurrent: number
  readonly summary: string
  readonly body: string
  readonly files: PrSource["files"]
}

// Review state from reviews, comments and review-thread comments by anyone but the author and bots.
const summarize = ({ repo, details: p, files }: PrSource): Pr => {
  const author = p.author?.login ?? "ghost"
  const events: Array<
    { who: string; at: string; kind: "review" | "comment" | "thread"; state?: string }
  > = []
  for (const r of p.reviews.nodes) {
    const who = r.author?.login
    if (isHuman(who) && who !== author && r.submittedAt !== null) {
      events.push({ who, at: r.submittedAt, kind: "review", state: r.state })
    }
  }
  for (const c of p.comments.nodes) {
    const who = c.author?.login
    if (isHuman(who) && who !== author) events.push({ who, at: c.createdAt, kind: "comment" })
  }
  for (const t of p.reviewThreads.nodes) {
    for (const c of t.comments.nodes) {
      const who = c.author?.login
      if (isHuman(who) && who !== author) events.push({ who, at: c.createdAt, kind: "thread" })
    }
  }
  events.sort((a, b) => byKey(a.at, b.at) || byKey(a.who, b.who))
  const reviewers: Record<string, ReviewerState> = {}
  for (const e of events) {
    const r = (reviewers[e.who] ??= { n: 0, state: null })
    r.n++
    if (e.kind === "review" && e.state !== "COMMENTED") r.state = e.state ?? null
    else if (e.kind === "review" && r.state === null) r.state = "COMMENTED"
  }
  const lastReview = events.at(-1)?.at ?? null
  const commits = p.commits.nodes.map((n) => n.commit)
  const lastCommit = commits.at(-1)
  const reviewedOids = p.reviews.nodes
    .filter((r) =>
      isHuman(r.author?.login) && r.author?.login !== author && r.commit !== null &&
      r.submittedAt !== null
    )
    .sort((a, b) => byKey(a.submittedAt ?? "", b.submittedAt ?? ""))
    .map((r) => r.commit?.oid ?? "")
  const lastReviewedOid = reviewedOids.at(-1)
  const idx = lastReviewedOid === undefined
    ? -1
    : commits.findIndex((c) => c.oid === lastReviewedOid)
  const body = p.body.replace(/<!--[\s\S]*?-->/g, "")
  const summary = body
    .split(/\n\s*\n/)
    .map((s) => s.trim())
    .find((s) =>
      s !== "" && !s.startsWith("#") && !s.startsWith("|") &&
      !/^(closes|fixes|resolves|linear)/i.test(s)
    ) ?? ""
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
    ci: lastCommit?.statusCheckRollup?.state ?? null,
    reviewers,
    reviewEvents: events.length,
    lastReview,
    commitsSince: lastReview === null
      ? null
      : commits.filter((c) => c.committedDate > lastReview).length,
    // Exact when the reviewed commit is still in history; null after a force push; undefined without a review.
    commitsAfterReviewedHead: lastReviewedOid === undefined
      ? undefined
      : idx >= 0
      ? commits.length - 1 - idx
      : null,
    threads: p.reviewThreads.nodes.length,
    openThreadsCurrent: p.reviewThreads.nodes.filter((t) => !t.isResolved && !t.isOutdated).length,
    summary: summary.length > 400 ? `${summary.slice(0, 397).replace(/\s+\S*$/, "")}…` : summary,
    body: p.body,
    files
  }
}

const CLOSED = new Set(["completed", "canceled", "duplicate"])
const EFFORT: Record<Action, number> = {
  required: 0.8,
  merge: 1,
  "merge-after-base": 0.9,
  conflicts: 0.7,
  "re-review": 0.8,
  review: 0.6,
  author: 0.3,
  draft: 0.12
}
const TIER: Record<Action, number> = {
  merge: 2000,
  "merge-after-base": 2000,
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
  "re-review",
  "review",
  "conflicts",
  "required"
]

export const compute = (input: ComputeInput): Dashboard => {
  const { config, linear: lin, schedule: sched } = input
  const maint = new Map(config.repositories.map((r) => [r.name, r.maintenanceBranches]))
  const rules = config.reviewRules.map((rule) => {
    const matchers = (rule.paths ?? []).map(pathMatcher)
    return {
      rule,
      match: matchers.length === 0 ? () => true : (f: string) => matchers.some((m) => m(f))
    }
  })

  // Track of a Linear project: its schedule entry, found by the project slug, or a configured extra project.
  const projectNum = new Map<string, number>()
  for (const issue of Object.values(lin)) {
    if (issue.project === null || projectNum.has(issue.project)) continue
    const slug = issue.projectSlug
    const hit = slug === null
      ? undefined
      : Object.entries(sched.projects).find(([, p]) =>
        p.slug === slug || p.slug.endsWith(`-${slug}`)
      )
    const num = hit !== undefined ? Number(hit[0]) : config.extraProjects[issue.project]
    if (num !== undefined) projectNum.set(issue.project, num)
  }
  const trackOf = (name: string | null): Omit<Track, "prs" | "unblocked"> => {
    const num = name === null ? undefined : projectNum.get(name)
    if (num === undefined) {
      return {
        key: name ?? "Other",
        ref: null,
        name: name ?? "Other",
        g2: false,
        open: null,
        slug: null
      }
    }
    const p = sched.projects[String(num)]
    return {
      key: `P${num}`,
      ref: p?.ref ?? null,
      name: name ?? "Other",
      g2: true,
      open: p?.open ?? null,
      slug: p?.slug ?? null
    }
  }
  const issue = (id: string): LinearIssue | undefined => lin[id]
  const isOpen = (id: string) => {
    const i = issue(id)
    return i !== undefined && !CLOSED.has(i.statusType)
  }
  const trackKey = (id: string) => trackOf(issue(id)?.project ?? null).key

  const prs = input.prs.map(summarize).sort((a, b) => byKey(a.key, b.key))
  const byNum = new Map(prs.map((p) => [p.key, p]))
  const isMaintBase = (p: Pr) => (maint.get(p.repo) ?? []).includes(p.base)

  // Primary tickets: IDs in the title or branch; else IDs in the body, except for maintenance branches.
  const tickets = new Map<string, Array<string>>()
  for (const p of prs) {
    let ids = ticketIds(`${p.title} ${p.head}`)
    if (ids.length === 0 && !isMaintBase(p)) ids = ticketIds(p.body)
    tickets.set(p.key, ids.filter((t) => issue(t) !== undefined))
  }
  const ticketsOf = (p: Pr) => tickets.get(p.key) ?? []

  // A PR is stacked when its base is another open PR's head branch in the same repository. Fork heads
  // named like a base branch never stack.
  const byHead = new Map<string, string>()
  for (const p of prs) {
    if (!["main", "master", ...(maint.get(p.repo) ?? [])].includes(p.head)) {
      byHead.set(`${p.repo}:${p.head}`, p.key)
    }
  }
  const baseOf = (p: Pr) => {
    const b = byHead.get(`${p.repo}:${p.base}`)
    return b === p.key ? undefined : b
  }
  const ticketPRs = new Map<string, Array<string>>()
  for (const p of prs) {
    for (const t of ticketsOf(p)) ticketPRs.set(t, [...(ticketPRs.get(t) ?? []), p.key])
  }

  interface Derived {
    downstream: Array<string>
    direct: Array<string>
    ready: Array<string>
    blockers: Array<{ id: string; status: string; prs: Array<string> }>
    ownTracks: Array<string>
    phase: string | null
    hardEdges: Array<string>
    after: Array<{ n: string; why: string }>
    before: Array<string>
    waitingPRs: Array<string>
    approved: boolean
    action: Action
    newCommits: number | "rebased" | null
    rules: Array<Row["rules"][number]>
    mismatches: Array<string>
    note: string | null
    maintenance: boolean
  }
  const d = new Map<string, Derived>()
  const D = (p: Pr | string): Derived => d.get(typeof p === "string" ? p : p.key) as Derived

  for (const p of prs) {
    const own = ticketsOf(p)
    const T = new Set(own)
    // Downstream: open issues reachable through "blocks" from the PR's open tickets.
    const seen = new Set<string>()
    const queue = own.filter(isOpen)
    while (queue.length > 0) {
      const next = queue.shift() as string
      for (const b of issue(next)?.blocks ?? []) {
        if (!seen.has(b) && !T.has(b)) {
          seen.add(b)
          queue.push(b)
        }
      }
    }
    const downstream = [...seen].filter(isOpen).sort(byKey)
    const direct = uniq(own.filter(isOpen).flatMap((t) => issue(t)?.blocks ?? [])).filter((x) =>
      !T.has(x) && isOpen(x)
    ).sort(byKey)
    const ready = direct.filter((x) =>
      (issue(x)?.blockedBy ?? []).every((b) => T.has(b) || !isOpen(b))
    )
    const blockers = uniq(own.flatMap((t) => issue(t)?.blockedBy ?? []))
      .filter((b) => !T.has(b) && isOpen(b))
      .sort(byKey)
      .map((b) => ({
        id: b,
        status: issue(b)?.status ?? "",
        prs: (ticketPRs.get(b) ?? []).filter((n) => n !== p.key)
      }))
    const ownTracks = uniq(own.map(trackKey))
    const phase = own.map((t) => sched.issuePhase[t]).find((x) => x !== undefined) ?? (() => {
      const tr = trackOf(issue(own[0] ?? "")?.project ?? null)
      const phases = tr.g2 ? sched.projects[tr.key.slice(1)]?.phases : undefined
      return phases?.length === 1 ? phases[0] ?? null : null
    })()
    const hardEdges = phase === null
      ? []
      : sched.edges.filter((e) => e.from === phase && e.hard).map((e) => e.to)
    d.set(p.key, {
      downstream,
      direct,
      ready,
      blockers,
      ownTracks,
      phase,
      hardEdges,
      after: [],
      before: [],
      waitingPRs: [],
      approved: false,
      action: "review",
      newCommits: null,
      rules: [],
      mismatches: [],
      note: null,
      maintenance: false
    })
  }

  // PR-to-PR prerequisites: a stacked base branch, or a Linear "blocked by" ticket carried by another open PR.
  for (const p of prs) {
    const pre = new Map<string, string>()
    const base = baseOf(p)
    if (base !== undefined) pre.set(base, "stacked on its branch")
    for (const b of D(p).blockers) {
      for (const n of b.prs) {
        if (!pre.has(n)) {
          pre.set(
            n,
            `${b.id} blocks ${ticketsOf(p).find((t) => issue(t)?.blockedBy.includes(b.id)) ?? ""}`
          )
        }
      }
    }
    D(p).after = [...pre].map(([n, why]) => ({ n, why }))
  }
  for (const p of prs) {
    D(p).before = prs.filter((o) => D(o).after.some((a) => a.n === p.key)).map((o) => o.key)
  }
  for (const p of prs) {
    const seen = new Set<string>()
    const queue = [p.key]
    while (queue.length > 0) {
      for (const n of D(queue.shift() as string).before) {
        if (!seen.has(n)) {
          seen.add(n)
          queue.push(n)
        }
      }
    }
    D(p).waitingPRs = [...seen].sort(byKey)
  }

  // Next action for the reviewer or author.
  for (const p of prs) {
    const x = D(p)
    const states = Object.values(p.reviewers).map((r) => r.state)
    const approved = states.includes("APPROVED") && !states.includes("CHANGES_REQUESTED")
    const reviewed = p.reviewEvents > 0
    const newCommits = p.commitsAfterReviewedHead === null
      ? "rebased" as const
      : (p.commitsAfterReviewedHead ?? p.commitsSince ?? 0)
    const fresh = reviewed && (newCommits === "rebased" || newCommits > 0)
    let action: Action
    if (p.draft) action = "draft"
    else if (p.ci === "FAILURE") action = "author"
    else if (approved && !fresh && p.openThreadsCurrent === 0) {
      action = p.mergeState === "DIRTY" ? "conflicts" : "merge"
    } else if (fresh) action = "re-review"
    else if (!reviewed) action = "review"
    else action = "author"
    if (action === "merge" && baseOf(p) !== undefined) action = "merge-after-base"
    x.approved = approved
    x.action = action
    x.newCommits = reviewed ? newCommits : null
  }

  // Required reviewers: a rule applies when the PR changes at least minLines lines under its paths, or
  // at least minShare of the PR's lines and 50 lines.
  for (const p of prs) {
    const x = D(p)
    const total = p.files.reduce((s, f) => s + f.additions + f.deletions, 0) || 1
    for (const { rule, match } of rules) {
      if (rule.repos !== undefined && !rule.repos.includes(p.repo)) continue
      if (rule.authors !== undefined && !rule.authors.includes(p.author)) continue
      if (rule.titlePattern !== undefined && !new RegExp(rule.titlePattern, "i").test(p.title)) {
        continue
      }
      const lines = p.files.filter((f) => match(f.path)).reduce(
        (s, f) => s + f.additions + f.deletions,
        0
      )
      if (!(lines >= rule.minLines || (lines / total >= rule.minShare && lines >= 50))) continue
      const rv = p.reviewers[rule.reviewer]
      const stale = x.newCommits === "rebased" || (x.newCommits ?? 0) > 0
      const status: RuleStatus = p.author === rule.reviewer
        ? "author"
        : rv?.state === "APPROVED"
        ? (stale ? "stale" : "ok")
        : rv !== undefined
        ? "commented"
        : "missing"
      x.rules.push({
        id: rule.id,
        reviewer: rule.reviewer,
        lines,
        share: Math.round((100 * lines) / total),
        status
      })
    }
    const pending = x.rules.some((r) => r.status !== "ok" && r.status !== "author")
    if (pending && ["merge", "merge-after-base", "conflicts"].includes(x.action)) {
      x.action = "required"
    }
  }

  // Ticket and PR state that disagree.
  for (const p of prs) {
    const x = D(p)
    for (const t of ticketsOf(p)) {
      const i = issue(t)
      if (i === undefined) continue
      if (i.statusType === "completed" || i.statusType === "canceled") {
        x.mismatches.push(`${t} is already ${i.status}, but the PR is still open`)
      } else if (!p.draft && (i.statusType === "backlog" || i.statusType === "unstarted")) {
        x.mismatches.push(`${t} is still ${i.status}, but the PR is ready for review`)
      } else if (p.draft && i.status === "In Review") {
        x.mismatches.push(`${t} is In Review, but the PR is a draft`)
      }
    }
    if (!p.draft && x.approved && ticketsOf(p).some((t) => issue(t)?.status === "In Progress")) {
      x.mismatches.push("The PR is approved, but its ticket is still In Progress")
    }
    if (/main validation/i.test(p.title)) {
      x.note = "Fixes Main validation, which every merged PR depends on."
    }
    x.maintenance = isMaintBase(p) ||
      (maint.get(p.repo) ?? []).some((b) => p.title.includes(b.replace(/\.x$/, "")))
  }

  const deps: Record<Mode, (p: Pr) => { issues: Array<string>; prs: Array<string> }> = {
    t: (p) => ({ issues: D(p).downstream, prs: D(p).waitingPRs }),
    d: (p) => ({ issues: D(p).direct, prs: D(p).before })
  }
  const trackCounts = (ids: Iterable<string>) => {
    const out: Record<string, number> = {}
    for (const id of ids) {
      const k = trackKey(id)
      out[k] = (out[k] ?? 0) + 1
    }
    return out
  }

  const modeResult = {} as Record<
    Mode,
    {
      order: Array<string>
      headline: Dashboard["modes"]["t"]["headline"]
      unblocked: Record<string, number>
      perPR: Record<string, ModeStats>
    }
  >
  for (const mode of ["t", "d"] as const) {
    const dep = deps[mode]
    const prio = new Map<string, number>()
    for (const p of prs) {
      const x = D(p)
      const { issues, prs: dependents } = dep(p)
      const earliest = x.phase === null ? 8 : sched.phases[x.phase]?.from ?? 8
      let value = 3 * x.ready.length + 4 * Math.log2(1 + issues.length) + 6 * dependents.length +
        2 * x.hardEdges.length + (x.phase === null ? 0 : Math.max(0, 8 - earliest))
      if (x.note !== null) value += 40
      const effort = EFFORT[x.action]
      const tier = x.note !== null ? 3000 : TIER[x.action]
      prio.set(
        p.key,
        tier + (value + 2) * effort * (p.additions + p.deletions > 4000 ? 0.85 : 1) +
          (x.maintenance ? 3 * effort : 0)
      )
    }
    // Highest priority first, but never before a prerequisite (Kahn's algorithm over "after"). A base PR
    // inherits the priority of the most valuable PR waiting on it, so it rises with its stack.
    const eff = (n: string) =>
      Math.max(
        prio.get(n) ?? 0,
        ...dep(byNum.get(n) as Pr).prs.map((w) => (prio.get(w) ?? 0) * 0.95)
      )
    const order: Array<string> = []
    const remaining = new Set(prs.map((p) => p.key))
    while (remaining.size > 0) {
      const avail = [...remaining].filter((n) => D(n).after.every((a) => !remaining.has(a.n)))
      const pick = (avail.length > 0 ? avail : [...remaining]).sort((a, b) =>
        eff(b) - eff(a) || byKey(a, b)
      )[0] as string
      order.push(pick)
      remaining.delete(pick)
    }
    const top = order.map((n) => byNum.get(n) as Pr).filter((p) => ACTIONABLE.includes(D(p).action))
      .slice(0, 10)
    const topIssues = new Set(top.flatMap((p) => dep(p).issues))
    modeResult[mode] = {
      order,
      headline: {
        prs: top.length,
        ready: new Set(top.flatMap((p) => D(p).ready)).size,
        downstream: topIssues.size,
        tracks: Object.keys(trackCounts(topIssues)).length
      },
      unblocked: trackCounts(new Set(prs.flatMap((p) => dep(p).issues))),
      perPR: Object.fromEntries(
        prs.map((
          p
        ) => [p.key, { n: dep(p).issues.length, t: trackCounts(dep(p).issues), w: dep(p).prs }])
      )
    }
  }

  const tracks: Record<string, Track> = {}
  for (const p of prs) {
    for (const k of [...D(p).ownTracks, ...Object.keys(modeResult.t.perPR[p.key]?.t ?? {})]) {
      if (tracks[k] !== undefined) continue
      const any = Object.values(lin).find((i) => trackOf(i.project).key === k)
      tracks[k] = { ...trackOf(any?.project ?? null), prs: [], unblocked: { t: 0, d: 0 } }
    }
  }
  for (const [k, t] of Object.entries(tracks)) {
    tracks[k] = {
      ...t,
      prs: prs.filter((p) => D(p).ownTracks.includes(k)).map((p) => p.key),
      unblocked: { t: modeResult.t.unblocked[k] ?? 0, d: modeResult.d.unblocked[k] ?? 0 }
    }
  }

  const rows: Array<Row> = modeResult.t.order.map((n) => {
    const p = byNum.get(n) as Pr
    const x = D(p)
    return {
      n,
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
      action: x.action,
      approved: x.approved,
      maintenance: x.maintenance,
      note: x.note,
      reviewers: Object.entries(p.reviewers).map(([who, r]) => ({ who, state: r.state })),
      lastReview: p.lastReview?.slice(0, 13) ?? null,
      newCommits: x.newCommits,
      rules: x.rules,
      mismatches: x.mismatches,
      openThreads: p.openThreadsCurrent,
      threads: p.threads,
      tickets: ticketsOf(p).map((t) => ({
        id: t,
        title: issue(t)?.title ?? "",
        status: issue(t)?.status ?? "",
        statusType: issue(t)?.statusType ?? ""
      })),
      ownTracks: x.ownTracks,
      phase: x.phase,
      hardEdges: x.hardEdges,
      after: x.after,
      before: x.before,
      m: { t: modeResult.t.perPR[n] as ModeStats, d: modeResult.d.perPR[n] as ModeStats },
      direct: x.direct
        .map((
          id
        ): [string, string, string, boolean] => [
          id,
          issue(id)?.title ?? "",
          trackKey(id),
          x.ready.includes(id)
        ])
        .sort((a, b) => Number(b[3]) - Number(a[3]) || byKey(a[0], b[0]))
        .slice(0, 10),
      directCount: x.direct.length,
      readyCount: x.ready.length,
      blockers: x.blockers,
      summary: p.summary
    }
  })

  const usedPhases = new Set(
    rows.flatMap((r) => [r.phase, ...r.hardEdges]).filter((x): x is string => x !== null)
  )
  const phases: Record<string, Phase> = {}
  for (const [k, v] of Object.entries(sched.phases)) {
    if (usedPhases.has(k)) {
      phases[k] = { owner: v.owner, title: v.title, label: v.label, from: v.from, units: v.units }
    }
  }

  const load = new Map<
    string,
    {
      who: string
      waiting: Array<string>
      required: Array<string>
      approved: number
      active: number
    }
  >()
  const L = (who: string) => {
    const existing = load.get(who)
    if (existing !== undefined) return existing
    const fresh = { who, waiting: [], required: [], approved: 0, active: 0 }
    load.set(who, fresh)
    return fresh
  }
  for (const p of prs) {
    for (const [who, r] of Object.entries(p.reviewers)) {
      const l = L(who)
      l.active++
      if (r.state === "APPROVED") l.approved++
      if (D(p).action === "re-review") l.waiting.push(p.key)
    }
    for (const r of D(p).rules) {
      if (!p.draft && ["missing", "commented", "stale"].includes(r.status)) {
        L(r.reviewer).required.push(p.key)
      }
    }
  }
  const reviewerLoad: ReviewerLoad = {
    people: [...load.values()].sort((a, b) =>
      b.waiting.length + b.required.length - (a.waiting.length + a.required.length) ||
      b.active - a.active || byKey(a.who, b.who)
    ),
    unassigned: prs.filter((p) =>
      D(p).action === "review" && !D(p).rules.some((r) => r.status === "missing")
    ).map((p) => p.key)
  }

  return {
    computedAt: input.computedAt,
    inputHash: input.inputHash,
    sources: input.sources,
    scheduleCheckedAt: sched.checkedAt,
    tracks,
    phases,
    rules: config.reviewRules,
    repositories: config.repositories.map((r) => r.name),
    org: config.org,
    reviewerLoad,
    modes: {
      t: { order: modeResult.t.order, headline: modeResult.t.headline },
      d: { order: modeResult.d.order, headline: modeResult.d.headline }
    },
    rows
  }
}
