import type { AppConfig } from "../domain/Config.ts"
import type { Track } from "../domain/Dashboard.ts"
import type { LinearIssue, PrSource, Schedule } from "../domain/Inputs.ts"
import { type Pr, summarize } from "./PullRequest.ts"
import { byKey, uniq } from "./util.ts"

// Lookups that every compute step shares: the PRs, their Linear tickets and tracks, and their stacking.

export type TrackInfo = Omit<Track, "prs" | "unblocked">

export interface Context {
  readonly config: AppConfig
  readonly schedule: Schedule
  readonly linear: Readonly<Record<string, LinearIssue>>
  // Sorted by key.
  readonly prs: ReadonlyArray<Pr>
  readonly pr: (key: string) => Pr
  readonly issue: (id: string) => LinearIssue | undefined
  readonly isOpen: (id: string) => boolean
  readonly trackOf: (project: string | null) => TrackInfo
  readonly trackKey: (id: string) => string
  readonly ticketsOf: (p: Pr) => ReadonlyArray<string>
  // The open PRs that carry a ticket.
  readonly prsOfTicket: (id: string) => ReadonlyArray<string>
  // The open PR whose head branch this PR is based on.
  readonly baseOf: (p: Pr) => string | undefined
  readonly maintenanceBranches: (repo: string) => ReadonlyArray<string>
  readonly isMaintenanceBase: (p: Pr) => boolean
}

const CLOSED = new Set(["completed", "canceled", "duplicate"])

const ticketIds = (text: string): Array<string> =>
  uniq([...text.matchAll(/gol[-_ ]?(\d{2,5})/gi)].map((m) => `GOL-${m[1]}`))

// The schedule number of each Linear project: its schedule entry, found by the project slug, or a
// configured extra project.
const projectNumbers = (
  linear: Readonly<Record<string, LinearIssue>>,
  schedule: Schedule,
  config: AppConfig
): Map<string, number> => {
  const numbers = new Map<string, number>()
  for (const issue of Object.values(linear)) {
    if (issue.project === null || numbers.has(issue.project)) continue
    const slug = issue.projectSlug
    const hit = slug === null
      ? undefined
      : Object.entries(schedule.projects).find(([, p]) =>
        p.slug === slug || p.slug.endsWith(`-${slug}`)
      )
    const num = hit !== undefined ? Number(hit[0]) : config.extraProjects[issue.project]
    if (num !== undefined) numbers.set(issue.project, num)
  }
  return numbers
}

const otherTrack = (name: string | null): TrackInfo => ({
  key: name ?? "Other",
  ref: null,
  name: name ?? "Other",
  g2: false,
  open: null,
  slug: null
})

export const makeContext = (
  config: AppConfig,
  sources: ReadonlyArray<PrSource>,
  linear: Readonly<Record<string, LinearIssue>>,
  schedule: Schedule,
  links: Readonly<Record<string, ReadonlyArray<string>>>
): Context => {
  const numbers = projectNumbers(linear, schedule, config)
  const trackOf = (name: string | null): TrackInfo => {
    const num = name === null ? undefined : numbers.get(name)
    if (num === undefined) return otherTrack(name)
    const p = schedule.projects[String(num)]
    return {
      key: `P${num}`,
      ref: p?.ref ?? null,
      name: name ?? "Other",
      g2: true,
      open: p?.open ?? null,
      slug: p?.slug ?? null
    }
  }
  const issue = (id: string): LinearIssue | undefined => linear[id]
  const isOpen = (id: string) => {
    const i = issue(id)
    return i !== undefined && !CLOSED.has(i.statusType)
  }

  const prs = sources.map(summarize).sort((a, b) => byKey(a.key, b.key))
  const byNum = new Map(prs.map((p) => [p.key, p]))
  const maintenance = new Map(config.repositories.map((r) => [r.name, r.maintenanceBranches]))
  const maintenanceBranches = (repo: string) => maintenance.get(repo) ?? []
  const isMaintenanceBase = (p: Pr) => maintenanceBranches(p.repo).includes(p.base)

  // Primary tickets: IDs in the title or branch; else IDs in the body, except for maintenance
  // branches. Tickets that a person linked on the dashboard always count.
  const tickets = new Map(prs.map((p) => {
    let ids = ticketIds(`${p.title} ${p.head}`)
    if (ids.length === 0 && !isMaintenanceBase(p)) ids = ticketIds(p.body)
    return [p.key, uniq([...ids, ...(links[p.key] ?? [])]).filter((t) => issue(t) !== undefined)]
  }))
  const ticketsOf = (p: Pr) => tickets.get(p.key) ?? []
  const ticketPRs = new Map<string, Array<string>>()
  for (const p of prs) {
    for (const t of ticketsOf(p)) ticketPRs.set(t, [...(ticketPRs.get(t) ?? []), p.key])
  }

  // A PR is stacked when its base is another open PR's head branch in the same repository. Fork heads
  // named like a base branch never stack.
  const byHead = new Map<string, string>()
  for (const p of prs) {
    if (!["main", "master", ...maintenanceBranches(p.repo)].includes(p.head)) {
      byHead.set(`${p.repo}:${p.head}`, p.key)
    }
  }
  const baseOf = (p: Pr) => {
    const b = byHead.get(`${p.repo}:${p.base}`)
    return b === p.key ? undefined : b
  }

  return {
    config,
    schedule,
    linear,
    prs,
    pr: (key) => byNum.get(key) as Pr,
    issue,
    isOpen,
    trackOf,
    trackKey: (id) => trackOf(issue(id)?.project ?? null).key,
    ticketsOf,
    prsOfTicket: (id) => ticketPRs.get(id) ?? [],
    baseOf,
    maintenanceBranches,
    isMaintenanceBase
  }
}
