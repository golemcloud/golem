// Copyright 2024-2026 Golem Cloud
//
// Licensed under the Golem Source License v1.1 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://license.golem.cloud/LICENSE
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// The standard multimodal value and the task update, as the host defines them
// in golem-schema's `multimodal` module, with their value codecs. Every SDK is
// checked against the same shapes.

import type { Role } from "golem:core/types@2.0.0"
import type { JsonValue } from "../../SchemaRef.js"
import { assertJsonValue, parseJsonValue, stringifyJsonValue } from "./json.js"
import {
  emptyMetadata,
  field,
  schemaType,
  t,
  v,
  variantCase,
  type SchemaGraph,
  type SchemaType,
  type SchemaValue,
  type TypeId,
} from "./model.js"

const STANDARD_MULTIMODAL_ROLE: Role = { tag: "standard-multimodal" }
const TASK_UPDATE_ROLE: Role = { tag: "task-update" }

const TEXT_PART_CASE = 0
const BINARY_PART_CASE = 1
const DATA_PART_CASE = 2
const BINARY_INLINE_CASE = 0
const PROGRESS_CASE = 0
const ARTIFACT_CASE = 1

/** Optional fields every standard part carries. */
export interface PartAnnotations {
  readonly mediaType?: string
  readonly filename?: string
  readonly metadata?: Readonly<Record<string, JsonValue>>
}

/** The content of a binary part: inline bytes or a URL reference. */
export type BinaryPartContent =
  | { readonly _tag: "inline"; readonly bytes: Uint8Array }
  | { readonly _tag: "url"; readonly url: string }

/** One part of the standard multimodal value. */
export type Part =
  | ({ readonly _tag: "text"; readonly text: string } & PartAnnotations)
  | ({ readonly _tag: "binary"; readonly content: BinaryPartContent } & PartAnnotations)
  | ({ readonly _tag: "data"; readonly data: JsonValue } & PartAnnotations)

/** The standard multimodal value. */
export type StandardMultimodal = ReadonlyArray<Part>

/** A progress or artifact update that an A2A handler streams. */
export type TaskUpdate =
  | { readonly _tag: "progress"; readonly parts: StandardMultimodal }
  | {
      readonly _tag: "artifact"
      readonly id: string
      readonly parts: StandardMultimodal
      readonly append: boolean
      readonly last: boolean
    }

function partRecord(name: string, first: SchemaType): SchemaType {
  return t.record([
    field(name, first),
    field("media-type", t.option(t.string())),
    field("filename", t.option(t.string())),
    field("metadata", t.option(t.map(t.string(), t.json()))),
  ])
}

function withRole(type: SchemaType, role: Role): SchemaType {
  return { body: type.body, metadata: { ...emptyMetadata(), role } }
}

function standardPartType(): SchemaType {
  return t.variant([
    variantCase("text", partRecord("text", t.string())),
    variantCase(
      "binary",
      partRecord(
        "content",
        t.variant([
          variantCase("inline", schemaType({ tag: "binary", restrictions: {} })),
          variantCase("url", t.url({})),
        ]),
      ),
    ),
    variantCase("data", partRecord("data", t.json())),
  ])
}

/** The standard multimodal value: a list of parts with the `standard-multimodal` role. */
export function standardMultimodalType(): SchemaType {
  return withRole(t.list(standardPartType()), STANDARD_MULTIMODAL_ROLE)
}

/** The task update: a progress or artifact variant with the `task-update` role. */
export function taskUpdateType(): SchemaType {
  return withRole(
    t.variant([
      variantCase("progress", standardMultimodalType()),
      variantCase(
        "artifact",
        t.record([
          field("id", t.string()),
          field("parts", standardMultimodalType()),
          field("append", t.bool()),
          field("last", t.bool()),
        ]),
      ),
    ]),
    TASK_UPDATE_ROLE,
  )
}

// ---------- Value guards and codecs ----------

function partIssue(part: unknown): string | undefined {
  if (part === null || typeof part !== "object") return "a part must be an object"
  const p = part as Record<string, unknown>
  switch (p._tag) {
    case "text":
      if (typeof p.text !== "string") return "a text part needs a string `text`"
      break
    case "binary": {
      const c = p.content as Record<string, unknown> | undefined
      const valid =
        (c?._tag === "inline" && c.bytes instanceof Uint8Array) ||
        (c?._tag === "url" && typeof c.url === "string")
      if (!valid) return "a binary part needs inline `bytes` or a `url` content"
      break
    }
    case "data":
      try {
        assertJsonValue(p.data)
      } catch (error) {
        return `a data part needs JSON \`data\`: ${String(error)}`
      }
      break
    default:
      return "a part `_tag` must be text, binary or data"
  }
  if (p.mediaType !== undefined && typeof p.mediaType !== "string")
    return "`mediaType` must be a string"
  if (p.filename !== undefined && typeof p.filename !== "string")
    return "`filename` must be a string"
  if (p.metadata !== undefined) {
    if (p.metadata === null || typeof p.metadata !== "object" || Array.isArray(p.metadata))
      return "`metadata` must be an object"
    try {
      for (const value of Object.values(p.metadata)) assertJsonValue(value)
    } catch (error) {
      return `\`metadata\` values must be JSON: ${String(error)}`
    }
  }
  return undefined
}

/** Is this a well-formed standard multimodal value? */
export function isStandardMultimodal(value: unknown): value is StandardMultimodal {
  return Array.isArray(value) && value.every((part) => partIssue(part) === undefined)
}

/** Is this a well-formed task update? */
export function isTaskUpdate(value: unknown): value is TaskUpdate {
  if (value === null || typeof value !== "object") return false
  const u = value as Record<string, unknown>
  if (u._tag === "artifact") {
    if (typeof u.id !== "string" || typeof u.append !== "boolean" || typeof u.last !== "boolean")
      return false
  } else if (u._tag !== "progress") {
    return false
  }
  return isStandardMultimodal(u.parts)
}

function optionalString(value: string | undefined): SchemaValue {
  return v.option(value === undefined ? undefined : v.string(value))
}

function partToValue(part: Part): SchemaValue {
  const annotations = [
    optionalString(part.mediaType),
    optionalString(part.filename),
    v.option(
      part.metadata === undefined
        ? undefined
        : v.map(
            Object.entries(part.metadata).map(([key, value]) => ({
              key: v.string(key),
              value: v.json(stringifyJsonValue(value)),
            })),
          ),
    ),
  ]
  switch (part._tag) {
    case "text":
      return v.variant(TEXT_PART_CASE, v.record([v.string(part.text), ...annotations]))
    case "binary": {
      const content =
        part.content._tag === "inline"
          ? v.variant(BINARY_INLINE_CASE, v.binary(part.content.bytes))
          : v.variant(1, v.url(part.content.url))
      return v.variant(BINARY_PART_CASE, v.record([content, ...annotations]))
    }
    case "data":
      return v.variant(
        DATA_PART_CASE,
        v.record([v.json(stringifyJsonValue(part.data)), ...annotations]),
      )
  }
}

function expect<Tag extends SchemaValue["tag"]>(
  value: SchemaValue | undefined,
  tag: Tag,
): Extract<SchemaValue, { tag: Tag }> {
  if (value?.tag !== tag) {
    throw new TypeError(`standard multimodal: expected a ${tag} value, got ${value?.tag}`)
  }
  return value as Extract<SchemaValue, { tag: Tag }>
}

function partFromValue(value: SchemaValue): Part {
  const variant = expect(value, "variant")
  const fields = expect(variant.payload, "record").fields
  const mediaType = expect(fields[1], "option").value
  const filename = expect(fields[2], "option").value
  const metadata = expect(fields[3], "option").value
  const annotations: {
    mediaType?: string
    filename?: string
    metadata?: Record<string, JsonValue>
  } = {}
  if (mediaType !== undefined) annotations.mediaType = expect(mediaType, "string").value
  if (filename !== undefined) annotations.filename = expect(filename, "string").value
  if (metadata !== undefined) {
    const record: Record<string, JsonValue> = {}
    for (const entry of expect(metadata, "map").entries) {
      // A plain assignment of `__proto__` would replace the prototype instead of adding a key.
      Object.defineProperty(record, expect(entry.key, "string").value, {
        value: parseJsonValue(expect(entry.value, "json").value),
        enumerable: true,
        writable: true,
        configurable: true,
      })
    }
    annotations.metadata = record
  }
  switch (variant.caseIndex) {
    case TEXT_PART_CASE:
      return { _tag: "text", text: expect(fields[0], "string").value, ...annotations }
    case BINARY_PART_CASE: {
      const content = expect(fields[0], "variant")
      return {
        _tag: "binary",
        content:
          content.caseIndex === BINARY_INLINE_CASE
            ? { _tag: "inline", bytes: expect(content.payload, "binary").bytes }
            : { _tag: "url", url: expect(content.payload, "url").value },
        ...annotations,
      }
    }
    case DATA_PART_CASE:
      return {
        _tag: "data",
        data: parseJsonValue(expect(fields[0], "json").value),
        ...annotations,
      }
    default:
      throw new TypeError(`standard multimodal: unknown part case ${variant.caseIndex}`)
  }
}

/** Encode a standard multimodal value. */
export function standardMultimodalToValue(value: StandardMultimodal): SchemaValue {
  return v.list(value.map(partToValue))
}

/** Decode a standard multimodal value. */
export function standardMultimodalFromValue(value: SchemaValue): StandardMultimodal {
  return expect(value, "list").elements.map(partFromValue)
}

/** Encode a task update. */
export function taskUpdateToValue(update: TaskUpdate): SchemaValue {
  return update._tag === "progress"
    ? v.variant(PROGRESS_CASE, standardMultimodalToValue(update.parts))
    : v.variant(
        ARTIFACT_CASE,
        v.record([
          v.string(update.id),
          standardMultimodalToValue(update.parts),
          v.bool(update.append),
          v.bool(update.last),
        ]),
      )
}

/** Decode a task update. */
export function taskUpdateFromValue(value: SchemaValue): TaskUpdate {
  const variant = expect(value, "variant")
  if (variant.caseIndex === PROGRESS_CASE) {
    return { _tag: "progress", parts: standardMultimodalFromValue(variant.payload!) }
  }
  const [id, parts, append, last] = expect(variant.payload, "record").fields
  return {
    _tag: "artifact",
    id: expect(id, "string").value,
    parts: standardMultimodalFromValue(parts!),
    append: expect(append, "bool").value,
    last: expect(last, "bool").value,
  }
}

// ---------- Shape check ----------

/**
 * Check that a type with the `standard-multimodal` or `task-update` role has
 * that role's shape. Returns the first difference, or `undefined` for a match
 * or any other role. Restrictions and metadata other than the role are not
 * compared.
 */
export function checkRoleShape(graph: SchemaGraph, type: SchemaType): string | undefined {
  const role = type.metadata.role?.tag
  const expected =
    role === "standard-multimodal"
      ? standardMultimodalType()
      : role === "task-update"
        ? taskUpdateType()
        : undefined
  if (expected === undefined) return undefined
  return compareShape(graph, expected, type, [])
}

function resolve(graph: SchemaGraph, type: SchemaType): SchemaType | undefined {
  let current = type
  const visited = new Set<TypeId>()
  while (current.body.tag === "ref") {
    const id = current.body.id
    if (visited.has(id)) return undefined
    visited.add(id)
    const definition = graph.defs.get(id)
    if (definition === undefined) return undefined
    current = definition.body
  }
  return current
}

function compareShape(
  graph: SchemaGraph,
  expected: SchemaType,
  actualType: SchemaType,
  path: ReadonlyArray<string>,
): string | undefined {
  const at = path.length === 0 ? "the root" : `\`${path.join(".")}\``
  const actual = resolve(graph, actualType)
  if (actual === undefined) return `${at} has an unresolvable reference`
  const actualRole = actualType.metadata.role?.tag ?? actual.metadata.role?.tag
  const expectedRole = expected.metadata.role?.tag
  if (path.length > 0 && expectedRole !== actualRole) {
    return `${at} must have role ${expectedRole ?? "none"}, found ${actualRole ?? "none"}`
  }
  const e = expected.body
  const a = actual.body
  if (e.tag !== a.tag) return `${at} must be ${e.tag}, found ${a.tag}`
  switch (e.tag) {
    case "record": {
      const fields = (a as typeof e).fields
      const eNames = e.fields.map((f) => f.name).join(", ")
      const aNames = fields.map((f) => f.name).join(", ")
      if (eNames !== aNames) return `${at} must have the fields [${eNames}], found [${aNames}]`
      for (let i = 0; i < e.fields.length; i++) {
        const diff = compareShape(graph, e.fields[i]!.body, fields[i]!.body, [
          ...path,
          e.fields[i]!.name,
        ])
        if (diff !== undefined) return diff
      }
      return undefined
    }
    case "variant": {
      const cases = (a as typeof e).cases
      const eNames = e.cases.map((c) => c.name).join(", ")
      const aNames = cases.map((c) => c.name).join(", ")
      if (eNames !== aNames) return `${at} must have the cases [${eNames}], found [${aNames}]`
      for (let i = 0; i < e.cases.length; i++) {
        const ep = e.cases[i]!.payload
        const ap = cases[i]!.payload
        const casePath = [...path, e.cases[i]!.name]
        if (ep === undefined || ap === undefined) {
          if (ep !== ap) return `\`${casePath.join(".")}\` has a different payload`
          continue
        }
        const diff = compareShape(graph, ep, ap, casePath)
        if (diff !== undefined) return diff
      }
      return undefined
    }
    case "list":
    case "option":
      return compareShape(graph, e.element, (a as typeof e).element, path)
    case "map":
      return (
        compareShape(graph, e.key, (a as typeof e).key, path) ??
        compareShape(graph, e.value, (a as typeof e).value, path)
      )
    default:
      return undefined
  }
}
