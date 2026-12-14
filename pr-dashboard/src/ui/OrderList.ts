import { Schema } from "effect"
import { AsyncResult } from "effect/reactivity"
import { Component, UiSchema } from "effect/ui"
import { Html } from "effect/ui/html"
import { type PrAction, prUrl } from "../domain/Order.ts"
import { GetOrder } from "./GetOrder.ts"

const OrderListMessage = UiSchema.TaggedEnum({
  ClickedRow: { key: Schema.String }
})

const actionLabel: Record<PrAction, string> = {
  fix: "Fix Main validation",
  merge: "Ready to merge",
  review: "Needs review",
  author: "Waiting on author",
  draft: "Draft"
}

export const OrderListNoDeps = Html.component({
  name: "OrderList",
  model: Schema.Struct({ open: Schema.NullOr(Schema.String) }),
  message: OrderListMessage,
  queries: {
    order: { query: GetOrder, args: () => ({}) }
  }
}).make({
  init: () => ({ open: null }),
  update: {
    ClickedRow: ($, { key }) => $.evolve({ open: (open) => (open === key ? null : key) })
  },
  view: (h, model) =>
    h.main(
      h.h1("Golem 2 PR dashboard (spike)"),
      AsyncResult.match(h.queries.order, {
        onInitial: () => h.p("Loading…"),
        onFailure: () => h.p.attr("role", "alert").children("Couldn't load the merge order."),
        onSuccess: ({ value }) =>
          h.ol.attr("aria-label", "Merge order").children(
            value.rows.map((row) =>
              h.li.key(row.key).children(
                h.button
                  .attr("aria-expanded", `${model.open === row.key}`)
                  .on("click", OrderListMessage.ClickedRow({ key: row.key }))
                  .children(`${row.key} · ${actionLabel[row.action]} · ${row.title}`),
                h.a.attrs({ href: prUrl(row.key), target: "_blank", rel: "noopener" }).children("GitHub"),
                model.open === row.key &&
                  h.div.attr("data-testid", "details").children(
                    h.p(`${row.author} · +${row.additions} −${row.deletions} · CI ${row.ci ?? "none"}`),
                    h.p(`Unblocks ${row.unblocksAll} downstream issues (${row.unblocksDirect} direct).`),
                    row.summary !== null && h.p(row.summary)
                  )
              )
            )
          )
      })
    )
})

export const OrderList = OrderListNoDeps.pipe(Component.provide(GetOrder.layer))
