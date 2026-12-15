import { describe, expect, it } from "vitest"
import type { Dashboard } from "../src/domain/Dashboard.ts"
import { messageText, newlyReady } from "../src/notify/Slack.ts"

// Only the fields newlyReady and messageText read.
const dashboard = (rows: ReadonlyArray<readonly [string, string]>) =>
  ({
    org: "golemcloud",
    modes: { t: { order: rows.map(([n]) => n) } },
    rows: rows.map(([n, action]) => ({
      n,
      action,
      repo: n.split("#")[0],
      num: Number(n.split("#")[1]),
      title: "Fix <stuff> & things",
      author: "noise64"
    }))
  }) as unknown as Dashboard

const heads = new Map([["golem#1", "a1"], ["golem#2", "b1"], ["golem#3", "c1"]])
const keys = (ready: ReturnType<typeof newlyReady>) => ready.map((r) => r.row.n)

describe("newlyReady", () => {
  const before = dashboard([["golem#1", "merge"], ["golem#2", "review"], ["golem#3", "review"]])

  it("names only PRs that moved into ready to merge", () => {
    const after = dashboard([
      ["golem#1", "merge"],
      ["golem#2", "merge"],
      ["golem#3", "merge-after-base"]
    ])
    expect(keys(newlyReady(before, after, heads, new Set()))).toEqual(["golem#2"])
  })

  it("sends nothing on the first compute, when there is no previous dashboard", () => {
    const after = dashboard([["golem#1", "merge"], ["golem#2", "merge"]])
    expect(newlyReady(null, after, heads, new Set())).toEqual([])
  })

  it("skips a head commit that already has a message, but not a new head of the same PR", () => {
    const after = dashboard([["golem#2", "merge"]])
    expect(newlyReady(before, after, heads, new Set(["golem#2@b1"]))).toEqual([])
    expect(keys(newlyReady(before, after, heads, new Set(["golem#2@b0"])))).toEqual(["golem#2"])
  })

  it("gives the rank in the merge order", () => {
    const after = dashboard([["golem#3", "review"], ["golem#2", "merge"]])
    expect(newlyReady(before, after, heads, new Set())[0]?.rank).toBe(2)
  })
})

describe("messageText", () => {
  it("links the PR and escapes the title for Slack", () => {
    const d = dashboard([["golem#2", "merge"]])
    const [ready] = newlyReady(dashboard([]), d, heads, new Set())
    const text = messageText(d, "https://dash.example/", ready!)
    expect(text).toContain("<https://github.com/golemcloud/golem/pull/2|golem#2>")
    expect(text).toContain("Fix &lt;stuff&gt; &amp; things")
    expect(text).toContain("by noise64 · rank 1")
  })
})
