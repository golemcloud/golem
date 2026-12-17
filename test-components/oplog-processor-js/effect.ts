import { Config, defineConfig, OplogProcessor, WitTypes } from "@golemcloud/effect-golem"
import { Effect, Schema } from "effect"
import { callbackBody } from "./callback.js"

const ProcessorConfig = defineConfig("ProcessorConfig", {
  callbackUrl: Schema.optional(Schema.String),
  settings: Config.static(
    Schema.Struct({ batchLimit: WitTypes.Uint32, labels: Schema.Array(Schema.String) }),
    { defaultValue: { batchLimit: 17, labels: ["sdk-default"] } },
  ),
})

export const oplogProcessor = OplogProcessor.define({
  config: ProcessorConfig,
  process: (batch) =>
    Effect.gen(function* () {
      const config = yield* ProcessorConfig
      const url = yield* config.callbackUrl
      if (url === undefined) return
      const settings = yield* config.settings
      yield* Effect.tryPromise(async () => {
        const response = await fetch(url, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: callbackBody(batch, settings),
        })
        await response.arrayBuffer()
        if (!response.ok) throw new Error(`Processor callback failed: HTTP ${response.status}`)
      })
    }),
})
