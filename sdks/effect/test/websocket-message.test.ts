import { describe, expect, it } from "@effect/vitest"
import { Effect, Schema } from "effect"
import * as Websocket from "../src/Websocket.js"
import { toWitCodec } from "../src/WitCodec.js"
import { validateSchemaGraph } from "../src/internal/schema-model/validation.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"

describe("Websocket.Message", () => {
  it.effect("round-trips text and binary messages with their kind", () =>
    Effect.gen(function* () {
      const codec = yield* toWitCodec(Websocket.Message)
      expect(codec.graph.root.metadata.role).toEqual({ tag: "other", val: "web-socket-message" })
      expect(validateSchemaGraph(codec.graph)).toEqual([])
      const messages: ReadonlyArray<readonly [Websocket.Message, number]> = [
        ["hello", 0],
        ["", 0],
        [new Uint8Array([0, 159, 255]), 1],
        [new Uint8Array(), 1],
        [new TextEncoder().encode("valid utf-8"), 1],
      ]
      for (const [message, caseIndex] of messages) {
        const encoded = yield* Schema.encodeEffect(codec.codec)(message)
        expect(encoded).toMatchObject({ tag: "variant", caseIndex })
        const wire = schemaValueFromWit(schemaValueToWit(encoded))
        expect(yield* Schema.decodeEffect(codec.codec)(wire)).toEqual(message)
      }
    }),
  )
})
