import { describe, expect, it } from "vitest"
import { compute, pathMatcher } from "../src/compute/Compute.ts"
import type { AppConfig } from "../src/domain/Config.ts"
import type { LinearIssue, PrSource, Schedule } from "../src/domain/Inputs.ts"

const config: AppConfig = {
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
  readonly files?: Array<[string, number]>
}
const pr = (s: PrSpec): PrSource => {
  const author = s.author ?? "alice"
  const commit = {
    oid: `c${s.number}`,
    committedDate: "2026-12-10T00:00:00Z",
    statusCheckRollup: { state: "SUCCESS" }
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
const linear: Record<string, LinearIssue> = {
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

const run = (prs: ReadonlyArray<PrSource>) =>
  compute({
    config,
    prs,
    linear,
    schedule,
    computedAt: "2026-12-14T00:00:00Z",
    inputHash: "h",
    sources: { github: null, linear: null, planning: null }
  })

describe("compute", () => {
  // #1 (GOL-101) is only under review, #2 is approved but stacked on #1's branch, #3 is approved and unrelated.
  const prs = [
    pr({ number: 1, title: "GOL-101: base", head: "base-branch" }),
    pr({
      number: 2,
      title: "GOL-109: stacked",
      head: "top-branch",
      base: "base-branch",
      approvedBy: "bob"
    }),
    pr({ number: 3, title: "unrelated", head: "other", approvedBy: "bob" })
  ]

  it("never ranks a stacked PR before its base, and lifts the base with its stack", () => {
    // #8 also needs a first review and frees more issues than #1 alone, so it would rank first without
    // the base inheriting the priority of the approved #2 stacked on it.
    const valuable = pr({ number: 8, title: "GOL-110: valuable", head: "valuable" })
    const order = run([...prs, valuable]).modes.t.order
    expect(order).toEqual(["golem#3", "golem#1", "golem#2", "golem#8"])
    const alone = run([prs[0] as PrSource, valuable]).modes.t.order
    expect(alone).toEqual(["golem#8", "golem#1"])
    const top = run(prs).rows.find((r) => r.n === "golem#2")
    expect(top?.action).toBe("merge-after-base")
    expect(top?.after).toEqual([{ n: "golem#1", why: "stacked on its branch" }])
  })

  it("counts transitive and direct downstream issues separately", () => {
    const base = run(prs).rows.find((r) => r.n === "golem#1")
    expect(base?.m.t.n).toBe(3)
    expect(base?.m.d.n).toBe(1)
    expect(base?.m.t.t).toEqual({ P53: 3 })
    expect(base?.readyCount).toBe(1)
  })

  it("keeps an approved PR out of ready to merge until the required reviewer approves", () => {
    const touching = pr({
      number: 4,
      title: "executor change",
      head: "exec",
      approvedBy: "bob",
      files: [["golem-worker-executor/src/x.rs", 200], ["docs/a.md", 10]]
    })
    const small = pr({
      number: 5,
      title: "small executor change",
      head: "exec2",
      approvedBy: "bob",
      files: [["golem-worker-executor/src/x.rs", 40], ["docs/a.md", 400]]
    })
    const byVigoo = pr({
      number: 6,
      title: "executor by owner",
      head: "exec3",
      author: "vigoo",
      approvedBy: "bob",
      files: [["golem-worker-executor/src/x.rs", 200]]
    })
    const rows = run([touching, small, byVigoo]).rows
    expect(rows.find((r) => r.n === "golem#4")?.action).toBe("required")
    expect(rows.find((r) => r.n === "golem#4")?.rules).toEqual([{
      id: "executor",
      reviewer: "vigoo",
      lines: 200,
      share: 95,
      status: "missing"
    }])
    // 40 lines is under both minLines and the 50-line floor of minShare.
    expect(rows.find((r) => r.n === "golem#5")?.action).toBe("merge")
    expect(rows.find((r) => r.n === "golem#6")?.action).toBe("merge")
  })

  it("gives the same dashboard whatever order the inputs arrive in", () => {
    expect(run([...prs].reverse())).toEqual(run(prs))
  })
})

describe("pathMatcher", () => {
  it("treats paths without wildcards as prefixes", () => {
    expect(pathMatcher("cli/")("cli/src/main.rs")).toBe(true)
    expect(pathMatcher("cli/")("golem-cli/src/main.rs")).toBe(false)
  })
  it("matches globs by path segment", () => {
    expect(pathMatcher("**/Cargo.toml")("Cargo.toml")).toBe(true)
    expect(pathMatcher("**/Cargo.toml")("a/b/Cargo.toml")).toBe(true)
    expect(pathMatcher("sdks/*/src/**")("sdks/rust/src/lib/x.rs")).toBe(true)
    expect(pathMatcher("sdks/*/src/**")("sdks/rust/extra/src/x.rs")).toBe(false)
    expect(pathMatcher("*.md")("docs/a.md")).toBe(false)
    expect(pathMatcher("a.?s")("a.rs")).toBe(true)
    expect(pathMatcher("a.?s")("axrs")).toBe(false)
  })
})
