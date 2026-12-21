import { afterEach, beforeEach, expect, test } from "bun:test"
import { execFileSync } from "node:child_process"
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { join, resolve } from "node:path"
import { changedPaths, report } from "./affected.ts"

const root = resolve(import.meta.dir, "../..")
const scratch = join(root, ".amp/in/orb-backup")
let cwd: string
beforeEach(() => {
  mkdirSync(scratch, { recursive: true })
  cwd = mkdtempSync(join(scratch, "affected-"))
})
afterEach(() => rmSync(cwd, { recursive: true }))

test("the read-only command leaves a stale Cargo.lock unchanged", () => {
  execFileSync("git", ["init", "-q"], { cwd })
  const tools = ".github/main-validation"
  mkdirSync(join(cwd, tools), { recursive: true })
  for (const file of ["affected.ts", "discovery.ts", "fixture-owners.ts"]) {
    copyFileSync(join(root, tools, file), join(cwd, tools, file))
  }
  mkdirSync(join(cwd, "src"))
  writeFileSync(join(cwd, "src/lib.rs"), "")
  writeFileSync(join(cwd, "Cargo.toml"), "[workspace]\n[package]\nname=\"example\"\nversion=\"0.2.0\"\n")
  const stale = "version = 4\n\n[[package]]\nname = \"example\"\nversion = \"0.1.0\"\n"
  writeFileSync(join(cwd, "Cargo.lock"), stale)
  const text = execFileSync("bun", ["--no-install", ".github/main-validation/affected.ts"], { cwd, encoding: "utf8" })
  expect(readFileSync(join(cwd, "Cargo.lock"), "utf8")).toBe(stale)
  expect(text).toContain("cargo fmt -p example")
})

test("the planner suggests its own checks", () => {
  const text = report([".github/main-validation/fixture-owners.ts"], cwd)
  expect(text).toContain("npm --prefix .github/main-validation run check")
  expect(text).toContain("npm --prefix .github/main-validation test")
  expect(text).not.toContain("Unmapped")
})

test("local paths include both rename sides, staged reversions and untracked names without splitting lines", () => {
  const git = (...args: string[]) =>
    execFileSync("git", [
      "-c",
      "user.name=Tester",
      "-c",
      "user.email=test@example.org",
      "-c",
      "commit.gpgSign=false",
      ...args
    ], { cwd })
  const write = (path: string, text = path) => writeFileSync(join(cwd, path), text)
  git("init", "-q", "-b", "base")
  for (const name of ["old", "revert", "unstaged", "before"]) write(name)
  write(".gitignore", "ignored\n")
  git("add", ".")
  git("commit", "-qm", "initial")
  git("branch", "topic")
  write("base-only")
  git("add", ".")
  git("commit", "-qm", "base advanced")
  git("switch", "-q", "topic")
  git("mv", "before", "after")
  git("commit", "-qm", "rename")
  expect(changedPaths(undefined, cwd)).toEqual([])
  git("mv", "old", "new name")
  write("revert", "staged")
  git("add", "revert")
  write("revert")
  write("unstaged", "edited")
  write("ignored")
  write("space\tand\nnewline")
  const expected = ["new name", "old", "revert", "space\tand\nnewline", "unstaged"]
  expect(changedPaths(undefined, cwd)).toEqual(expected)
  expect(changedPaths("base", cwd)).toEqual(["after", "before", ...expected])
  expect(() => changedPaths("missing", cwd)).toThrow("--base")
  expect(() => changedPaths("HEAD^{tree}", cwd)).toThrow("--base")
})

test("unusual workspace names never become shell arguments", () => {
  for (const dir of ["space here", "single'quote", "$(example)"]) {
    mkdirSync(join(cwd, dir, "src"), { recursive: true })
    writeFileSync(join(cwd, dir, "Cargo.toml"), "[workspace]\n[package]\nname=\"example\"\nversion=\"0.1.0\"\n")
    writeFileSync(join(cwd, dir, "src/lib.rs"), "")
    const checks = report([`${dir}/src/lib.rs`], cwd)
    expect(checks).toContain("Select Cargo checks manually")
    expect(checks).not.toContain("--manifest-path")
  }
})

test("Cargo metadata distinguishes root members from independent workspaces", () => {
  const checks = report(["test-components/human-approval-service/src/lib.rs", "golem-common/src/lib.rs"], root)
  expect(checks).toContain("cargo fmt -p golem-human-approval")
  expect(checks).toContain("cargo test -p golem-common -- <filter> --report-time")
  expect(checks).toContain("cargo check -p golem-common --no-default-features --features full,engine")
  expect(checks).toContain("cargo make check-clippy")
  expect(checks).toContain("real caller tests")
  const nested = report(["sdks/rust/golem-rust/src/lib.rs", "dev-tools/dir-mirror/src/main.rs"], root)
  expect(nested).toContain("--manifest-path sdks/rust/Cargo.toml -p golem-rust")
  expect(nested).toContain("--manifest-path dev-tools/Cargo.toml -p dir-mirror")
  expect(nested).not.toContain("cargo make check-clippy")
})

test("missing inputs and unknown paths give partial advice without writing lockfiles or generated artifacts", () => {
  writeFileSync(join(cwd, "Cargo.toml"), "invalid")
  const checks = report(["src/lib.rs", "wit/deps/custom/a.wit", "unknown", "sdks/ts/index.ts"], cwd)
  for (const text of ["partial", "cargo metadata", "Makefile.toml", "Unmapped", "validate-sdk-ts"]) {
    expect(checks).toContain(text)
  }
  expect(readdirSync(cwd)).toEqual(["Cargo.toml"])
})

test("WIT destination rules come from the local Makefile and work in reverse", () => {
  writeFileSync(
    join(cwd, "Makefile.toml"),
    `[tasks.wit-custom]\nargs = ["--src", "wit/deps/custom", "--dst", "other/wit/deps/pkg"]`
  )
  expect(report(["other/wit/deps/pkg/a.wit"], cwd)).toContain("Canonical \"wit/deps/custom/a.wit\"")
  const checks = report(["wit/deps/golem-tool/common.wit"], root)
  expect(checks).toContain("golem-schema/wit/deps/golem-tool/common.wit")
  expect(checks).toContain("golem-component-host/wit/deps/golem-tool/common.wit")
  expect(checks).not.toContain("cli/golem-cli/wit/deps/golem-tool")
  expect(checks).toContain("clean committed checkout")
  for (const sdk of ["rust-check", "scala", "ts", "go", "moonbit", "effect"]) {
    expect(checks).toContain(`validate-sdk-${sdk}`)
  }
})

test("REST and CLI output suggestions distinguish generated outputs from handwritten sources", () => {
  const checks = report(["golem-worker-service/src/api/worker.rs", "cli/golem-cli/src/model/cli_output/mod.rs"], root)
  for (
    const text of [
      "generate-openapi",
      "generate-docs-openapi",
      "rest-api/*.mdx",
      "golem-client",
      "handwritten",
      "check-cli-output-schema",
      "temporary review summary"
    ]
  ) expect(checks).toContain(text)
})
