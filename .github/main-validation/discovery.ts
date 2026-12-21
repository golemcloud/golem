import { closeSync, lstatSync, openSync, readFileSync, readSync, statSync } from "node:fs"
import { join } from "node:path"
import { resolveFixtureOwners } from "./fixture-owners.ts"

interface Discovery {
  format: string
  version: number
  harness: { framework: string; executable: string | null }
  selection: {
    filters: string[]
    skip: string[]
    exact: boolean
    kind: string
    include_ignored: boolean
    exclude_should_panic: boolean
  }
  cases: { name: string; ignored: boolean; direct: number[] | null }[]
  retained: { id: number; inputs: number[]; companions: number[]; labels: Record<string, string> }[]
}

function exportState(path: string) {
  const file = lstatSync(path, { throwIfNoEntry: false })
  if (!file) return "missing"
  if (!file.isFile() || file.size <= 8) return "invalid"
  const fd = openSync(path, "r")
  try {
    const header = Buffer.alloc(8)
    return readSync(fd, header) === 8 && header.toString("hex") === "0061736d0d000100"
      ? "present, unverified"
      : "invalid"
  } finally {
    closeSync(fd)
  }
}

export function discoveryReport(paths: readonly string[], file?: string, root = process.cwd()) {
  if (!file) {
    return [
      "No compiled test selection. Run a trusted harness separately (registration and generators run):",
      "Replace FILTER with a test filter or omit it for reverse candidates. Use a fresh destination each time:",
      "  report=\"$(mktemp -d)/selection.json\"",
      "  cargo test -p golem-worker-executor-tests --test integration -- --discover-to \"$report\" FILTER",
      "  bun --no-install .github/main-validation/affected.ts --discovery \"$report\""
    ].join("\n")
  }
  const data: Discovery = JSON.parse(readFileSync(file, "utf8"))
  const { selection, cases, retained, harness } = data
  if (
    data.format !== "test-r-discovery" || data.version !== 1 || harness?.framework !== "test-r" ||
    !Array.isArray(cases) || !Array.isArray(retained)
  ) throw new Error("Expected test-r-discovery v1")
  const filtered = selection.filters.length || selection.skip.length || selection.exact || selection.kind !== "all" ||
    selection.exclude_should_panic
  const lines = [
    `${cases.length} cases in ${
      harness.executable === null ? "an unknown executable" : JSON.stringify(harness.executable)
    }. Partial: only declared fixtures in this binary; freshness is not guaranteed.`
  ]
  const binary = harness.executable && statSync(harness.executable, { throwIfNoEntry: false })
  if (
    !binary || binary.mtimeMs > statSync(file).mtimeMs || paths.some((p) => /(?:\.rs|Cargo\.(?:toml|lock))$/.test(p))
  ) lines.push("Possibly stale discovery. Regenerate from the current trusted binary.")
  if (filtered) lines.push("Filtered selection. Use a separate unfiltered report for reverse candidates.")
  if (!cases.length) lines.push("Empty selection.")
  else if (!selection.include_ignored && cases.every((c) => c.ignored)) {
    lines.push("Ignored-only selection. Retention can exceed actual execution.")
  }
  const graph = new Map(retained.map((d) => [d.id, d]))
  const reasons = new Map<string, Set<string>>()
  for (const d of retained) {
    if (
      graph.size !== retained.length || !Number.isSafeInteger(d.id) || d.id < 0 || !Array.isArray(d.inputs) ||
      !Array.isArray(d.companions) || [...d.inputs, ...d.companions].some((id) => !graph.has(id))
    ) throw new Error("Invalid discovery graph")
    const name = d.labels["golem.wasm"]
    if (name !== undefined) {
      if (!name || typeof name !== "string") throw new Error("Invalid golem.wasm label")
      reasons.set(name, new Set())
    }
  }
  for (const c of cases) {
    if (c.direct === null) {
      lines.push(`Unknown requirements: ${JSON.stringify(c.name)}`)
      continue
    }
    if (!Array.isArray(c.direct)) throw new Error("Invalid case dependencies")
    const queue = new Set(c.direct)
    for (const id of queue) {
      const dep = graph.get(id)
      if (!dep) throw new Error("Unknown dependency reference")
      const name = dep.labels["golem.wasm"]
      if (name) reasons.get(name)!.add(c.name)
      for (const next of [...dep.inputs, ...dep.companions]) queue.add(next)
    }
  }
  if (!reasons.size) return [...lines, "No declared Wasm exports retained."].join("\n")
  const caseNames = (output: string) =>
    [...reasons.get(output)!].map((n) => JSON.stringify(n)).join(", ") || "retained by planner"
  let resolution
  try {
    resolution = resolveFixtureOwners(root, [...reasons.keys()])
  } catch (error) {
    lines.push(
      `Build advice unavailable: cannot rule out other producers. ${error instanceof Error ? error.message : error}`
    )
    for (const output of reasons.keys()) lines.push(`${output}.wasm; ${caseNames(output)}`)
    return lines.join("\n")
  }
  const { owners, issues } = resolution
  const builds = new Set<string>()
  for (const { output, app, preset, inputs } of owners) {
    const changed = paths.filter((p) => inputs.some((i) => p === i || p.startsWith(`${i}/`)))
    const state = exportState(join(root, "test-components", `${output}.wasm`))
    const names = caseNames(output)
    lines.push(`${output}.wasm (${app}:${preset}): ${state}; ${names}`)
    if (changed.length) {
      lines.push(`  Changed inputs: ${JSON.stringify(changed)}${filtered ? "" : `; reverse candidates: ${names}`}`)
    }
    if (filtered || changed.length) builds.add(app)
  }
  for (const issue of issues) {
    lines.push(
      `${JSON.stringify(issue.output)}: ${issue.kind}: ${issue.detail}; ${
        JSON.stringify([...reasons.get(issue.output)!])
      }`
    )
  }
  if (builds.size) {
    lines.push(
      "Check test bodies for undeclared runtime file reads. A test can load a second Wasm file during a component update that these builds do not produce.",
      "Build separately after SDK and binding setup. Keep manifest migrations. Verify each top-level export and rerun discovery with the intended filters."
    )
  }
  for (const app of builds) lines.push(`  (cd test-components && bash build-components.sh --app ${app})`)
  return lines.join("\n")
}
