import { Effect } from "effect"
import { HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/http"
import { GitHubApp } from "../auth/GitHubApp.ts"
import { Sessions } from "../auth/Session.ts"
import { SettingsProblems, SettingsSave, SettingsView } from "../domain/Settings.ts"
import { GitHub } from "../sources/GitHub.ts"
import { AppConfigRef, LiveConfig } from "../sync/LiveConfig.ts"
import { Wakeups } from "../sync/Wakeups.ts"

// GET and POST /api/settings: the watched repositories and the review rules, which every signed-in
// member may change. A save takes effect at once: it wakes the sync, which recomputes the order.

const viewJson = HttpServerResponse.schemaJson(SettingsView)
const problemsJson = (problems: ReadonlyArray<string>, status: number) =>
  HttpServerResponse.schemaJson(SettingsProblems)({ problems }, { status })

export const SettingsRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const config = yield* AppConfigRef
  const live = yield* LiveConfig
  const app = yield* GitHubApp
  const sessions = yield* Sessions
  const github = yield* GitHub
  const wakeups = yield* Wakeups

  // The same rule as the page: "owner" until sign-in is set up.
  const viewer = Effect.gen(function*() {
    if ((yield* app.credentials) === null) return "owner"
    return yield* sessions.viewer(config.org)
  })

  // A repository added in this save must exist and be readable with the dashboard's access.
  const unreadable = (added: ReadonlyArray<string>) =>
    Effect.forEach(added, (repo) =>
      github.listOpen(repo).pipe(
        Effect.as([]),
        Effect.orElseSucceed(() => [
          `${config.org}/${repo} doesn't exist, or the dashboard can't read it.`
        ])
      )).pipe(Effect.map((lists) => lists.flat()))

  yield* router.add(
    "GET",
    "/api/settings",
    Effect.gen(function*() {
      if ((yield* viewer) === null) return HttpServerResponse.text("sign in first", { status: 401 })
      return yield* viewJson(yield* live.view)
    }).pipe(
      Effect.catch((e) => Effect.succeed(HttpServerResponse.text(e.message, { status: 500 })))
    )
  )

  yield* router.add(
    "POST",
    "/api/settings",
    Effect.gen(function*() {
      const login = yield* viewer
      if (login === null) return HttpServerResponse.text("sign in first", { status: 401 })
      const input = yield* HttpServerRequest.schemaBodyJson(SettingsSave).pipe(
        Effect.mapError(() => "The request is not a settings save.")
      )
      const before = (yield* live.config).repositories.map((r) => r.name)
      const added = input.settings.repositories.map((r) => r.name).filter((n) =>
        !before.includes(n)
      )
      const missing = yield* unreadable(added)
      if (missing.length > 0) return yield* problemsJson(missing, 400)
      const result = yield* live.save(input, login)
      if (result._tag === "Invalid") return yield* problemsJson(result.problems, 400)
      if (result._tag === "Stale") {
        return yield* problemsJson([
          "Someone saved the settings while you edited them. Reload the page to see their version."
        ], 409)
      }
      yield* wakeups.wakeGitHub([])
      return yield* viewJson(result.view)
    }).pipe(
      Effect.catch((e) =>
        typeof e === "string"
          ? problemsJson([e], 400)
          : Effect.succeed(HttpServerResponse.text(e.message, { status: 500 }))
      )
    )
  )
}))
