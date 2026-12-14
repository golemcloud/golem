import { NodeHttpServer, NodeRuntime, NodeServices } from "@effect/platform-node"
import { Config, Effect, identity, Layer, Schema } from "effect"
import {
  FetchHttpClient,
  HttpClient,
  HttpClientRequest,
  HttpRouter,
  HttpServerResponse
} from "effect/http"
import { HtmlServer } from "effect/ui/html"
import { readFileSync } from "node:fs"
import { createServer } from "node:http"
import { join } from "node:path"
import { GitHubApp } from "./auth/GitHubApp.ts"
import { Sessions } from "./auth/Session.ts"
import { Tokens } from "./auth/Tokens.ts"
import { AppConfig } from "./domain/Config.ts"
import { Dashboard, forViewer } from "./domain/Dashboard.ts"
import { Enricher } from "./enrich/Enricher.ts"
import { McpRoutes } from "./mcp/Mcp.ts"
import { Notifier } from "./notify/Slack.ts"
import { AuthRoutes, signInPage } from "./routes/Auth.ts"
import { LinkRoutes } from "./routes/Links.ts"
import { SettingsRoutes } from "./routes/Settings.ts"
import { TokenRoutes } from "./routes/Tokens.ts"
import { WebhookRoutes } from "./routes/Webhooks.ts"
import { GitHub } from "./sources/GitHub.ts"
import { Linear } from "./sources/Linear.ts"
import { Planning } from "./sources/Planning.ts"
import { Store } from "./store/Store.ts"
import { AppConfigRef, LiveConfig } from "./sync/LiveConfig.ts"
import { Sync } from "./sync/Sync.ts"
import { Wakeups } from "./sync/Wakeups.ts"
import { DashboardPage } from "./ui/DashboardPage.ts"
import { SettingsPage } from "./ui/SettingsPage.ts"
import { styles } from "./ui/styles.ts"

const port = Config.Port("PORT").pipe(Config.withDefault(3000))
const publicDir = join(import.meta.dirname, "public")
const dashboardJson = HttpServerResponse.schemaJson(Dashboard)

const document = (
  rendered: HtmlServer.Rendered<unknown>,
  page: "dashboard" | "settings"
) => `<!doctype html>
<html lang="en" ${rendered.htmlAttributes}>
  <head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Golem 2 PR dashboard</title><style>${styles}</style>${rendered.head}</head>
  <body ${rendered.bodyAttributes}>
    <div id="app" data-page="${page}">${rendered.html}</div>
    <script type="application/json" id="state">${HtmlServer.serializeState(rendered.state)}</script>
    <script type="module" src="/client.js"></script>
  </body>
</html>`

// Sign-in is on once the GitHub App exists. Before that, the deployment is private on the Box, so
// only its owner reaches these routes.
const PageRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const ownPort = yield* port
  const store = yield* Store
  const config = yield* AppConfigRef
  const app = yield* GitHubApp
  const sessions = yield* Sessions
  const live = yield* LiveConfig
  // The server renders the same query the browser runs, so it calls its own `/api` route with the
  // visitor's cookie.
  const selfClient = (cookie: string | undefined) =>
    Layer.effect(
      HttpClient.HttpClient,
      Effect.map(
        HttpClient.HttpClient,
        HttpClient.mapRequest((request) =>
          request.pipe(
            HttpClientRequest.prependUrl(`http://127.0.0.1:${ownPort}`),
            cookie === undefined ? identity : HttpClientRequest.setHeader("cookie", cookie)
          )
        )
      )
    ).pipe(Layer.provide(FetchHttpClient.layer))

  // The signed-in login; "owner" while sign-in is not set up yet; null when signed out.
  const viewer = Effect.gen(function*() {
    if ((yield* app.credentials) === null) return "owner"
    return yield* sessions.viewer(config.org)
  })

  yield* router.add("GET", "/health", Effect.succeed(HttpServerResponse.text("ok")))
  yield* router.add(
    "GET",
    "/api/dashboard",
    Effect.gen(function*() {
      const who = yield* viewer
      if (who === null) return HttpServerResponse.text("sign in first", { status: 401 })
      const d = yield* store.dashboard
      return d === null
        ? HttpServerResponse.text("not computed yet", { status: 503 })
        : yield* dashboardJson(forViewer(d, who, config.ampKeyOwner))
    }).pipe(
      Effect.catch((e) => Effect.succeed(HttpServerResponse.text(String(e), { status: 500 })))
    )
  )
  yield* router.add(
    "GET",
    "/client.js",
    HttpServerResponse.file(join(publicDir, "client.js"), { contentType: "text/javascript" })
  )
  yield* router.add("GET", "/", (request) =>
    Effect.gen(function*() {
      const who = yield* viewer
      if (who === null) return signInPage(config.org)
      const rendered = yield* HtmlServer.renderToHtml(
        DashboardPage,
        { viewer: who === "owner" ? null : who },
        { budget: "2 seconds", includeProps: true }
      ).pipe(Effect.provide(selfClient(request.headers.cookie)))
      return HttpServerResponse.html(document(rendered, "dashboard"))
    }).pipe(
      Effect.catch((e) => Effect.succeed(HttpServerResponse.text(String(e), { status: 500 })))
    ))
  yield* router.add("GET", "/settings", (request) =>
    Effect.gen(function*() {
      const who = yield* viewer
      if (who === null) return signInPage(config.org)
      const rendered = yield* HtmlServer.renderToHtml(
        SettingsPage,
        { initial: yield* live.view },
        { budget: "2 seconds", includeProps: true }
      ).pipe(Effect.provide(selfClient(request.headers.cookie)))
      return HttpServerResponse.html(document(rendered, "settings"))
    }).pipe(
      Effect.catch((e) => Effect.succeed(HttpServerResponse.text(String(e), { status: 500 })))
    ))
}))

// config.json sits next to the bundle in the release, and in the project folder during development.
const AppConfigLive = Layer.effect(
  AppConfigRef,
  Effect.gen(function*() {
    const path = yield* Config.String("PR_DASHBOARD_CONFIG").pipe(
      Config.withDefault(join(import.meta.dirname, "..", "config.json"))
    )
    const text = yield* Effect.sync(() => readFileSync(path, "utf8"))
    return yield* Schema.decodeEffect(Schema.fromJsonString(AppConfig))(text)
  })
)

const Services = Layer.mergeAll(GitHubApp.layer, Wakeups.layer, AppConfigLive).pipe(
  Layer.provideMerge(
    Layer.merge(Sessions.layer, Tokens.layer).pipe(Layer.provide(GitHubApp.layer))
  ),
  Layer.provide(FetchHttpClient.layer)
)

const SyncLive = Sync.loop.pipe(
  Layer.provide(Sync.layer),
  Layer.provide(Enricher.layer),
  Layer.provide(GitHub.layer),
  Layer.provide([Linear.layer, Planning.layer, Notifier.layer])
)

const Main = Layer.unwrap(
  Effect.map(
    port,
    (ownPort) =>
      HttpRouter.serve(
        Layer.mergeAll(
          PageRoutes,
          AuthRoutes,
          WebhookRoutes,
          TokenRoutes,
          LinkRoutes,
          McpRoutes,
          SettingsRoutes
        )
      ).pipe(
        Layer.provide(NodeHttpServer.layer(createServer, { host: "0.0.0.0", port: ownPort })),
        Layer.merge(SyncLive),
        Layer.provide(GitHub.layer),
        Layer.provideMerge(LiveConfig.layer),
        Layer.provide(Services),
        Layer.provide(Store.layerSqlite),
        Layer.provide(NodeServices.layer)
      )
  )
)

Layer.launch(Main).pipe(NodeRuntime.runMain)
