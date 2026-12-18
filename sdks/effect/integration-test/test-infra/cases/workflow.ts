/**
 * Workflow case — runs an `effect/workflow` workflow on Golem durable agents through
 * `GolemWorkflow` (one agent per execution).
 *
 *   - crash: the workflow agent crashes while it waits for a DurableDeferred. After the approval,
 *     a DurableClock longer than the 60 s in-memory threshold, and the last activity, the
 *     ledger holds exactly one `reserve`: replay did not run the completed activity again.
 *   - rejected: a failed approval fails the workflow and runs the compensation.
 *   - interrupted: `Workflow.interrupt` stops the waiting run and runs the compensation.
 *   - early: a deferred completed before the run waits on it is returned at once.
 */
import { Duration, Effect } from "effect"
import { GolemCli } from "../harness/golem-cli.ts"
import { TestFailure, TestSession, defineCase, expectMatch, liftCliError } from "../harness/case.ts"

const run: Effect.Effect<void, TestFailure, GolemCli | TestSession> = Effect.gen(function* () {
  const cli = yield* GolemCli
  const session = yield* TestSession
  const driver = `OrderDriver("wf-${session.stamp}")`
  const order = (name: string) => JSON.stringify(`${name}-${session.stamp}`)

  const invoke = (method: string, args: ReadonlyArray<string>) =>
    liftCliError(cli.invoke(driver, method, args)).pipe(Effect.map((r) => r.stdout))

  const fail = (message: string, diagnostic: string) =>
    Effect.fail(new TestFailure({ testName: session.currentTest, message, diagnostic }))

  const pollUntil = (orderId: string, expected: RegExp, timeout: Duration.Input) =>
    Effect.gen(function* () {
      const deadline = Date.now() + Duration.toMillis(Duration.fromInputUnsafe(timeout))
      let last = ""
      while (Date.now() < deadline) {
        last = yield* invoke("poll", [orderId])
        if (expected.test(last)) return last
        yield* Effect.sleep(Duration.seconds(2))
      }
      return yield* fail(`poll ${orderId} did not reach ${expected} in time`, last)
    })

  const ledgerEntries = (orderId: string) =>
    Effect.map(invoke("ledger", [orderId]), (out) =>
      Array.from(out.matchAll(/"([^"]+)"/g), (m) => m[1]!).filter(
        (e) => e !== `wf-${session.stamp}`,
      ),
    )

  const expectLedger = (orderId: string, expected: ReadonlyArray<string>) =>
    Effect.gen(function* () {
      const entries = yield* ledgerEntries(orderId)
      if (JSON.stringify(entries) !== JSON.stringify(expected))
        return yield* fail(
          `ledger of ${orderId} is ${JSON.stringify(entries)}, expected ${JSON.stringify(expected)}`,
          entries.join("\n"),
        )
    })

  const start = (orderId: string, cooldownSeconds: string) =>
    Effect.gen(function* () {
      const started = yield* invoke("start", [orderId, cooldownSeconds])
      const executionId = Array.from(started.matchAll(/"([^"]+)"/g), (m) => m[1]!)
        .filter((s) => s !== `wf-${session.stamp}`)
        .at(-1)
      if (!executionId) return yield* fail("start did not print an execution ID", started)
      return `OrderWorkflow(${JSON.stringify(executionId)})`
    })

  // crash: wait, crash the workflow agent, approve, wait out the durable clock.
  const crashed = order("crash")
  const workflowAgent = yield* start(crashed, "65")
  // Crash only once the run waits for its approval: the reservation exists, and the `run`
  // invocation has not finished.
  let reserved = false
  for (let attempt = 0; attempt < 30 && !reserved; attempt++) {
    yield* Effect.sleep(Duration.seconds(1))
    reserved = (yield* ledgerEntries(crashed)).includes("reserve")
  }
  if (!reserved) return yield* fail("the order was not reserved", "")
  yield* Effect.sleep(Duration.seconds(1))
  yield* expectMatch(yield* invoke("poll", [crashed]), /pending/, "a waiting run has no result")
  const oplog = (yield* liftCliError(
    cli.run(["--local", "-F", "json", "agent", "oplog", workflowAgent]),
  )).stdout
  const types = oplog
    .split("\n")
    .filter((line) => line.trim().startsWith("{"))
    .map(
      (line) => (JSON.parse(line) as { readonly entry?: { readonly type?: string } }).entry?.type,
    )
  const count = (type: string) => types.filter((t) => t === type).length
  if (count("AgentInvocationStarted") - count("AgentInvocationFinished") !== 1)
    return yield* fail("the run invocation does not wait at the crash", oplog.slice(-4000))
  yield* liftCliError(cli.run(["--local", "--yes", "agent", "simulate-crash", workflowAgent]))
  yield* invoke("approve", [crashed, "65", "true"])
  yield* pollUntil(crashed, new RegExp(`success:done:`), "150 seconds")
  yield* expectLedger(crashed, ["reserve", `charge:res-${crashed.slice(1, -1)}`])

  // rejected: the compensation releases the reservation.
  const rejected = order("rejected")
  yield* invoke("start", [rejected, "0"])
  yield* invoke("approve", [rejected, "0", "false"])
  yield* pollUntil(rejected, /failure:OrderRejected/, "30 seconds")
  yield* expectLedger(rejected, ["reserve", "release"])

  // interrupted: the interrupt stops the waiting run and runs the compensation.
  const interrupted = order("interrupted")
  const interruptedAgent = yield* start(interrupted, "0")
  yield* Effect.sleep(Duration.seconds(2))
  yield* invoke("interrupt", [interrupted])
  yield* pollUntil(interrupted, /interrupted/, "30 seconds").pipe(
    Effect.catchTag("TestFailure", (failure) =>
      Effect.flatMap(liftCliError(cli.oplog(interruptedAgent)), (oplog) =>
        fail(failure.message, oplog.stdout),
      ),
    ),
  )
  yield* expectLedger(interrupted, ["reserve", "release"])

  // early: the approval is stored before the run asks for it.
  const early = order("early")
  yield* invoke("approve", [early, "0", "true"])
  yield* expectMatch(
    yield* invoke("execute", [early, "0"]),
    /success:done:/,
    "an awaited execute returns the workflow's success",
  )
  yield* expectLedger(early, ["reserve", `charge:res-${early.slice(1, -1)}`])
})

export const case_ = defineCase(
  "workflow",
  "GolemWorkflow: activities, DurableDeferred by token, DurableClock, compensation, interrupt and crash replay",
  run,
)
