import { Effect } from "effect"
import {
  atomicJson,
  attempt,
  checkedCommand,
  cli,
  exists,
  object,
  objects,
  OperatorError,
  parseJson,
  publicOrigin,
  readJson,
  request
} from "./runtime.ts"

// The observer usually publishes a completed attempt within minutes of its completion delivery.
export const graceMs = 30 * 60 * 1000
const repository = "golemcloud/golem"

export type Attempt = { run: number; attempt: number }
export type Missed = Attempt & { completedAt: string }

export const key = ({ run, attempt }: Attempt) => `${run}-a${attempt}`

/** Dashboard records that the observer has not yet completed. Runner progress alone creates them. */
export function unfinished(data: unknown): Attempt[] {
  return objects(object(data).runs).flatMap((record) =>
    record.status !== "completed" && Number.isSafeInteger(record.run_id) && Number.isSafeInteger(record.attempt)
      ? [{ run: record.run_id as number, attempt: record.attempt as number }]
      : []
  )
}

/** GitHub's completion time of an attempt that should already have a completed dashboard record. */
export function overdue(github: unknown, now: number): string | undefined {
  const run = object(github)
  const completed = Date.parse(String(run.updated_at))
  return run.status === "completed" && Number.isFinite(completed) && now - completed >= graceMs
    ? String(run.updated_at)
    : undefined
}

/** Posts each missed attempt once, and once more when the dashboard has completed it. */
export function decide(missed: Missed[], alerted: string[]) {
  const current = new Set(missed.map(key))
  return {
    alert: missed.filter((entry) => !alerted.includes(key(entry))),
    resolved: alerted.filter((entry) => !current.has(entry)),
    alerted: [...current]
  }
}

export function alertText(missed: Missed[], dashboard: string): string {
  return [
    `:rotating_light: *The Main validation observer missed ${missed.length} completed run${
      missed.length === 1 ? "" : "s"
    }*`,
    `GitHub completed these attempts more than ${graceMs / 60000} minutes ago, but the dashboard has no result:`,
    ...missed.map((entry) =>
      `• Run ${entry.run} attempt ${entry.attempt}, completed ${entry.completedAt}: ` +
      `<https://github.com/${repository}/actions/runs/${entry.run}/attempts/${entry.attempt}|Actions>, ` +
      `<${dashboard}/#run-${key(entry)}|dashboard>`
    ),
    "The observer's completion plugin may not be loaded, for example after its Amp process restarted, or its " +
    "analysis failed. Check the plugin in the observer thread, reload it if needed, and request a wake-up; see " +
    "`.github/main-validation/observer/README.md`."
  ].join("\n")
}

export const resolvedText = (resolved: string[]) =>
  `:white_check_mark: The dashboard now has a completed result for ${resolved.join(", ")}.`

const check = Effect.gen(function*() {
  const dashboard = yield* attempt(() => publicOrigin(process.env.CI_DASHBOARD_URL ?? ""))
  const webhook = process.env.SLACK_WEBHOOK_URL ?? ""
  if (!webhook.startsWith("https://hooks.slack.com/")) {
    return yield* Effect.fail(new OperatorError("SLACK_WEBHOOK_URL must be a Slack incoming webhook URL"))
  }
  const statePath = process.env.OBSERVER_CHECK_STATE ?? ""
  if (!statePath) return yield* Effect.fail(new OperatorError("OBSERVER_CHECK_STATE must name the alert state file"))
  const response = yield* request(`${dashboard}/data.json`, { headers: { Accept: "application/json" } })
  if (response.status !== 200) {
    return yield* Effect.fail(new OperatorError(`dashboard returned HTTP ${response.status}`))
  }
  const missed: Missed[] = []
  for (const record of unfinished(yield* parseJson(response.body))) {
    const path = `repos/${repository}/actions/runs/${record.run}/attempts/${record.attempt}`
    const completedAt = overdue(yield* checkedCommand(["gh", "api", path]).pipe(Effect.flatMap(parseJson)), Date.now())
    if (completedAt) missed.push({ ...record, completedAt })
  }
  missed.sort((a, b) => a.run - b.run || a.attempt - b.attempt)
  const alerted = (yield* exists(statePath)) ? (yield* readJson(statePath)) : []
  if (!Array.isArray(alerted) || !alerted.every((entry) => typeof entry === "string")) {
    return yield* Effect.fail(new OperatorError("the alert state file is not a list of attempts"))
  }
  const result = decide(missed, alerted)
  const messages = [
    ...(result.alert.length ? [alertText(result.alert, dashboard)] : []),
    ...(result.resolved.length ? [resolvedText(result.resolved)] : [])
  ]
  for (const message of messages) {
    const posted = yield* request(webhook, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ text: message })
    })
    // A failed post leaves the state unchanged, so the next check posts the same change again.
    if (posted.status !== 200 || posted.body !== "ok") {
      return yield* Effect.fail(new OperatorError(`Slack rejected the alert with HTTP ${posted.status}`))
    }
  }
  yield* atomicJson(statePath, result.alerted)
  console.log(
    missed.length
      ? `Missed attempts: ${result.alerted.join(", ")}; posted ${messages.length} Slack message(s).`
      : `The observer has completed every overdue attempt; posted ${messages.length} Slack message(s).`
  )
})

if (import.meta.main) cli(check)
