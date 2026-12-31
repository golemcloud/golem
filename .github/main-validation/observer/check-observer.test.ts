import { expect, test } from "bun:test"
import { alertText, decide, graceMs, overdue, unfinished } from "./check-observer.ts"

const now = Date.parse("2026-12-30T16:00:00Z")
const at = (ms: number) => new Date(now - ms).toISOString()

test("only completed GitHub attempts past the grace period count as missed", () => {
  expect(unfinished({
    runs: [
      { run_id: 1, attempt: 1, status: "in_progress" },
      { run_id: 2, attempt: 2, status: "running" },
      { run_id: 3, attempt: 1, status: "completed", conclusion: "failure" },
      { run_id: null, attempt: 1, status: "in_progress" }
    ]
  })).toEqual([{ run: 1, attempt: 1 }, { run: 2, attempt: 2 }])
  const late = at(graceMs + 60_000)
  expect(overdue({ status: "completed", updated_at: late }, now)).toBe(late)
  expect(overdue({ status: "completed", updated_at: at(graceMs - 60_000) }, now)).toBeUndefined()
  expect(overdue({ status: "in_progress", updated_at: late }, now)).toBeUndefined()
})

test("each missed attempt is posted once and resolved once", () => {
  const first = { run: 52517059002, attempt: 1, completedAt: "2026-12-29T17:25:12Z" }
  const second = { run: 52574216306, attempt: 2, completedAt: "2026-12-29T22:30:09Z" }
  expect(decide([first], [])).toEqual({ alert: [first], resolved: [], alerted: ["52517059002-a1"] })
  expect(decide([first], ["52517059002-a1"])).toEqual({ alert: [], resolved: [], alerted: ["52517059002-a1"] })
  expect(decide([first, second], ["52517059002-a1"])).toEqual({
    alert: [second],
    resolved: [],
    alerted: ["52517059002-a1", "52574216306-a2"]
  })
  expect(decide([second], ["52517059002-a1", "52574216306-a2"])).toEqual({
    alert: [],
    resolved: ["52517059002-a1"],
    alerted: ["52574216306-a2"]
  })
  expect(alertText([second], "https://ci.example")).toContain(
    "<https://github.com/golemcloud/golem/actions/runs/52574216306/attempts/2|Actions>, " +
      "<https://ci.example/#run-52574216306-a2|dashboard>"
  )
})
