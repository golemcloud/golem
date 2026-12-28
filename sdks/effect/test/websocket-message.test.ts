import { describe, expect, it } from "@effect/vitest"
import { Effect, Schema } from "effect"
import * as Websocket from "../src/Websocket.js"
import { toWitCodec } from "../src/WitCodec.js"
import * as WitTypes from "../src/WitTypes.js"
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

  it.effect("keeps the role of a message type that has other metadata", () =>
    Effect.gen(function* () {
      const { graph } = yield* toWitCodec(
        Websocket.Message.pipe(WitTypes.metadata({ doc: "a chat message" })),
      )
      expect(graph.root.metadata.doc).toBe("a chat message")
      expect(graph.root.metadata.role).toEqual({ tag: "other", val: "web-socket-message" })
    }),
  )

  it.effect("marks only the message type of a field, and keeps another custom role", () =>
    Effect.gen(function* () {
      const role = { tag: "other", val: "custom" } as const
      const codec = yield* toWitCodec(
        Schema.Struct({
          msg: Websocket.Message,
          custom: Schema.String.pipe(WitTypes.metadata({ role })),
        }),
      )
      const body = codec.graph.root.body
      if (body.tag !== "record") throw new Error(`expected a record, got ${body.tag}`)
      const [msg, custom] = body.fields
      expect(msg!.body.metadata.role).toEqual({ tag: "other", val: "web-socket-message" })
      expect(msg!.metadata.role).toBeUndefined()
      expect(custom!.metadata.role).toEqual(role)
    }),
  )
})
