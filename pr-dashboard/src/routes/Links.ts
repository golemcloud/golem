import { Effect, Schedule, Schema } from "effect"
import { HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/http"
import { GitHubApp } from "../auth/GitHubApp.ts"
import { Sessions } from "../auth/Session.ts"
import { Store } from "../store/Store.ts"
import { AppConfigRef } from "../sync/LiveConfig.ts"
import { Wakeups } from "../sync/Wakeups.ts"

// POST /links: a signed-in member accepts a suggested ticket for a PR, or removes a link. A link
// counts in the ranking like a ticket ID in the PR's title, from the next compute on.

const LinkForm = Schema.Struct({
  pr: Schema.String,
  ticket: Schema.String,
  op: Schema.Literals(["accept", "remove"])
})

// Waits up to 15 seconds for a compute that shows the change, so the redirect shows it too.
const shown = (store: Store["Service"], form: typeof LinkForm.Type) =>
  store.dashboard.pipe(
    Effect.map((d) => {
      const tickets = d?.rows.find((r) => r.n === form.pr)?.tickets ?? []
      return tickets.some((t) => t.id === form.ticket) === (form.op === "accept")
    }),
    Effect.repeat({ until: (done) => done, schedule: Schedule.spaced("250 millis") }),
    Effect.timeoutOrElse({ duration: "15 seconds", orElse: () => Effect.succeed(false) })
  )

export const LinkRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const config = yield* AppConfigRef
  const sessions = yield* Sessions
  const app = yield* GitHubApp
  const store = yield* Store
  const wakeups = yield* Wakeups

  yield* router.add(
    "POST",
    "/links",
    Effect.gen(function*() {
      // The same rule as the page, which shows the forms: "owner" until sign-in is set up.
      const login = (yield* app.credentials) === null ? "owner" : yield* sessions.viewer(config.org)
      if (login === null) return HttpServerResponse.text("sign in first", { status: 401 })
      const form = yield* HttpServerRequest.schemaBodyUrlParams(LinkForm)
      const open = (yield* store.dashboard)?.rows.some((r) => r.n === form.pr) ?? false
      const known = (yield* store.linear)?.[form.ticket] !== undefined
      if (!open || !known) {
        return HttpServerResponse.text("unknown PR or ticket", { status: 400 })
      }
      yield* form.op === "accept"
        ? store.putLink(form.pr, form.ticket, login, new Date().toISOString())
        : store.deleteLink(form.pr, form.ticket)
      yield* Effect.logInfo("ticket link changed", { ...form, by: login })
      yield* wakeups.wakeGitHub([])
      yield* shown(store, form)
      return HttpServerResponse.redirect("/", { status: 303 })
    }).pipe(
      Effect.catch((e) => Effect.succeed(HttpServerResponse.text(e.message, { status: 500 })))
    )
  )
}))
