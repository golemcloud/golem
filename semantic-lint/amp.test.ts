import assert from "node:assert/strict"
import { copyFile, mkdir, readdir, readFile } from "node:fs/promises"
import { join } from "node:path"
import { test } from "node:test"
import { pathToFileURL } from "node:url"
import plugin from "./amp.ts"
import { prepare } from "./prepare.ts"
import { packageRoot } from "./setup.ts"
import { repository } from "./test-support.ts"

test("plugin registers without npm dependencies and fails before inference with setup instructions", async (t) => {
  const { root } = await repository(t)
  const bootstrap = join(root, "bootstrap")
  await mkdir(bootstrap)
  for (const file of ["amp.ts", "setup.ts", "process.ts", "package.json"]) {
    await copyFile(join(packageRoot, file), join(bootstrap, file))
  }
  const { default: isolated } = await import(pathToFileURL(join(bootstrap, "amp.ts")).href)
  let tool: any
  let calls = 0
  isolated({
    registerTool: (value: any) => {
      tool = value
    },
    system: { workspaceRoot: pathToFileURL(root).href },
    helpers: { filePathFromURI: () => root },
    ai: {
      decide: () => {
        calls++
      },
      generate: () => {
        calls++
      }
    }
  })
  assert.equal(tool.name, "semantic_lint")
  await assert.rejects(
    tool.execute({}, { signal: new AbortController().signal, thread: { id: "T-test" } }),
    /npm --prefix semantic-lint ci/
  )
  assert.equal(calls, 0)
  assert.deepEqual((await readdir(bootstrap)).sort(), ["amp.ts", "package.json", "process.ts", "setup.ts"])
})

test("plugin uses shared preparation and saves evidence before mocked inference", async (t) => {
  const { root, write } = await repository(t)
  await write("src/é file.rs", "fn target() { println!(\"candidate\"); }\n")
  const expected = await prepare({ maxCalls: 1 }, root)
  let tool: any
  let calls = 0
  plugin({
    registerTool: (value: any) => {
      tool = value
    },
    system: { workspaceRoot: pathToFileURL(root).href },
    helpers: { filePathFromURI: () => root },
    ai: {
      decide: async () => {
        throw new Error("A one-call budget must go straight to reasoning")
      },
      generate: async (request: any) => {
        const files = await readdir(join(root, "tmp", "semantic-lint"))
        const saved = JSON.parse(
          await readFile(join(root, "tmp", "semantic-lint", files.find((f) => f.endsWith(".bundle.json"))!), "utf8")
        )
        assert.deepEqual(saved, expected)
        assert.equal(request.threadID, "T-test")
        assert.equal(request.model, expected.checks[0]!.execution.reasoning.model)
        calls++
        return {
          answer: "violation",
          explanation: "The candidate bypasses output helpers.",
          candidateEvidenceID: saved.checks[0]!.state.candidate.id,
          candidateStart: 1,
          candidateEnd: 1,
          evidenceIDs: [saved.checks[0]!.state.candidate.id]
        }
      }
    }
  } as any)
  const result = JSON.parse(
    await tool.execute({ maxCalls: 1 }, { signal: new AbortController().signal, thread: { id: "T-test" } })
  )
  const saved = JSON.parse(await readFile(result.reportPath, "utf8"))
  assert.equal(calls, 1)
  assert.equal(saved.threadID, "T-test")
  assert.equal(saved.report.calls, 1)
  assert.equal(saved.report.results[0].status, "reviewed")
  assert.equal(saved.report.results[0].change, "changed")
  assert.equal(saved.report.results[0].reasoner.decision, "violation")
  assert.deepEqual(result.counts, { reviewed: 1 })
})
