import { describe, expect, it } from "vitest"
import { pathMatcher } from "../src/compute/Compute.ts"
import type { PrSource } from "../src/domain/Inputs.ts"
import { pr, run } from "./fixtures.ts"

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

  it("ranks a linked ticket like one in the title, and drops suggestions once linked", () => {
    // #9 names no ticket; linking it to GOL-110 gives it eight downstream issues.
    const unlinked = pr({ number: 9, title: "speed things up", head: "speed" })
    const notes = {
      "golem#9": {
        tickets: {
          tickets: [{ id: "GOL-999", reason: "no such issue" }, { id: "GOL-110", reason: "same" }],
          thread: "T-1"
        }
      }
    }
    const before = run([prs[0] as PrSource, unlinked], {}, notes)
    expect(before.modes.t.order).toEqual(["golem#1", "golem#9"])
    const row = before.rows.find((r) => r.n === "golem#9")
    expect(row?.m.t.n).toBe(0)
    expect(row?.notes.suggestions.map((t) => t.id)).toEqual(["GOL-110"])

    const after = run([prs[0] as PrSource, unlinked], { "golem#9": ["GOL-110"] }, notes)
    expect(after.modes.t.order).toEqual(["golem#9", "golem#1"])
    const linked = after.rows.find((r) => r.n === "golem#9")
    expect(linked?.tickets.map((t) => t.id)).toEqual(["GOL-110"])
    expect(linked?.m.t.n).toBe(8)
    expect(linked?.notes).toMatchObject({ suggestions: [], linked: ["GOL-110"] })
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

  it("marks an approved PR ready to merge only once CI is green or it has no checks", () => {
    const states = [
      ["SUCCESS", "merge"],
      [null, "merge"],
      ["PENDING", "ci-running"],
      ["EXPECTED", "ci-running"],
      ["ERROR", "author"],
      ["FAILURE", "author"]
    ] as const
    states.forEach(([ci, action], i) => {
      const source = pr({ number: 20 + i, title: "fix", head: `ci${i}`, approvedBy: "bob", ci })
      expect([ci, run([source]).rows[0]?.action]).toEqual([ci, action])
    })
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
