/**
 * Workflow conformance case — runs the engine-neutral scenarios of Effect 4.0.0's own workflow
 * test suites on Golem (see `components/agents/src/workflow-conformance.ts`), and one Golem
 * scenario that crashes a runner while three activities run concurrently.
 *
 * `ConformanceDriver.run` returns `ok` or the first difference from the expected result. Every
 * scenario runs on its own driver agent, six at a time, and the case reports every failure.
 */
import { Effect } from "effect"
import * as NodeHttp from "node:http"
import { GolemCli } from "../harness/golem-cli.ts"
import { TestFailure, TestSession, defineCase, liftCliError } from "../harness/case.ts"

const quoted = (stdout: string) => Array.from(stdout.matchAll(/"((?:[^"\\]|\\.)*)"/g), (m) => m[1]!)

const run: Effect.Effect<void, TestFailure, GolemCli | TestSession> = Effect.gen(function* () {
  const cli = yield* GolemCli
  const session = yield* TestSession
  const driver = (name: string) => `ConformanceDriver("${name}-${session.stamp}")`
  const fail = (message: string, diagnostic: string) =>
    Effect.fail(new TestFailure({ testName: session.currentTest, message, diagnostic }))

  const runScenario = (scenario: string, id = `${scenario}-${session.stamp}`) =>
    Effect.gen(function* () {
      const result = yield* liftCliError(
        cli.invoke(driver(scenario), "run", [JSON.stringify(scenario), JSON.stringify(id)]),
      )
      const answer = quoted(result.stdout).find(
        (value) =>
          value === "ok" ||
          value.startsWith("ok:") ||
          value.startsWith("fail:") ||
          value.startsWith("unknown"),
      )
      return { scenario, answer: answer ?? result.stdout }
    })

  const listed = yield* liftCliError(cli.invoke(driver("list"), "scenarios", []))
  const scenarios = quoted(listed.stdout).filter((name) => name !== `list-${session.stamp}`)
  if (scenarios.length < 30)
    return yield* fail(`expected at least 30 scenarios, got ${scenarios.length}`, listed.stdout)

  const results = yield* Effect.forEach(scenarios, (scenario) => runScenario(scenario), {
    concurrency: 6,
  })

  // Concurrent activities across a crash of the runner.
  const fanOutId = `fan-out-${session.stamp}`
  const fanOut = yield* runScenario("fan-out-start", fanOutId)
  const executionId = fanOut.answer.startsWith("ok:") ? fanOut.answer.slice(3) : undefined
  if (executionId === undefined) results.push(fanOut)
  else {
    yield* liftCliError(
      cli.run([
        "--local",
        "agent",
        "simulate-crash",
        `ConfFanOutWorkflow(${JSON.stringify(executionId)})`,
      ]),
    )
    results.push({ ...(yield* runScenario("fan-out-check", fanOutId)), scenario: "fan-out-crash" })
  }

  // WorkflowProxy: the workflows' HttpApi group, served by a Golem HTTP router.
  // Connects to 127.0.0.1 with the deployment's Host header, so no *.localhost resolution is needed.
  const post = (path: string, body: unknown) =>
    Effect.callback<{ status: number; body: string }>((resume) => {
      const payload = JSON.stringify(body)
      const request = NodeHttp.request(
        {
          hostname: "127.0.0.1",
          port: 9008,
          method: "POST",
          path: `/workflow-proxy${path}`,
          headers: {
            host: "effect-golem.localhost:9008",
            "content-type": "application/json",
            "content-length": Buffer.byteLength(payload),
          },
        },
        (response) => {
          let text = ""
          response.setEncoding("utf8")
          response.on("data", (chunk: string) => (text += chunk))
          response.on("end", () =>
            resume(Effect.succeed({ status: response.statusCode ?? 0, body: text })),
          )
        },
      )
      request.on("error", (error) => resume(Effect.succeed({ status: 0, body: String(error) })))
      request.end(payload)
    })
  const value = Date.now() % 1_000_000_000
  const proxyChecks: ReadonlyArray<[string, string, unknown, (body: string) => boolean]> = [
    ["proxy-execute", "/confincrement", { value }, (body) => body === String(value + 1)],
    [
      "proxy-discard",
      "/confincrement/discard",
      { value: value + 7 },
      (body) => /^"[0-9a-f]{32}"$/.test(body),
    ],
    [
      "proxy-queue",
      "/confqueue/successworkflow",
      { id: `proxy-${session.stamp}`, value: 1 },
      (body) => body === "2",
    ],
  ]
  for (const [scenario, path, body, ok] of proxyChecks) {
    const response = yield* post(path, body)
    results.push({
      scenario,
      answer:
        response.status === 200 && ok(response.body)
          ? "ok"
          : `fail: ${response.status} ${response.body}`,
    })
  }

  const failures = results.filter((r) => r.answer !== "ok")
  if (failures.length > 0)
    return yield* fail(
      `${failures.length} of ${results.length} workflow scenarios failed: ${failures.map((f) => f.scenario).join(", ")}`,
      failures.map((f) => `--- ${f.scenario}\n${f.answer.replace(/\\n/g, "\n")}`).join("\n"),
    )
})

export const case_ = defineCase(
  "workflowConformance",
  "GolemWorkflow: Effect 4.0.0 workflow test scenarios and concurrent activities across a crash",
  run,
)
