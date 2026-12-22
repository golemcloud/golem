import { expect, test } from "bun:test"
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { discoveryReport } from "./discovery.ts"

function run(
  cases: { name: string; direct: number[] | null; ignored?: boolean }[],
  outputs: string[],
  filters = ["rpc"],
  paths = ["test-components/agent-rpc/golem.yaml"],
  root = resolve(import.meta.dir, "../..")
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
    return discoveryReport(paths, file, root)
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

test("preserve all case and companion reasons but suggest a single app build", () => {
  const cases = [{ name: "rpc1", direct: [0] }, { name: "rpc2", direct: [1] }]
  const outputs = ["golem_it_agent_rpc", "golem_it_agent_rpc_rust_release"]
  const text = run(cases, outputs)
  expect(text.match(/--app agent-rpc/g)).toHaveLength(1)
  expect(text).toContain("undeclared runtime file reads")
  expect(text.match(/"rpc1", "rpc2"/g)).toHaveLength(2)
  expect(text).toContain("Possibly stale")
  expect(text).toContain("unknown executable")
  expect(text).not.toContain("reverse candidates:")
  expect(run(cases, outputs, [])).toContain("reverse candidates: \"rpc1\", \"rpc2\"")
})

test("an unreadable app preserves requirements but prevents a unique producer claim", () => {
  const root = mkdtempSync(join(tmpdir(), "partial-"))
  try {
    const dir = join(root, "test-components")
    mkdirSync(join(dir, "one"), { recursive: true })
    writeFileSync(join(root, "builtin-artifacts.json"), "{}")
    writeFileSync(join(dir, "build-components.sh"), "printf 'rust\\tone\\nrust\\ttwo\\n'")
    writeFileSync(join(dir, "golem-test-components-common.yaml"), "{}")
    writeFileSync(
      join(dir, "one/golem.yaml"),
      `components:
  example:
    customCommands:
      copy:
      - command: cp "src.wasm" ../first.wasm
`
    )
    const text = run([{ name: "upgrade", direct: [0] }], ["first", "second"], ["upgrade"], [], root)
    expect(text).toContain("Build advice unavailable")
    expect(text).toContain("two/golem.yaml")
    for (const name of ["first", "second"]) expect(text).toContain(`${name}.wasm; "upgrade"`)
    expect(text).not.toContain("--app")
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test("a CLI build template selects only apps inheriting it in an unfiltered report", () => {
  const text = run(
    [{ name: "typescript", direct: [0] }, { name: "upgrade", direct: [2] }],
    ["golem_it_agent_rpc", "golem_it_agent_sdk_ts", "it_agent_update_v1_release"],
    [],
    ["cli/golem-cli/templates/ts/common-on-demand/golem.yaml"]
  )
  expect(text.match(/reverse candidates: "typescript"/g)).toHaveLength(2)
  expect(text).toContain("--app agent-rpc")
  expect(text).toContain("--app agent-sdk-ts")
  expect(text).not.toContain("--app agent-updates-v1")
})

test("root dependencies select Rust fixture builds in an unfiltered report", () => {
  const text = run(
    [{ name: "upgrade", direct: [0] }],
    ["it_agent_update_v1_release", "it_agent_update_v2_release"],
    [],
    ["Cargo.toml"]
  )
  expect(text.match(/reverse candidates: "upgrade"/g)).toHaveLength(2)
  expect(text).toContain("--app agent-updates-v1")
  expect(text).toContain("--app agent-updates-v2")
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
