import { describe, expect, it } from "vitest"
import type { Secret as RawSecret } from "golem:core/types@2.0.0"
import {
  emptyMetadata,
  schemaType,
  t,
  v,
  type SchemaType,
} from "../src/internal/schema-model/model.js"
import {
  standardMultimodalType,
  taskUpdateType,
} from "../src/internal/schema-model/multimodalShape.js"
import {
  schemaGraphFromWit,
  schemaGraphToWit,
  schemaValueFromWit,
  schemaValueToWit,
} from "../src/internal/schema-model/wit.js"
import { validateSchemaGraph } from "../src/internal/schema-model/validation.js"
import { withCapabilityAdoptionTransaction } from "../src/internal/schema-model/capabilityTransaction.js"
import {
  adoptGuestSecretHandle,
  createGuestSecretHandle,
} from "../src/internal/schema-model/secretHandle.js"
import { SECRET_INTERNAL } from "../src/internal/schema-model/secretInternal.js"

describe("schema-native graph and value model", () => {
  it("accepts the standard multimodal value and the task update", () => {
    const codes = (root: SchemaType) =>
      validateSchemaGraph({ defs: new Map(), root }).map((error) => error.code)
    expect(codes(standardMultimodalType())).toEqual([])
    expect(codes(taskUpdateType())).toEqual([])
    expect(codes(t.stream(taskUpdateType()))).toEqual([])
  })

  it("rejects a shape role on another shape, a field, a case or a union branch", () => {
    for (const role of [{ tag: "standard-multimodal" }, { tag: "task-update" }] as const) {
      const metadata = { ...emptyMetadata(), role }
      const wrongShape = { ...t.json(), metadata }
      expect(validateSchemaGraph({ defs: new Map(), root: wrongShape })).toEqual([
        expect.objectContaining({ code: "role-shape-mismatch" }),
      ])
      for (const root of [
        t.record([{ name: "payload", body: standardMultimodalType(), metadata }]),
        t.variant([{ name: "payload", payload: standardMultimodalType(), metadata }]),
        t.union([
          { tag: "payload", body: t.string(), discriminator: { tag: "prefix", val: "" }, metadata },
        ]),
      ]) {
        const graph = { defs: new Map(), root }
        expect(schemaGraphFromWit(schemaGraphToWit(graph))).toEqual(graph)
        expect(validateSchemaGraph(graph).map((error) => error.code)).toEqual(["misplaced-role"])
      }
    }
    const renamed = taskUpdateType()
    const artifact = (renamed.body as Extract<SchemaType["body"], { tag: "variant" }>).cases[1]!
      .payload!
    ;(artifact.body as Extract<SchemaType["body"], { tag: "record" }>).fields[3]!.name = "final"
    expect(validateSchemaGraph({ defs: new Map(), root: renamed })).toEqual([
      expect.objectContaining({
        code: "role-shape-mismatch",
        message: expect.stringContaining(
          "[id, parts, append, last], found [id, parts, append, final]",
        ),
      }),
    ])
    const root = {
      ...t.json(),
      metadata: { ...emptyMetadata(), role: { tag: "other" as const, val: "TaskUpdate" } },
    }
    expect(validateSchemaGraph({ defs: new Map(), root })).toEqual([])
  })

  it("round-trips recursive definitions and rich nodes through canonical WIT", () => {
    const metadata = emptyMetadata()
    const node = t.record([
      {
        name: "name",
        body: schemaType({ tag: "text", restrictions: { minLength: 1 } }),
        metadata,
      },
      { name: "children", body: t.list(t.ref("example.node")), metadata },
      { name: "created", body: t.datetime(), metadata },
    ])
    const graph = {
      defs: new Map([["example.node", { name: "Node", body: node }]]),
      root: t.ref("example.node"),
    }
    expect(validateSchemaGraph(graph)).toEqual([])
    expect(schemaGraphFromWit(schemaGraphToWit(graph))).toEqual(graph)

    const value = v.record([
      v.text("root", "en"),
      v.list([]),
      v.datetime({ seconds: 1n, nanoseconds: 2 }),
    ])
    expect(schemaValueFromWit(schemaValueToWit(value))).toEqual(value)
  })

  it("rejects duplicate affine handles before moving either occurrence", () => {
    const raw = {} as RawSecret
    const handle = createGuestSecretHandle(SECRET_INTERNAL, raw)
    expect(() => schemaValueToWit(v.list([v.secret(handle), v.secret(handle)]))).toThrow(
      /more than once/,
    )
    expect(schemaValueToWit(v.secret(handle)).valueNodes[0]?.tag).toBe("secret-value")
  })

  it("rolls back adopted capabilities when a composite conversion fails", () => {
    const raw = {} as RawSecret
    expect(() =>
      withCapabilityAdoptionTransaction((transaction) => {
        adoptGuestSecretHandle(SECRET_INTERNAL, raw, transaction)
        throw new Error("later field failed")
      }),
    ).toThrow("later field failed")
    expect(createGuestSecretHandle(SECRET_INTERNAL, raw)).toBeDefined()
  })
})
