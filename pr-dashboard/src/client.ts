import { Effect, Layer } from "effect"
import { FetchHttpClient } from "effect/http"
import { HtmlHydrate } from "effect/ui/html"
import { DashboardPage } from "./ui/DashboardPage.ts"

const root = document.getElementById("app")
const stateElement = document.getElementById("state")

if (root !== null && stateElement?.textContent) {
  HtmlHydrate.hydrate(DashboardPage, {}, root, JSON.parse(stateElement.textContent)).pipe(
    Layer.provide(FetchHttpClient.layer),
    Layer.launch,
    Effect.runFork
  )
}
