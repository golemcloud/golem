import { expect, it } from "@effect/vitest"
import { Effect, Schema } from "effect"
import type { oplogProcessor } from "oplog-processor-guest"
import * as Config from "../src/Config.js"
import * as OplogProcessor from "../src/OplogProcessor.js"
import { v } from "../src/internal/schema-model/model.js"
import { schemaGraphFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { Uint32 } from "../src/WitTypes.js"
import { __resetGetConfigValueImpl, __setGetConfigValueImpl } from "./mocks/golem-agent-host.js"

it("describes code defaults without reading the host and provides fresh config to each effect", async () => {
  const ProcessorConfig = Config.defineConfig("ProcessorConfig", {
    batchLimit: Config.static(Uint32, { defaultValue: 17 }),
    callbackUrl: Schema.optional(Schema.String),
  })
  const handled: Array<[bigint, number]> = []
  const guest = OplogProcessor.define({
    config: ProcessorConfig,
    process: (batch) =>
      Effect.gen(function* () {
        const config = yield* ProcessorConfig
        handled.push([batch.firstEntryIndex, yield* config.batchLimit])
      }),
  })
  const values = [31, 42]
  const reads: string[][] = []
  __setGetConfigValueImpl((path) => {
    reads.push([...path])
    return schemaValueToWit(v.u32(values.shift()!))
  })
  try {
    const { schema, fields } = guest.describeInstallationConfig()
    expect(reads).toEqual([])
    expect(fields.map((field) => field.path)).toEqual([["batchLimit"], ["callbackUrl"]])
    expect(fields[0]!.defaultValue).toEqual(schemaValueToWit(v.u32(17)))
    expect(schemaGraphFromWit({ ...schema, root: fields[0]!.valueType }).root.body.tag).toBe("u32")

    const uuid = { highBits: 0n, lowBits: 1n }
    const metadata = {} as oplogProcessor.AgentMetadata
    await guest.process({ accountId: { uuid } }, { uuid }, metadata, 2n, [])
    await guest.process({ accountId: { uuid } }, { uuid }, metadata, 3n, [])
    expect(reads).toEqual([["batchLimit"], ["batchLimit"]])
    expect(handled).toEqual([
      [2n, 31],
      [3n, 42],
    ])
  } finally {
    __resetGetConfigValueImpl()
  }
})

it("rejects secret fields in the installation schema", () => {
  const SecretConfig = Config.defineConfig("SecretConfig", {
    token: Schema.Redacted(Schema.String),
  })
  expect(() => OplogProcessor.define({ config: SecretConfig, process: () => Effect.void })).toThrow(
    "Processor installation config 'token' must be static",
  )
})
