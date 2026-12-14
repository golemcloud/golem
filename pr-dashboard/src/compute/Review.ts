import type { ReviewRule } from "../domain/Config.ts"
import type { Action, Row, RuleStatus } from "../domain/Dashboard.ts"
import type { LinearIssue } from "../domain/Inputs.ts"
import type { Context } from "./Context.ts"
import type { Pr } from "./PullRequest.ts"

// What has to happen next for each PR, and the review facts behind it.

export type NewCommits = number | "rebased" | null

export interface ReviewState {
  readonly approved: boolean
  readonly action: Action
  readonly newCommits: NewCommits
  readonly rules: Array<Row["rules"][number]>
  readonly mismatches: Array<string>
  readonly note: string | null
  readonly maintenance: boolean
}

// A rule path is a prefix ("cli/") or a glob ("**/Cargo.toml", "sdks/*/src/**").
// "**/" matches any number of directories, "**" anything, "*" within one segment, "?" one character.
const GLOB_PARTS = new Map([["**/", "(?:.*/)?"], ["**", ".*"], ["*", "[^/]*"], ["?", "[^/]"]])

export const pathMatcher = (glob: string): (file: string) => boolean => {
  if (!/[*?]/.test(glob)) return (file) => file.startsWith(glob)
  const source = glob
    .split(/(\*\*\/|\*\*|\*|\?)/)
    .map((part) => GLOB_PARTS.get(part) ?? part.replace(/[.+^${}()|[\]\\]/g, "\\$&"))
    .join("")
  const re = new RegExp(`^${source}$`)
  return (file) => re.test(file)
}

const ruleMatcher = (rule: ReviewRule): (file: string) => boolean => {
  const matchers = (rule.paths ?? []).map(pathMatcher)
  return matchers.length === 0 ? () => true : (f) => matchers.some((m) => m(f))
}

const hasNewCommits = (newCommits: NewCommits) => newCommits === "rebased" || (newCommits ?? 0) > 0

// CI states of GitHub's status rollup. No rollup means the PR has no checks, which counts as green,
// because pull requests to main run none. PENDING and EXPECTED mean checks are still to report.
const CI_RED = ["FAILURE", "ERROR"]
const ciGreen = (ci: string | null) => ci === null || ci === "SUCCESS"

const nextAction = (p: Pr, approved: boolean, fresh: boolean, reviewed: boolean): Action => {
  if (p.draft) return "draft"
  if (p.ci !== null && CI_RED.includes(p.ci)) return "author"
  if (approved && !fresh && p.openThreadsCurrent === 0) {
    if (p.mergeState === "DIRTY") return "conflicts"
    return ciGreen(p.ci) ? "merge" : "ci-running"
  }
  if (fresh) return "re-review"
  if (!reviewed) return "review"
  return "author"
}

const ruleStatus = (p: Pr, rule: ReviewRule, newCommits: NewCommits): RuleStatus => {
  if (p.author === rule.reviewer) return "author"
  const reviewer = p.reviewers[rule.reviewer]
  if (reviewer === undefined) return "missing"
  if (reviewer.state !== "APPROVED") return "commented"
  return hasNewCommits(newCommits) ? "stale" : "ok"
}

const ruleApplies = (rule: ReviewRule, p: Pr) =>
  (rule.repos === undefined || rule.repos.includes(p.repo)) &&
  (rule.authors === undefined || rule.authors.includes(p.author)) &&
  (rule.titlePattern === undefined || new RegExp(rule.titlePattern, "i").test(p.title))

const changedLines = (files: Pr["files"]) =>
  files.reduce((s, f) => s + f.additions + f.deletions, 0)

// Required reviewers: a rule applies when the PR changes at least minLines lines under its paths, or
// at least minShare of the PR's lines and 50 lines.
const matchingRules = (
  p: Pr,
  rules: ReadonlyArray<ReviewRule>,
  newCommits: NewCommits
): ReviewState["rules"] => {
  const total = changedLines(p.files) || 1
  return rules.flatMap((rule) => {
    if (!ruleApplies(rule, p)) return []
    const match = ruleMatcher(rule)
    const lines = changedLines(p.files.filter((f) => match(f.path)))
    if (!(lines >= rule.minLines || (lines / total >= rule.minShare && lines >= 50))) return []
    return [{
      id: rule.id,
      reviewer: rule.reviewer,
      lines,
      share: Math.round((100 * lines) / total),
      status: ruleStatus(p, rule, newCommits)
    }]
  })
}

const ticketMismatch = (t: string, i: LinearIssue, p: Pr): string | null => {
  if (i.statusType === "completed" || i.statusType === "canceled") {
    return `${t} is already ${i.status}, but the PR is still open`
  }
  if (!p.draft && (i.statusType === "backlog" || i.statusType === "unstarted")) {
    return `${t} is still ${i.status}, but the PR is ready for review`
  }
  if (p.draft && i.status === "In Review") return `${t} is In Review, but the PR is a draft`
  return null
}

// Ticket and PR states that disagree.
const mismatches = (ctx: Context, p: Pr, approved: boolean): Array<string> => {
  const tickets = ctx.ticketsOf(p).flatMap((t) => {
    const i = ctx.issue(t)
    const m = i === undefined ? null : ticketMismatch(t, i, p)
    return m === null ? [] : [m]
  })
  const inProgress = ctx.ticketsOf(p).some((t) => ctx.issue(t)?.status === "In Progress")
  return !p.draft && approved && inProgress
    ? [...tickets, "The PR is approved, but its ticket is still In Progress"]
    : tickets
}

const isMaintenance = (ctx: Context, p: Pr) =>
  ctx.isMaintenanceBase(p) ||
  ctx.maintenanceBranches(p.repo).some((b) => p.title.includes(b.replace(/\.x$/, "")))

// Commits since the last review: after the reviewed head when it is still in history, else after the
// last review's time.
const commitsToReview = (p: Pr): number | "rebased" =>
  p.commitsAfterReviewedHead === null
    ? "rebased"
    : (p.commitsAfterReviewedHead ?? p.commitsSince ?? 0)

const MERGEABLE: ReadonlyArray<Action> = ["merge", "merge-after-base", "ci-running", "conflicts"]

export const review = (ctx: Context, p: Pr): ReviewState => {
  const states = Object.values(p.reviewers).map((r) => r.state)
  const approved = states.includes("APPROVED") && !states.includes("CHANGES_REQUESTED")
  const reviewed = p.reviewEvents > 0
  const commits = commitsToReview(p)
  const newCommits = reviewed ? commits : null

  let action = nextAction(p, approved, reviewed && hasNewCommits(commits), reviewed)
  if (action === "merge" && ctx.baseOf(p) !== undefined) action = "merge-after-base"
  const rules = matchingRules(p, ctx.config.reviewRules, newCommits)
  const pending = rules.some((r) => r.status !== "ok" && r.status !== "author")
  if (pending && MERGEABLE.includes(action)) action = "required"

  return {
    approved,
    action,
    newCommits,
    rules,
    mismatches: mismatches(ctx, p, approved),
    note: /main validation/i.test(p.title)
      ? "Fixes Main validation, which every merged PR depends on."
      : null,
    maintenance: isMaintenance(ctx, p)
  }
}
