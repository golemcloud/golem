import { Effect } from "effect"
import { HttpClient, HttpClientResponse } from "effect/http"
import { Query } from "effect/ui"
import { Dashboard } from "../domain/Dashboard.ts"

// The page refetches every minute, so it shows a new poll without a reload.
export class GetDashboard extends Query.Service<GetDashboard>()("pr-dashboard/ui/GetDashboard", {
  success: Dashboard,
  staleTime: "30 seconds",
  refetchInterval: "1 minute"
}) {
  static readonly layer = this.toLayer(
    Effect.gen(function*() {
      const client = HttpClient.filterStatusOk(yield* HttpClient.HttpClient)
      return () =>
        client.get("/api/dashboard").pipe(
          Effect.flatMap(HttpClientResponse.schemaBodyJson(Dashboard)),
          Effect.orDie
        )
    })
  )
}
