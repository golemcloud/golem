import { describe, expect, it } from "vitest"
import { detail, findRow, order, work } from "../src/mcp/Answers.ts"
import { pr, run } from "./fixtures.ts"

// #1 (GOL-101) needs a first review, #2 is approved but stacked on #1, #3 is approved and unrelated.
const d = run([
  pr({ number: 1, title: "GOL-101: base", head: "base-branch" }),
  pr({ number: 2, title: "GOL-109: stacked", head: "top", base: "base-branch", approvedBy: "bob" }),
  pr({ number: 3, title: "unrelated", head: "other", approvedBy: "bob" })
])

describe("MCP answers", () => {
  it("finds a PR by key, bare number or GitHub URL, and nothing for an unknown one", () => {
    expect(findRow(d, "golem#2")?.n).toBe("golem#2")
    expect(findRow(d, "#2")?.n).toBe("golem#2")
    expect(findRow(d, "3")?.n).toBe("golem#3")
    expect(findRow(d, "https://github.com/golemcloud/golem/pull/1")?.n).toBe("golem#1")
    expect(findRow(d, "golem#99")).toBeNull()
    expect(findRow(d, "wasm-rquickjs#1")).toBeNull()
  })

  it("lists the page's order and applies the group filter and the limit", () => {
    expect(order(d, {}).prs.map((p) => [p.rank, p.pr])).toEqual([
      [1, "golem#3"],
      [2, "golem#1"],
      [3, "golem#2"]
    ])
    const ready = order(d, { filter: "merge" })
    expect(ready.prs.map((p) => p.pr)).toEqual(["golem#3", "golem#2"])
    expect(order(d, { limit: 1 })).toMatchObject({ total: 3, prs: [{ pr: "golem#3" }] })
    expect(order(d, { filter: "no-such-filter" }).total).toBe(0)
  })

  it("reports both dependency modes and the merge prerequisites of a PR", () => {
    const base = detail(d, findRow(d, "golem#1")!)
    expect(base.unblocksTransitive.issues).toBe(3)
    expect(base.unblocksDirect.issues).toBe(1)
    expect(base.mergeBefore).toEqual(["golem#2"])
    expect(detail(d, findRow(d, "golem#2")!).mergeAfter).toEqual([
      { pr: "golem#1", why: "stacked on its branch" }
    ])
  })

  it("groups a person's work like My work, each PR in its first group only", () => {
    expect(work(d, "alice").groups.map((g) => [g.task, g.prs.map((p) => p.pr)])).toEqual([
      ["Merge your approved PRs", ["golem#3", "golem#2"]],
      ["Your PRs waiting on others", ["golem#1"]]
    ])
    expect(work(d, "carol").groups.map((g) => [g.task, g.prs.map((p) => p.pr)])).toEqual([
      ["First reviews nobody has picked up", ["golem#1"]]
    ])
  })
})
