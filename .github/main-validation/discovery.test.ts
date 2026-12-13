import { expect, test } from "bun:test"
import { mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { discoveryReport } from "./discovery.ts"

function run(
  cases: { name: string; direct: number[] | null; ignored?: boolean }[],
  outputs: string[],
  filters = ["rpc"]
) {
  const dir = mkdtempSync(join(tmpdir(), "discovery-"))
  try {
    const file = join(dir, "selection.json")
    writeFileSync(
      file,
      JSON.stringify({
        format: "test-r-discovery",
        version: 1,
        harness: { framework: "test-r", executable: null },
        selection: {
          filters,
          skip: [],
          kind: "all",
          exact: false,
          include_ignored: false,
          exclude_should_panic: false
        },
        cases: cases.map((c) => ({ ignored: false, ...c })),
        retained: outputs.map((output, id) => ({
          id,
          inputs: id === 1 ? [0] : [],
          companions: id === 0 && outputs.length > 1 ? [1] : [],
          labels: { "golem.wasm": output }
        }))
      })
    )
    return discoveryReport(["test-components/agent-rpc/golem.yaml"], file, resolve(import.meta.dir, "../.."))
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

test("preserve all case and companion reasons but suggest a single app build", () => {
  const cases = [{ name: "rpc1", direct: [0] }, { name: "rpc2", direct: [1] }]
  const outputs = ["golem_it_agent_rpc", "golem_it_agent_rpc_rust_release"]
  const text = run(cases, outputs)
  expect(text.match(/--app agent-rpc/g)).toHaveLength(1)
  expect(text.match(/"rpc1", "rpc2"/g)).toHaveLength(2)
  expect(text).toContain("Possibly stale")
  expect(text).toContain("unknown executable")
  expect(text).not.toContain("reverse candidates:")
  expect(run(cases, outputs, [])).toContain("reverse candidates: \"rpc1\", \"rpc2\"")
})

test("unknown, ignored, empty and invalid selections are distinct", () => {
  expect(run([], [])).toContain("Empty selection")
  expect(run([{ name: "wat", direct: [] }], [])).not.toContain("Unknown requirements")
  const text = run([{ name: "generated", direct: null, ignored: true }], ["golem_it_host_api_tests_release"])
  expect(text).toContain("Unknown requirements")
  expect(text).toContain("Ignored-only")
  expect(text).toContain("retained by planner")
  expect(() => run([{ name: "invalid", direct: [1] }], [])).toThrow("Unknown dependency")
})
