import { ByteSize, Config, Effect, Option, Redacted } from "effect"
import {
  HttpIncomingMessage,
  HttpRouter,
  type HttpServerRequest,
  HttpServerResponse
} from "effect/http"
import { GitHubApp } from "../auth/GitHubApp.ts"
import { gitHubPrKeys, verifyGitHub, verifyLinear } from "../auth/Webhooks.ts"
import { AppConfigRef, LiveConfig } from "../sync/LiveConfig.ts"
import { Wakeups } from "../sync/Wakeups.ts"

// GitHub and Linear webhooks. Each verified delivery asks the sync for an early pass.

// The body is read before the signature can be checked, so an unauthenticated sender must not
// make the server buffer much. The events the dashboard uses are far smaller than these limits; a
// larger delivery is refused and costs only an early pass, because polling catches up.
const body = (request: HttpServerRequest.HttpServerRequest, megabytes: number) =>
  request.text.pipe(
    Effect.provideService(HttpIncomingMessage.MaxBodySize, ByteSize.megabytes(megabytes))
  )

export const WebhookRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const config = yield* AppConfigRef
  const app = yield* GitHubApp
  const wakeups = yield* Wakeups
  const linearSecret = yield* Config.option(Config.Redacted("LINEAR_WEBHOOK_SECRET"))
  const live = yield* LiveConfig
  const status = (code: number) => HttpServerResponse.empty({ status: code })

  yield* router.add("POST", "/webhooks/github", (request) =>
    Effect.gen(function*() {
      const credentials = yield* app.credentials
      if (credentials === null) return status(503)
      const text = yield* body(request, 5)
      if (!verifyGitHub(credentials.webhookSecret, text, request.headers["x-hub-signature-256"])) {
        return status(401)
      }
      const repositories = (yield* live.config).repositories.map((r) => r.name)
      const keys = gitHubPrKeys(text, config.org, repositories)
      if (keys.length > 0) yield* wakeups.wakeGitHub(keys)
      return status(204)
    }).pipe(Effect.orElseSucceed(() => status(500))))

  yield* router.add("POST", "/webhooks/linear", (request) =>
    Effect.gen(function*() {
      if (Option.isNone(linearSecret)) return status(503)
      const text = yield* body(request, 1)
      const signature = request.headers["linear-signature"]
      if (!verifyLinear(Redacted.value(linearSecret.value), text, signature, Date.now())) {
        return status(401)
      }
      yield* wakeups.wakeLinear
      return status(204)
    }).pipe(Effect.orElseSucceed(() => status(500))))
}))
