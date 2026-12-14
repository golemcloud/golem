import { NodeHttpServer, NodeRuntime, NodeServices } from "@effect/platform-node"
import { Config, Effect, Layer, Schema } from "effect"
import { FetchHttpClient, HttpClient, HttpClientRequest, HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/http"
import { HtmlServer } from "effect/ui/html"
import { createServer } from "node:http"
import { join } from "node:path"
import { Order } from "./domain/Order.ts"
import fixture from "./fixture/order.json" with { type: "json" }
import { AmpJob, AmpJobResult } from "./spike/AmpJob.ts"
import { Planning } from "./spike/PlanningData.ts"
import { OrderList } from "./ui/OrderList.ts"

const port = Config.Port("PORT").pipe(Config.withDefault(3000))
const publicDir = join(import.meta.dirname, "public")

const orderJson = HttpServerResponse.schemaJson(Order)
const ampJson = HttpServerResponse.schemaJson(AmpJobResult)
const decodeOrder = Schema.decodeUnknownSync(Order)
const order = decodeOrder(fixture)

const AmpJobRequest = Schema.Struct({ title: Schema.String })

const page = (rendered: HtmlServer.Rendered<unknown>) =>
  `<!doctype html>
<html ${rendered.htmlAttributes}>
  <head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>PR dashboard</title>${rendered.head}</head>
  <body ${rendered.bodyAttributes}>
    <div id="app">${rendered.html}</div>
    <script type="application/json" id="state">${HtmlServer.serializeState(rendered.state)}</script>
    <script type="module" src="/client.js"></script>
  </body>
</html>`

const Routes = HttpRouter.use(Effect.fn(function*(router) {
  const ownPort = yield* port
  // The server renders the same queries the browser runs, so it calls its own `/api` routes.
  const selfClient = Layer.effect(
    HttpClient.HttpClient,
    Effect.map(HttpClient.HttpClient, HttpClient.mapRequest(HttpClientRequest.prependUrl(`http://127.0.0.1:${ownPort}`)))
  ).pipe(Layer.provide(FetchHttpClient.layer))

  yield* router.add("GET", "/health", Effect.succeed(HttpServerResponse.text("ok")))
  yield* router.add("GET", "/api/order", orderJson(order))
  yield* router.add(
    "GET",
    "/api/spike/planning",
    Effect.gen(function*() {
      const planning = yield* Planning
      const data = yield* planning.load
      return yield* HttpServerResponse.json({
        checkedAt: data.checkedAt,
        estimates: Object.keys(data.estimates).length,
        projects: data.projects.length,
        issues: data.issues.length,
        sample: data.projects.slice(0, 3)
      })
    }).pipe(
      Effect.catchTag("PlanningDataError", (error) => Effect.succeed(HttpServerResponse.text(error.reason, { status: 502 }))),
      Effect.provide(Planning.layer)
    )
  )
  yield* router.add(
    "POST",
    "/api/spike/amp",
    Effect.gen(function*() {
      const { title } = yield* HttpServerRequest.schemaBodyJson(AmpJobRequest)
      const job = yield* AmpJob
      const result = yield* job.run(
        `Summarize this pull request title for a dashboard in at most twelve words. Reply with the summary only.\n\nTitle: ${title}`
      )
      return yield* ampJson(result)
    }).pipe(
      Effect.catchTag("AmpJobError", (error) => Effect.succeed(HttpServerResponse.text(error.reason, { status: 502 }))),
      Effect.provide(AmpJob.layer)
    )
  )
  yield* router.add("GET", "/client.js", HttpServerResponse.file(join(publicDir, "client.js"), { contentType: "text/javascript" }))
  yield* router.add(
    "GET",
    "/",
    HtmlServer.renderToHtml(OrderList, {}, { budget: "1 second" }).pipe(
      Effect.map((rendered) => HttpServerResponse.html(page(rendered))),
      Effect.provide(selfClient)
    )
  )
}))

const Main = Layer.unwrap(
  Effect.map(port, (ownPort) =>
    HttpRouter.serve(Routes).pipe(
      Layer.provide(NodeHttpServer.layer(createServer, { host: "0.0.0.0", port: ownPort })),
      Layer.provide(NodeServices.layer)
    ))
)

Layer.launch(Main).pipe(NodeRuntime.runMain)
