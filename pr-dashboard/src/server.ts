import { NodeHttpServer, NodeRuntime, NodeServices } from "@effect/platform-node"
import { Config, Effect, Layer, Schema } from "effect"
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
import { AppConfig } from "./domain/Config.ts"
import { Dashboard } from "./domain/Dashboard.ts"
import { GitHub } from "./sources/GitHub.ts"
import { Linear } from "./sources/Linear.ts"
import { Planning } from "./sources/Planning.ts"
import { Store } from "./store/Store.ts"
import { AppConfigRef, Sync } from "./sync/Sync.ts"
import { DashboardPage } from "./ui/DashboardPage.ts"
import { styles } from "./ui/styles.ts"

const port = Config.Port("PORT").pipe(Config.withDefault(3000))
const publicDir = join(import.meta.dirname, "public")
const dashboardJson = HttpServerResponse.schemaJson(Dashboard)

const document = (rendered: HtmlServer.Rendered<unknown>) => `<!doctype html>
<html lang="en" ${rendered.htmlAttributes}>
  <head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Golem 2 PR dashboard</title><style>${styles}</style>${rendered.head}</head>
  <body ${rendered.bodyAttributes}>
    <div id="app">${rendered.html}</div>
    <script type="application/json" id="state">${HtmlServer.serializeState(rendered.state)}</script>
    <script type="module" src="/client.js"></script>
  </body>
</html>`

const Routes = HttpRouter.use(Effect.fn(function*(router) {
  const ownPort = yield* port
  const store = yield* Store
  // The server renders the same query the browser runs, so it calls its own `/api` route.
  const selfClient = Layer.effect(
    HttpClient.HttpClient,
    Effect.map(
      HttpClient.HttpClient,
      HttpClient.mapRequest(HttpClientRequest.prependUrl(`http://127.0.0.1:${ownPort}`))
    )
  ).pipe(Layer.provide(FetchHttpClient.layer))

  yield* router.add("GET", "/health", Effect.succeed(HttpServerResponse.text("ok")))
  yield* router.add(
    "GET",
    "/api/dashboard",
    store.dashboard.pipe(
      Effect.flatMap((
        d
      ) => (d === null
        ? Effect.succeed(HttpServerResponse.text("not computed yet", { status: 503 }))
        : dashboardJson(d))
      ),
      Effect.catchTag(
        "StoreError",
        (e) => Effect.succeed(HttpServerResponse.text(e.reason, { status: 500 }))
      )
    )
  )
  yield* router.add(
    "GET",
    "/client.js",
    HttpServerResponse.file(join(publicDir, "client.js"), { contentType: "text/javascript" })
  )
  yield* router.add(
    "GET",
    "/",
    HtmlServer.renderToHtml(DashboardPage, {}, { budget: "2 seconds" }).pipe(
      Effect.map((rendered) => HttpServerResponse.html(document(rendered))),
      Effect.provide(selfClient)
    )
  )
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

const SyncLive = Sync.loop.pipe(
  Layer.provide(Sync.layer),
  Layer.provide([GitHub.layer, Linear.layer, Planning.layer, AppConfigLive])
)

const Main = Layer.unwrap(
  Effect.map(port, (ownPort) =>
    HttpRouter.serve(Routes).pipe(
      Layer.provide(NodeHttpServer.layer(createServer, { host: "0.0.0.0", port: ownPort })),
      Layer.merge(SyncLive),
      Layer.provide(Store.layerSqlite),
      Layer.provide(NodeServices.layer)
    ))
)

Layer.launch(Main).pipe(NodeRuntime.runMain)
