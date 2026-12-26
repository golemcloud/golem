import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises"
import { dirname, join } from "node:path"
import type { TestContext } from "node:test"
import { processOutput } from "./process.ts"
import { packageRoot } from "./setup.ts"

export async function repository(t: TestContext) {
  const parent = join(packageRoot, "..", ".amp", "in", "orb-backup", "semantic-lint-tests")
  await mkdir(parent, { recursive: true })
  const root = await mkdtemp(join(parent, "repo-"))
  t.after(async () => await rm(root, { recursive: true, force: true }))
  const git = async (...args: string[]) =>
    (await processOutput("git", [
      "-c",
      "core.autocrlf=false",
      "-c",
      "commit.gpgsign=false",
      "-c",
      "user.name=Semantic lint fixture",
      "-c",
      "user.email=fixture@example.invalid",
      ...args
    ], { cwd: root })).toString("utf8").trim()
  const write = async (path: string, text: string | Uint8Array) => {
    await mkdir(dirname(join(root, path)), { recursive: true })
    await writeFile(join(root, path), text)
  }
  await git("init", "-q")
  await write("semantic-lint/config.yaml", JSON.stringify({ ruleDirs: ["semantic-lint/rules"] }))
  const rule = {
    id: "output",
    language: "Rust",
    scope: { paths: ["src/**/*.rs"], exclude: ["**/generated/**"] },
    selector: { kind: "macro_invocation", regex: "^println!" },
    policy: "Use output helpers",
    exceptions: [],
    context: [{ role: "owner", paths: ["$FILE"], selection: "enclosing", selector: { kind: "function_item" } }]
  }
  await write("semantic-lint/rules/output.yaml", JSON.stringify(rule))
  await write("src/é file.rs", "use std::fmt;\r\nfn target() { log_action(); }\r\nfn neighbor() {}\r\n")
  await git("add", ".")
  await git("commit", "-qm", "Prepare source fixture")
  return { root, git, write, rule, base: await git("rev-parse", "HEAD") }
}
