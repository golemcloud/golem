import { Option } from "effect"
import { describe, expect, it } from "vitest"
import { candidates, parseOutput, selectJobs } from "../src/enrich/Jobs.ts"
import { linear, pr, run } from "./fixtures.ts"

const sourcesOf = (ps: ReadonlyArray<ReturnType<typeof pr>>) =>
  new Map(ps.map((p) => [`golem#${p.details.number}`, p]))

describe("selectJobs", () => {
  // pr() gives 100 added lines, which is not over the summary threshold.
  const ticketed = pr({ number: 1, title: "GOL-101: base", head: "a", files: [["x.rs", 300]] })
  const plain = pr({ number: 2, title: "no ticket", head: "b" })
  const kinds = (ps: ReadonlyArray<ReturnType<typeof pr>>, known = new Set<string>()) =>
    selectJobs(run(ps).rows, sourcesOf(ps), known).map((j) => `${j.prKey}:${j.kind}`)

  it("asks for tickets only without one, and a summary only over 100 changed lines", () => {
    const big = { ...ticketed, details: { ...ticketed.details, additions: 300 } }
    expect(kinds([big, plain]).sort()).toEqual(["golem#1:summary", "golem#2:tickets"])
  })

  it("skips drafts and jobs that already have a result, but not a new head", () => {
    const draft = { ...plain, details: { ...plain.details, isDraft: true } }
    expect(kinds([draft])).toEqual([])
    const first = selectJobs(run([plain]).rows, sourcesOf([plain]), new Set())
    expect(kinds([plain], new Set(first.map((j) => j.key)))).toEqual([])
    const edited = { ...plain, details: { ...plain.details, title: "no ticket, renamed" } }
    expect(kinds([edited], new Set(first.map((j) => j.key)))).toEqual(["golem#2:tickets"])
  })
})

describe("parseOutput", () => {
  const allowed = new Set(["GOL-1", "GOL-2", "GOL-3", "GOL-4"])
  const tickets = (text: string) =>
    Option.map(
      parseOutput("tickets", text, allowed),
      (s) => JSON.parse(s).tickets.map((t: { id: string }) => t.id)
    )

  it("reads an answer in a code fence and keeps at most three allowed, distinct IDs", () => {
    const answer = "```json\n" + JSON.stringify({
      tickets: ["GOL-9", "GOL-1", "GOL-1", "GOL-2", "GOL-3", "GOL-4"].map((id) => ({
        id,
        reason: "r"
      }))
    }) + "\n```"
    expect(tickets(answer)).toEqual(Option.some(["GOL-1", "GOL-2", "GOL-3"]))
  })

  it("rejects answers that do not match the job's schema", () => {
    expect(parseOutput("threads", `{"verdict":"maybe","text":"x"}`, allowed)).toEqual(Option.none())
    expect(parseOutput("summary", `{"text":"  "}`, allowed)).toEqual(Option.none())
    expect(parseOutput("summary", "no json here", allowed)).toEqual(Option.none())
  })
})

describe("candidates", () => {
  it("offers only open issues that share a word with the PR", () => {
    const closed = {
      ...linear["GOL-109"]!,
      id: "GOL-200",
      title: "speed cache",
      statusType: "completed"
    }
    const open = { ...linear["GOL-109"]!, id: "GOL-201", title: "speed cache" }
    const source = pr({ number: 5, title: "Speed up the cache", head: "x" })
    const ids = candidates({ ...linear, "GOL-200": closed, "GOL-201": open }, source).map((i) =>
      i.id
    )
    expect(ids).toEqual(["GOL-201"])
  })
})
