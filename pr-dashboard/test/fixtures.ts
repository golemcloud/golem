import { compute } from "../src/compute/Compute.ts"
import type { AppConfig } from "../src/domain/Config.ts"
import type { LinearIssue, PrSource, Schedule } from "../src/domain/Inputs.ts"
import type { StoredNotes } from "../src/domain/Notes.ts"

// A small world for compute: one repository, one track, Linear blocker chains and a PR builder.

export const config: AppConfig = {
  org: "golemcloud",
  linearTeam: "GOL",
  repositories: [{ name: "golem", maintenanceBranches: ["1.6.x"] }],
  extraProjects: {},
  reviewRules: [{
    id: "executor",
    name: "Executor",
    reviewer: "vigoo",
    repos: ["golem"],
    paths: ["golem-worker-executor/"],
    minLines: 150,
    minShare: 0.3
  }]
}

const schedule: Schedule = {
  checkedAt: "2026-12-14",
  phases: {},
  edges: [],
  projects: {
    "53": {
      ref: "5.3",
      slug: "caller-to-agent-authorization-abc123",
      phases: [],
      open: 10,
      total: 10,
      done: 0,
      plan: null
    }
  },
  issuePhase: {}
}

const issue = (
  id: string,
  blocks: Array<string> = [],
  blockedBy: Array<string> = [],
  statusType = "unstarted"
): LinearIssue => ({
  id,
  title: id,
  status: statusType === "completed" ? "Done" : "Todo",
  statusType,
  project: "Caller-to-agent authorization",
  projectSlug: "abc123",
  blocks,
  blockedBy
})

interface PrSpec {
  readonly number: number
  readonly title: string
  readonly head: string
  readonly base?: string
  readonly author?: string
  readonly approvedBy?: string
  readonly ci?: string | null
  readonly files?: Array<[string, number]>
}
export const pr = (s: PrSpec): PrSource => {
  const author = s.author ?? "alice"
  const commit = {
    oid: `c${s.number}`,
    committedDate: "2026-12-10T00:00:00Z",
    statusCheckRollup: s.ci === null ? null : { state: s.ci ?? "SUCCESS" }
  }
  return {
    repo: "golem",
    details: {
      number: s.number,
      title: s.title,
      body: "",
      isDraft: false,
      url: `https://github.com/golemcloud/golem/pull/${s.number}`,
      createdAt: "2026-12-01T00:00:00Z",
      updatedAt: "2026-12-10T00:00:00Z",
      baseRefName: s.base ?? "main",
      headRefName: s.head,
      mergeStateStatus: "CLEAN",
      additions: 100,
      deletions: 0,
      author: { login: author },
      commits: { totalCount: 1, nodes: [{ commit }] },
      reviews: {
        nodes: s.approvedBy === undefined
          ? []
          : [{
            author: { login: s.approvedBy },
            state: "APPROVED",
            submittedAt: "2026-12-11T00:00:00Z",
            commit: { oid: commit.oid }
          }]
      },
      reviewThreads: { nodes: [] },
      comments: { nodes: [] }
    },
    files: (s.files ?? [["src/a.rs", 100]]).map(([path, additions]) => ({
      path,
      additions,
      deletions: 0
    }))
  }
}

// GOL-101 blocks GOL-102, which blocks GOL-103 and GOL-104.
export const linear: Record<string, LinearIssue> = {
  "GOL-101": issue("GOL-101", ["GOL-102"]),
  "GOL-102": issue("GOL-102", ["GOL-103", "GOL-104"], ["GOL-101"]),
  "GOL-103": issue("GOL-103", [], ["GOL-102"]),
  "GOL-104": issue("GOL-104", [], ["GOL-102"]),
  "GOL-109": issue("GOL-109"),
  // GOL-110 blocks eight issues that nothing else blocks.
  "GOL-110": issue("GOL-110", [
    "GOL-111",
    "GOL-112",
    "GOL-113",
    "GOL-114",
    "GOL-115",
    "GOL-116",
    "GOL-117",
    "GOL-118"
  ]),
  ...Object.fromEntries(
    [111, 112, 113, 114, 115, 116, 117, 118].map((
      n
    ) => [`GOL-${n}`, issue(`GOL-${n}`, [], ["GOL-110"])])
  )
}

export const run = (
  prs: ReadonlyArray<PrSource>,
  links: Readonly<Record<string, ReadonlyArray<string>>> = {},
  notes: Readonly<Record<string, StoredNotes>> = {}
) =>
  compute({
    config,
    prs,
    linear,
    schedule,
    links,
    notes,
    computedAt: "2026-12-14T00:00:00Z",
    inputHash: "h",
    sources: { github: null, linear: null, planning: null }
  })
