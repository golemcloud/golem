import { expect, test } from "bun:test"
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs"
import { join, resolve } from "node:path"
import { resolveFixtureOwners } from "./fixture-owners.ts"

const root = resolve(import.meta.dir, "../..")
const script = join(root, "test-components/build-components.sh")

test("listing and invalid selectors do not need any build tools", () => {
  const run = (...args: string[]) => Bun.spawnSync(["/bin/bash", script, ...args], { env: { PATH: "/nonexistent" } })
  const list = run("list-apps")
  expect(list.success).toBe(true)
  expect(list.stdout.toString()).toContain("rust\thost-api-tests\n")
  expect(list.stdout.toString()).not.toContain("benchmarks")
  for (
    const args of [
      ["--app"],
      ["--app", "missing"],
      ["--app", "../host-api-tests"],
      ["--app", "benchmarks"],
      ["--app", "host-api-tests", "rust-1"],
      ["go", "--app", "agent-rpc"],
      ["--app", "agent-rpc", "--app", "agent-rpc"],
      ["--app", "host-api-tests", "list-apps"],
      ["go-99"]
    ]
  ) {
    const result = run(...args)
    expect(result.exitCode).toBe(1)
    expect(result.stderr.toString()).toMatch(/^(Unknown|Select only one|Invalid chunk)/)
  }
})

test("one Rust app goes through the release build and copy without retention", () => {
  const result = Bun.spawnSync(["bash", script, "--app", "host-api-tests"], {
    env: { PATH: "/bin:/usr/bin", GOLEM_CLI: "/bin/echo", CARGO_MAKE_CRATE_TARGET_DIRECTORY: "/nonexistent" }
  })
  expect(result.success).toBe(true)
  const log = result.stdout.toString()
  expect(log.match(/^Building .*\.\.\.$/gm)).toEqual(["Building host-api-tests..."])
  expect(log).toContain("--preset release build --yes --skip-check\n--preset release exec copy")
})

test("release copies use inherited templates and versioned overrides, not manifest app names", () => {
  const { owners, issues } = resolveFixtureOwners(root, [
    "golem_it_host_api_tests_release",
    "it_agent_update_v1_release",
    "it_agent_update_v2_release",
    "it_agent_update_release",
    "golem_it_gc_initializer_release",
    "oplog_processor_go",
    "golem_it_agent_sdk_moonbit_gc"
  ])
  expect(owners.map(({ app, preset }) => [app, preset])).toEqual([
    ["host-api-tests", "release"],
    ["agent-updates-v1", "release"],
    ["agent-updates-v2", "release"],
    ["gc-heap", "release"],
    ["oplog-processor-go", "release"],
    ["agent-sdk-moonbit", "release-gc"]
  ])
  expect(issues.map((i) => i.output)).toEqual(["it_agent_update_release"])
  expect(owners[0]?.inputs).toContain("test-components/host-api-tests")
  expect(owners[0]?.inputs).not.toContain("sdks/ts")
})

test("mixed RPC exports share one application and all of its SDK inputs", () => {
  const { owners, issues } = resolveFixtureOwners(root, [
    "golem_it_agent_rpc",
    "golem_it_agent_rpc_rust_release",
    "golem_it_agent_rpc_moonbit_release"
  ])
  expect(issues).toEqual([])
  expect(owners).toHaveLength(3)
  for (const owner of owners) {
    expect(owner.app).toBe("agent-rpc")
    expect(owner.preset).toBe(process.env.GOLEM_TS_PRESET || "optimized")
    expect(owner.inputs).toEqual(expect.arrayContaining(["sdks/rust", "sdks/moonbit", "sdks/ts"]))
  }
})

test("fault matrix exports resolve across all six builder groups", () => {
  const groups = ["rust", "ts", "effect", "scala", "moonbit", "go"]
  const { owners, issues } = resolveFixtureOwners(
    root,
    groups.map((g) => `golem_it_fault_matrix_${g === "rust" ? "rust_release" : g}`)
  )
  expect(issues).toEqual([])
  expect(owners.map((o) => o.app)).toEqual(groups.map((g) => `fault-matrix-${g}`))
  for (const owner of owners) expect(owner.inputs).toContain(`sdks/${owner.group}`)
})

test("special producers and dynamic variants are never guessed", () => {
  const { owners, issues } = resolveFixtureOwners(root, [
    "missing",
    "retention_empty",
    "it_agent_initializer_release",
    "it_agent_initializer_key-value_release",
    "../builtin-tools/bash",
    "otlp-exporter",
    "concurrent_runtime_events",
    "concurrent_delivery_order"
  ])
  expect(owners.map((o) => o.app)).toEqual(["agent-initializer"])
  expect(issues.map((i) => i.kind)).toEqual([
    "unknown",
    "unsupported",
    "unsupported",
    "builtin",
    "builtin",
    "tracked",
    "tracked"
  ])
})

test("reject duplicate destinations and shell commands without running them", () => {
  const scratch = join(root, ".amp/in/orb-backup")
  mkdirSync(scratch, { recursive: true })
  const repo = mkdtempSync(join(scratch, "fixture-owners-"))
  try {
    const dir = join(repo, "test-components")
    mkdirSync(join(dir, "one"), { recursive: true })
    mkdirSync(join(dir, "two"))
    writeFileSync(join(repo, "builtin-artifacts.json"), "{}")
    writeFileSync(join(dir, "build-components.sh"), "printf 'rust\\tone\\nrust\\ttwo\\n'")
    writeFileSync(join(dir, "golem-test-components-common.yaml"), "{}")
    const shared = `components:
  it:example:
    customCommands:
      copy:
      - command: cp "src.wasm" ../duplicate.wasm
`
    writeFileSync(join(dir, "one/golem.yaml"), shared)
    writeFileSync(
      join(dir, "two/golem.yaml"),
      shared + `      - command: cp "a.wasm" ../collision.wasm
      - command: cp "b.wasm" ../collision.wasm
      - command: cp "src.wasm" ../other.wasm && touch "${repo}/marker"
`
    )
    const { issues } = resolveFixtureOwners(repo, ["duplicate", "collision", "other"])
    expect(issues.map((i) => i.kind)).toEqual(["ambiguous", "conflict", "unsupported"])
    expect(existsSync(join(repo, "marker"))).toBe(false)
  } finally {
    rmSync(repo, { recursive: true, force: true })
  }
})
