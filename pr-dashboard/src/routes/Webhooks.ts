import { Config, Effect, Option, Redacted } from "effect"
import { HttpRouter, HttpServerResponse } from "effect/http"
import { GitHubApp } from "../auth/GitHubApp.ts"
import { gitHubPrKeys, verifyGitHub, verifyLinear } from "../auth/Webhooks.ts"
import { AppConfigRef } from "../sync/Sync.ts"
import { Wakeups } from "../sync/Wakeups.ts"

// GitHub and Linear webhooks. Each verified delivery asks the sync for an early pass.

export const WebhookRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const config = yield* AppConfigRef
  const app = yield* GitHubApp
  const wakeups = yield* Wakeups
  const linearSecret = yield* Config.option(Config.Redacted("LINEAR_WEBHOOK_SECRET"))
  const repositories = config.repositories.map((r) => r.name)
  const status = (code: number) => HttpServerResponse.empty({ status: code })

  yield* router.add("POST", "/webhooks/github", (request) =>
    Effect.gen(function*() {
      const credentials = yield* app.credentials
      const body = yield* request.text
      if (credentials === null) return status(503)
      if (!verifyGitHub(credentials.webhookSecret, body, request.headers["x-hub-signature-256"])) {
        return status(401)
      }
      const keys = gitHubPrKeys(body, config.org, repositories)
      if (keys.length > 0) yield* wakeups.wakeGitHub(keys)
      return status(204)
    }).pipe(Effect.orElseSucceed(() => status(500))))

  yield* router.add("POST", "/webhooks/linear", (request) =>
    Effect.gen(function*() {
      if (Option.isNone(linearSecret)) return status(503)
      const body = yield* request.text
      const signature = request.headers["linear-signature"]
      if (!verifyLinear(Redacted.value(linearSecret.value), body, signature, Date.now())) {
        return status(401)
      }
      yield* wakeups.wakeLinear
      return status(204)
    }).pipe(Effect.orElseSucceed(() => status(500))))
}))
