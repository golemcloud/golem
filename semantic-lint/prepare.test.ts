import assert from "node:assert/strict"
import { rm, symlink } from "node:fs/promises"
import { join } from "node:path"
import { test } from "node:test"
import { run } from "./cli.ts"
import { applies, calibrationHash, defaults, globs, parseConfig, parseRule, resolveRule, yaml } from "./config.ts"
import { inspect, prepare } from "./prepare.ts"
import { repository } from "./test-support.ts"

test("YAML scopes, presets, custom choices and run overrides remain strict", () => {
  const config = parseConfig(yaml(`defaultPreset: shadow
defaults:
  reasoning: {effort: low, maxTokens: 1024}
presets:
  shadow:
    reasoning: {effort: high, maxTokens: 2048}
`))
  const raw = {
    id: "scoped",
    language: "Rust",
    scope: { paths: ["cli/**/*.rs"], exclude: ["**/generated/**"] },
    selector: { kind: "struct_item" },
    policy: "Keep owned state private",
    exceptions: [],
    context: [],
    execution: { reasoning: { effort: "medium" } }
  }
  const rule = parseRule(raw, config)
  assert.equal(applies(rule, "cli/é file.rs"), true)
  for (
    const path of [
      "sdks/rust/context.rs",
      "cli/context.ts",
      "cli/generated/context.rs",
      "cli/deep/generated/context.rs"
    ]
  ) {
    assert.equal(applies(rule, path), false, path)
  }
  assert.equal(globs(["cli/*.rs"])("cli/deep/context.rs"), false)
  assert.equal(globs(["cli/**/*.rs"])("cli/.hidden.rs"), true)
  const execution = resolveRule(config, rule, { execution: { reasoning: { maxTokens: 3072 } } })
  assert.deepEqual(execution.reasoning, { model: "openai/gpt-6.1-sol", effort: "medium", maxTokens: 3072 })
  const custom = resolveRule(config, rule, {
    execution: {
      decision: {
        choices: { routed: "Uses helpers", direct: "Bypasses helpers", unclear: "Missing evidence" },
        outcomes: { routed: "compliant", direct: "violation", unclear: "insufficient_context" }
      }
    }
  })
  assert.deepEqual(Object.keys(custom.decision.choices).sort(), ["direct", "routed", "unclear"])
  const hash = calibrationHash(rule, custom)
  assert.notEqual(calibrationHash({ ...rule, policy: rule.policy + " with exceptions" }, custom), hash)
  assert.notEqual(calibrationHash(rule, { ...custom, reasoning: { ...custom.reasoning, maxTokens: 4096 } }), hash)
  assert.equal(calibrationHash({ ...rule, execution: {} }, custom), hash)
  for (
    const execution of [
      { run: { maxCalls: 100 } },
      { reasoning: { effrot: "high" } },
      { reasoning: false },
      { decision: { outcomes: { missing: "compliant" } } },
      { routing: { skipCompliant: true } },
      { decision: { choices: { yes: "Fits", no: "Breaks" }, outcomes: { yes: "compliant", no: "violation" } } }
    ]
  ) {
    assert.throws(() => resolveRule(config, rule, { execution }))
  }
  assert.throws(() => resolveRule(config, rule, { preset: "missing" }))
  assert.throws(() => parseConfig({ run: { maxCalls: 101 } }))
  assert.throws(() => parseConfig({ presets: { ignored: { reasoning: { effrot: "low" } } } }))
  assert.throws(() => yaml("run: {}\nrun: {}"))
  for (
    const patch of [{ command: "echo arbitrary" }, { language: "Unknown" }, { id: "Scoped" }, {
      scope: { paths: ["../outside/*.rs"] }
    }, { scope: { paths: ["[invalid"] } }]
  ) {
    assert.throws(() => parseRule({ ...raw, ...patch }, config))
  }
})

test("staged, worktree and range isolate sources and preserve byte-exact context", async (t) => {
  const { root, git, write, rule, base } = await repository(t)
  await write("AGENTS.md", "# Policy\r\nUse helpers, é.\r\n")
  await write("src/helper.rs", "fn helper() { let base_only = 1; }\n")
  await git("add", ".")
  await git("commit", "-qm", "Add base context")
  const contextBase = await git("rev-parse", "HEAD")
  await write(
    "semantic-lint/rules/output.yaml",
    JSON.stringify({
      ...rule,
      context: [
        ...rule.context,
        { role: "imports", paths: ["$FILE"], selector: { kind: "use_declaration" } },
        {
          role: "neighbors",
          paths: ["$FILE"],
          selection: "nearby",
          maxDistance: 30,
          selector: { kind: "function_item" }
        },
        { role: "prior", paths: ["src/helper.rs"], source: "base", selector: { kind: "function_item" } },
        { role: "guidance", paths: ["AGENTS.md"], selection: "text", source: "base", lines: [2, 2] }
      ]
    })
  )
  const stagedText = "use std::fmt;\r\n// é😀\r\nfn target() { println!(\"staged\"); }\r\nfn neighbor() {}\r\n"
  await write("src/é file.rs", stagedText)
  await git("add", "src/é file.rs")
  const index = await git("ls-files", "--stage")
  const worktreeText = stagedText.replace("staged", "worktree")
  await write("src/é file.rs", worktreeText)
  await write("src/helper.rs", "fn helper() { let dirty = 2; }\n")
  await write("AGENTS.md", "Wrong worktree guidance.\n")
  await write("src/untracked.rs", "fn untracked() { println!(\"new\"); }\n")
  const staged = await prepare({ mode: "staged" }, root)
  assert.equal(staged.base, contextBase)
  assert.equal(staged.checks.length, 1)
  const check = staged.checks[0]!
  assert.deepEqual(check.incomplete, [])
  assert.equal(check.state.candidate.text, "println!(\"staged\")")
  assert.equal(check.state.candidate.startByte, Buffer.byteLength(stagedText.split("println!")[0]!))
  assert.equal(check.state.candidate.startLine, 3)
  const roles = Object.fromEntries(check.state.context.map((e) => [e.role, e]))
  assert.match(roles.owner!.text, /staged/)
  assert.equal(roles.neighbors!.text, "fn neighbor() {}")
  assert.equal(roles.imports!.text, "use std::fmt;")
  assert.match(roles.prior!.text, /base_only/)
  assert.equal(roles.guidance!.text, "Use helpers, é.\r\n")
  assert.equal(roles.guidance!.snapshot, contextBase)
  assert.equal(roles.guidance!.startByte, Buffer.byteLength("# Policy\r\n"))
  assert.equal(await git("ls-files", "--stage"), index)
  const worktree = await prepare({ maxCalls: 3, execution: { reasoning: { maxTokens: 3072 } } }, root)
  assert.equal(worktree.config.run.maxCalls, 3)
  assert.equal(
    worktree.checks.find((c) => c.state.candidate.path === "src/é file.rs")!.state.candidate.text,
    "println!(\"worktree\")"
  )
  assert.equal(worktree.checks[0]!.execution.reasoning.maxTokens, 3072)
  assert(worktree.checks.some((c) => c.state.candidate.path === "src/untracked.rs"))
  assert.deepEqual(
    worktree,
    await run(["prepare", "--max-calls", "3", "--execution", "{\"reasoning\":{\"maxTokens\":3072}}"], root)
  )
  const explained = await inspect("explain", { file: "src/é file.rs" }, root) as { rules: { execution: unknown }[] }
  assert.deepEqual(explained.rules[0]!.execution, check.execution)
  await git("add", ".")
  await git("commit", "-qm", "Freeze candidate")
  const head = await git("rev-parse", "HEAD")
  await write("src/é file.rs", "fn dirty() { println!(\"dirty\"); }\n")
  const ranged = await prepare({ mode: "range", base, head }, root)
  assert.equal(ranged.head, head)
  assert.equal(
    ranged.checks.find((c) => c.state.candidate.path === "src/é file.rs")!.state.candidate.text,
    "println!(\"worktree\")"
  )
  assert.deepEqual((await prepare({ mode: "range", base: head, head }, root)).checks, [])
})

test("real scanners cover SDK languages and retain missing, invalid and limited evidence", async (t) => {
  const { root, git, write, rule } = await repository(t)
  await write("src/deleted.rs", "fn gone() {}\n")
  await git("add", ".")
  await git("commit", "-qm", "Add deletion fixture")
  await rm(join(root, "src/deleted.rs"))
  await write("src/é file.rs", "fn target() { println!(\"é😀\"); }\n")
  await write("src/broken.rs", "fn broken(\n")
  await write("src/generated/ignored.rs", "fn ignored() { println!(\"ignored\"); }\n")
  if (process.platform !== "win32") await symlink(join(root, "src/é file.rs"), join(root, "src/link.rs"))
  for (
    const [language, extension, kind, source] of [
      ["TypeScript", "ts", "function_declaration", "export function agent() { return 7; }\n"],
      ["Python", "py", "function_definition", "def agent():\n    return 9\n"]
    ]
  ) {
    await write(
      `semantic-lint/rules/${extension}.yaml`,
      JSON.stringify({
        ...rule,
        id: extension,
        language,
        scope: { paths: [`src/**/*.${extension}`] },
        selector: { kind },
        context: []
      })
    )
    await write(`src/agent.${extension}`, source!)
  }
  const prepared = await prepare({}, root)
  assert.deepEqual(prepared.checks.map((c) => c.state.candidate.path).sort(), [
    "src/agent.py",
    "src/agent.ts",
    "src/é file.rs"
  ])
  for (const path of ["src/deleted.rs", "src/broken.rs", ...(process.platform === "win32" ? [] : ["src/link.rs"])]) {
    assert(prepared.ledger.find((entry) => entry.path === path)!.unavailable.length)
  }
  assert.deepEqual(prepared.ledger.find((entry) => entry.path === "src/generated/ignored.rs")!.rules, [])
  await write(
    "semantic-lint/config.yaml",
    JSON.stringify({ ruleDirs: ["semantic-lint/rules"], preparation: { maxChecks: 1 } })
  )
  const limited = await prepare({}, root)
  assert.equal(limited.checks.length, 1)
  assert(limited.ledger.some((entry) => entry.unavailable.some((message) => message.includes("check limit"))))
  await write(
    "semantic-lint/config.yaml",
    JSON.stringify({ ruleDirs: ["semantic-lint/rules"], preparation: { maxPacketBytes: 100 } })
  )
  const oversized = await prepare({}, root)
  assert(oversized.checks.every((c) => c.incomplete.some((message) => message.includes("no truncation"))))
  assert.equal(
    oversized.checks.find((c) => c.state.candidate.path === "src/é file.rs")!.state.candidate.text,
    "println!(\"é😀\")"
  )
  await write(
    "semantic-lint/rules/output.yaml",
    JSON.stringify({
      ...rule,
      context: [{ role: "missing", paths: ["src/absent.rs"], selector: { kind: "impl_item" } }]
    })
  )
  assert((await prepare({}, root)).checks.some((c) => c.incomplete.includes("Missing context role: missing")))
})

test("PR metadata uses exact head and merge base without checkout, and HTTP failures stay failures", async (t) => {
  const { root, git, write, base } = await repository(t)
  await write("src/é file.rs", "fn feature() { println!(\"feature\"); }\n")
  await git("add", ".")
  await git("commit", "-qm", "Feature candidate")
  const head = await git("rev-parse", "HEAD")
  await git("checkout", "-qb", "target", base)
  await write("target-only.txt", "Advanced target\n")
  await git("add", ".")
  await git("commit", "-qm", "Advance target")
  const target = await git("rev-parse", "HEAD")
  t.mock.method(globalThis, "fetch", async (url: string) => {
    assert.equal(url, "https://api.github.com/repos/golemcloud/golem/pulls/4951")
    return Response.json({
      base: { sha: target },
      head: { sha: head },
      html_url: "https://github.com/golemcloud/golem/pull/4951"
    })
  })
  const pr = await prepare({ mode: "pr", pr: "4951" }, root)
  assert.equal(pr.base, base)
  assert.equal(pr.head, head)
  assert.equal(pr.pr!.baseRefOid, target)
  assert.equal(pr.checks[0]!.state.candidate.text, "println!(\"feature\")")
  assert.equal(await git("branch", "--show-current"), "target")
  assert.equal(await git("rev-parse", "HEAD"), target)
  t.mock.method(globalThis, "fetch", async () => new Response("Rate limited", { status: 403 }))
  await assert.rejects(prepare({ mode: "pr", pr: "4951" }, root), /HTTP 403.*range mode/)
  for (
    const options of [{ mode: "range" as const }, { mode: "worktree" as const, head }, {
      mode: "pr" as const,
      pr: "https://other.example/1"
    }]
  ) await assert.rejects(prepare(options, root))
  const controller = new AbortController()
  controller.abort()
  await assert.rejects(prepare({}, root, controller.signal))
  assert.deepEqual(defaults.routing.skipCompliant, false)
})

test("fixtures check selection, and an empty rule set reports every file as not reviewed", async (t) => {
  const { root, write } = await repository(t)
  const fixture = {
    name: "direct print",
    rule: "output",
    path: "src/lib.rs",
    sources: { "src/lib.rs": "fn target() { println!(\"direct\"); }\n" },
    candidates: 1,
    incomplete: false,
    policyLabel: "violation"
  }
  await assert.rejects(inspect("fixtures", {}, root))
  await write("semantic-lint/fixtures/output.yaml", JSON.stringify([]))
  await assert.rejects(inspect("fixtures", {}, root), /No fixtures found/)
  await write("semantic-lint/fixtures/output.yaml", JSON.stringify([fixture]))
  assert.equal((await inspect("fixtures", {}, root) as unknown[]).length, 1)
  await write("semantic-lint/fixtures/output.yaml", JSON.stringify([{ ...fixture, candidates: 2 }]))
  await assert.rejects(inspect("fixtures", {}, root), /expected 2 candidates, got 1/)

  await write("src/é file.rs", "fn target() { println!(\"changed\"); }\n")
  await rm(join(root, "semantic-lint/rules/output.yaml"))
  await write("semantic-lint/fixtures/output.yaml", JSON.stringify([]))
  assert.deepEqual((await inspect("validate", {}, root) as { rules: string[] }).rules, [])
  assert.deepEqual(await inspect("fixtures", {}, root), [])
  const empty = await prepare({}, root)
  assert.deepEqual(empty.checks, [])
  assert.match(empty.ledger.find((entry) => entry.path === "src/é file.rs")!.coverage, /not reviewed/)
  await rm(join(root, "semantic-lint/rules"), { recursive: true })
  await assert.rejects(prepare({}, root), /ENOENT/)
})

test("changed candidates are labelled and checked before untouched ones", async (t) => {
  const { root, git, write } = await repository(t)
  const old = "fn kept() { println!(\"kept\"); }\n"
  await write("src/a.rs", old)
  await write("src/b.rs", old)
  await write("src/c.rs", "fn broken(\n")
  await git("add", ".")
  await git("commit", "-qm", "Add existing output")
  await write("src/a.rs", "// moved down\n" + old)
  await write("src/b.rs", old + "fn repeated() { println!(\"kept\"); }\nfn edited() { println!(\"new\"); }\n")
  await write("src/c.rs", "fn repaired() { println!(\"repaired\"); }\n")
  await write("src/d.rs", old)
  const prepared = await prepare({}, root)
  const labels = prepared.checks.map((c) => [c.state.candidate.path, c.state.candidate.startLine, c.change])
  assert.deepEqual(labels, [
    ["src/b.rs", 2, "changed"],
    ["src/b.rs", 3, "changed"],
    ["src/d.rs", 1, "changed"],
    ["src/c.rs", 1, "unknown"],
    ["src/a.rs", 2, "unchanged"],
    ["src/b.rs", 1, "unchanged"]
  ])
  assert(prepared.checks.every((c) => !JSON.stringify(c.state).includes("\"change\"")))
  await write(
    "semantic-lint/config.yaml",
    JSON.stringify({ ruleDirs: ["semantic-lint/rules"], preparation: { maxChecks: 4 } })
  )
  const limited = await prepare({}, root)
  assert.deepEqual(limited.checks.map((c) => c.id), prepared.checks.slice(0, 4).map((c) => c.id))
  const entry = (path: string) => limited.ledger.find((e) => e.path === path)!
  assert.deepEqual(entry("src/a.rs").unavailable, ["output: check limit 4 reached"])
  assert.deepEqual(entry("src/b.rs").unavailable, ["output: check limit 4 reached"])
  assert.equal(entry("src/b.rs").checks.length, 2)
  assert.deepEqual(entry("src/d.rs").unavailable, [])
})
