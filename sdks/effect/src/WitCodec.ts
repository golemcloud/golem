/**
 * @since 1.6.0
 *
 * Compiles an Effect Schema into the `golem:core/types@2.0.0` schema model:
 * a recursive {@link SchemaType} (the WIT type) plus a bidirectional value
 * codec to/from {@link SchemaValue}. The flat wire carriers
 * (`schema-graph` / `schema-value-tree`) are produced from these by
 * `./internal/schema-model/wit.ts` at the dispatch boundary.
 */
import {
  Effect,
  HashMap,
  Option,
  Result,
  Schema,
  SchemaAST,
  SchemaGetter,
  SchemaIssue,
  Stream,
} from "effect"
import {
  field,
  emptyMetadata,
  schemaType,
  t,
  v,
  variantCase,
  type NumericBound,
  type NumericRestrictions,
  type SchemaGraph,
  type MetadataEnvelope,
  type SchemaType,
  type SchemaValue,
  type UnionBranch,
  type VariantCaseType,
} from "./internal/schema-model/model.js"
import { validateSchemaGraph } from "./internal/schema-model/validation.js"
import { hasDeclaredField, readDeclaredField } from "./internal/schema-model/fields.js"
import {
  GuestQuotaTokenHandle,
  isGuestQuotaTokenHandle,
  peekGuestQuotaTokenHandle,
} from "./internal/schema-model/quotaTokenHandle.js"
import { QUOTA_INTERNAL } from "./internal/schema-model/quotaInternal.js"
import { WIT_QUOTA_TOKEN_RESOURCE_NAME_ANNOTATION_KEY } from "./internal/schema-model/annotations.js"
import type * as CoreTypes from "golem:core/types@2.0.0"
import {
  schemaGraphToWit,
  schemaValueFromWit,
  schemaValueToWit,
  restoreEncodedCapabilitiesOnAbort,
  schemaValueToWitAsync,
  assertSchemaValueRepresentable,
  preflightWitValueTree,
} from "./internal/schema-model/wit.js"
import { withCapabilityTransaction } from "./internal/schema-model/capabilityTransaction.js"
import {
  variantCaseNameAnnotationKey,
  witNumericRestrictionsKey,
  witPrincipalRefAnnotationKey,
  witQuotaTokenAnnotationKey,
  witTypeAnnotationKey,
  witTypedArrayAnnotationKey,
  witMetadataAnnotationKey,
  witSchemaNodeAnnotationKey,
  type NumericRestrictionsInput,
  type WitSchemaNode,
  type WitNumericKind,
  type WitTypedArrayKind,
} from "./WitTypes.js"
import { agentStreamFromHandle, agentStreamToHandle } from "./internal/agentStream.js"
import { GuestSecretHandle, peekGuestSecretHandle } from "./internal/schema-model/secretHandle.js"
import { SECRET_INTERNAL } from "./internal/schema-model/secretInternal.js"
import {
  assignGuestPermissionCardHandleKind,
  GuestPermissionCardHandle,
  peekGuestPermissionCardHandle,
} from "./internal/schema-model/permissionCardHandle.js"
import { PERMISSION_CARD_INTERNAL } from "./internal/schema-model/permissionCardInternal.js"
import { SchemaRef, SchemaRenderError, type JsonValue } from "./SchemaRef.js"
import { packJson, unpackJson, toCanonicalJson } from "./internal/reflection/schemaRender.js"
import { parseJsonValue, stringifyJsonValue } from "./internal/schema-model/json.js"
import {
  standardMultimodalFromValue,
  standardMultimodalToValue,
  standardMultimodalType,
  taskUpdateFromValue,
  taskUpdateToValue,
  taskUpdateType,
} from "./internal/schema-model/multimodalShape.js"
import { schemaValueConforms } from "./internal/reflection/schemaValidation.js"

// Branded so `Durability.wrap` (and any other downstream consumer that uses
// nominal SDK-error detection) can route this into the defect channel without
// `_tag`-string sniffing. `Symbol.for(...)` guarantees the same runtime symbol
// across modules.
const sdkErrorBrand: unique symbol = Symbol.for("effect-golem/durable-function/sdk-error")

/**
 * Raised by {@link toWitCodec} (and registration helpers that compile a user
 * schema) when an Effect Schema construct cannot be represented in the Golem
 * schema model.
 *
 * @since 1.6.0
 * @category errors
 */
export class UnsupportedSchemaError {
  readonly _tag = "UnsupportedSchemaError"
  readonly [sdkErrorBrand] = true
  constructor(readonly reason: string) {}
}

/**
 * A pair of pure transforms mirroring a single AST node onto its
 * {@link SchemaValue} representation. They operate on the user schema's
 * **encoded** values, never the decoded domain values — so the user's own
 * decode/encode logic (refinements, transformations, branded types, …) still
 * runs when the full codec is evaluated.
 */
interface ValuePair {
  /** Encoded → schema value. Called during `Schema.encode`. */
  readonly toValue: (encoded: any) => SchemaValue
  /** Schema value → encoded. Called during `Schema.decode`. */
  readonly fromValue: (value: SchemaValue) => any
  readonly wire?: WirePair
}

interface WirePair {
  readonly write: (value: any, writer: WireWriter) => number
  readonly read: (nodes: CoreTypes.SchemaValueNode[], index: number) => any
}

class WireWriter {
  readonly nodes: CoreTypes.SchemaValueNode[] = []
  add(node: CoreTypes.SchemaValueNode): number {
    this.nodes.push(node)
    return this.nodes.length - 1
  }
}

const wireCodecs = new WeakMap<Schema.Top, Schema.Top>()
const sequenceWire = (
  tag: "tuple-value" | "fixed-list-value",
  pairs: ReadonlyArray<ValuePair>,
  length: number,
): WirePair | undefined =>
  pairs.every((p) => p.wire)
    ? {
        write: (xs, writer) => {
          if (tag === "fixed-list-value" && xs.length !== length)
            throw new Error(`value: expected ${tag} with ${length} elements`)
          return writer.add({
            tag,
            val: Array.from({ length }, (_, i) =>
              pairs[i % pairs.length]!.wire!.write(xs[i], writer),
            ),
          })
        },
        read: (nodes, index) => {
          const indices = wireNode(nodes, index, tag).val
          if (indices.length !== length)
            throw new Error(`value: expected ${tag} with ${length} elements`)
          return indices.map((child, i) => pairs[i % pairs.length]!.wire!.read(nodes, child))
        },
      }
    : undefined

const mapWire = (
  key: ValuePair,
  value: ValuePair,
  native: boolean,
  hash = false,
): WirePair | undefined =>
  key.wire && value.wire
    ? {
        write: (map, writer) => {
          const entries = hash ? HashMap.toEntries(map) : map.entries()
          if (native)
            return writer.add({
              tag: "map-value",
              val: Array.from(entries as Iterable<[unknown, unknown]>, ([k, v]) => ({
                key: key.wire!.write(k, writer),
                value: value.wire!.write(v, writer),
              })),
            })
          return writer.add({
            tag: "list-value",
            val: Array.from(entries as Iterable<[unknown, unknown]>, ([k, v]) =>
              writer.add({
                tag: "tuple-value",
                val: [key.wire!.write(k, writer), value.wire!.write(v, writer)],
              }),
            ),
          })
        },
        read: (nodes, index) => {
          const entries: Array<[unknown, unknown]> = native
            ? wireNode(nodes, index, "map-value").val.map((e) => [
                key.wire!.read(nodes, e.key),
                value.wire!.read(nodes, e.value),
              ])
            : wireNode(nodes, index, "list-value").val.map((i) => {
                const tuple = wireNode(nodes, i, "tuple-value").val
                if (tuple.length !== 2) throw new Error("value: expected tuple with 2 elements")
                return [key.wire!.read(nodes, tuple[0]!), value.wire!.read(nodes, tuple[1]!)]
              })
          return hash ? HashMap.fromIterable(entries) : new Map(entries)
        },
      }
    : undefined

const wireNode = <T extends CoreTypes.SchemaValueNode["tag"]>(
  nodes: CoreTypes.SchemaValueNode[],
  index: number,
  tag: T,
): Extract<CoreTypes.SchemaValueNode, { tag: T }> => {
  const node = nodes[index]!
  if (node.tag !== tag) throw new Error(`value: expected ${tag}, received ${node.tag}`)
  return node as Extract<CoreTypes.SchemaValueNode, { tag: T }>
}

let conversionContext: ReturnType<typeof Effect.context<any>> extends Effect.Effect<
  infer C,
  any,
  any
>
  ? C | undefined
  : never

const withConversionContext = <A>(
  context: NonNullable<typeof conversionContext>,
  f: () => A,
): A => {
  const previous = conversionContext
  conversionContext = context
  try {
    return f()
  } finally {
    conversionContext = previous
  }
}

const requireConversionContext = (): NonNullable<typeof conversionContext> => {
  if (conversionContext === undefined)
    throw new Error("stream conversion requires an Effect context")
  return conversionContext
}

/**
 * The full mapping for a single Effect Schema:
 *
 * - `graph`  — a self-contained `SchemaGraph` (`root` schema type + nominal
 *              defs; defs are empty for the structural shapes we emit)
 * - `isUnit` — true for void/undefined returns (→ WIT `output-schema.unit`);
 *              the graph/codec are placeholders in that case
 * - `codec`  — `Codec<domainType, SchemaValue>`, composed on top of the user's
 *              own schema so refinements/transformations are honoured
 *
 * @since 1.6.0
 * @category codecs
 */
export interface WitCodec<S extends Schema.Top> {
  readonly schema: S
  readonly graph: SchemaGraph
  readonly isUnit: boolean
  readonly codec: Schema.Codec<S["Type"], SchemaValue, S["DecodingServices"], S["EncodingServices"]>
}

/** A schema-native compiler result with direct sync and async wire conversion. */
export interface CompiledWitCodec<S extends Schema.Top> extends WitCodec<S> {
  readonly schemaGraph: CoreTypes.SchemaGraph
  readonly encode: (
    value: S["Type"],
  ) => Effect.Effect<CoreTypes.SchemaValueTree, Schema.SchemaError, S["EncodingServices"]>
  readonly encodeAsync: (
    value: S["Type"],
  ) => Effect.Effect<CoreTypes.SchemaValueTree, Schema.SchemaError, S["EncodingServices"]>
  readonly decode: (
    value: CoreTypes.SchemaValueTree,
  ) => Effect.Effect<S["Type"], Schema.SchemaError, S["DecodingServices"]>
}

/** A compiled schema whose public boundary is the schema model's canonical JSON representation. */
export interface CompiledJsonCodec<S extends Schema.Top> {
  readonly schema: S
  readonly jsonSchema: JsonValue
  readonly decode: (
    value: JsonValue,
  ) => Effect.Effect<S["Type"], Schema.SchemaError, S["DecodingServices"]>
  readonly encode: (
    value: S["Type"],
  ) => Effect.Effect<JsonValue, Schema.SchemaError, S["EncodingServices"]>
}

/** Leaf pair for a primitive whose schema value carries a single `value`. */
const primPair = (
  make: (val: any) => SchemaValue,
  numericTag?: WitNumericKind,
  coerce: (val: any) => any = (val) => val,
): ValuePair => {
  const tag =
    numericTag ??
    (make === v.string
      ? "string"
      : make === v.bool
        ? "bool"
        : make === v.char
          ? "char"
          : make === v.f64
            ? "f64"
            : make === v.s64
              ? "s64"
              : make === v.path
                ? "path"
                : make === v.url
                  ? "url"
                  : make === v.uuid
                    ? "uuid"
                    : make === v.datetime
                      ? "datetime"
                      : make === v.quantity
                        ? "quantity"
                        : undefined)
  const wireTag = (
    tag === "quantity" ? "quantity-value-node" : `${tag}-value`
  ) as CoreTypes.SchemaValueNode["tag"]
  return {
    toValue: (val) => make(val),
    fromValue: (sv) => (sv as { value: unknown }).value,
    ...(tag === undefined
      ? {}
      : {
          wire: {
            write: (val: any, writer: WireWriter) => {
              return writer.add({
                tag: wireTag,
                val: coerce(val),
              } as CoreTypes.SchemaValueNode)
            },
            read: (nodes: CoreTypes.SchemaValueNode[], index: number) =>
              (wireNode(nodes, index, wireTag) as { val: unknown }).val,
          },
        }),
  }
}

const assertValueShape = (
  graph: SchemaGraph,
  type: SchemaType,
  value: SchemaValue,
  path = "value",
): void => {
  const body = type.body.tag === "ref" ? graph.defs.get(type.body.id)?.body.body : type.body
  if (body === undefined) throw new Error(`${path}: unresolved schema reference`)
  const expectedTag = body.tag === "fixed-list" ? "fixed-list" : body.tag
  if (value.tag !== expectedTag) {
    throw new Error(`${path}: expected ${expectedTag}, received ${value.tag}`)
  }
  switch (body.tag) {
    case "record":
      if (value.tag !== "record" || value.fields.length !== body.fields.length) {
        throw new Error(`${path}: expected record with ${body.fields.length} fields`)
      }
      body.fields.forEach((field, i) =>
        assertValueShape(graph, field.body, value.fields[i]!, `${path}.${field.name}`),
      )
      break
    case "tuple":
      if (value.tag !== "tuple" || value.elements.length !== body.elements.length) {
        throw new Error(`${path}: expected tuple with ${body.elements.length} elements`)
      }
      body.elements.forEach((element, i) =>
        assertValueShape(graph, element, value.elements[i]!, `${path}[${i}]`),
      )
      break
    case "list":
      if (value.tag === "list") {
        value.elements.forEach((element, i) =>
          assertValueShape(graph, body.element, element, `${path}[${i}]`),
        )
      }
      break
    case "fixed-list":
      if (value.tag !== "fixed-list" || value.elements.length !== body.length) {
        throw new Error(`${path}: expected fixed-list with ${body.length} elements`)
      }
      value.elements.forEach((element, i) =>
        assertValueShape(graph, body.element, element, `${path}[${i}]`),
      )
      break
    case "option":
      if (value.tag === "option" && value.value !== undefined) {
        assertValueShape(graph, body.element, value.value, `${path}.some`)
      }
      break
    case "variant": {
      if (value.tag !== "variant") break
      const variant = body.cases[value.caseIndex]
      if (variant === undefined) throw new Error(`${path}: invalid variant case ${value.caseIndex}`)
      if ((variant.payload === undefined) !== (value.payload === undefined)) {
        throw new Error(`${path}: variant payload arity mismatch`)
      }
      if (variant.payload !== undefined && value.payload !== undefined) {
        assertValueShape(graph, variant.payload, value.payload, `${path}.${variant.name}`)
      }
      break
    }
    case "enum":
      if (value.tag === "enum" && body.cases[value.caseIndex] === undefined) {
        throw new Error(`${path}: invalid enum case ${value.caseIndex}`)
      }
      break
    case "flags":
      if (value.tag !== "flags" || value.flags.length !== body.names.length) {
        throw new Error(`${path}: expected flags with ${body.names.length} values`)
      }
      break
    case "union": {
      if (value.tag !== "union") break
      const branch = body.branches.find((candidate) => candidate.tag === value.unionTag)
      if (branch === undefined) throw new Error(`${path}: unknown union branch '${value.unionTag}'`)
      assertValueShape(graph, branch.body, value.body, `${path}.${branch.tag}`)
      break
    }
  }
}

/**
 * Mapping from a {@link WitNumericKind} annotation to the matching schema-type
 * constructor, schema-value constructor, and a coercion re-shaping the encoded
 * JS value into what the value expects (e.g. `bigint` for `u64`/`s64`).
 */
const numericMapping: Record<
  WitNumericKind,
  {
    make: (r?: NumericRestrictions) => SchemaType
    toV: (v: any) => SchemaValue
    coerce: (v: any) => any
  }
> = {
  u8: { make: t.u8, toV: v.u8, coerce: (v) => v },
  u16: { make: t.u16, toV: v.u16, coerce: (v) => v },
  u32: { make: t.u32, toV: v.u32, coerce: (v) => v },
  u64: {
    make: t.u64,
    toV: v.u64,
    coerce: (v) => (typeof v === "bigint" ? v : BigInt(v as number)),
  },
  s8: { make: t.s8, toV: v.s8, coerce: (v) => v },
  s16: { make: t.s16, toV: v.s16, coerce: (v) => v },
  s32: { make: t.s32, toV: v.s32, coerce: (v) => v },
  s64: {
    make: t.s64,
    toV: v.s64,
    coerce: (v) => (typeof v === "bigint" ? v : BigInt(v as number)),
  },
  f32: { make: t.f32, toV: v.f32, coerce: (v) => v },
  f64: { make: t.f64, toV: v.f64, coerce: (v) => v },
}

/**
 * Look up an annotation by key on an AST node. Effect Schema attaches
 * annotations from `Schema.annotate(...)` to the *last check* (refinement),
 * not the AST root, so we delegate to `SchemaAST.resolveAt` which knows the
 * right traversal order.
 */
const annotationOf = <T = unknown>(a: SchemaAST.AST, key: string): T | undefined =>
  (
    SchemaAST as unknown as {
      resolveAt: <U>(k: string) => (a: SchemaAST.AST) => U | undefined
    }
  ).resolveAt<T>(key)(a)

const metadataOf = (a: SchemaAST.AST): MetadataEnvelope => {
  const annotations = (a.annotations ?? {}) as Record<string, unknown>
  const explicit = annotationOf<Partial<MetadataEnvelope>>(a, witMetadataAnnotationKey) ?? {}
  return {
    ...emptyMetadata(),
    ...(typeof annotations.description === "string" ? { doc: annotations.description } : {}),
    ...(typeof annotations.deprecated === "string" ? { deprecated: annotations.deprecated } : {}),
    ...explicit,
    aliases: explicit.aliases ? [...explicit.aliases] : [],
    examples: [...(explicit.examples ?? [])],
  }
}

/**
 * The metadata a field, case or branch declaration takes from its type. A
 * shape role marks only the type, so the declaration does not repeat it.
 */
function declarationMetadata(metadata: MetadataEnvelope): MetadataEnvelope
function declarationMetadata(metadata: MetadataEnvelope | undefined): MetadataEnvelope | undefined
function declarationMetadata(metadata: MetadataEnvelope | undefined): MetadataEnvelope | undefined {
  const role = metadata?.role
  const marksShape =
    role?.tag === "standard-multimodal" ||
    role?.tag === "task-update" ||
    (role?.tag === "other" && role.val === "web-socket-message")
  if (metadata === undefined || !marksShape) return metadata
  const { role: _role, ...rest } = metadata
  return rest
}

const numericKindOf = (a: SchemaAST.AST): WitNumericKind | undefined =>
  annotationOf<WitNumericKind>(a, witTypeAnnotationKey)

const F64_BITS_VIEW = new DataView(new ArrayBuffer(8))
const f64Bits = (x: number): bigint => {
  // Canonicalize -0.0 to +0.0 so equal bounds compare equal (mirrors the codec).
  F64_BITS_VIEW.setFloat64(0, x === 0 ? 0 : x)
  return F64_BITS_VIEW.getBigUint64(0)
}

/** The `numeric-bound` tag for a numeric pin kind. */
const boundKindOf = (kind: WitNumericKind): "signed" | "unsigned" | "float-bits" =>
  kind[0] === "f" ? "float-bits" : kind[0] === "s" ? "signed" : "unsigned"

const makeBound = (
  boundKind: "signed" | "unsigned" | "float-bits",
  x: number | bigint,
): NumericBound =>
  boundKind === "float-bits"
    ? { tag: "float-bits", val: f64Bits(Number(x)) }
    : { tag: boundKind, val: BigInt(x) }

/** Read inline numeric restrictions (from a `restrict(...)` annotation) for `kind`. */
const numericRestrictionsOf = (
  a: SchemaAST.AST,
  kind: WitNumericKind,
): NumericRestrictions | undefined => {
  const opts = annotationOf<NumericRestrictionsInput>(a, witNumericRestrictionsKey)
  if (!opts || (opts.min === undefined && opts.max === undefined && !opts.unit)) return undefined
  const bk = boundKindOf(kind)
  return {
    min: opts.min !== undefined ? makeBound(bk, opts.min) : undefined,
    max: opts.max !== undefined ? makeBound(bk, opts.max) : undefined,
    unit: opts.unit,
  }
}

const numericNode = (
  kind: WitNumericKind,
  a: SchemaAST.AST,
): { type: SchemaType; pair: ValuePair } => {
  const m = numericMapping[kind]
  return {
    type: m.make(numericRestrictionsOf(a, kind)),
    pair: primPair((val) => m.toV(m.coerce(val)), kind, m.coerce),
  }
}

const isNullOrUndefinedAST = (a: SchemaAST.AST): boolean =>
  a._tag === "Null" || a._tag === "Undefined" || a._tag === "Void"

const isVoidLikeAST = (a: SchemaAST.AST): boolean => a._tag === "Undefined" || a._tag === "Void"

/**
 * A "shape signature" classifying an AST's *encoded* form, used to dispatch
 * encoded values to the matching variant case at encode time and to reject
 * unions whose members would be ambiguous.
 */
interface EncodedShape {
  readonly tag:
    | "string"
    | "number"
    | "boolean"
    | "bigint"
    | "null"
    | "undefined"
    | "literal"
    | "array"
    | "object"
    | "object-with-tag"
    | "unknown"
  readonly literal?: string | number | boolean | bigint
  /** For `object-with-tag`: the discriminator value of the `_tag` field. */
  readonly tagLiteral?: string
  readonly matches: (v: unknown) => boolean
}

/**
 * Compute an `EncodedShape` for a schema AST. Operates on the *encoded* form
 * because the codec walks encoded values, not decoded ones.
 */
const encodedShapeOf = (a: SchemaAST.AST): EncodedShape => {
  switch (a._tag) {
    case "String":
      return { tag: "string", matches: (v) => typeof v === "string" }
    case "Number":
      return { tag: "number", matches: (v) => typeof v === "number" }
    case "Boolean":
      return { tag: "boolean", matches: (v) => typeof v === "boolean" }
    case "BigInt":
      return { tag: "bigint", matches: (v) => typeof v === "bigint" }
    case "Null":
      return { tag: "null", matches: (v) => v === null }
    case "Undefined":
    case "Void":
      return { tag: "undefined", matches: (v) => v === undefined }
    case "Literal": {
      const lit = (a as SchemaAST.Literal).literal
      return {
        tag: "literal",
        literal: lit as EncodedShape["literal"],
        matches: (v) => v === lit,
      }
    }
    case "Arrays":
      return { tag: "array", matches: Array.isArray }
    case "Enum": {
      const values = (a as SchemaAST.Enum).enums.map(([, value]) => value)
      const kind = typeof values[0]
      return {
        tag: kind === "string" ? "string" : "number",
        matches: (value) => typeof value === kind && values.includes(value as never),
      }
    }
    case "Objects": {
      const tagPs = (a as SchemaAST.Objects).propertySignatures.find((ps) => ps.name === "_tag")
      // Only treat _tag as a discriminator if the property is *required*.
      if (
        tagPs !== undefined &&
        !SchemaAST.isOptional(tagPs.type) &&
        SchemaAST.isLiteral(tagPs.type) &&
        typeof tagPs.type.literal === "string"
      ) {
        const lit = tagPs.type.literal as string
        return {
          tag: "object-with-tag",
          tagLiteral: lit,
          matches: (v) =>
            typeof v === "object" &&
            v !== null &&
            !Array.isArray(v) &&
            (v as { _tag?: unknown })._tag === lit,
        }
      }
      return {
        tag: "object",
        matches: (v) => typeof v === "object" && v !== null && !Array.isArray(v),
      }
    }
    default:
      return { tag: "unknown", matches: () => true }
  }
}

const variantCaseNameOf = (a: SchemaAST.AST): string | undefined =>
  annotationOf<string>(a, variantCaseNameAnnotationKey)

const discriminatorMatches = (rule: UnionBranch["discriminator"], value: unknown): boolean => {
  switch (rule.tag) {
    case "prefix":
      return typeof value === "string" && value.startsWith(rule.val)
    case "suffix":
      return typeof value === "string" && value.endsWith(rule.val)
    case "contains":
      return typeof value === "string" && value.includes(rule.val)
    case "regex":
      return typeof value === "string" && new RegExp(rule.val, "u").test(value)
    case "field-equals":
      return (
        typeof value === "object" &&
        value !== null &&
        hasDeclaredField(value, rule.val.fieldName) &&
        (rule.val.literal === undefined ||
          (value as Record<string, unknown>)[rule.val.fieldName] === rule.val.literal)
      )
    case "field-absent":
      return typeof value === "object" && value !== null && !hasDeclaredField(value, rule.val)
  }
}

const declarationConstructorTag = (a: SchemaAST.AST): string | undefined => {
  if (a._tag !== "Declaration") return undefined
  const id = (a.annotations as { representation?: { id?: string } } | undefined)?.representation?.id
  switch (id) {
    case "effect/schema/Option":
      return "effect/Option"
    case "effect/schema/Result":
      return "effect/Result"
    case "effect/schema/ReadonlyMap":
      return "ReadonlyMap"
    case "effect/schema/HashMap":
      return "effect/HashMap"
    default:
      return undefined
  }
}

const typedArrayKindOf = (a: SchemaAST.AST): WitTypedArrayKind | undefined =>
  annotationOf<WitTypedArrayKind>(a, witTypedArrayAnnotationKey)

const isQuotaTokenAST = (a: SchemaAST.AST): boolean =>
  annotationOf<boolean>(a, witQuotaTokenAnnotationKey) === true

const quotaTokenResourceNameOf = (a: SchemaAST.AST): string | undefined =>
  annotationOf<string>(a, WIT_QUOTA_TOKEN_RESOURCE_NAME_ANNOTATION_KEY)

const isPrincipalRefAST = (a: SchemaAST.AST): boolean =>
  annotationOf<boolean>(a, witPrincipalRefAnnotationKey) === true

// ---------- PrincipalRef (the named record `principal-ref { issuer, subject }`) ----------
//
// A `PrincipalRef` is the identity of a principal as plain data. Every SDK emits the same named
// record, so a cross-SDK call with a `PrincipalRef` argument decodes the same everywhere. A
// `Principal` or a `Caller` is a live value and has no schema.

const PRINCIPAL_REF_TYPE_ID = "principal-ref"

const principalRefNode = (
  defs: Map<string, { name?: string; body: SchemaType }>,
): { type: SchemaType; pair: ValuePair } => {
  defs.set(PRINCIPAL_REF_TYPE_ID, {
    body: t.record([field("issuer", t.string()), field("subject", t.string())]),
  })
  return {
    type: t.ref(PRINCIPAL_REF_TYPE_ID),
    pair: {
      toValue: (value: { issuer: string; subject: string }) =>
        v.record([v.string(value.issuer), v.string(value.subject)]),
      fromValue: (sv) => {
        const fields = (sv as { tag: "record"; fields: ReadonlyArray<SchemaValue> }).fields
        return {
          issuer: (fields[0] as { tag: "string"; value: string }).value,
          subject: (fields[1] as { tag: "string"; value: string }).value,
        }
      },
    },
  }
}

/**
 * Type + value bridge for the opaque `quota-token` capability node. The graph
 * root is `t.quotaToken({})`; the value pair lowers a host `QuotaToken` (a raw
 * owned `own<quota-token>` resource) into `v.quotaToken(handle)` and lifts it
 * back out via `handle.take()`. The take-once cell guarantees the owned handle
 * is moved exactly once; decoding a value whose handle was already consumed
 * throws.
 */
const quotaTokenNode = (resourceName?: string): { type: SchemaType; pair: ValuePair } => ({
  type: t.quotaToken({ resourceName }),
  pair: {
    toValue: (handle) => {
      if (!isGuestQuotaTokenHandle(handle)) {
        throw new Error("quota-token schemas only accept SDK-owned quota tokens")
      }
      return v.quotaToken(handle)
    },
    fromValue: (sv) => {
      const handle = (sv as { handle: GuestQuotaTokenHandle }).handle
      const raw = peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)
      if (raw === undefined) {
        throw new Error(
          "quota-token handle was already consumed; an owned quota-token can only be decoded once",
        )
      }
      return handle
    },
  },
})

/**
 * Per-typed-array element schema-type/value constructors plus an optional
 * coercion (used to keep `bigint` payloads for s64/u64 arrays without forcing
 * the user to pre-convert).
 */
const typedArrayElement: Record<
  WitTypedArrayKind,
  { make: () => SchemaType; toV: (v: any) => SchemaValue; coerce: (v: unknown) => any }
> = {
  u8: { make: t.u8, toV: v.u8, coerce: (v) => v },
  i8: { make: t.s8, toV: v.s8, coerce: (v) => v },
  u16: { make: t.u16, toV: v.u16, coerce: (v) => v },
  i16: { make: t.s16, toV: v.s16, coerce: (v) => v },
  u32: { make: t.u32, toV: v.u32, coerce: (v) => v },
  i32: { make: t.s32, toV: v.s32, coerce: (v) => v },
  f32: { make: t.f32, toV: v.f32, coerce: (v) => v },
  f64: { make: t.f64, toV: v.f64, coerce: (v) => v },
  "big-i64": {
    make: t.s64,
    toV: v.s64,
    coerce: (v) => (typeof v === "bigint" ? v : BigInt(v as number)),
  },
  "big-u64": {
    make: t.u64,
    toV: v.u64,
    coerce: (v) => (typeof v === "bigint" ? v : BigInt(v as number)),
  },
}

/** Construct the JS TypedArray subclass matching a `WitTypedArrayKind`. */
const typedArrayCtor: Record<WitTypedArrayKind, new (entries: Iterable<any>) => any> = {
  u8: Uint8Array,
  i8: Int8Array,
  u16: Uint16Array,
  i16: Int16Array,
  u32: Uint32Array,
  i32: Int32Array,
  f32: Float32Array,
  f64: Float64Array,
  "big-i64": BigInt64Array,
  "big-u64": BigUint64Array,
}

/**
 * Walk a Schema AST into a recursive {@link SchemaType} plus a top-level
 * {@link ValuePair}. Unlike the WIT-graph model, the type is recursive — the
 * flattening into the indexed `schema-graph` is done later by `GraphEncoder`.
 */
const walk = (
  ast: SchemaAST.AST,
): Effect.Effect<
  { type: SchemaType; pair: ValuePair; defs: SchemaGraph["defs"] },
  UnsupportedSchemaError
> => {
  interface Entry {
    readonly id: string
    active: boolean
    recursive: boolean
    pair?: ValuePair
    type?: SchemaType
  }
  const entries = new WeakMap<object, Entry>()
  const defs = new Map<string, { name?: string; body: SchemaType }>()
  const examples: Array<{ type: SchemaType; pair: ValuePair; values: readonly unknown[] }> = []
  let nextId = 0
  return Effect.gen(function* () {
    const unsupported = (reason: string) => Effect.fail(new UnsupportedSchemaError(reason))

    function* children(a: SchemaAST.AST): Generator<SchemaAST.AST> {
      const native = annotationOf<WitSchemaNode>(a, witSchemaNodeAnnotationKey)
      if (native?.tag === "variant") {
        for (const schema of Object.values(native.cases)) if (schema !== undefined) yield schema.ast
      } else if (native?.tag === "discriminated-union") {
        for (const branch of native.branches) yield branch.schema.ast
      } else if (native?.tag === "stream" && native.elementSchema !== undefined) {
        yield native.elementSchema.ast
      }
      switch (a._tag) {
        case "Objects":
          for (const property of a.propertySignatures) yield property.type
          for (const index of a.indexSignatures) {
            yield index.parameter
            yield index.type
          }
          break
        case "Arrays":
          yield* a.elements
          yield* a.rest
          break
        case "Union":
          yield* a.types
          break
        case "Declaration":
          yield* a.typeParameters
          break
        case "Suspend":
          yield a.thunk()
          break
      }
    }

    const containsTransformation = (a: SchemaAST.AST, seen = new Set<SchemaAST.AST>()): boolean => {
      if (seen.has(a)) return false
      seen.add(a)
      if (a.encoding !== undefined) return true
      for (const child of children(a)) if (containsTransformation(child, seen)) return true
      return false
    }

    // Inspect the decoded AST before toEncoded removes transformation information.
    const pending = [ast]
    const inspected = new Set<SchemaAST.AST>()
    while (pending.length > 0) {
      const a = pending.pop()!
      if (inspected.has(a)) continue
      inspected.add(a)
      if (
        (annotationOf<readonly unknown[]>(a, "examples")?.length ?? 0) > 0 &&
        annotationOf<Partial<MetadataEnvelope>>(a, witMetadataAnnotationKey)?.examples ===
          undefined &&
        containsTransformation(a)
      )
        return yield* unsupported(
          "Native schema examples containing transformations require explicit canonical examples " +
            "via WitTypes.metadata({ examples: [canonicalJsonText] }); metadata export does not execute transformations",
        )
      pending.push(...children(a))
      if (a.encoding !== undefined) for (const link of a.encoding) pending.push(link.to)
    }

    const encodedNodes = new WeakMap<SchemaAST.AST, SchemaAST.AST>()
    const toEncoded = (raw: SchemaAST.AST): SchemaAST.AST => {
      const cached = encodedNodes.get(raw)
      if (cached !== undefined) return cached
      // Preserve metadata inside encoded carriers before Effect drops the decoded annotations.
      const a =
        raw.encoding === undefined
          ? raw
          : SchemaAST.toEncoded(
              (
                SchemaAST as unknown as {
                  replaceEncoding: (a: SchemaAST.AST, links: SchemaAST.Encoding) => SchemaAST.AST
                }
              ).replaceEncoding(
                raw,
                raw.encoding.map(
                  (link) => new SchemaAST.Link(toEncoded(link.to), link.transformation),
                ) as unknown as SchemaAST.Encoding,
              ),
            )
      const composite = a as SchemaAST.AST & {
        recur?: (f: (child: SchemaAST.AST) => SchemaAST.AST) => SchemaAST.AST
      }
      const encoded = composite.recur?.(toEncoded) ?? SchemaAST.toEncoded(a)
      const metadata = annotationOf<Partial<MetadataEnvelope>>(raw, witMetadataAnnotationKey)
      const result =
        metadata === undefined
          ? encoded
          : Schema.make<Schema.Top>(encoded).pipe(
              Schema.annotate({
                [witMetadataAnnotationKey]: {
                  ...annotationOf<Partial<MetadataEnvelope>>(encoded, witMetadataAnnotationKey),
                  ...Object.fromEntries(
                    Object.entries(metadata).filter(([, value]) => value !== undefined),
                  ),
                },
              }),
            ).ast
      encodedNodes.set(raw, result)
      encodedNodes.set(result, result)
      return result
    }

    /** Recurse into a child AST, returning its type + pair. */
    const child = (
      a: SchemaAST.AST,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      nodeFor(a, true)

    /**
     * Build a record-type node + pair given a list of property signatures.
     * Used for both `Objects` schemas and tagged-variant payloads.
     */
    const recordNode = (
      props: ReadonlyArray<SchemaAST.PropertySignature>,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        type Field = {
          readonly name: string
          readonly type: SchemaType
          readonly pair: ValuePair
          readonly optional: boolean
        }
        const fields: Array<Field> = []
        for (const ps of props) {
          if (typeof ps.name !== "string") {
            return yield* unsupported(`non-string property key: ${String(ps.name)}`)
          }
          const { type: rawType, pair: rawPair } = yield* child(ps.type)
          const optional = SchemaAST.isOptional(ps.type)
          if (optional) {
            const pair: ValuePair = {
              toValue: (val) => v.option(val === undefined ? undefined : rawPair.toValue(val)),
              fromValue: (sv) => {
                const ov = sv as { value?: SchemaValue }
                return ov.value === undefined ? undefined : rawPair.fromValue(ov.value)
              },
              wire: rawPair.wire && {
                write: (val, writer) =>
                  writer.add({
                    tag: "option-value",
                    val: val === undefined ? undefined : rawPair.wire!.write(val, writer),
                  }),
                read: (nodes, index) => {
                  const child = wireNode(nodes, index, "option-value").val
                  return child === undefined ? undefined : rawPair.wire!.read(nodes, child)
                },
              },
            }
            fields.push({ name: ps.name, type: t.option(rawType), pair, optional })
          } else {
            fields.push({ name: ps.name, type: rawType, pair: rawPair, optional })
          }
        }
        const type = t.record(
          fields.map((f) => field(f.name, f.type, declarationMetadata(f.type.metadata))),
        )
        const pair: ValuePair = {
          toValue: (obj: Record<string, unknown>) =>
            v.record(fields.map((f) => f.pair.toValue(readDeclaredField(obj, f.name)))),
          fromValue: (sv) => {
            const rv = sv as { fields: ReadonlyArray<SchemaValue> }
            const entries: Array<[string, unknown]> = []
            for (let i = 0; i < fields.length; i++) {
              const f = fields[i]!
              const val = f.pair.fromValue(rv.fields[i]!)
              if (!f.optional || val !== undefined) entries.push([f.name, val])
            }
            return Object.fromEntries(entries)
          },
          wire: fields.every((f) => f.pair.wire)
            ? {
                write: (obj, writer) =>
                  writer.add({
                    tag: "record-value",
                    val: fields.map((f) =>
                      f.pair.wire!.write(readDeclaredField(obj, f.name), writer),
                    ),
                  }),
                read: (nodes, index) => {
                  const indices = wireNode(nodes, index, "record-value").val
                  if (indices.length !== fields.length)
                    throw new Error(`value: expected record with ${fields.length} fields`)
                  const entries: Array<[string, unknown]> = []
                  fields.forEach((f, i) => {
                    const val = f.pair.wire!.read(nodes, indices[i]!)
                    if (!f.optional || val !== undefined) entries.push([f.name, val])
                  })
                  return Object.fromEntries(entries)
                },
              }
            : undefined,
        }
        return { type, pair }
      })

    /**
     * Build an option-type node + pair wrapping an inner type/pair, with a
     * configurable "encoded empty" representation (the value standing in for
     * `None` in the user's encoded form, e.g. `null` for `NullOr`).
     */
    const optionWrap = (
      innerType: SchemaType,
      innerPair: ValuePair,
      empty: { readonly kind: "null" | "undefined" | "effect-option" },
    ): { type: SchemaType; pair: ValuePair } => {
      const isEmpty = (val: unknown): boolean => {
        switch (empty.kind) {
          case "null":
            return val === null
          case "undefined":
            return val === undefined
          case "effect-option":
            return Option.isOption(val as any) && Option.isNone(val as any)
        }
      }
      const wrap = (encoded: unknown): unknown =>
        empty.kind === "effect-option" ? Option.some(encoded) : encoded
      const unwrap = (val: any): unknown =>
        empty.kind === "effect-option"
          ? (val as Option.Option<unknown>).pipe(Option.getOrElse(() => undefined))
          : val
      const emptyEncoded = (): unknown => {
        switch (empty.kind) {
          case "null":
            return null
          case "undefined":
            return undefined
          case "effect-option":
            return Option.none()
        }
      }
      const pair: ValuePair = {
        toValue: (val) => v.option(isEmpty(val) ? undefined : innerPair.toValue(unwrap(val))),
        fromValue: (sv) => {
          const ov = sv as { value?: SchemaValue }
          if (ov.value === undefined) return emptyEncoded()
          return wrap(innerPair.fromValue(ov.value))
        },
        wire: innerPair.wire && {
          write: (val, writer) =>
            writer.add({
              tag: "option-value",
              val: isEmpty(val) ? undefined : innerPair.wire!.write(unwrap(val), writer),
            }),
          read: (nodes, index) => {
            const child = wireNode(nodes, index, "option-value").val
            return child === undefined ? emptyEncoded() : wrap(innerPair.wire!.read(nodes, child))
          },
        },
      }
      return { type: t.option(innerType), pair }
    }

    /** Build a type + pair for a single AST node (no graph mutation). */
    const buildNode = (
      a: SchemaAST.AST,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        // The encoded record of `PrincipalRefSchema` is the named `principal-ref` record.
        if (isPrincipalRefAST(a)) {
          return principalRefNode(defs)
        }
        const native = annotationOf<WitSchemaNode>(a, witSchemaNodeAnnotationKey)
        if (native !== undefined) {
          switch (native.tag) {
            case "variant": {
              const entries = Object.entries(native.cases)
              const payloads: Array<{ type: SchemaType; pair: ValuePair } | undefined> = []
              for (const [, schema] of entries)
                payloads.push(schema === undefined ? undefined : yield* child(schema.ast))
              return {
                type: t.variant(
                  entries.map(([name], index) => variantCase(name, payloads[index]?.type)),
                ),
                pair: {
                  toValue: (value: { _tag: string; value?: unknown }) => {
                    const index = entries.findIndex(
                      ([name]) => name === readDeclaredField(value, "_tag"),
                    )
                    if (index < 0) throw new Error("Unknown variant case")
                    if (!payloads[index] && hasDeclaredField(value, "value"))
                      throw new Error("Unexpected variant payload")
                    return v.variant(
                      index,
                      payloads[index]?.pair.toValue(readDeclaredField(value, "value")),
                    )
                  },
                  fromValue: (value) => {
                    if (value.tag !== "variant" || !entries[value.caseIndex])
                      throw new Error("Unknown variant case")
                    const payload = payloads[value.caseIndex]
                    if ((payload === undefined) !== (value.payload === undefined))
                      throw new Error("Variant payload arity mismatch")
                    return payload
                      ? {
                          _tag: entries[value.caseIndex]![0],
                          value: payload.pair.fromValue(value.payload!),
                        }
                      : { _tag: entries[value.caseIndex]![0] }
                  },
                },
              }
            }
            case "text":
              return {
                type: schemaType(native),
                pair: {
                  toValue: v.text,
                  fromValue: (x) => (x as Extract<SchemaValue, { tag: "text" }>).text,
                  wire: {
                    write: (text, writer) =>
                      writer.add({ tag: "text-value", val: { text, language: undefined } }),
                    read: (nodes, index) => wireNode(nodes, index, "text-value").val.text,
                  },
                },
              }
            case "binary":
              return {
                type: schemaType(native),
                pair: {
                  toValue: v.binary,
                  fromValue: (x) => (x as Extract<SchemaValue, { tag: "binary" }>).bytes,
                  wire: {
                    write: (bytes, writer) =>
                      writer.add({ tag: "binary-value", val: { bytes, mimeType: undefined } }),
                    read: (nodes, index) => wireNode(nodes, index, "binary-value").val.bytes,
                  },
                },
              }
            case "path":
              return { type: t.path(native.spec), pair: primPair(v.path) }
            case "url":
              return { type: t.url(native.restrictions), pair: primPair(v.url) }
            case "uuid":
              return { type: t.uuid(), pair: primPair(v.uuid) }
            case "json": {
              return {
                type: t.json(),
                pair: {
                  toValue: (value) => v.json(stringifyJsonValue(value)),
                  fromValue: (value) => {
                    if (value.tag !== "json") throw new TypeError("Expected a JSON schema value")
                    return parseJsonValue(value.value)
                  },
                  wire: {
                    write: (value, writer) =>
                      writer.add({ tag: "json-value", val: stringifyJsonValue(value) }),
                    read: (nodes, index) =>
                      parseJsonValue(wireNode(nodes, index, "json-value").val),
                  },
                },
              }
            }
            case "standard-multimodal":
              return {
                type: standardMultimodalType(),
                pair: {
                  toValue: standardMultimodalToValue,
                  fromValue: standardMultimodalFromValue,
                },
              }
            case "task-update":
              return {
                type: taskUpdateType(),
                pair: { toValue: taskUpdateToValue, fromValue: taskUpdateFromValue },
              }
            case "websocket-message":
              return {
                type: {
                  ...t.variant([
                    variantCase("text", t.string()),
                    variantCase("binary", t.binary({})),
                  ]),
                  metadata: {
                    ...emptyMetadata(),
                    role: { tag: "other", val: "web-socket-message" },
                  },
                },
                pair: {
                  toValue: (message: string | Uint8Array) =>
                    typeof message === "string"
                      ? v.variant(0, v.string(message))
                      : v.variant(1, v.binary(message)),
                  fromValue: (value) => {
                    const payload = value.tag === "variant" ? value.payload : undefined
                    if (payload?.tag === "string") return payload.value
                    if (payload?.tag === "binary") return payload.bytes
                    throw new TypeError("Expected a WebSocket message")
                  },
                },
              }
            case "datetime":
              return { type: t.datetime(), pair: primPair(v.datetime) }
            case "duration":
              return {
                type: t.duration(),
                pair: {
                  toValue: v.duration,
                  fromValue: (x) => (x as Extract<SchemaValue, { tag: "duration" }>).nanoseconds,
                  wire: {
                    write: (nanoseconds, writer) =>
                      writer.add({ tag: "duration-value", val: { nanoseconds } }),
                    read: (nodes, index) =>
                      wireNode(nodes, index, "duration-value").val.nanoseconds,
                  },
                },
              }
            case "quantity":
              return { type: t.quantity(native.spec), pair: primPair(v.quantity) }
            case "fixed-list": {
              if (a._tag !== "Arrays" || a.rest.length !== 1) {
                return yield* unsupported("FixedList annotation must be attached to Schema.Array")
              }
              const item = yield* child(a.rest[0]!)
              return {
                type: t.fixedList(item.type, native.length),
                pair: {
                  toValue: (xs: ReadonlyArray<unknown>) => v.fixedList(xs.map(item.pair.toValue)),
                  wire: sequenceWire("fixed-list-value", [item.pair], native.length),
                  fromValue: (x) =>
                    (x as Extract<SchemaValue, { tag: "fixed-list" }>).elements.map(
                      item.pair.fromValue,
                    ),
                },
              }
            }
            case "map": {
              if (a._tag !== "Declaration" || a.typeParameters.length < 2) {
                return yield* unsupported("Map annotation must be attached to Schema.ReadonlyMap")
              }
              const key = yield* child(a.typeParameters[0]!)
              const value = yield* child(a.typeParameters[1]!)
              return {
                type: t.map(key.type, value.type),
                pair: {
                  wire: mapWire(key.pair, value.pair, true),
                  toValue: (map: ReadonlyMap<unknown, unknown>) =>
                    v.map(
                      [...map].map(([k, val]) => ({
                        key: key.pair.toValue(k),
                        value: value.pair.toValue(val),
                      })),
                    ),
                  fromValue: (x) =>
                    new Map(
                      (x as Extract<SchemaValue, { tag: "map" }>).entries.map((entry) => [
                        key.pair.fromValue(entry.key),
                        value.pair.fromValue(entry.value),
                      ]),
                    ),
                },
              }
            }
            case "flags": {
              const duplicate = native.names.find((name, i) => native.names.indexOf(name) !== i)
              if (native.names.length === 0) return yield* unsupported("flags has no names")
              if (duplicate !== undefined) {
                return yield* unsupported(`duplicate flag name '${duplicate}'`)
              }
              return {
                type: t.flags([...native.names]),
                pair: {
                  wire: {
                    write: (flags, writer) => writer.add({ tag: "flags-value", val: [...flags] }),
                    read: (nodes, index) => {
                      const flags = wireNode(nodes, index, "flags-value").val
                      if (flags.length !== native.names.length)
                        throw new Error(`value: expected ${native.names.length} flags`)
                      return [...flags]
                    },
                  },
                  toValue: (flags: ReadonlyArray<boolean>) => v.flags([...flags]),
                  fromValue: (value) => [
                    ...(value as Extract<SchemaValue, { tag: "flags" }>).flags,
                  ],
                },
              }
            }
            case "discriminated-union": {
              const branches: Array<{
                model: UnionBranch
                pair: ValuePair
              }> = []
              for (const branch of native.branches) {
                const compiled = yield* child(toEncoded(branch.schema.ast))
                branches.push({
                  model: {
                    tag: branch.tag,
                    body: compiled.type,
                    discriminator: branch.discriminator,
                    metadata: declarationMetadata(compiled.type.metadata),
                  },
                  pair: compiled.pair,
                })
              }
              const type = t.union(branches.map((branch) => branch.model))
              const errors = validateSchemaGraph({ defs, root: type })
              if (errors.length > 0) {
                return yield* unsupported(errors.map((error) => error.message).join("; "))
              }
              return {
                type,
                pair: {
                  toValue: (value) => {
                    const matches = branches.filter((branch) =>
                      discriminatorMatches(branch.model.discriminator, value),
                    )
                    if (matches.length !== 1) {
                      throw new Error(
                        `discriminated union value matched ${matches.length} branches; expected exactly one`,
                      )
                    }
                    const branch = matches[0]!
                    return v.union(branch.model.tag, branch.pair.toValue(value))
                  },
                  fromValue: (value) => {
                    const union = value as Extract<SchemaValue, { tag: "union" }>
                    const branch = branches.find((entry) => entry.model.tag === union.unionTag)
                    if (branch === undefined) {
                      throw new Error(`unknown discriminated union tag '${union.unionTag}'`)
                    }
                    const decoded = branch.pair.fromValue(union.body)
                    if (!discriminatorMatches(branch.model.discriminator, decoded)) {
                      throw new Error(
                        `discriminated union branch '${branch.model.tag}' does not match its discriminator`,
                      )
                    }
                    return decoded
                  },
                },
              }
            }
            case "secret": {
              if (a._tag !== "Declaration" || a.typeParameters[0] === undefined) {
                return yield* unsupported("Secret requires an inner schema")
              }
              const inner = yield* child(a.typeParameters[0])
              return {
                type: t.secret(inner.type, { category: native.category }),
                pair: {
                  toValue: (handle: GuestSecretHandle) => v.secret(handle),
                  fromValue: (x) => {
                    const handle = (x as Extract<SchemaValue, { tag: "secret" }>).handle
                    if (peekGuestSecretHandle(SECRET_INTERNAL, handle) === undefined) {
                      throw new Error("secret handle was already consumed")
                    }
                    return handle
                  },
                },
              }
            }
            case "quota-token":
              return {
                type: t.quotaToken({ resourceName: native.resourceName }),
                pair: quotaTokenNode(native.resourceName).pair,
              }
            case "permission-card":
              return {
                type: t.permissionCard(native.spec),
                pair: {
                  toValue: (handle: GuestPermissionCardHandle) => v.permissionCard(handle),
                  // A received card takes the kind that the schema declares.
                  fromValue: (x) => {
                    const handle = (x as Extract<SchemaValue, { tag: "permission-card" }>).handle
                    if (
                      peekGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, handle) === undefined
                    ) {
                      throw new Error("permission-card handle was already consumed")
                    }
                    return assignGuestPermissionCardHandleKind(
                      PERMISSION_CARD_INTERNAL,
                      handle,
                      native.spec.polymorphic ? "template" : "concrete",
                    )
                  },
                },
              }
            case "stream": {
              if (a._tag !== "Declaration" || a.typeParameters[0] === undefined) {
                return yield* unsupported("AgentStream requires an element schema")
              }
              const itemAst = a.typeParameters[0]
              const item = yield* child(itemAst)
              const itemSchema = native.elementSchema ?? (Schema.make(itemAst) as Schema.Top)
              let itemCodec: WitCodec<Schema.Top> | undefined
              const codec = () => (itemCodec ??= Effect.runSync(toWitCodec(itemSchema))).codec
              return {
                type: t.stream(item.type),
                pair: {
                  toValue: (stream: Stream.Stream<unknown, unknown, any>) =>
                    v.stream(agentStreamToHandle(stream, codec(), requireConversionContext())),
                  fromValue: (x) =>
                    agentStreamFromHandle(
                      (x as Extract<SchemaValue, { tag: "stream" }>).handle,
                      codec(),
                      requireConversionContext(),
                    ),
                },
              }
            }
          }
        }
        switch (a._tag) {
          case "String": {
            // `Char` annotates Schema.Char with witType: "char".
            const witHint = annotationOf<string>(a, witTypeAnnotationKey)
            if (witHint === "char") {
              return { type: t.char(), pair: primPair(v.char) }
            }
            return { type: t.string(), pair: primPair(v.string) }
          }
          case "Boolean":
            return { type: t.bool(), pair: primPair(v.bool) }
          case "Literal": {
            // Preserve the received payload so Effect Schema validates the literal.
            const lit = (a as SchemaAST.Literal).literal
            if (typeof lit === "string") {
              return {
                type: t.string(),
                pair: primPair(v.string),
              }
            }
            if (typeof lit === "boolean") {
              return { type: t.bool(), pair: primPair(v.bool) }
            }
            if (typeof lit === "number") {
              return { type: t.f64(), pair: primPair(v.f64) }
            }
            if (typeof lit === "bigint") {
              return { type: t.s64(), pair: primPair(v.s64) }
            }
            return yield* unsupported(`unsupported literal type: ${typeof lit}`)
          }
          case "Number": {
            const kind = numericKindOf(a) ?? "f64"
            return numericNode(kind, a)
          }
          case "BigInt": {
            const kind = numericKindOf(a) ?? "s64"
            return numericNode(kind, a)
          }
          case "Enum": {
            if (a.enums.length === 0) return yield* unsupported("empty enum")
            const allStrings = a.enums.every(([, value]) => typeof value === "string")
            const cases = allStrings
              ? a.enums.map(([, value]) => value as string)
              : a.enums.map(([name]) => name)
            const values = a.enums.map(([, value]) => value)
            return {
              type: t.enum(cases),
              pair: {
                toValue: (value) => v.enum(values.indexOf(value)),
                fromValue: (value) => values[(value as { caseIndex: number }).caseIndex],
                wire: {
                  write: (value, writer) =>
                    writer.add({ tag: "enum-value", val: values.indexOf(value) }),
                  read: (nodes, index) => {
                    const caseIndex = wireNode(nodes, index, "enum-value").val
                    if (caseIndex >= values.length)
                      throw new Error("value: enum case index out of range")
                    return values[caseIndex]
                  },
                },
              },
            }
          }

          case "Objects": {
            if (a.indexSignatures.length > 0) {
              return yield* unsupported(
                "index signatures cannot be represented in the schema model",
              )
            }
            return yield* recordNode(a.propertySignatures)
          }

          case "Arrays": {
            if (a.rest.length === 0) {
              const elemTypes: Array<SchemaType> = []
              const elemPairs: Array<ValuePair> = []
              for (const el of a.elements) {
                const { type, pair } = yield* child(el)
                elemTypes.push(type)
                elemPairs.push(pair)
              }
              return {
                type: t.tuple(elemTypes),
                pair: {
                  wire: sequenceWire("tuple-value", elemPairs, elemPairs.length),
                  toValue: (arr: ReadonlyArray<unknown>) =>
                    v.tuple(elemPairs.map((p, i) => p.toValue(arr[i]))),
                  fromValue: (sv) => {
                    const tv = sv as { elements: ReadonlyArray<SchemaValue> }
                    return elemPairs.map((p, i) => p.fromValue(tv.elements[i]!))
                  },
                },
              }
            }
            if (a.elements.length === 0 && a.rest.length === 1) {
              const { type, pair } = yield* child(a.rest[0]!)
              return {
                type: t.list(type),
                pair: {
                  toValue: (arr: ReadonlyArray<unknown>) => v.list(arr.map((x) => pair.toValue(x))),
                  fromValue: (sv) => {
                    const lv = sv as { elements: ReadonlyArray<SchemaValue> }
                    return lv.elements.map((c) => pair.fromValue(c))
                  },
                  wire: pair.wire && {
                    write: (arr, writer) =>
                      writer.add({
                        tag: "list-value",
                        val: (arr as ReadonlyArray<unknown>).map((x) =>
                          pair.wire!.write(x, writer),
                        ),
                      }),
                    read: (nodes, index) =>
                      wireNode(nodes, index, "list-value").val.map((i) =>
                        pair.wire!.read(nodes, i),
                      ),
                  },
                },
              }
            }
            return yield* unsupported("mixed tuple/rest arrays are not supported")
          }

          case "Union":
            return yield* unionNode(a)

          case "Declaration": {
            // The opaque `quota-token` capability is a declared schema marked
            // with `witQuotaTokenAnnotationKey`; emit the dedicated capability
            // node rather than treating it as an unknown declared type.
            if (isQuotaTokenAST(a)) {
              return quotaTokenNode(quotaTokenResourceNameOf(a))
            }
            // Typed-array hints (Uint8ArraySchema, …) take precedence — emit a
            // dedicated `list<primN>` shape rather than an unknown declared type.
            const tak = typedArrayKindOf(a)
            if (tak !== undefined) {
              const elem = typedArrayElement[tak]
              const Ctor = typedArrayCtor[tak]
              const item = primPair(elem.toV, elem.make().body.tag as WitNumericKind, elem.coerce)
              return {
                type: t.list(elem.make()),
                pair: {
                  toValue: (arr) => {
                    const items: Array<SchemaValue> = []
                    for (const x of arr as Iterable<unknown>) items.push(elem.toV(elem.coerce(x)))
                    return v.list(items)
                  },
                  fromValue: (sv) => {
                    const lv = sv as { elements: ReadonlyArray<SchemaValue> }
                    const raw = lv.elements.map((c) => (c as { value: unknown }).value)
                    return new Ctor(raw as Iterable<any>)
                  },
                  wire: {
                    write: (arr, writer) =>
                      writer.add({
                        tag: "list-value",
                        val: Array.from(arr as Iterable<unknown>, (value) =>
                          item.wire!.write(value, writer),
                        ),
                      }),
                    read: (nodes, index) =>
                      new Ctor(
                        wireNode(nodes, index, "list-value").val.map((i) =>
                          item.wire!.read(nodes, i),
                        ),
                      ),
                  },
                },
              }
            }
            return yield* declarationNode(a)
          }

          default:
            return yield* unsupported(`unsupported AST node: ${a._tag}`)
        }
      })

    const nodeFor = (
      raw: SchemaAST.AST,
      alreadyEncoded = false,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        if (raw._tag === "Suspend") {
          const thunk = (raw as unknown as { thunk: () => SchemaAST.AST }).thunk
          return yield* nodeFor(thunk(), true)
        }
        const key = raw as object
        const existing = entries.get(key)
        if (existing !== undefined) {
          if (existing.active) existing.recursive = true
          if (existing.recursive || existing.active) {
            return {
              type: t.ref(existing.id),
              pair: {
                toValue: (value) => existing.pair!.toValue(value),
                fromValue: (value) => existing.pair!.fromValue(value),
              },
            }
          }
          return { type: existing.type!, pair: existing.pair! }
        }
        const entry: Entry = {
          id: `effect-schema-${nextId++}`,
          active: true,
          recursive: false,
        }
        entries.set(key, entry)
        const a = alreadyEncoded ? raw : toEncoded(raw)
        entries.set(a as object, entry)
        const built = yield* buildNode(a)
        entry.active = false
        entry.pair = built.pair
        const explicit = metadataOf(a)
        const role = explicit.role ?? built.type.metadata.role
        const type = { ...built.type, metadata: role ? { ...explicit, role } : explicit }
        entry.type = type
        const nativeExamples = annotationOf<readonly unknown[]>(a, "examples")
        if (
          annotationOf<Partial<MetadataEnvelope>>(a, witMetadataAnnotationKey)?.examples ===
            undefined &&
          nativeExamples !== undefined
        ) {
          examples.push({ type, pair: built.pair, values: nativeExamples })
        }
        if (entry.recursive) {
          const title = (a.annotations as { title?: unknown } | undefined)?.title
          defs.set(entry.id, {
            ...(typeof title === "string" ? { name: title } : {}),
            body: type,
          })
          return { type: t.ref(entry.id), pair: built.pair }
        }
        return { type, pair: built.pair }
      })

    const unionNode = (
      a: SchemaAST.Union,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        // String-literal enum: every member is a string Literal.
        if (
          a.types.length > 0 &&
          a.types.every(
            (m): m is SchemaAST.Literal => SchemaAST.isLiteral(m) && typeof m.literal === "string",
          )
        ) {
          const literals = a.types.map((m) => m.literal as string)
          return {
            type: t.enum(literals),
            pair: {
              toValue: (s: string) => v.enum(literals.indexOf(s)),
              fromValue: (sv) => literals[(sv as { caseIndex: number }).caseIndex]!,
            },
          }
        }

        // NullOr / UndefinedOr: a union with exactly one Null OR Undefined/Void
        // member and exactly one "real" member maps to `option<inner>`.
        // NullishOr (Null + Undefined + T) is intentionally NOT collapsed — both
        // empty kinds can't round-trip through a single option, so it falls
        // through to the generic variant path.
        const emptyMembers = a.types.filter(isNullOrUndefinedAST)
        const realMembers = a.types.filter((m) => !isNullOrUndefinedAST(m))
        if (emptyMembers.length === 1 && realMembers.length === 1) {
          const empty =
            emptyMembers[0]!._tag === "Null" ? ("null" as const) : ("undefined" as const)
          const { type, pair } = yield* child(realMembers[0]!)
          return optionWrap(type, pair, { kind: empty })
        }

        if (a.types.length === 0) {
          return yield* unsupported("empty union")
        }

        // Tagged variant: every member is an Objects with a *required*
        // string-literal _tag. Falls through to generic variant otherwise.
        if (a.types.every(SchemaAST.isObjects)) {
          const tagged = a.types.every((m) => {
            const tagPs = m.propertySignatures.find((ps) => ps.name === "_tag")
            return (
              !!tagPs &&
              !SchemaAST.isOptional(tagPs.type) &&
              SchemaAST.isLiteral(tagPs.type) &&
              typeof tagPs.type.literal === "string"
            )
          })
          if (tagged) {
            return yield* taggedVariantNode(a as SchemaAST.Union<SchemaAST.Objects>)
          }
        }

        // Generic variant: arbitrary union members.
        return yield* genericVariantNode(a)
      })

    /**
     * Build a tagged variant where every member is an Objects with a
     * string-literal `_tag` discriminator.
     */
    const taggedVariantNode = (
      a: SchemaAST.Union<SchemaAST.Objects>,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        type Case = {
          readonly tag: string
          readonly payloadType: SchemaType | undefined
          readonly payloadPair: ValuePair | undefined
        }
        const cases: Array<Case> = []
        const seenTags = new Set<string>()
        for (const m of a.types) {
          const tagPs = m.propertySignatures.find((ps) => ps.name === "_tag")!
          const tag = (tagPs.type as SchemaAST.Literal).literal as string
          if (seenTags.has(tag)) {
            return yield* unsupported(`duplicate variant tag '${tag}' in tagged union`)
          }
          seenTags.add(tag)
          const rest = m.propertySignatures.filter((ps) => ps.name !== "_tag")
          if (rest.length === 0) {
            cases.push({ tag, payloadType: undefined, payloadPair: undefined })
          } else {
            const { type, pair } = yield* recordNode(rest)
            cases.push({ tag, payloadType: type, payloadPair: pair })
          }
        }
        const tagToIdx = new Map(cases.map((c, i) => [c.tag, i] as const))
        const variantCases: Array<VariantCaseType> = cases.map((c) =>
          variantCase(c.tag, c.payloadType, declarationMetadata(c.payloadType?.metadata)),
        )
        const isEnum = cases.every((c) => c.payloadPair === undefined)
        return {
          type: isEnum ? t.enum(cases.map((c) => c.tag)) : t.variant(variantCases),
          pair: {
            toValue: (obj: { _tag: string } & Record<string, unknown>) => {
              const i = tagToIdx.get(obj._tag)
              if (i === undefined) throw new Error(`unknown variant tag: ${obj._tag}`)
              const c = cases[i]!
              if (isEnum) return v.enum(i)
              if (c.payloadPair === undefined) return v.variant(i, undefined)
              return v.variant(i, c.payloadPair.toValue(obj))
            },
            fromValue: (sv) => {
              const vv = sv as { caseIndex: number; payload?: SchemaValue }
              const c = cases[vv.caseIndex]!
              if (c.payloadPair === undefined || vv.payload === undefined) {
                return { _tag: c.tag }
              }
              return { _tag: c.tag, ...c.payloadPair.fromValue(vv.payload) }
            },
          },
        }
      })

    /**
     * Each member requires a stable case name and a distinguishable native shape.
     * Overlapping payloads use the explicit Variant carrier instead.
     */
    const genericVariantNode = (
      a: SchemaAST.Union,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        // Conflict detection on encoded shapes.
        const shapes = a.types.map(encodedShapeOf)
        const seen = new Set<string>()
        let plainObjectCount = 0
        let plainArrayCount = 0
        let taggedObjectCount = 0
        const literalTypeKinds = new Set<string>()
        const primitiveKinds = new Set<string>()
        for (const s of shapes) {
          if (s.tag === "object") plainObjectCount++
          if (s.tag === "array") plainArrayCount++
          if (s.tag === "object-with-tag") taggedObjectCount++
          if (s.tag === "literal") literalTypeKinds.add(typeof s.literal)
          if (
            s.tag === "string" ||
            s.tag === "number" ||
            s.tag === "boolean" ||
            s.tag === "bigint"
          ) {
            primitiveKinds.add(s.tag)
          }
          const key =
            s.tag === "literal"
              ? `literal:${typeof s.literal}:${String(s.literal)}`
              : s.tag === "object-with-tag"
                ? `object-with-tag:${s.tagLiteral}`
                : s.tag
          if (s.tag !== "object" && s.tag !== "array" && s.tag !== "unknown" && seen.has(key)) {
            return yield* unsupported(`ambiguous union: two members share encoded shape '${key}'`)
          }
          seen.add(key)
        }
        if (plainObjectCount > 1) {
          return yield* unsupported(
            "ambiguous union: multiple object members without distinct `_tag` discriminators",
          )
        }
        if (plainObjectCount > 0 && taggedObjectCount > 0) {
          return yield* unsupported(
            "ambiguous union: cannot mix plain object members with `_tag`-discriminated object members",
          )
        }
        if (plainArrayCount > 1) {
          return yield* unsupported(
            "ambiguous union: multiple array members cannot be distinguished",
          )
        }
        const primitiveOfLiteralKind: Record<string, string> = {
          string: "string",
          number: "number",
          boolean: "boolean",
          bigint: "bigint",
        }
        for (const litKind of literalTypeKinds) {
          const conflict = primitiveOfLiteralKind[litKind]
          if (conflict !== undefined && primitiveKinds.has(conflict)) {
            return yield* unsupported(
              `ambiguous union: primitive '${conflict}' member overlaps a literal of the same type`,
            )
          }
        }
        if (shapes.some((s) => s.tag === "unknown") && shapes.length > 1) {
          return yield* unsupported(
            "ambiguous union: contains a member whose encoded shape cannot be classified for variant dispatch",
          )
        }

        type Case = {
          readonly name: string
          readonly type: SchemaType | undefined
          readonly pair: ValuePair | undefined
          readonly matches: (v: unknown) => boolean
          /** Encoded value to reconstruct for unit (payload-less) cases. */
          readonly emptyEncoded: unknown
        }

        const usedNames = new Set<string>()
        const cases: Array<Case> = []
        for (let i = 0; i < a.types.length; i++) {
          const m = a.types[i]!
          const annotated = variantCaseNameOf(m)
          if (annotated === undefined)
            return yield* unsupported(
              "Payload sums require explicit case names or discriminator rules",
            )
          const name = annotated
          if (usedNames.has(name)) {
            return yield* unsupported(`duplicate variant case name '${name}' in Schema.Union`)
          }
          usedNames.add(name)
          const shape = encodedShapeOf(m)
          if (m._tag === "Null" || m._tag === "Undefined" || m._tag === "Void") {
            cases.push({
              name,
              type: undefined,
              pair: undefined,
              matches: shape.matches,
              emptyEncoded: m._tag === "Null" ? null : undefined,
            })
          } else {
            const { type, pair } = yield* child(m)
            cases.push({ name, type, pair, matches: shape.matches, emptyEncoded: undefined })
          }
        }

        const variantCases: Array<VariantCaseType> = cases.map((c) =>
          variantCase(c.name, c.type, declarationMetadata(c.type?.metadata)),
        )
        return {
          type: t.variant(variantCases),
          pair: {
            toValue: (val: unknown) => {
              const matches = cases.map((c, i) => ({ c, i })).filter(({ c }) => c.matches(val))
              if (matches.length !== 1)
                throw new Error(`Named sum matched ${matches.length} cases; expected exactly one`)
              const { c, i } = matches[0]!
              return v.variant(i, c.pair?.toValue(val))
            },
            fromValue: (sv) => {
              const vv = sv as { caseIndex: number; payload?: SchemaValue }
              const c = cases[vv.caseIndex]!
              if (c.pair === undefined || vv.payload === undefined) return c.emptyEncoded
              return c.pair.fromValue(vv.payload)
            },
          },
        }
      })

    /**
     * Recognised `Schema.declareConstructor`-based types mapped to their schema
     * shape: `Schema.Option`, `Schema.Result`, `Schema.ReadonlyMap`,
     * `Schema.HashMap`.
     */
    const declarationNode = (
      a: SchemaAST.Declaration,
    ): Effect.Effect<{ type: SchemaType; pair: ValuePair }, UnsupportedSchemaError> =>
      Effect.gen(function* () {
        const tc = declarationConstructorTag(a)
        switch (tc) {
          case "effect/Option": {
            const inner = a.typeParameters[0]
            if (inner === undefined) {
              return yield* unsupported("Schema.Option without inner type parameter")
            }
            const { type, pair } = yield* child(inner)
            return optionWrap(type, pair, { kind: "effect-option" })
          }

          case "effect/Result": {
            const okAst = a.typeParameters[0]
            const errAst = a.typeParameters[1]
            if (okAst === undefined || errAst === undefined) {
              return yield* unsupported("Schema.Result without both type parameters")
            }
            const { type: okType, pair: okPair } = yield* child(okAst)
            const { type: errType, pair: errPair } = yield* child(errAst)
            const pair: ValuePair = {
              wire:
                okPair.wire && errPair.wire
                  ? {
                      write: (r, writer) =>
                        writer.add({
                          tag: "result-value",
                          val: Result.isSuccess(r)
                            ? { tag: "ok-value", val: okPair.wire!.write(r.success, writer) }
                            : { tag: "err-value", val: errPair.wire!.write(r.failure, writer) },
                        }),
                      read: (nodes, index) => {
                        const result = wireNode(nodes, index, "result-value").val
                        if (result.val === undefined)
                          throw new Error("value: result payload is required")
                        return result.tag === "ok-value"
                          ? Result.succeed(okPair.wire!.read(nodes, result.val))
                          : Result.fail(errPair.wire!.read(nodes, result.val))
                      },
                    }
                  : undefined,
              toValue: (val) => {
                const r = val as Result.Result<unknown, unknown>
                return Result.isSuccess(r)
                  ? v.ok(okPair.toValue(r.success))
                  : v.err(errPair.toValue(r.failure))
              },
              fromValue: (sv) => {
                const rv = (sv as { result: { tag: "ok" | "err"; value?: SchemaValue } }).result
                if (rv.tag === "ok") {
                  return Result.succeed(
                    rv.value === undefined ? undefined : okPair.fromValue(rv.value),
                  )
                }
                return Result.fail(rv.value === undefined ? undefined : errPair.fromValue(rv.value))
              },
            }
            return { type: t.result(okType, errType), pair }
          }

          case "ReadonlyMap":
          case "effect/HashMap": {
            const kAst = a.typeParameters[0]
            const vAst = a.typeParameters[1]
            if (kAst === undefined || vAst === undefined) {
              return yield* unsupported("Schema.ReadonlyMap/HashMap without both type parameters")
            }
            const { type: kType, pair: kPair } = yield* child(kAst)
            const { type: vType, pair: vPair } = yield* child(vAst)
            const isHashMap = tc === "effect/HashMap"
            // Represented as `list<tuple<k, v>>` so arbitrary (non-primitive)
            // key types are allowed, matching the previous model's behaviour.
            const pair: ValuePair = {
              wire: mapWire(kPair, vPair, false, isHashMap),
              toValue: (val) => {
                const entries: Iterable<readonly [unknown, unknown]> = isHashMap
                  ? HashMap.toEntries(val as HashMap.HashMap<unknown, unknown>)
                  : (val as ReadonlyMap<unknown, unknown>).entries()
                const items: Array<SchemaValue> = []
                for (const [k, val2] of entries) {
                  items.push(v.tuple([kPair.toValue(k), vPair.toValue(val2)]))
                }
                return v.list(items)
              },
              fromValue: (sv) => {
                const lv = sv as { elements: ReadonlyArray<SchemaValue> }
                const entries: Array<[unknown, unknown]> = lv.elements.map((it) => {
                  const tv = it as { elements: ReadonlyArray<SchemaValue> }
                  return [kPair.fromValue(tv.elements[0]!), vPair.fromValue(tv.elements[1]!)]
                })
                return isHashMap ? HashMap.fromIterable(entries) : new Map(entries)
              },
            }
            return { type: t.list(t.tuple([kType, vType])), pair }
          }

          default:
            return yield* unsupported(`unsupported declaration: ${tc ?? "unknown"}`)
        }
      })

    // Walk on the *encoded* AST so user-defined `decodeTo` chains (Schema.Option,
    // Schema.Result, custom record↔class bridges, …) surface their wire shape.
    const root = yield* nodeFor(ast)
    const graph = { root: root.type, defs }
    for (const example of examples) {
      const canonical = yield* Effect.try({
        try: () =>
          example.values.map((value) => {
            const encoded = example.pair.toValue(value)
            assertValueShape(graph, example.type, encoded)
            if (!schemaValueConforms(graph, example.type, encoded))
              throw new Error("example does not conform to its schema")
            return stringifyJsonValue(toCanonicalJson(graph, example.type, encoded))
          }),
        catch: (error) =>
          new UnsupportedSchemaError(
            `Invalid schema example: ${error instanceof Error ? error.message : String(error)}`,
          ),
      })
      example.type.metadata.examples.push(...canonical)
    }
    return { ...root, defs }
  })
}

/**
 * Build a `WitCodec<S>` for a single Effect Schema. Composes:
 *
 *     userSchema (Type ↔ Encoded)
 *       ↕  per-AST value transforms (encoded ↔ SchemaValue)
 *
 * into one `Codec<S["Type"], SchemaValue>`. Refinements / transformations
 * inside the user's schema run as part of the outer codec, so we get validation
 * and good error messages for free. The flat `schema-value-tree` wire carrier is
 * produced from `SchemaValue` at the dispatch boundary.
 *
 * @since 1.6.0
 * @category codecs
 */
export const toWitCodec = <S extends Schema.Top>(
  schema: S,
): Effect.Effect<WitCodec<S>, UnsupportedSchemaError> =>
  Effect.gen(function* () {
    const EncodedCarrier = Schema.declare((_u): _u is S["Encoded"] => true)
    const SchemaValueCarrier = Schema.declare((_u): _u is SchemaValue => true)

    // Void/undefined returns map to WIT `output-schema.unit`; the graph + codec
    // are placeholders the agent layer ignores when `isUnit` is set.
    const encodedAst = SchemaAST.toEncoded(schema.ast)
    const isUnit = isVoidLikeAST(encodedAst)

    const walked = isUnit ? undefined : yield* walk(schema.ast)
    const pair: ValuePair = walked?.pair ?? {
      toValue: () => v.record([]),
      fromValue: () => undefined,
    }
    const root: SchemaType = walked?.type ?? t.record([])
    const graph: SchemaGraph = { defs: walked?.defs ?? new Map(), root }

    const svToEncoded = SchemaValueCarrier.pipe(
      Schema.decodeTo(EncodedCarrier, {
        decode: SchemaGetter.transformEffect((sv: SchemaValue, options) => {
          const converted = Effect.try({
            try: () => {
              assertValueShape(graph, root, sv)
              return sv
            },
            catch: (error) =>
              new SchemaIssue.InvalidValue(
                {
                  message: error instanceof Error ? error.message : String(error),
                },
                sv,
                options,
              ),
          })
          return Effect.flatMap(converted, (checked) =>
            Effect.flatMap(Effect.context<any>(), (context) =>
              Effect.try({
                try: () => withConversionContext(context, () => pair.fromValue(checked)),
                catch: (error) =>
                  new SchemaIssue.InvalidValue(
                    {
                      message: error instanceof Error ? error.message : String(error),
                    },
                    sv,
                    options,
                  ),
              }),
            ),
          )
        }),
        encode: SchemaGetter.transformEffect((enc: S["Encoded"], options) =>
          Effect.flatMap(Effect.context<any>(), (context) =>
            Effect.try({
              try: () => withConversionContext(context, () => pair.toValue(enc)),
              catch: (error) =>
                new SchemaIssue.InvalidValue(
                  {
                    message: error instanceof Error ? error.message : String(error),
                  },
                  enc,
                  options,
                ),
            }),
          ),
        ),
      }),
    )

    const codec = svToEncoded.pipe(Schema.decodeTo(schema)) as Schema.Codec<
      S["Type"],
      SchemaValue,
      S["DecodingServices"],
      S["EncodingServices"]
    >

    if (pair.wire) {
      const direct = pair.wire
      const carrier = Schema.declare((_): _ is CoreTypes.SchemaValueTree => true)
      const wireCodec = carrier.pipe(
        Schema.decodeTo(EncodedCarrier, {
          decode: SchemaGetter.transformEffect((tree, options) =>
            Effect.try({
              try: () => {
                return direct.read(tree.valueNodes, tree.root)
              },
              catch: (error) =>
                new SchemaIssue.InvalidValue(
                  { message: error instanceof Error ? error.message : String(error) },
                  tree,
                  options,
                ),
            }),
          ),
          encode: SchemaGetter.transformEffect((value, options) =>
            Effect.try({
              try: () => {
                const writer = new WireWriter()
                const root = direct.write(value, writer)
                return { valueNodes: writer.nodes, root }
              },
              catch: (error) =>
                new SchemaIssue.InvalidValue(
                  { message: error instanceof Error ? error.message : String(error) },
                  value,
                  options,
                ),
            }),
          ),
        }),
        Schema.decodeTo(schema),
      )
      wireCodecs.set(codec, wireCodec)
    }

    return {
      schema,
      graph,
      isUnit,
      codec,
    }
  })

const wireSchemaError = (error: unknown): Schema.SchemaError =>
  new Schema.SchemaError(
    new SchemaIssue.InvalidValue({
      message: error instanceof Error ? error.message : String(error),
    }),
  )

/** Compile an Effect Schema and expose its canonical graph and wire codecs. */
export const compile = <S extends Schema.Top>(
  schema: S,
): Effect.Effect<CompiledWitCodec<S>, UnsupportedSchemaError> =>
  Effect.map(toWitCodec(schema), (compiled) => {
    const decode = makeWireDecoder(compiled.codec)
    return {
      ...compiled,
      schemaGraph: schemaGraphToWit(compiled.graph),
      encode: makeWireEncoder(compiled.codec, false, true),
      encodeAsync: makeWireEncoder(compiled.codec, true, true),
      decode,
    }
  })

/** Compile an Effect Schema to its validated canonical JSON boundary. */
export const compileJson = <S extends Schema.Top>(
  schema: S,
): Effect.Effect<CompiledJsonCodec<S>, UnsupportedSchemaError> =>
  Effect.flatMap(toWitCodec(schema), (compiled) => {
    const ref = new SchemaRef(schemaGraphToWit(compiled.graph))
    const eligibility = ref.jsonEligibility()
    if (!eligibility.success)
      return Effect.fail(
        new UnsupportedSchemaError(
          eligibility.issues[0]?.message ?? "schema has no canonical JSON representation",
        ),
      )
    const encode = Schema.encodeEffect(compiled.codec)
    const decode = Schema.decodeEffect(compiled.codec)
    const validate = (value: SchemaValue): SchemaValue => {
      if (!schemaValueConforms(ref.graph, ref.root, value))
        throw new SchemaRenderError([], "schema value does not conform to the expected schema")
      return value
    }
    return Effect.succeed({
      schema,
      jsonSchema: ref.toJsonSchema({ includeDraftMarker: false }),
      decode: (value) =>
        Effect.flatMap(
          Effect.try({
            try: () => validate(packJson(ref.graph, ref.root, value)),
            catch: wireSchemaError,
          }),
          decode,
        ),
      encode: (value) =>
        Effect.flatMap(encode(value), (encoded) =>
          Effect.try({
            try: () => {
              assertSchemaValueRepresentable(encoded)
              return unpackJson(ref.graph, ref.root, validate(encoded))
            },
            catch: wireSchemaError,
          }),
        ),
    })
  })

/** Decode a complete wire value while retaining ownership until validation succeeds.
 * @since 1.6.0 @category codecs
 */
export const decodeFromWire = <A, RD, RE>(
  codec: Schema.Codec<A, SchemaValue, RD, RE>,
  value: CoreTypes.SchemaValueTree,
): Effect.Effect<A, Schema.SchemaError, RD> => makeWireDecoder(codec)(value)

/** Prepare a wire decoder once, with a fresh ownership transaction for every execution.
 * @since 1.6.0 @category codecs
 */
export const makeWireDecoder = <A, RD, RE>(codec: Schema.Codec<A, SchemaValue, RD, RE>) => {
  const decode = Schema.decodeEffect(codec)
  const direct = wireCodecs.get(codec) as
    | Schema.Codec<A, CoreTypes.SchemaValueTree, RD, RE>
    | undefined
  const decodeDirect = direct && Schema.decodeEffect(direct)
  return (value: CoreTypes.SchemaValueTree): Effect.Effect<A, Schema.SchemaError, RD> =>
    withCapabilityTransaction((transaction) =>
      Effect.flatMap(
        Effect.try({
          try: () =>
            !!decodeDirect &&
            !value.valueNodes.some(
              (node) =>
                node?.tag === "secret-value" ||
                node?.tag === "quota-token-handle" ||
                node?.tag === "permission-card-handle" ||
                node?.tag === "stream-value",
            ),
          catch: wireSchemaError,
        }),
        (useDirect) =>
          useDirect
            ? Effect.flatMap(
                Effect.try({
                  try: () => {
                    preflightWitValueTree(value.valueNodes, value.root)
                    return value
                  },
                  catch: wireSchemaError,
                }),
                decodeDirect!,
              )
            : Effect.flatMap(
                Effect.try({
                  try: () => schemaValueFromWit(value, transaction),
                  catch: wireSchemaError,
                }),
                decode,
              ),
      ),
    )
}

/** Prepare a wire encoder, retaining the resource transaction path for unsupported shapes.
 * @since 1.6.0 @category codecs
 */
export const makeWireEncoder = <A, RD, RE>(
  codec: Schema.Codec<A, SchemaValue, RD, RE>,
  asynchronous = true,
  typedWireErrors = false,
) => {
  const sync = <T>(run: () => T) =>
    typedWireErrors ? Effect.try({ try: run, catch: wireSchemaError }) : Effect.sync(run)
  const async = <T>(run: (signal: AbortSignal) => Promise<T>) =>
    typedWireErrors ? Effect.tryPromise({ try: run, catch: wireSchemaError }) : Effect.promise(run)
  const direct = wireCodecs.get(codec) as
    | Schema.Codec<A, CoreTypes.SchemaValueTree, RD, RE>
    | undefined
  if (direct) {
    const encode = Schema.encodeEffect(direct)
    const validate = (tree: CoreTypes.SchemaValueTree) => {
      preflightWitValueTree(tree.valueNodes, tree.root)
      return tree
    }
    return (value: A): Effect.Effect<CoreTypes.SchemaValueTree, Schema.SchemaError, RE> =>
      Effect.flatMap(encode(value), (tree) =>
        asynchronous
          ? async((signal) =>
              restoreEncodedCapabilitiesOnAbort(
                signal,
                Promise.resolve().then(() => validate(tree)),
              ),
            )
          : sync(() => validate(tree)),
      )
  }
  const encode = Schema.encodeEffect(codec)
  return (value: A): Effect.Effect<CoreTypes.SchemaValueTree, Schema.SchemaError, RE> =>
    Effect.flatMap(encode(value), (encoded) =>
      asynchronous
        ? async((signal) =>
            restoreEncodedCapabilitiesOnAbort(signal, schemaValueToWitAsync(encoded, signal)),
          )
        : sync(() => schemaValueToWit(encoded)),
    )
}

/** Prepare structural wire operations for a named record from its existing child codecs.
 * @since 1.6.0 @category codecs
 */
export const prepareWireRecordCodec = <A, RD, RE>(
  codec: Schema.Codec<A, SchemaValue, RD, RE>,
  entries: ReadonlyArray<{ readonly name: string; readonly codec: Schema.Top }>,
): void => {
  const children = entries.map((entry) => wireCodecs.get(entry.codec))
  if (children.some((child) => child === undefined)) return
  const carrier = Schema.declare((_): _ is CoreTypes.SchemaValueTree => true)
  const records = Schema.declare((_): _ is Record<string, CoreTypes.SchemaValueTree> => true)
  const childRecord = Schema.Struct(
    Object.fromEntries(entries.map((entry, i) => [entry.name, children[i]!])) as Record<
      string,
      Schema.Top
    >,
  )
  const transform = <T, B>(run: (value: T) => B) =>
    SchemaGetter.transformEffect((value: T, options) =>
      Effect.try({
        try: () => run(value),
        catch: (error) =>
          new SchemaIssue.InvalidValue(
            { message: error instanceof Error ? error.message : String(error) },
            value,
            options,
          ),
      }),
    )
  const direct = carrier.pipe(
    Schema.decodeTo(records, {
      decode: transform((tree: CoreTypes.SchemaValueTree) => {
        const fields = wireNode(tree.valueNodes, tree.root, "record-value").val
        if (fields.length !== entries.length)
          throw new Error(`expected record with ${entries.length} fields`)
        return Object.fromEntries(
          entries.map((entry, i) => [
            entry.name,
            { valueNodes: tree.valueNodes, root: fields[i]! },
          ]),
        )
      }),
      encode: transform((record: Record<string, CoreTypes.SchemaValueTree>) => {
        const nodes: CoreTypes.SchemaValueNode[] = []
        const roots: number[] = []
        for (const entry of entries) {
          const tree = record[entry.name]!
          const offset = nodes.length
          roots.push(tree.root + offset)
          for (const node of tree.valueNodes) {
            if (offset === 0) {
              nodes.push(node)
              continue
            }
            switch (node.tag) {
              case "record-value":
              case "tuple-value":
              case "list-value":
              case "fixed-list-value":
                nodes.push({ tag: node.tag, val: node.val.map((i) => i + offset) })
                break
              case "map-value":
                nodes.push({
                  tag: node.tag,
                  val: node.val.map((entry) => ({
                    key: entry.key + offset,
                    value: entry.value + offset,
                  })),
                })
                break
              case "option-value":
                nodes.push({
                  tag: node.tag,
                  val: node.val === undefined ? undefined : node.val + offset,
                })
                break
              case "result-value":
                nodes.push({
                  tag: node.tag,
                  val: {
                    ...node.val,
                    val: node.val.val === undefined ? undefined : node.val.val + offset,
                  },
                })
                break
              case "variant-value":
                nodes.push({
                  tag: node.tag,
                  val: {
                    ...node.val,
                    payload: node.val.payload === undefined ? undefined : node.val.payload + offset,
                  },
                })
                break
              case "union-value":
                nodes.push({ tag: node.tag, val: { ...node.val, body: node.val.body + offset } })
                break
              default:
                nodes.push(node)
            }
          }
        }
        const root = nodes.length
        nodes.push({ tag: "record-value", val: roots })
        return { valueNodes: nodes, root }
      }),
    }),
    Schema.decodeTo(childRecord),
  )
  wireCodecs.set(codec, direct)
}
