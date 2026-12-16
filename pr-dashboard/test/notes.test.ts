import { describe, expect, it } from "vitest"
import { forViewer } from "../src/domain/Dashboard.ts"
import { pr, run } from "./fixtures.ts"

// #9 has a summary, a thread verdict and a ticket suggestion, each from a private Amp thread.
const d = run(
  [pr({ number: 9, title: "speed things up", head: "speed" })],
  {},
  {
    "golem#9": {
      summary: { text: "Speeds things up.", thread: "T-summary" },
      threads: { verdict: "minor", text: "Only docs asks.", thread: "T-threads" },
      tickets: { tickets: [{ id: "GOL-110", reason: "same work" }], thread: "T-tickets" }
    }
  }
)
const threadIds = (seen: typeof d) => JSON.stringify(seen).match(/T-(summary|threads|tickets)/g)

describe("forViewer", () => {
  it("keeps the note thread links for the owner of the Amp key", () => {
    const notes = forViewer(d, "vigoo", "vigoo").rows[0]?.notes
    expect(notes?.summary?.thread).toBe("T-summary")
    expect(notes?.threads?.thread).toBe("T-threads")
    expect(notes?.suggestionsThread).toBe("T-tickets")
  })

  it("removes every note thread ID for anyone else, but keeps the notes", () => {
    const viewers: ReadonlyArray<[string | null, string | undefined]> = [
      ["noise64", "vigoo"],
      [null, "vigoo"],
      ["owner", "vigoo"],
      ["vigoo", undefined]
    ]
    for (const [viewer, keyOwner] of viewers) {
      const seen = forViewer(d, viewer, keyOwner)
      expect([viewer, keyOwner, threadIds(seen)]).toEqual([viewer, keyOwner, null])
      expect(seen.rows[0]?.notes).toMatchObject({
        summary: { text: "Speeds things up.", thread: "" },
        threads: { verdict: "minor", thread: "" },
        suggestions: [{ id: "GOL-110" }],
        suggestionsThread: null
      })
    }
  })
})
