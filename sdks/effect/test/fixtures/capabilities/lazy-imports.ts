import { Effect, Schema } from "effect"
import { defineAgent, method } from "@golemcloud/effect-golem"
import { evaluated } from "./lazy-imports/shared.js"

// Awaited through a function, and the imported module shares a dependency with this one.
const load = async () => await import("./lazy-imports/b.js")
const b = await load()
const again = await import("./lazy-imports/b.js")
const c = await b.nested()
const optional = await import("./lazy-imports/throws.js").then(
  () => "loaded",
  (error: Error) => error.message,
)
const state = JSON.stringify({
  names: [b?.name, c?.name],
  same: b === again,
  optional,
  evaluated,
})

defineAgent({
  name: "LazyImports",
  description: state,
  id: {},
  methods: { late: method({ input: {}, success: Schema.String }) },
}).implement({
  init: () => Effect.succeed({}),
  methods: () => ({
    late: () =>
      Effect.promise(() => import("./lazy-imports/late.js")).pipe(Effect.map((m) => m.name)),
  }),
})
