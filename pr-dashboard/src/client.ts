import { Effect, Layer } from "effect"
import { FetchHttpClient } from "effect/http"
import { HtmlHydrate } from "effect/ui/html"
import { DashboardPage } from "./ui/DashboardPage.ts"

const root = document.getElementById("app")
const stateElement = document.getElementById("state")

if (root !== null && stateElement?.textContent) {
  const state = JSON.parse(stateElement.textContent)
  // The server renders with includeProps, so the props (the signed-in login) come from the state.
  HtmlHydrate.hydrate(DashboardPage, HtmlHydrate.decodeProps(DashboardPage, state), root, state)
    .pipe(Layer.provide(FetchHttpClient.layer), Layer.launch, Effect.runFork)
}
