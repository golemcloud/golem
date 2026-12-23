import { existsSync, readFileSync } from "node:fs"
import { join, posix, relative, sep } from "node:path"
import { parseArgs } from "node:util"
import { discoveryReport } from "./discovery.ts"

function run(cwd: string, ...cmd: string[]): string {
  const result = Bun.spawnSync(cmd, {
    cwd,
    env: { ...process.env, GIT_OPTIONAL_LOCKS: "0", GIT_NO_LAZY_FETCH: "1" }
  })
  if (!result.success) throw new Error(`${cmd[0]} ${cmd[1]} failed: ${result.stderr.toString().trim()}`)
  return result.stdout.toString()
}

export function changedPaths(base?: string, cwd = process.cwd()): string[] {
  const git = (...args: string[]) => run(cwd, "git", ...args)
  // Disabling rename detection keeps the deletion and addition as separate paths.
  const diff = (...args: string[]) => git("diff", "--no-ext-diff", "--no-renames", "--name-only", "-z", ...args, "--")
  const changes = [diff("--cached"), diff(), git("ls-files", "-z", "--others", "--exclude-standard")]
  if (base !== undefined) {
    if (!base) throw new Error("--base requires a local commit or ref")
    let ancestor: string
    try {
      const commit = git("rev-parse", "--verify", "--end-of-options", `${base}^{commit}`).trim()
      ancestor = git("merge-base", "HEAD", commit).trim()
    } catch {
      throw new Error(
        `Cannot resolve --base ${
          JSON.stringify(base)
        } or find a merge base with HEAD in local history. No fetch attempted.`
      )
    }
    changes.push(diff(ancestor, "HEAD"))
  }
  return [...new Set(changes.flatMap((chunk) => chunk.split("\0").filter(Boolean)))].sort()
}

interface Metadata {
  workspace_root: string
  packages: { manifest_path: string; name: string }[]
}

function cargoOwners(cwd: string, warnings: Set<string>) {
  const owners = new Map<string, { workspace: string; name?: string } | undefined>()
  const local = (path: string) => relative(cwd, path).split(sep).join("/")
  return (path: string) => {
    let dir = posix.dirname(path)
    while (dir !== "." && !existsSync(join(cwd, dir, "Cargo.toml"))) dir = posix.dirname(dir)
    const manifest = posix.join(dir, "Cargo.toml")
    if (!owners.has(manifest)) {
      owners.set(manifest, undefined)
      try {
        const data: Metadata = JSON.parse(
          run(
            cwd,
            "cargo",
            "metadata",
            "--offline",
            "--locked",
            "--no-deps",
            "--format-version=1",
            "--manifest-path",
            manifest
          )
        )
        const workspace = local(data.workspace_root)
        owners.set(posix.join(workspace, "Cargo.toml"), { workspace })
        for (const pkg of data.packages) {
          owners.set(local(pkg.manifest_path), { workspace, name: pkg.name })
        }
      } catch {
        warnings.add(`Locked offline cargo metadata unavailable for ${manifest}; verify package ownership manually.`)
      }
    }
    const match = owners.get(manifest)
    if (match && !match.name && ![manifest, posix.join(dir, "Cargo.lock"), ".cargo/config.toml"].includes(path)) {
      warnings.add(`No package in ${manifest} owns ${JSON.stringify(path)}`)
    }
    return match
  }
}

function witMirrors(cwd: string) {
  const { tasks } = Bun.TOML.parse(readFileSync(join(cwd, "Makefile.toml"), "utf8")) as {
    tasks: Record<string, { args?: string[] }>
  }
  const mirrors: [string, string][] = []
  for (const [name, { args }] of Object.entries(tasks)) {
    if (!name.startsWith("wit-") || !args) continue
    for (const [i, arg] of args.entries()) {
      if (arg !== "--src") continue
      const src = args[i + 1]
      const dst = args[i + 3]
      if (!src || args[i + 2] !== "--dst" || !dst) throw new Error("Invalid WIT mirror")
      mirrors.push([src, dst])
    }
  }
  if (!mirrors.length) throw new Error("Missing WIT mirrors")
  return mirrors
}

const sdkChecks: Record<string, string> = {
  rust:
    "Rust (wasm32-wasip2): cargo make validate-sdk-rust-check; if relevant, validate-sdk-rust-tool or validate-sdk-rust-ui",
  scala: "Scala (JDK, sbt): cargo make validate-sdk-scala; regenerate agent_guest.wasm for guest/WIT changes",
  go:
    "Go (version in go.mod, golangci-lint v2.13.2): cargo make validate-sdk-go includes cargo make generate-sdk-go-bindings (untracked)",
  moonbit:
    "MoonBit (moon): cargo make validate-sdk-moonbit; for WIT, run moon run script bindgen in sdks/moonbit/golem_sdk",
  ts: "TypeScript (Node 24, pnpm): cargo make validate-sdk-ts",
  effect: "Effect (Node 24, npm): cargo make validate-sdk-effect",
  javascript: "Shared JS: cargo make test-javascript-tool-process-backend; check affected TS and Effect consumers",
  "ai-contract": "SDK AI contract: cargo make check-ai-contract",
  "http-contract":
    "Shared HTTP contract: check consumers with cargo make validate-sdk-ts and cargo make validate-sdk-effect"
}

export function report(paths: readonly string[], cwd = process.cwd()): string {
  if (!paths.length) return "No changed paths. No checks run."
  const warnings = new Set<string>()
  const owner = cargoOwners(cwd, warnings)
  const groups = new Map<string, Set<string>>()
  const add = (reason: string, path: string) => {
    if (!groups.has(reason)) groups.set(reason, new Set())
    groups.get(reason)!.add(path)
  }
  let mirrors: [string, string][] | undefined
  let rootRust = false
  let sdk = false
  for (const path of paths) {
    let mapped = false
    const suggest = (reason: string) => {
      add(reason, path)
      mapped = true
    }
    const checkSdk = (file: string) => {
      const language = /^sdks\/([^/]+)\//.exec(file)?.[1]
      if (language && Object.hasOwn(sdkChecks, language)) {
        suggest(sdkChecks[language]!)
        sdk = true
      }
    }
    checkSdk(path)
    if (path.startsWith(".github/main-validation/")) {
      suggest(
        "With Bun and the cargo-test-r version from .github/actions/setup-main-validation/action.yml on PATH:\n  npm --prefix .github/main-validation run check\n  npm --prefix .github/main-validation test"
      )
    }
    if (/\.rs$|(^|\/)Cargo\.(toml|lock)$|^\.cargo\/config\.toml$/.test(path)) {
      const match = owner(path)
      if (match) {
        const { workspace, name } = match
        rootRust ||= !workspace
        if (workspace && !/^[a-zA-Z0-9_][a-zA-Z0-9_./-]*$/.test(workspace)) {
          warnings.add(`Select Cargo checks manually for workspace ${JSON.stringify(workspace)}.`)
          continue
        }
        if (!workspace && (name === "golem-common" || name === "golem-schema" || name === "golem-component-host")) {
          const features = name === "golem-common" ?
            ["", "client", "full", "engine", "full,engine"] :
            name === "golem-schema"
            ? ["", "host", "guest"]
            : ["", "javascript"]
          suggest(
            [
              "Check each feature set separately to avoid workspace feature unification:",
              ...features.map((f) => `cargo check -p ${name} --no-default-features${f ? ` --features ${f}` : ""}`)
            ].join("\n  ")
          )
        }
        if (path.startsWith("cli/golem-cli/src/bridge_gen/")) {
          suggest(
            "Run cargo test -p golem-cli --lib -- bridge_gen:: --report-time and cargo make component-size-report. Build and invoke a generated client for each affected language."
          )
        }
        const scope = `${workspace ? ` --manifest-path ${workspace}/Cargo.toml` : ""} -p ${
          name ?? "<affected-package>"
        }`
        suggest([
          `${workspace || "Root"} Rust workspace: ${name ?? "select packages affected by workspace configuration"}`,
          `cargo fmt${scope} -- --check`,
          `cargo clippy${scope} --all-targets --no-deps -- -D warnings`,
          `Select changed tests and the closest behavior tests: cargo test${scope} -- <filter>${
            workspace ? "" : " --report-time"
          }`
        ].join("\n  "))
      }
    }
    if (path.startsWith("test-components/")) {
      suggest(
        "Use an unfiltered --discovery report for reverse candidates, then discover the filtered run. Check SDK templates and bindings before rebuilding. Keep manifest migrations."
      )
    }
    if (path.endsWith(".wit") || path.includes("wit/deps/")) {
      if (!mirrors) {
        try {
          mirrors = witMirrors(cwd)
        } catch {
          mirrors = []
          warnings.add("Cannot read WIT mirrors from Makefile.toml; verify destinations manually.")
        }
      }
      const reverse = mirrors.find(([, dst]) => path.startsWith(`${dst}/`))
      const manual = "golem-schema/"
      const canonical = reverse
        ? reverse[0] + path.slice(reverse[1].length)
        : path.startsWith(manual)
        ? path.slice(manual.length)
        : path
      if (canonical.startsWith("wit/deps/")) {
        suggest(
          "WIT: edit canonical inputs, run cargo make wit, review and commit synchronized copies. Only run cargo make check-wit on a clean committed checkout (rewrites copies)."
        )
        const targets = mirrors.filter(([src]) => canonical.startsWith(`${src}/`)).map(([src, dst]) =>
          dst + canonical.slice(src.length)
        )
        if (!targets.length) warnings.add(`No automatic mirrors found for ${JSON.stringify(canonical)}`)
        for (const target of targets) {
          checkSdk(target)
          if (!target.startsWith("sdks/")) {
            const consumer = owner(target)
            if (consumer?.name) suggest(`Check generated bindings with cargo check -p ${consumer.name}`)
          }
        }
        suggest(
          `Canonical ${JSON.stringify(canonical)} → ${targets.map((target) => JSON.stringify(target)).join(", ")}`
        )
        if (["wit/deps/golem-core-v2/golem-core-v2.wit", "wit/deps/golem-tool/common.wit"].includes(canonical)) {
          suggest(`Also copy by hand and compare with diff -q: ${manual}${canonical}; run cargo check -p golem-schema`)
        }
      } else {warnings.add(
          `WIT outside known mirrors: ${JSON.stringify(path)}; check importers and generated bindings manually.`
        )}
    }
    if (
      /^(golem-(registry|worker)-service\/src\/api[/.]|openapi\/|docs\/(openapi\/|src\/content\/next\/rest-api\/))/
        .test(path)
    ) {
      suggest(
        "REST/OpenAPI (Rust, Bun): if the API changed, cargo make generate-openapi; if YAML is current, cargo make generate-docs-openapi. Commit openapi/*.yaml and docs/src/content/next/rest-api/*.mdx. Rebuild with cargo build -p golem-client and test affected services and callers. Drift: cargo make check-openapi on a clean checkout (regenerates docs)."
      )
    }
    if (
      /^cli\/golem-cli\/(command-output-schema\/|src\/(model[/.]|command_handler[/.]|command[/.]|.*output))/.test(path)
    ) {
      suggest(
        "If CLI structured output changed, update handwritten cli/golem-cli/command-output-schema/command-output.schema.json and DTOs together. Run cargo test -p golem-cli --lib -- cli_output_schema_ --report-time and cargo make check-cli-output-schema. Generate a temporary review summary with cargo make update-cli-output-schema-summary. Smoke-test golem output-schema and the affected command. If skills change, cargo make generate-docs-skills and commit generated how-to guides."
      )
    }
    if (!mapped) warnings.add(`Unmapped: ${JSON.stringify(path)}`)
  }
  const lines = [`Advisory${warnings.size ? " (partial)" : ""}: ${paths.length} changed paths. No checks run.`]
  for (const warning of warnings) lines.push(`Warning: ${warning}`)
  for (const [reason, inputs] of groups) {
    lines.push(`\nBecause: ${[...inputs].map((path) => JSON.stringify(path)).join(", ")}\n  ${reason}`)
  }
  if (sdk || paths.includes("Cargo.toml")) {
    lines.push(
      "\nFor SDK codegen, guest bridges, ABI wrappers, runtime retention or release profiles: cargo make component-size-report."
    )
  }
  if (rootRust || warnings.size) {
    lines.push(
      `\n${
        rootRust ? "Required for root Rust changes" : "If root Rust code changes"
      }: run cargo make check-clippy on the final head with current stable Rust.`
    )
  }
  lines.push(
    "If shared behavior changes, run real caller tests for each affected worker executor, service, CLI and SDK. Build only required test components first; use Redis/Docker as needed and RUST_MIN_STACK=33554432 for worker tests. Report selected tests and gaps in the PR."
  )
  return lines.join("\n")
}

if (import.meta.main) {
  try {
    const { values } = parseArgs({ options: { base: { type: "string" }, discovery: { type: "string" } } })
    const paths = changedPaths(values.base)
    console.log(report(paths))
    console.log(discoveryReport(paths, values.discovery))
  } catch (error) {
    console.error(`affected: ${error instanceof Error ? error.message : error}`)
    process.exitCode = 1
  }
}
