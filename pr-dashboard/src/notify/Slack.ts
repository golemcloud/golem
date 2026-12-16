import { Config, Context, Effect, Layer, Option, Redacted } from "effect"
import { FetchHttpClient, HttpClient, HttpClientRequest } from "effect/http"
import type { Dashboard, Row } from "../domain/Dashboard.ts"
import { Store } from "../store/Store.ts"

// Posts to Slack when a PR becomes ready to merge: approved by everyone required, green, with no
// new commits and no open threads. A PR approved but stacked on an open base is not ready yet; it
// gets its message once the base merges.

export interface ReadyPr {
  readonly row: Row
  readonly rank: number
  readonly headOid: string
}

// Rows that are ready to merge in the next dashboard but were not in the previous one, at a head
// commit that has no message yet. Without a previous dashboard nothing is new, so the first compute
// after a fresh start sends nothing.
export const newlyReady = (
  previous: Dashboard | null,
  next: Dashboard,
  heads: ReadonlyMap<string, string>,
  notified: ReadonlySet<string>
): Array<ReadyPr> => {
  if (previous === null) return []
  const wasReady = new Set(previous.rows.filter((r) => r.action === "merge").map((r) => r.n))
  const rank = new Map(next.modes.t.order.map((n, i) => [n, i + 1]))
  return next.rows.flatMap((row) => {
    const headOid = heads.get(row.n)
    if (row.action !== "merge" || wasReady.has(row.n) || headOid === undefined) return []
    if (notified.has(`${row.n}@${headOid}`)) return []
    return [{ row, rank: rank.get(row.n) ?? 0, headOid }]
  })
}

const escape = (text: string) =>
  text.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;")

export const messageText = (d: Dashboard, base: string, { row, rank }: ReadyPr) => {
  const url = `https://github.com/${d.org}/${row.repo}/pull/${row.num}`
  return `:white_check_mark: <${url}|${row.repo}#${row.num}> is ready to merge: ${
    escape(row.title)
  }\nby ${row.author} · rank ${rank} in the <${base}|merge order>`
}

export class Notifier extends Context.Service<Notifier, {
  // Sends one message per newly ready PR. A failed send is logged and not retried.
  notify(
    previous: Dashboard | null,
    next: Dashboard,
    heads: ReadonlyMap<string, string>
  ): Effect.Effect<void>
}>()("pr-dashboard/notify/Notifier") {
  static readonly layer = Layer.effect(
    Notifier,
    Effect.gen(function*() {
      const store = yield* Store
      const client = HttpClient.filterStatusOk(yield* HttpClient.HttpClient)
      const webhook = yield* Config.option(Config.Redacted("SLACK_WEBHOOK_URL"))
      const base = yield* Config.String("AMP_DEPLOYMENT_URL").pipe(
        Config.withDefault("http://localhost:3000/")
      )

      const send = (next: Dashboard, url: string, ready: ReadyPr) =>
        HttpClientRequest.post(url).pipe(
          HttpClientRequest.bodyJsonUnsafe({ text: messageText(next, base, ready) }),
          client.execute,
          Effect.andThen(
            store.markNotified(ready.row.n, ready.headOid, new Date().toISOString())
          ),
          Effect.andThen(Effect.logInfo("sent Slack message", { pr: ready.row.n })),
          // The webhook URL is the secret and errors print the request URL, so log only the kind of
          // failure and the status.
          Effect.catch((error) =>
            Effect.logError("Slack message failed", {
              pr: ready.row.n,
              error: error._tag,
              status: "response" in error ? (error.response?.status ?? null) : null
            })
          )
        )

      const notify = (
        previous: Dashboard | null,
        next: Dashboard,
        heads: ReadonlyMap<string, string>
      ) =>
        Effect.gen(function*() {
          if (Option.isNone(webhook)) return
          const url = Redacted.value(webhook.value)
          const ready = newlyReady(previous, next, heads, yield* store.notified)
          yield* Effect.forEach(ready, (r) => send(next, url, r), { discard: true })
        }).pipe(
          Effect.catch((error) => Effect.logError("Slack notify failed", { reason: error.reason }))
        )

      return Notifier.of({ notify })
    })
  ).pipe(Layer.provide(FetchHttpClient.layer))
}
