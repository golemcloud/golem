import type { SchemaGraph, SchemaType, SchemaTypeBody } from "./schema-model/model.js"
import { composeSchemaGraphs } from "./schema-model/builder.js"
import { parseJsonValue, stringifyJsonValue } from "./schema-model/json.js"
import { validateSchemaGraph } from "./schema-model/validation.js"
import { SchemaRef } from "../SchemaRef.js"

const canonicalName = (name: string): string => {
  const words: string[] = []
  for (const word of name.split(/[^\p{Alphabetic}\p{Number}]+/u)) {
    const chars = [...word]
    let start = 0
    let mode: "boundary" | "lower" | "upper" = "boundary"
    for (let i = 0; i < chars.length; i++) {
      const char = chars[i]!
      const next = chars[i + 1]
      if (next === undefined) {
        words.push(chars.slice(start).join(""))
        break
      }
      const upper = /\p{Uppercase}/u.test(char)
      const nextMode: "boundary" | "lower" | "upper" = /\p{Lowercase}/u.test(char)
        ? "lower"
        : upper
          ? "upper"
          : mode
      if (nextMode === "lower" && /\p{Uppercase}/u.test(next)) {
        words.push(chars.slice(start, i + 1).join(""))
        start = i + 1
        mode = "boundary"
      } else if (mode === "upper" && upper && /\p{Lowercase}/u.test(next)) {
        words.push(chars.slice(start, i).join(""))
        start = i
        mode = "boundary"
      } else {
        mode = nextMode
      }
    }
  }
  // Match heck's scalar casing, including its terminal sigma rule.
  return words
    .map((word, index) =>
      [...word]
        .map((char, i, chars) =>
          index > 0 && i === 0
            ? char.toUpperCase()
            : char === "Σ" && i === chars.length - 1
              ? "ς"
              : char.toLowerCase(),
        )
        .join(""),
    )
    .join("")
}

export const configName = (name: string): string => {
  const canonical = canonicalName(name)
  if (!/^[A-Za-z_-][A-Za-z0-9_-]*$/.test(name) || !/^[A-Za-z_-][A-Za-z0-9_-]*$/.test(canonical))
    throw new Error(`invalid config field '${name}'`)
  return canonical
}

/** Project only config metadata; the source codec still reads native properties positionally. */
export const configGraph = (source: SchemaGraph, scope: string): SchemaGraph => {
  const composed = composeSchemaGraphs([source], scope)
  const graph = { defs: composed.defs, root: composed.roots[0]! }
  const refId = (id: string) => `${id}/config`
  const examples: Array<{
    source: SchemaType
    target: SchemaType
    texts: ReadonlyArray<string>
    values: string[]
  }> = []
  const metadata = (
    original: SchemaType["metadata"],
    source: SchemaType,
    target: SchemaType,
  ): SchemaType["metadata"] => {
    if (original.examples.length === 0) return original
    const values: string[] = []
    examples.push({ source, target, texts: original.examples, values })
    return { ...original, examples: values }
  }
  const visit = (type: SchemaType): SchemaType => {
    const body = type.body
    let projected: SchemaTypeBody = body
    switch (body.tag) {
      case "ref":
        projected = { ...body, id: refId(body.id) }
        break
      case "record": {
        const names = new Set<string>()
        projected = {
          ...body,
          fields: body.fields.map((field) => {
            const name = configName(field.name)
            if (names.has(name)) throw new Error(`duplicate canonical config field '${name}'`)
            names.add(name)
            const body = visit(field.body)
            return { ...field, name, body, metadata: metadata(field.metadata, field.body, body) }
          }),
        }
        break
      }
      case "union":
        projected = {
          ...body,
          branches: body.branches.map((branch) => {
            const rule = branch.discriminator
            const discriminator =
              rule.tag === "field-equals"
                ? { ...rule, val: { ...rule.val, fieldName: configName(rule.val.fieldName) } }
                : rule.tag === "field-absent"
                  ? { ...rule, val: configName(rule.val) }
                  : rule
            const body = visit(branch.body)
            return {
              ...branch,
              discriminator,
              body,
              metadata: metadata(branch.metadata, branch.body, body),
            }
          }),
        }
        break
      case "enum": {
        const names = new Set<string>()
        projected = {
          ...body,
          cases: body.cases.map((entry) => {
            const name = canonicalName(entry)
            if (names.has(name)) throw new Error(`duplicate canonical config case '${name}'`)
            names.add(name)
            return name
          }),
        }
        break
      }
      case "variant": {
        const names = new Set<string>()
        projected = {
          ...body,
          cases: body.cases.map((entry) => {
            const name = canonicalName(entry.name)
            if (names.has(name)) throw new Error(`duplicate canonical config case '${name}'`)
            names.add(name)
            const payload = entry.payload && visit(entry.payload)
            return {
              ...entry,
              name,
              payload,
              metadata:
                entry.payload && payload
                  ? metadata(entry.metadata, entry.payload, payload)
                  : entry.metadata,
            }
          }),
        }
        break
      }
      case "tuple":
        projected = { ...body, elements: body.elements.map(visit) }
        break
      case "map":
        projected = { ...body, key: visit(body.key), value: visit(body.value) }
        break
      case "option":
      case "list":
      case "fixed-list":
        projected = { ...body, element: visit(body.element) }
        break
      case "result":
        projected = { ...body, ok: body.ok && visit(body.ok), err: body.err && visit(body.err) }
        break
    }
    const target = { ...type, body: projected }
    return { ...target, metadata: metadata(type.metadata, type, target) }
  }
  const projected = {
    root: visit(graph.root),
    defs: new Map(
      [...graph.defs].map(([id, definition]) => [
        refId(id),
        { ...definition, body: visit(definition.body) },
      ]),
    ),
  }
  const errors = validateSchemaGraph(projected)
  if (errors.length > 0) throw new Error(errors.map((error) => error.message).join("; "))
  for (const example of examples) {
    const original = SchemaRef.fromImmutableGraph(graph, example.source)
    const target = SchemaRef.fromImmutableGraph(projected, example.target)
    example.values.push(
      ...example.texts.map((text) =>
        stringifyJsonValue(target.unpackJson(original.packJson(parseJsonValue(text)))),
      ),
    )
  }
  return projected
}
