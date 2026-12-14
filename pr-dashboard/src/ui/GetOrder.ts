import { Effect } from "effect"
import { HttpClient, HttpClientResponse } from "effect/http"
import { Query } from "effect/ui"
import { Order } from "../domain/Order.ts"

export class GetOrder extends Query.Service<GetOrder>()("pr-dashboard/ui/GetOrder", {
  success: Order,
  staleTime: "30 seconds"
}) {
  static readonly layer = this.toLayer(
    Effect.gen(function*() {
      const client = HttpClient.filterStatusOk(yield* HttpClient.HttpClient)
      return () =>
        client.get("/api/order").pipe(
          Effect.flatMap(HttpClientResponse.schemaBodyJson(Order)),
          Effect.orDie
        )
    })
  )
}
