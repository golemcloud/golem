import { Effect, Layer } from "effect"
import { FetchHttpClient } from "effect/http"
import type { Renderer } from "effect/ui"
import { HtmlHydrate } from "effect/ui/html"
import { DashboardPage } from "./ui/DashboardPage.ts"
import { SettingsPage } from "./ui/SettingsPage.ts"

const root = document.getElementById("app")
const stateElement = document.getElementById("state")

// The server renders with includeProps, so each page's props come from the state. The root's
// data-page says which page the server rendered.
const hydrate = (root: HTMLElement, state: Renderer.State) =>
  root.dataset.page === "settings"
    ? HtmlHydrate.hydrate(SettingsPage, HtmlHydrate.decodeProps(SettingsPage, state), root, state)
    : HtmlHydrate.hydrate(DashboardPage, HtmlHydrate.decodeProps(DashboardPage, state), root, state)

if (root !== null && stateElement?.textContent) {
  hydrate(root, JSON.parse(stateElement.textContent)).pipe(
    Layer.provide(FetchHttpClient.layer),
    Layer.launch,
    Effect.runFork
  )
}
