import { Option } from "effect"
import { describe, expect, it } from "vitest"
import { diffText, openIssues, parseOutput, selectJobs, ticketsPrompt } from "../src/enrich/Jobs.ts"
import { linear, pr, run } from "./fixtures.ts"

const sourcesOf = (ps: ReadonlyArray<ReturnType<typeof pr>>) =>
  new Map(ps.map((p) => [`golem#${p.details.number}`, p]))

describe("selectJobs", () => {
  const ticketed = pr({ number: 1, title: "GOL-101: base", head: "a" })
  const plain = pr({ number: 2, title: "no ticket", head: "b" })
  const kinds = (ps: ReadonlyArray<ReturnType<typeof pr>>, known = new Set<string>()) =>
    selectJobs(run(ps).rows, sourcesOf(ps), known).map((j) => `${j.prKey}:${j.kind}`)

  it("summarizes every PR and asks for tickets only when it has none", () => {
    expect(kinds([ticketed, plain]).sort()).toEqual([
      "golem#1:summary",
      "golem#2:summary",
      "golem#2:tickets"
    ])
  })

  it("waits with a summary while CI runs or the merge state is unknown", () => {
    const running = pr({ number: 3, title: "GOL-101: x", head: "c", ci: "PENDING" })
    const unknown = { ...ticketed, details: { ...ticketed.details, mergeStateStatus: "UNKNOWN" } }
    expect(kinds([running])).toEqual([])
    expect(kinds([unknown])).toEqual([])
  })

  it("skips drafts and jobs that already have a result, but not changed inputs", () => {
    const draft = { ...plain, details: { ...plain.details, isDraft: true } }
    expect(kinds([draft])).toEqual([])
    const first = selectJobs(run([plain]).rows, sourcesOf([plain]), new Set())
    expect(kinds([plain], new Set(first.map((j) => j.key)))).toEqual([])
    const edited = { ...plain, details: { ...plain.details, title: "no ticket, renamed" } }
    expect(kinds([edited], new Set(first.map((j) => j.key)))).toEqual(["golem#2:tickets"])
  })
})

describe("diffText", () => {
  const file = (path: string, size: number) => ({
    path,
    additions: 1,
    deletions: 0,
    patch: path[0]?.repeat(size) ?? ""
  })

  it("leaves out generated files and keeps a share of every other file within the budget", () => {
    const text = diffText([
      file("Cargo.lock", 5000),
      file("a.rs", 100),
      file("b.rs", 10_000),
      file("c.rs", 10_000),
      file("docs/src/content/next/rest-api/x.mdx", 5000)
    ], 2100)
    expect(text).not.toContain("Cargo.lock")
    expect(text).not.toContain("rest-api")
    expect(text).toContain("[2 generated files left out]")
    // a.rs fits whole; b.rs and c.rs share what the headers and markers leave of the budget.
    expect(text).toContain(`--- a.rs (+1 -0)\n${"a".repeat(100)}\n`)
    expect(text).toMatch(/b{800,}\n\[\.\.\. \d+ more characters\]/)
    expect(text).toMatch(/c{800,}\n\[\.\.\. \d+ more characters\]/)
    expect(text.length).toBeLessThanOrEqual(2100)
  })

  it("stays within the budget when the file headers alone overflow it", () => {
    const many = Array.from({ length: 3000 }, (_, i) => file(`src/module_${i}/file.rs`, 500))
    const text = diffText(many, 50_000)
    expect(text.length).toBeLessThanOrEqual(50_000)
    expect(text).toContain("--- src/module_0/file.rs")
    expect(text.endsWith("[... the diff is cut: too many files]")).toBe(true)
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

describe("openIssues", () => {
  it("lists every open issue and no closed one", () => {
    const closed = { ...linear["GOL-109"]!, id: "GOL-200", statusType: "completed" }
    const ids = openIssues({ ...linear, "GOL-200": closed }).map((i) => i.id)
    expect(ids).toHaveLength(Object.keys(linear).length)
    expect(ids).not.toContain("GOL-200")
  })
})

describe("ticketsPrompt", () => {
  it("keeps whole issue lines within the budget and says how many it left out", () => {
    const many = Array.from({ length: 5000 }, (_, i) => ({
      ...Object.values(linear)[0]!,
      id: `GOL-${i}`,
      title: "x".repeat(60)
    }))
    const prompt = ticketsPrompt(pr({ number: 7, title: "t", head: "h" }), many)
    expect(prompt.length).toBeLessThan(200_000)
    const lines = prompt.split("\n")
    const listed = lines.filter((l) => /^GOL-\d+ \[/.test(l))
    expect(lines.at(-1)).toBe(`[... ${5000 - listed.length} more issues left out]`)
    expect(listed.every((l) => l.endsWith("x".repeat(60)))).toBe(true)
  })
})
