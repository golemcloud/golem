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

// Vendor-neutral "marker" schemas. Standard Schema can express scalar shapes
// (string/number/boolean/…) but has NO way to pin a numeric to a specific WIT
// width, to say "this string is a single `char`", or to select the capability /
// rich nodes (secret, quota-token, multimodal, unstructured). A marker fills
// that gap by carrying the extra WIT intent alongside a plain Standard Schema.
//
// A marker is a fully-valid {@link StandardSchemaV1} (so it passes the existing
// param/return typing and `isStandardSchema` checks) that ALSO carries a hidden
// brand under the {@link WIT_MARKER} symbol key. The brand is a
// `MarkerDescriptor`: a thunk that, given a `recurse` callback for inner
// schemas, builds the {@link SchemaCodec}. `compileSchema` checks for this brand
// BEFORE the vendor dispatch and, when present, builds the codec from the
// descriptor — so markers never reach a vendor walker.

import {
  emptyMetadata,
  type DiscriminatorRule,
  field,
  SchemaBuilder,
  mergeGraphDefs,
  schemaType,
  SchemaType,
  SchemaValue,
  t,
  type TypeId,
  v,
  variantCase,
  VariantCaseType,
  type Datetime,
  type NumericBound,
  type NumericRestrictions,
  type Role,
} from '../internal/schema-model';
import {
  adoptGuestSecretHandle,
  GuestSecretHandle,
  releaseGuestSecretHandle,
} from '../internal/schema-model/secretHandle';
import { SECRET_INTERNAL } from '../internal/schema-model/secretInternal';
import {
  adoptGuestQuotaTokenHandle,
  GuestQuotaTokenHandle,
  releaseGuestQuotaTokenHandle,
} from '../internal/schema-model/quotaTokenHandle';
import { QUOTA_INTERNAL } from '../internal/schema-model/quotaInternal';
import { GuestPermissionCardHandle } from '../internal/schema-model/permissionCardHandle';
import { PERMISSION_CARD_INTERNAL } from '../internal/schema-model/permissionCardInternal';
import {
  PermissionCard,
  permissionCardFromSchemaHandleInternal,
  permissionCardToSchemaValueInternal,
  PolymorphicPermissionCard,
  polymorphicPermissionCardFromSchemaHandleInternal,
} from '../host/permissions';
import type {
  BinaryRestrictions,
  TextRestrictions,
  PathDirection,
  PathKind,
  QuantitySpec,
  QuantityValue,
  Secret as RawSecret,
  QuotaToken as RawQuotaToken,
} from 'golem:core/types@2.0.0';
import { hasDeclaredField, readDeclaredField, SchemaCodec, sourceValueIsCanonical } from './codec';
import { portableDefault } from './configDefault';
import { schemaValueConforms } from '../internal/tool/validation';
import { compileSchema } from './adapter';
import { discriminatorMatches, toCanonicalJson } from './render';
import { buildResultCodec } from './result';
import { StandardSchemaV1 } from './standardSchema';
import { Result } from '../host/result';
import { PrincipalRef } from '../caller';
import { AgentStream, agentStreamFromHandle, agentStreamToHandle } from './agentStream';
import { Uuid } from '../uuid';
import type { JsonValue } from './ref';
import { assertJsonValue, parseJsonValue, stringifyJsonValue } from '../internal/schema-model/json';
import {
  ARTIFACT_CASE,
  BINARY_INLINE_CASE,
  BINARY_PART_CASE,
  BINARY_URL_CASE,
  DATA_PART_CASE,
  PROGRESS_CASE,
  standardMultimodalType,
  taskUpdateType,
  TEXT_PART_CASE,
} from '../internal/schema-model/multimodalShape';
import type { WebSocketMessage } from '../websocket';
import type {
  Multimodal,
  PartAnnotations,
  StandardPart,
  TaskUpdate,
} from '../newTypes/multimodalAdvanced';

/**
 * Hidden brand key carried by every marker schema. The value is a
 * {@link MarkerDescriptor} the adapter uses to build the {@link SchemaCodec}.
 * A unique, unexported `Symbol` cannot be forged or guessed, so only this module
 * mints markers and only the adapter reads the brand.
 */
export const WIT_MARKER: unique symbol = Symbol('golem.witMarker');

/**
 * Build a {@link SchemaCodec} from a marker. `recurse` compiles an inner
 * Standard Schema (the same `compileSchema` callback the vendor walkers use), so
 * capability wrappers (e.g. `s.secret(inner)`) can descend into their payload.
 */
export type MarkerDescriptor = (
  recurse: (child: unknown) => SchemaCodec,
  context?: { readonly config?: boolean },
) => SchemaCodec;

/**
 * Type-level wire classification used by HTTP binding checks. Scalars bind
 * from string sources; options and maps retain their concrete child schemas.
 * Rich payloads and capabilities require a request body.
 */
export type MarkerKind =
  | 'scalar'
  | 'rich'
  | 'map'
  | 'multimodal'
  | 'unstructured-text'
  | 'unstructured-binary'
  | 'secret'
  | 'result'
  | 'option'
  | 'typed-array'
  | 'stream';

/** Pure phantom key carrying a marker's {@link MarkerKind} at the type level. */
declare const MARKER_KIND: unique symbol;
declare const MARKER_INNER: unique symbol;

/** A Standard Schema that additionally carries a {@link WIT_MARKER} brand. */
export interface MarkerSchema<
  Output = unknown,
  Kind extends MarkerKind = 'scalar',
  Inner = unknown,
> extends StandardSchemaV1<Output, Output> {
  readonly [WIT_MARKER]: MarkerDescriptor;
  /**
   * PURE PHANTOM: never assigned at runtime (no runtime object carries it), so
   * marker values are structurally unchanged. It exists only so the marker's
   * {@link MarkerKind} is recoverable at the type level via {@link MarkerKindOf}.
   */
  readonly [MARKER_KIND]?: Kind;
  /** Concrete child schemas retained for schema-based HTTP type checks. */
  readonly [MARKER_INNER]?: Inner;
}

/**
 * Recover a marker's {@link MarkerKind} at the type level. Resolves to
 * `undefined` for any value that is not a {@link MarkerSchema} (e.g. a plain
 * Zod / Valibot / ArkType schema).
 */
export type MarkerKindOf<V> = V extends MarkerSchema<any, infer K> ? K : undefined;

declare const DEFAULT_INNER: unique symbol;

/** Retain structural config inference through a data-only default wrapper. */
export interface DefaultMarkerSchema<S extends StandardSchemaV1> extends MarkerSchema<
  StandardSchemaV1.InferOutput<S>
> {
  readonly [DEFAULT_INNER]: S;
}

export type DefaultInnerOf<S> = S extends DefaultMarkerSchema<infer Inner> ? Inner : never;

/**
 * Runtime brand key carried by every secret marker; its value is the marker's
 * INNER Standard Schema (describing the revealed plaintext). It doubles as the
 * type-level carrier of the inner type — {@link SecretInnerOf} recovers it — so
 * no separate phantom field is needed. Symbol-keyed, so it is invisible to
 * `JSON.stringify` / `Object.keys` and does not disturb the codec build.
 */
export const SECRET_INNER: unique symbol = Symbol('golem.secretInner');

/**
 * A secret marker: a {@link MarkerSchema} of kind `'secret'` that additionally
 * carries its inner (revealed) schema under {@link SECRET_INNER}. The static
 * `Inner` type is recoverable via {@link SecretInnerOf}.
 */
export interface SecretMarkerSchema<Inner> extends MarkerSchema<RawSecret, 'secret'> {
  readonly [SECRET_INNER]: StandardSchemaV1<Inner>;
}

/** Recover the inner (revealed) type of a secret marker, else `never`. */
export type SecretInnerOf<V> = V extends SecretMarkerSchema<infer I> ? I : never;

/** Type guard: is this value a secret marker (kind `'secret'`)? */
export function isSecretMarker(value: unknown): value is SecretMarkerSchema<unknown> {
  return isMarkerSchema(value) && SECRET_INNER in value;
}

/** Type guard: does this value carry a {@link WIT_MARKER} brand? */
export function isMarkerSchema(value: unknown): value is MarkerSchema<unknown, MarkerKind> {
  return (
    typeof value === 'object' &&
    value !== null &&
    WIT_MARKER in (value as Record<PropertyKey, unknown>) &&
    typeof (value as Record<PropertyKey, unknown>)[WIT_MARKER] === 'function'
  );
}

/**
 * The thunk of a lazy schema: the `getter` that a Zod v4 definition
 * (`type: 'lazy'`), a Zod v3 definition (`typeName: 'ZodLazy'`) or a Valibot
 * schema (`type: 'lazy'`) keeps. The walkers call the same thunk; a Valibot thunk
 * ignores its input for a schema definition.
 */
function lazyGetter(value: object): ((input: unknown) => unknown) | undefined {
  const node = value as { type?: unknown; typeName?: unknown; getter?: unknown };
  if (typeof node.getter !== 'function') return undefined;
  if (node.type !== 'lazy' && node.typeName !== 'ZodLazy') return undefined;
  return node.getter as (input: unknown) => unknown;
}

/** The most nested lazy schemas that {@link containsMarker} follows on one path. */
const MAX_LAZY_DEPTH = 64;

/** The most lazy schema thunks that {@link containsMarker} calls in total. */
const MAX_LAZY_CALLS = 100_000;

/**
 * Whether an SDK marker is reachable from `schema` through its own properties
 * and the thunks of lazy schemas. It does not depend on the order in which a
 * walker visits the fields. A recursive lazy factory can return a new schema at
 * each level, so the scan calls a thunk again only from a shallower path, follows at most
 * {@link MAX_LAZY_DEPTH} nested lazy schemas on one path, and calls at most
 * {@link MAX_LAZY_CALLS} thunks in total. It still visits every other value, so
 * only a marker that is reachable solely through a skipped thunk is not found.
 */
export function containsMarker(schema: unknown): boolean {
  const depthSeen = new WeakMap<object, number>();
  const calledAt = new WeakMap<object, number>();
  const pending: [unknown, number][] = [[schema, 0]];
  let calls = 0;
  while (pending.length > 0) {
    const [value, depth] = pending.pop()!;
    if (value === null || typeof value !== 'object') continue;
    const seenAt = depthSeen.get(value);
    if (seenAt !== undefined && seenAt <= depth) continue;
    depthSeen.set(value, depth);
    if (isMarkerSchema(value)) return true;
    const getter = lazyGetter(value);
    if (
      getter !== undefined &&
      (calledAt.get(getter) ?? Infinity) > depth &&
      depth < MAX_LAZY_DEPTH &&
      calls < MAX_LAZY_CALLS
    ) {
      calledAt.set(getter, depth);
      calls++;
      try {
        pending.push([getter(undefined), depth + 1]);
      } catch {
        // A throwing thunk holds no marker that the walker could compile.
      }
    }
    for (const key of Object.keys(value)) {
      try {
        pending.push([(value as Record<string, unknown>)[key], depth]);
      } catch {
        // A throwing getter holds no marker that the walker could compile.
      }
    }
  }
  return false;
}

// ============================================================
// Marker construction helpers
// ============================================================

type Validator<Output> = (
  value: unknown,
) => StandardSchemaV1.Result<Output> | Promise<StandardSchemaV1.Result<Output>>;

/**
 * Mint a marker: a Standard Schema whose `~standard.validate` runs `validate`,
 * branded with the codec-builder `descriptor`. The `vendor` is informational
 * (markers are intercepted before vendor dispatch).
 */
function marker<Output, Kind extends MarkerKind = 'scalar', Inner = unknown>(
  validate: Validator<Output>,
  descriptor: MarkerDescriptor,
): MarkerSchema<Output, Kind, Inner> {
  return {
    '~standard': {
      version: 1,
      vendor: 'golem.marker',
      validate,
    },
    [WIT_MARKER]: descriptor,
  };
}

function ok<Output>(value: Output): StandardSchemaV1.Result<Output> {
  return { value };
}

function fail(message: string): StandardSchemaV1.FailureResult {
  return { issues: [{ message }] };
}

// ============================================================
// Numeric restrictions (inline min/max/unit bounds)
// ============================================================

/** Options for pinning a numeric with inline min/max/unit restrictions. */
export interface NumericOpts {
  min?: number | bigint;
  max?: number | bigint;
  unit?: string;
}

const F64_BITS_VIEW = new DataView(new ArrayBuffer(8));
/** Canonical IEEE-754 f64 bits of `x` as a u64 (the `float-bits` bound payload). */
function f64Bits(x: number): bigint {
  // Canonicalize -0.0 to +0.0 so equal bounds compare equal (mirrors the codec).
  F64_BITS_VIEW.setFloat64(0, x === 0 ? 0 : x);
  return F64_BITS_VIEW.getBigUint64(0);
}

type BoundKind = 'unsigned' | 'signed' | 'float-bits';

function makeBound(kind: BoundKind, x: number | bigint): NumericBound {
  return kind === 'float-bits'
    ? { tag: 'float-bits', val: f64Bits(Number(x)) }
    : { tag: kind, val: BigInt(x) };
}

/** Build `NumericRestrictions` from user opts, or `undefined` when empty (= unconstrained). */
function buildRestrictions(kind: BoundKind, opts?: NumericOpts): NumericRestrictions | undefined {
  if (!opts || (opts.min === undefined && opts.max === undefined && !opts.unit)) return undefined;
  return {
    min: opts.min !== undefined ? makeBound(kind, opts.min) : undefined,
    max: opts.max !== undefined ? makeBound(kind, opts.max) : undefined,
    unit: opts.unit,
  };
}

// ============================================================
// Scalar pins
// ============================================================

interface IntPin {
  /** WIT body tag, also the matching `t.*` / `v.*` key. */
  tag: 'u8' | 'u16' | 'u32' | 'u64' | 's8' | 's16' | 's32' | 's64';
  min: bigint;
  max: bigint;
  /** Whether the runtime value is a `bigint` (64-bit) or a `number`. */
  big: boolean;
}

function intMarker(pin: IntPin & { big: false }, opts?: NumericOpts): MarkerSchema<number>;
function intMarker(pin: IntPin & { big: true }, opts?: NumericOpts): MarkerSchema<bigint>;
function intMarker(pin: IntPin, opts?: NumericOpts): MarkerSchema<number | bigint> {
  const { tag, min: typeMin, max: typeMax, big } = pin;
  const kind: BoundKind = tag.startsWith('s') ? 'signed' : 'unsigned';
  const restrictions = buildRestrictions(kind, opts);
  // Effective bounds tighten the type range with the user's min/max.
  const lo = opts?.min !== undefined && BigInt(opts.min) > typeMin ? BigInt(opts.min) : typeMin;
  const hi = opts?.max !== undefined && BigInt(opts.max) < typeMax ? BigInt(opts.max) : typeMax;
  const validate: Validator<number | bigint> = (value) => {
    if (big) {
      const n =
        typeof value === 'bigint' ? value : typeof value === 'number' ? BigInt(value) : undefined;
      if (n === undefined) return fail(`Expected a bigint or number for WIT ${tag}`);
      if (n < lo || n > hi) return fail(`Value ${n} out of range for WIT ${tag}`);
      return ok(n);
    }
    if (typeof value !== 'number' || !Number.isInteger(value)) {
      return fail(`Expected an integer for WIT ${tag}`);
    }
    if (BigInt(value) < lo || BigInt(value) > hi) {
      return fail(`Value ${value} out of range for WIT ${tag}`);
    }
    return ok(value);
  };
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t[tag](restrictions) },
    toValue: (value) =>
      big
        ? (v[tag] as (x: bigint) => SchemaValue)(
            typeof value === 'bigint' ? value : BigInt(value as number),
          )
        : (v[tag] as (x: number) => SchemaValue)(value as number),
    fromValue: (sv) => (sv as { value: number | bigint }).value,
  });
  return marker(validate, descriptor);
}

function f32Marker(opts?: NumericOpts): MarkerSchema<number> {
  const restrictions = buildRestrictions('float-bits', opts);
  const validate: Validator<number> = (value) => {
    if (typeof value !== 'number') return fail('Expected a number for WIT f32');
    if (opts?.min !== undefined && value < Number(opts.min))
      return fail(`Value ${value} below min for WIT f32`);
    if (opts?.max !== undefined && value > Number(opts.max))
      return fail(`Value ${value} above max for WIT f32`);
    return ok(value);
  };
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.f32(restrictions) },
    toValue: (value) => v.f32(value as number),
    fromValue: (sv) => (sv as { tag: 'f32'; value: number }).value,
  });
  return marker(validate, descriptor);
}

// ============================================================
// char / datetime / duration / url / bytes
// ============================================================

function charMarker(): MarkerSchema<string> {
  const validate: Validator<string> = (value) =>
    typeof value === 'string' && Array.from(value).length === 1
      ? ok(value)
      : fail('Expected a single-character string for WIT char');
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.char() },
    toValue: (value) => v.char(value as string),
    fromValue: (sv) => (sv as { tag: 'char'; value: string }).value,
  });
  return marker(validate, descriptor);
}

function uuidMarker(): MarkerSchema<Uuid, 'rich'> {
  const validate: Validator<Uuid> = (value) =>
    value instanceof Uuid &&
    value.highBits >= 0n &&
    value.highBits < 1n << 64n &&
    value.lowBits >= 0n &&
    value.lowBits < 1n << 64n
      ? ok(value)
      : fail('Expected a Uuid with unsigned 64-bit halves');
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.uuid() },
    toValue: (value) => v.uuid(value as Uuid),
    fromValue: (sv) => (sv as { tag: 'uuid'; value: Uuid }).value,
  });
  return marker(validate, descriptor);
}

function jsonMarker(): MarkerSchema<JsonValue, 'rich'> {
  const validate: Validator<JsonValue> = (value) => {
    try {
      assertJsonValue(value);
      return ok(value);
    } catch (error) {
      return fail(String(error));
    }
  };
  return marker(validate, () => ({
    graph: { defs: new Map(), root: t.json() },
    toValue: (value) => {
      return v.json(stringifyJsonValue(value));
    },
    fromValue: (value) => {
      if (value.tag !== 'json') throw new TypeError('Expected a JSON schema value');
      return parseJsonValue(value.value);
    },
  }));
}

function isDatetime(value: unknown): value is Datetime {
  return (
    typeof value === 'object' &&
    value !== null &&
    typeof (value as Datetime).seconds === 'bigint' &&
    typeof (value as Datetime).nanoseconds === 'number'
  );
}

function datetimeMarker(): MarkerSchema<Datetime, 'rich'> {
  const validate: Validator<Datetime> = (value) =>
    isDatetime(value)
      ? ok(value)
      : fail('Expected a { seconds: bigint, nanoseconds: number } datetime');
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.datetime() },
    toValue: (value) => v.datetime(value as Datetime),
    fromValue: (sv) => (sv as { tag: 'datetime'; value: Datetime }).value,
  });
  return marker(validate, descriptor);
}

function durationMarker(): MarkerSchema<bigint, 'rich'> {
  const validate: Validator<bigint> = (value) => {
    if (typeof value === 'bigint') return ok(value);
    if (typeof value === 'number' && Number.isInteger(value)) return ok(BigInt(value));
    return fail('Expected a bigint (nanoseconds) for WIT duration');
  };
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.duration() },
    toValue: (value) => v.duration(typeof value === 'bigint' ? value : BigInt(value as number)),
    fromValue: (sv) => (sv as { tag: 'duration'; nanoseconds: bigint }).nanoseconds,
  });
  return marker(validate, descriptor);
}

function urlMarker(): MarkerSchema<string, 'rich'> {
  const validate: Validator<string> = (value) =>
    typeof value === 'string' ? ok(value) : fail('Expected a string URL for WIT url');
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.url({}) },
    toValue: (value) => v.url(value as string),
    fromValue: (sv) => (sv as { tag: 'url'; value: string }).value,
  });
  return marker(validate, descriptor);
}

// ============================================================
// Tool value markers: path / quantity / key-value / binary
// ============================================================

export interface PathOptions {
  direction?: PathDirection;
  kind?: PathKind;
  allowedMimeTypes?: string[];
  allowedExtensions?: string[];
}

function pathMarker(options: PathOptions = {}): MarkerSchema<string, 'rich'> {
  const spec = {
    direction: options.direction ?? ('in-out' as const),
    kind: options.kind ?? ('any' as const),
    allowedMimeTypes: options.allowedMimeTypes ? [...options.allowedMimeTypes] : undefined,
    allowedExtensions: options.allowedExtensions ? [...options.allowedExtensions] : undefined,
  };
  return marker(
    (value) => {
      if (typeof value !== 'string') return fail('Expected a string path');
      if (value.length === 0) return fail('Expected a non-empty path');
      const name = value.split('/').at(-1);
      const dot = name?.lastIndexOf('.') ?? -1;
      const extension =
        dot >= 0 && dot + 1 < (name?.length ?? 0) ? name?.slice(dot + 1) : undefined;
      if (
        extension !== undefined &&
        spec.allowedExtensions !== undefined &&
        !spec.allowedExtensions.includes(extension)
      ) {
        return fail(`Path extension ${extension} is not allowed`);
      }
      return ok(value);
    },
    () => ({
      graph: { defs: new Map(), root: t.path(spec) },
      toValue: (value) => v.path(value as string),
      fromValue: (value) => (value as Extract<SchemaValue, { tag: 'path' }>).value,
    }),
  );
}

export interface QuantityOptions {
  baseUnit: string;
  allowedSuffixes?: string[];
  min?: QuantityValue;
  max?: QuantityValue;
}

function isQuantityValue(value: unknown): value is QuantityValue {
  return (
    typeof value === 'object' &&
    value !== null &&
    typeof (value as QuantityValue).mantissa === 'bigint' &&
    (value as QuantityValue).mantissa >= -(2n ** 63n) &&
    (value as QuantityValue).mantissa <= 2n ** 63n - 1n &&
    Number.isSafeInteger((value as QuantityValue).scale) &&
    (value as QuantityValue).scale >= -(2 ** 31) &&
    (value as QuantityValue).scale <= 2 ** 31 - 1 &&
    typeof (value as QuantityValue).unit === 'string'
  );
}

const I128_MIN = -(2n ** 127n);
const I128_MAX = 2n ** 127n - 1n;

function quantityLessOrEqual(a: QuantityValue, b: QuantityValue): boolean | undefined {
  const commonScale = Math.max(a.scale, b.scale);
  const leftShift = commonScale - a.scale;
  const rightShift = commonScale - b.scale;
  if (leftShift > 38 || rightShift > 38) return undefined;
  const left = a.mantissa * 10n ** BigInt(leftShift);
  const right = b.mantissa * 10n ** BigInt(rightShift);
  if (left < I128_MIN || left > I128_MAX || right < I128_MIN || right > I128_MAX) {
    return undefined;
  }
  return left <= right;
}

function quantityMarker(options: QuantityOptions): MarkerSchema<QuantityValue, 'rich'> {
  const spec: QuantitySpec = {
    baseUnit: options.baseUnit,
    allowedSuffixes: options.allowedSuffixes ? [...options.allowedSuffixes] : [],
    min: options.min,
    max: options.max,
  };
  const allowedUnits = new Set(
    spec.allowedSuffixes.length === 0 ? [spec.baseUnit] : spec.allowedSuffixes,
  );
  return marker(
    (value) => {
      if (!isQuantityValue(value)) {
        return fail('Expected a { mantissa: bigint, scale: number, unit: string } quantity');
      }
      if (
        (spec.min && (!isQuantityValue(spec.min) || spec.min.unit !== spec.baseUnit)) ||
        (spec.max && (!isQuantityValue(spec.max) || spec.max.unit !== spec.baseUnit)) ||
        (spec.min && spec.max && quantityLessOrEqual(spec.min, spec.max) !== true)
      ) {
        return fail('Quantity schema has invalid bounds');
      }
      if (!allowedUnits.has(value.unit)) {
        return fail(`Quantity unit ${value.unit} is not allowed`);
      }
      if (spec.min && quantityLessOrEqual(spec.min, value) !== true) {
        return fail('Quantity value is below the minimum');
      }
      if (spec.max && quantityLessOrEqual(value, spec.max) !== true) {
        return fail('Quantity value is above the maximum');
      }
      return ok(value);
    },
    () => ({
      graph: { defs: new Map(), root: t.quantity(spec) },
      toValue: (value) => v.quantity(value as QuantityValue),
      fromValue: (value) => (value as Extract<SchemaValue, { tag: 'quantity' }>).value,
    }),
  );
}

export interface KeyValueOptions<Key> {
  keySchema?: StandardSchemaV1<Key>;
}

function keyValueMarker<Value, Key = string>(
  valueSchema: StandardSchemaV1<Value>,
  options?: KeyValueOptions<Key>,
): MarkerSchema<Map<Key, Value>, 'map'> {
  return marker(
    (value) => {
      if (!(value instanceof Map)) return fail('Expected a Map value');
      const results = [...value].flatMap(([key, item]) => [
        options?.keySchema
          ? options.keySchema['~standard'].validate(key)
          : typeof key === 'string'
            ? ok(key)
            : fail('Expected a string map key'),
        valueSchema['~standard'].validate(item),
      ]);
      const finish = (
        resolved: StandardSchemaV1.Result<unknown>[],
      ): StandardSchemaV1.Result<Map<Key, Value>> => {
        const failure = resolved.find(
          (result): result is StandardSchemaV1.FailureResult => result.issues !== undefined,
        );
        if (failure) return { issues: failure.issues };
        const transformed = new Map<Key, Value>();
        for (let index = 0; index < resolved.length; index += 2) {
          transformed.set(
            (resolved[index] as StandardSchemaV1.SuccessResult<Key>).value,
            (resolved[index + 1] as StandardSchemaV1.SuccessResult<Value>).value,
          );
        }
        return ok(transformed);
      };
      return results.some((result) => result instanceof Promise)
        ? Promise.all(results).then(finish)
        : finish(results as StandardSchemaV1.Result<unknown>[]);
    },
    (recurse) => {
      const keyCodec: SchemaCodec = options?.keySchema
        ? recurse(options.keySchema)
        : {
            graph: { defs: new Map(), root: t.string() },
            toValue: (value) => v.string(value as string),
            fromValue: (value) => (value as Extract<SchemaValue, { tag: 'string' }>).value,
          };
      const valueCodec = recurse(valueSchema);
      const defs = mergeGraphDefs([keyCodec.graph, valueCodec.graph]);
      return {
        graph: { defs, root: t.map(keyCodec.graph.root, valueCodec.graph.root) },
        mapKey: keyCodec,
        mapValue: valueCodec,
        toValue: (value) =>
          v.map(
            [...(value as Map<Key, Value>)].map(([key, item]) => ({
              key: keyCodec.toValue(key),
              value: valueCodec.toValue(item),
            })),
          ),
        fromValue: (value) =>
          new Map(
            (value as Extract<SchemaValue, { tag: 'map' }>).entries.map((entry) => [
              keyCodec.fromValue(entry.key) as Key,
              valueCodec.fromValue(entry.value) as Value,
            ]),
          ),
      };
    },
  );
}

function binaryMarker(options: BinaryRestrictions = {}): MarkerSchema<Uint8Array, 'rich'> {
  const restrictions: BinaryRestrictions = {
    mimeTypes: options.mimeTypes ? [...options.mimeTypes] : undefined,
    minBytes: options.minBytes,
    maxBytes: options.maxBytes,
  };
  return marker(
    (value) => {
      if (!(value instanceof Uint8Array)) return fail('Expected a Uint8Array for WIT binary');
      if (restrictions.minBytes !== undefined && value.byteLength < restrictions.minBytes) {
        return fail(`Binary value has fewer than ${restrictions.minBytes} bytes`);
      }
      if (restrictions.maxBytes !== undefined && value.byteLength > restrictions.maxBytes) {
        return fail(`Binary value has more than ${restrictions.maxBytes} bytes`);
      }
      return ok(value);
    },
    () => ({
      graph: { defs: new Map(), root: schemaType({ tag: 'binary', restrictions }) },
      toValue: (value) => ({ tag: 'binary', bytes: value as Uint8Array }),
      fromValue: (value) => (value as Extract<SchemaValue, { tag: 'binary' }>).bytes,
    }),
  );
}

function textMarker(options: TextRestrictions = {}): MarkerSchema<string, 'rich'> {
  const restrictions: TextRestrictions = {
    languages: options.languages ? [...options.languages] : undefined,
    minLength: options.minLength,
    maxLength: options.maxLength,
    regex: options.regex,
  };
  return marker(
    (value) => {
      if (typeof value !== 'string') return fail('Expected a string for WIT text');
      const length = [...value].length;
      if (restrictions.minLength !== undefined && length < restrictions.minLength) {
        return fail(`Text value has fewer than ${restrictions.minLength} characters`);
      }
      if (restrictions.maxLength !== undefined && length > restrictions.maxLength) {
        return fail(`Text value has more than ${restrictions.maxLength} characters`);
      }
      if (restrictions.regex !== undefined && !new RegExp(restrictions.regex, 'u').test(value)) {
        return fail('Text value does not match the required pattern');
      }
      return ok(value);
    },
    () => ({
      graph: { defs: new Map(), root: schemaType({ tag: 'text', restrictions }) },
      concrete: { tag: 'plain-text' },
      toValue: (value) => v.text(value as string),
      fromValue: (value) => (value as Extract<SchemaValue, { tag: 'text' }>).text,
    }),
  );
}

/** A filesystem path value backed by the rich WIT `path` schema node. */
export function Path(options?: PathOptions): MarkerSchema<string, 'rich'> {
  return pathMarker(options);
}

/** A fixed-point quantity backed by the rich WIT `quantity` schema node. */
export function Quantity(options: QuantityOptions): MarkerSchema<QuantityValue, 'rich'> {
  return quantityMarker(options);
}

/** A key-value collection backed by a real WIT `map` node. */
export function KeyValue<V extends StandardSchemaV1>(
  valueSchema: V,
): MarkerSchema<
  Map<string, StandardSchemaV1.InferOutput<V>>,
  'map',
  { key: MarkerSchema<string>; value: V }
>;
export function KeyValue<V extends StandardSchemaV1, K extends StandardSchemaV1>(
  valueSchema: V,
  options: { keySchema: K },
): MarkerSchema<
  Map<StandardSchemaV1.InferOutput<K>, StandardSchemaV1.InferOutput<V>>,
  'map',
  { key: K; value: V }
>;
export function KeyValue<Value, Key = string>(
  valueSchema: StandardSchemaV1<Value>,
  options?: KeyValueOptions<Key>,
): MarkerSchema<Map<Key, Value>, 'map'> {
  return keyValueMarker(valueSchema, options);
}

/** Binary data backed by the rich WIT `binary` node, not `list<u8>`. */
export function Bytes(options?: BinaryRestrictions): MarkerSchema<Uint8Array, 'rich'> {
  return binaryMarker(options);
}

/**
 * A typed-array marker: a JS TypedArray (`Int32Array`, `Float64Array`, `Uint8Array`,
 * …) carried as a WIT `list<primN>`. Generalises the former `bytesMarker`: the
 * per-kind `spec` pins the concrete subclass (`ctor`), the element type node
 * (`elemType`, e.g. `t.s32`) and the element value builder (`elemValue`, e.g.
 * `v.s32`). Encode iterates the array → `v.list([...])`; decode reconstructs the
 * CONCRETE subclass via `new ctor(len)`. The 64-bit kinds (`BigInt64Array` /
 * `BigUint64Array`) carry `bigint` elements (`v.s64` / `v.u64`).
 */
function typedArrayMarker<TArr, E extends number | bigint>(spec: {
  ctor: { new (length: number): TArr; readonly name: string };
  elemType: () => SchemaType;
  elemValue: (x: E) => SchemaValue;
}): MarkerSchema<TArr, 'typed-array'> {
  const validate: Validator<TArr> = (value) =>
    value instanceof spec.ctor
      ? ok(value)
      : fail(`Expected a ${spec.ctor.name} for a typed-array WIT list`);
  const descriptor: MarkerDescriptor = (recurse) => {
    const itemCodec = recurse(
      marker<E>(
        (value) => ok(value as E),
        () => ({
          graph: { defs: new Map(), root: spec.elemType() },
          toValue: (value) => spec.elemValue(value as E),
          fromValue: (value) => (value as unknown as { value: E }).value,
        }),
      ),
    );
    return {
      graph: { defs: new Map(), root: t.list(itemCodec.graph.root) },
      listItem: itemCodec,
      typedArrayConstructor: spec.ctor,
      toValue: (value) => v.list(Array.from(value as Iterable<E>).map((x) => spec.elemValue(x))),
      fromValue: (sv) => {
        const elements = (sv as Extract<SchemaValue, { tag: 'list' }>).elements;
        const out = new spec.ctor(elements.length);
        elements.forEach((e, i) => {
          (out as Record<number, E>)[i] = (e as unknown as { value: E }).value;
        });
        return out;
      },
    };
  };
  return marker<TArr, 'typed-array'>(validate, descriptor);
}

// ============================================================
// Capability wrapper: secret
// ============================================================

function secretMarker<Output>(inner: StandardSchemaV1<Output>): SecretMarkerSchema<Output> {
  // The runtime secret value is an opaque owned `secret` resource handle, not
  // the revealed plaintext — so `validate` only checks it is a non-null object
  // (the inner schema constrains the *revealed* type, surfaced on the wire as
  // `secret<inner>`). The inner schema is recursed to build the inner WIT type.
  const validate: Validator<RawSecret> = (value) =>
    value !== null && typeof value === 'object'
      ? ok(value as RawSecret)
      : fail('Expected an opaque secret handle for WIT secret');
  const descriptor: MarkerDescriptor = (recurse) => {
    const innerCodec = recurse(inner);
    return {
      graph: { ...innerCodec.graph, root: t.secret(innerCodec.graph.root) },
      // Encode: wrap the freshly received owned `secret` resource in a
      // take-once handle. Decode: move the owned handle back out (take once).
      toValue: (value) => v.secret(adoptGuestSecretHandle(SECRET_INTERNAL, value as RawSecret)),
      fromValue: (sv) => {
        const handle = (sv as { tag: 'secret'; handle: GuestSecretHandle }).handle;
        const raw = releaseGuestSecretHandle(SECRET_INTERNAL, handle);
        if (raw === undefined) {
          throw new Error(
            'secret handle was already consumed; an owned secret can only be decoded once',
          );
        }
        return raw;
      },
      // Expose the inner (revealed-value) codec so the config surface can decode
      // a secret leaf's plaintext after `golem:secrets/reveal`, at any depth.
      secretInner: innerCodec,
    };
  };
  // Carry the inner schema under SECRET_INNER so `compileConfig` can detect the
  // secret at runtime and recover the inner codec, and so `SecretInnerOf` can
  // recover the inner type. The symbol field does not affect the marker's codec
  // (compileSchema dispatches on WIT_MARKER before reading any other field).
  const base = marker<RawSecret, 'secret'>(validate, descriptor);
  return Object.assign(base, { [SECRET_INNER]: inner }) as SecretMarkerSchema<Output>;
}

// ============================================================
// Capability node: quota-token
// ============================================================

function quotaTokenMarker(): MarkerSchema<RawQuotaToken, 'rich'> {
  const validate: Validator<RawQuotaToken> = (value) =>
    value !== null && typeof value === 'object'
      ? ok(value as RawQuotaToken)
      : fail('Expected an opaque quota-token handle for WIT quota-token');
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.quotaToken({}) },
    toValue: (value) =>
      v.quotaToken(adoptGuestQuotaTokenHandle(QUOTA_INTERNAL, value as RawQuotaToken)),
    fromValue: (sv) => {
      const handle = (sv as { tag: 'quota-token'; handle: GuestQuotaTokenHandle }).handle;
      const raw = releaseGuestQuotaTokenHandle(QUOTA_INTERNAL, handle);
      if (raw === undefined) {
        throw new Error(
          'quota-token handle was already consumed; an owned quota-token can only be decoded once',
        );
      }
      return raw;
    },
  });
  return marker(validate, descriptor);
}

// ============================================================
// Capability node: stream
// ============================================================

function streamMarker<Output>(
  inner: StandardSchemaV1<Output>,
): MarkerSchema<AgentStream<Output>, 'stream'> {
  const validate: Validator<AgentStream<Output>> = (value) =>
    value instanceof AgentStream ? ok(value) : fail('Expected an AgentStream');
  const descriptor: MarkerDescriptor = (recurse) => {
    const itemCodec = recurse(inner);
    return {
      graph: { defs: itemCodec.graph.defs, root: t.stream(itemCodec.graph.root) },
      streamItem: itemCodec,
      toValue: (value) => v.stream(agentStreamToHandle(value as AgentStream<Output>, itemCodec)),
      fromValue: (value) => {
        if (value.tag !== 'stream') {
          throw new TypeError(`Expected a stream schema value, got '${value.tag}'`);
        }
        return agentStreamFromHandle<Output>(value.handle, itemCodec);
      },
    };
  };
  return marker<AgentStream<Output>, 'stream'>(validate, descriptor);
}

// ============================================================
// Capability node: permission-card
// ============================================================

export interface PermissionCardOptions<Polymorphic extends boolean = boolean> {
  /**
   * `true` for a template card, whose grants may contain slot variables;
   * `false` for a concrete card. `s.permissionCard` needs a literal value.
   */
  polymorphic: Polymorphic;
}

/**
 * A `permission-card` schema node. `polymorphic: false` declares a concrete
 * {@link PermissionCard}; `polymorphic: true` declares a template
 * {@link PolymorphicPermissionCard}. A received card is decoded into the
 * declared type; the host keeps the card's real kind.
 */
function permissionCardMarker(
  options: PermissionCardOptions<false>,
): MarkerSchema<PermissionCard, 'rich'>;
function permissionCardMarker(
  options: PermissionCardOptions<true>,
): MarkerSchema<PolymorphicPermissionCard, 'rich'>;
function permissionCardMarker(
  options: PermissionCardOptions,
): MarkerSchema<PermissionCard | PolymorphicPermissionCard, 'rich'> {
  const polymorphic = options.polymorphic;
  if (typeof polymorphic !== 'boolean') {
    throw new TypeError('s.permissionCard expects { polymorphic: boolean }');
  }
  const validate: Validator<PermissionCard | PolymorphicPermissionCard> = polymorphic
    ? (value) =>
        value instanceof PolymorphicPermissionCard
          ? ok(value)
          : fail(
              'Expected a PolymorphicPermissionCard for WIT permission-card { polymorphic: true }',
            )
    : (value) =>
        value instanceof PermissionCard
          ? ok(value)
          : fail('Expected a PermissionCard for WIT permission-card { polymorphic: false }');
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: t.permissionCard({ polymorphic }) },
    toValue: (value) => {
      const issues = (validate(value) as StandardSchemaV1.FailureResult).issues;
      if (issues !== undefined) throw new TypeError(issues[0].message);
      return permissionCardToSchemaValueInternal(
        PERMISSION_CARD_INTERNAL,
        value as PermissionCard | PolymorphicPermissionCard,
      );
    },
    fromValue: (sv) => {
      const handle = (
        sv as {
          tag: 'permission-card';
          handle: GuestPermissionCardHandle;
        }
      ).handle;
      return polymorphic
        ? polymorphicPermissionCardFromSchemaHandleInternal(PERMISSION_CARD_INTERNAL, handle)
        : permissionCardFromSchemaHandleInternal(PERMISSION_CARD_INTERNAL, handle);
    },
  });
  return marker(validate, descriptor);
}

// ============================================================
// Rich nodes: unstructured text / binary
// ============================================================

const UNSTRUCTURED_TEXT_ROLE: Role = { tag: 'unstructured-text' };
const UNSTRUCTURED_BINARY_ROLE: Role = { tag: 'unstructured-binary' };
const MULTIMODAL_ROLE: Role = { tag: 'multimodal' };

// Variant case indices shared by unstructured text/binary (mirrors rich.ts).
const INLINE_CASE = 0;
const URL_CASE = 1;

/** Domain value of an unstructured-text parameter: `url` or `inline` text. */
export type TextReferenceValue =
  | { tag: 'url'; val: string }
  | { tag: 'inline'; val: string; languageCode?: string };

/** Domain value of an unstructured-binary parameter: `url` or `inline` bytes. */
export type BinaryReferenceValue =
  | { tag: 'url'; val: string }
  | { tag: 'inline'; val: Uint8Array; mimeType?: string };

interface UnstructuredTextOpts {
  languages?: string[];
}
interface UnstructuredBinaryOpts {
  mimeTypes?: string[];
}

function unstructuredTextMarker(
  opts?: UnstructuredTextOpts,
): MarkerSchema<TextReferenceValue, 'unstructured-text'> {
  const languages = opts?.languages ?? [];
  const validate: Validator<TextReferenceValue> = (value) =>
    value !== null && typeof value === 'object' && 'tag' in (value as object)
      ? ok(value as TextReferenceValue)
      : fail('Expected an unstructured-text reference ({ tag: "url" | "inline", … })');
  const descriptor: MarkerDescriptor = () => {
    const restrictions = languages.length > 0 ? { languages: [...languages] } : {};
    const variant = t.variant([
      variantCase('inline', schemaType({ tag: 'text', restrictions })),
      variantCase('url', schemaType({ tag: 'url', restrictions: {} })),
    ]);
    const root: SchemaType = {
      body: variant.body,
      metadata: { ...emptyMetadata(), role: UNSTRUCTURED_TEXT_ROLE },
    };
    return {
      graph: { defs: new Map(), root },
      toValue: (value) => {
        const ref = value as TextReferenceValue;
        if (ref.tag === 'url') return v.variant(URL_CASE, { tag: 'url', value: ref.val });
        return v.variant(INLINE_CASE, { tag: 'text', text: ref.val, language: ref.languageCode });
      },
      fromValue: (sv) => {
        const vv = sv as Extract<SchemaValue, { tag: 'variant' }>;
        if (vv.caseIndex === URL_CASE) {
          const p = vv.payload as Extract<SchemaValue, { tag: 'url' }>;
          return { tag: 'url', val: p.value };
        }
        const p = vv.payload as Extract<SchemaValue, { tag: 'text' }>;
        if (languages.length > 0 && p.language && !languages.includes(p.language)) {
          throw new Error(
            `Language code \`${p.language}\` is not allowed. Allowed: ${languages.join(', ')}`,
          );
        }
        return p.language
          ? { tag: 'inline', val: p.text, languageCode: p.language }
          : { tag: 'inline', val: p.text };
      },
    };
  };
  return marker<TextReferenceValue, 'unstructured-text'>(validate, descriptor);
}

function unstructuredBinaryMarker(
  opts?: UnstructuredBinaryOpts,
): MarkerSchema<BinaryReferenceValue, 'unstructured-binary'> {
  const mimeTypes = opts?.mimeTypes ?? [];
  const validate: Validator<BinaryReferenceValue> = (value) =>
    value !== null && typeof value === 'object' && 'tag' in (value as object)
      ? ok(value as BinaryReferenceValue)
      : fail('Expected an unstructured-binary reference ({ tag: "url" | "inline", … })');
  const descriptor: MarkerDescriptor = () => {
    const restrictions = mimeTypes.length > 0 ? { mimeTypes: [...mimeTypes] } : {};
    const variant = t.variant([
      variantCase('inline', schemaType({ tag: 'binary', restrictions })),
      variantCase('url', schemaType({ tag: 'url', restrictions: {} })),
    ]);
    const root: SchemaType = {
      body: variant.body,
      metadata: { ...emptyMetadata(), role: UNSTRUCTURED_BINARY_ROLE },
    };
    return {
      graph: { defs: new Map(), root },
      toValue: (value) => {
        const ref = value as BinaryReferenceValue;
        if (ref.tag === 'url') return v.variant(URL_CASE, { tag: 'url', value: ref.val });
        return v.variant(INLINE_CASE, { tag: 'binary', bytes: ref.val, mimeType: ref.mimeType });
      },
      fromValue: (sv) => {
        const vv = sv as Extract<SchemaValue, { tag: 'variant' }>;
        if (vv.caseIndex === URL_CASE) {
          const p = vv.payload as Extract<SchemaValue, { tag: 'url' }>;
          return { tag: 'url', val: p.value };
        }
        const p = vv.payload as Extract<SchemaValue, { tag: 'binary' }>;
        if (mimeTypes.length > 0 && p.mimeType && !mimeTypes.includes(p.mimeType)) {
          throw new Error(
            `Mime type \`${p.mimeType}\` is not allowed. Allowed: ${mimeTypes.join(', ')}`,
          );
        }
        return p.mimeType
          ? { tag: 'inline', val: p.bytes, mimeType: p.mimeType }
          : { tag: 'inline', val: p.bytes };
      },
    };
  };
  return marker<BinaryReferenceValue, 'unstructured-binary'>(validate, descriptor);
}

// ============================================================
// Rich node: multimodal
// ============================================================

/** Domain value element of a multimodal payload: `{ tag, value }`. */
export interface MultimodalElement {
  tag: string;
  value: unknown;
}

/** One named multimodal case: a name plus the marker / Standard Schema for it. */
export interface MultimodalCase {
  name: string;
  schema: unknown;
}

function multimodalMarker(
  cases: MultimodalCase[],
): MarkerSchema<MultimodalElement[], 'multimodal'> {
  const validate: Validator<MultimodalElement[]> = (value) =>
    Array.isArray(value)
      ? ok(value as MultimodalElement[])
      : fail('Expected an array of multimodal elements');
  const descriptor: MarkerDescriptor = (recurse) => {
    const caseCodecs = cases.map((c) => ({ name: c.name, codec: recurse(c.schema) }));
    const byName = new Map(
      caseCodecs.map((c, i) => [c.name, { codec: c.codec, index: i }] as const),
    );
    const variantCases: VariantCaseType[] = caseCodecs.map((c) =>
      variantCase(c.name, c.codec.graph.root),
    );
    const variant = t.variant(variantCases);
    const defs = mergeGraphDefs(caseCodecs.map((c) => c.codec.graph));
    const root: SchemaType = {
      body: t.list(variant).body,
      metadata: { ...emptyMetadata(), role: MULTIMODAL_ROLE },
    };
    return {
      graph: { defs, root },
      toValue: (value) => {
        const elements = (value as MultimodalElement[]).map((item) => {
          const entry = byName.get(item.tag);
          if (entry === undefined) throw new Error(`multimodal: unknown case '${item.tag}'`);
          return v.variant(entry.index, entry.codec.toValue(item.value));
        });
        return v.list(elements);
      },
      fromValue: (sv) => {
        const list = sv as Extract<SchemaValue, { tag: 'list' }>;
        return list.elements.map((el) => {
          const vv = el as Extract<SchemaValue, { tag: 'variant' }>;
          const c = caseCodecs[vv.caseIndex];
          if (c === undefined) throw new Error(`multimodal: unknown case index ${vv.caseIndex}`);
          if (vv.payload === undefined)
            throw new Error(`multimodal: missing payload for case '${c.name}'`);
          return { tag: c.name, value: c.codec.fromValue(vv.payload) };
        });
      },
    };
  };
  return marker<MultimodalElement[], 'multimodal'>(validate, descriptor);
}

// ============================================================
// Rich nodes: the standard multimodal value and the task update
// ============================================================

const PART_KINDS = ['text', 'binary', 'data'] as const;

function standardPartIssue(part: unknown): string | undefined {
  if (part === null || typeof part !== 'object') return 'a part must be an object';
  const p = part as Record<string, unknown>;
  switch (p.tag) {
    case 'text':
      if (typeof p.text !== 'string') return 'a text part needs a string `text`';
      break;
    case 'binary': {
      const c = p.content as { tag?: unknown; val?: unknown } | undefined;
      const valid =
        (c?.tag === 'inline' && c.val instanceof Uint8Array) ||
        (c?.tag === 'url' && typeof c.val === 'string');
      if (!valid)
        return 'a binary part needs `content` of { tag: "inline", val: Uint8Array } or { tag: "url", val: string }';
      break;
    }
    case 'data':
      try {
        assertJsonValue(p.data);
      } catch (error) {
        return `a data part needs JSON \`data\`: ${String(error)}`;
      }
      break;
    default:
      return `a part tag must be one of ${PART_KINDS.join(', ')}`;
  }
  if (p.mediaType !== undefined && typeof p.mediaType !== 'string')
    return '`mediaType` must be a string';
  if (p.filename !== undefined && typeof p.filename !== 'string')
    return '`filename` must be a string';
  if (p.metadata !== undefined) {
    if (p.metadata === null || typeof p.metadata !== 'object' || Array.isArray(p.metadata))
      return '`metadata` must be an object';
    try {
      for (const value of Object.values(p.metadata)) assertJsonValue(value);
    } catch (error) {
      return `\`metadata\` values must be JSON: ${String(error)}`;
    }
  }
  return undefined;
}

function standardMultimodalIssue(value: unknown): string | undefined {
  if (!Array.isArray(value)) return 'Expected an array of standard multimodal parts';
  for (const part of value) {
    const issue = standardPartIssue(part);
    if (issue !== undefined) return `Invalid standard multimodal part: ${issue}`;
  }
  return undefined;
}

function optionalString(value: string | undefined): SchemaValue {
  return v.option(value === undefined ? undefined : v.string(value));
}

function standardPartToValue(part: StandardPart): SchemaValue {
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
  ];
  switch (part.tag) {
    case 'text':
      return v.variant(TEXT_PART_CASE, v.record([v.string(part.text), ...annotations]));
    case 'binary': {
      const content =
        part.content.tag === 'inline'
          ? v.variant(BINARY_INLINE_CASE, v.binary(part.content.val))
          : v.variant(BINARY_URL_CASE, v.url(part.content.val));
      return v.variant(BINARY_PART_CASE, v.record([content, ...annotations]));
    }
    case 'data':
      return v.variant(
        DATA_PART_CASE,
        v.record([v.json(stringifyJsonValue(part.data)), ...annotations]),
      );
  }
}

function standardPartFromValue(sv: SchemaValue): StandardPart {
  const variant = sv as Extract<SchemaValue, { tag: 'variant' }>;
  const [first, mediaType, filename, metadata] = (
    variant.payload as Extract<SchemaValue, { tag: 'record' }>
  ).fields as [
    SchemaValue,
    Extract<SchemaValue, { tag: 'option' }>,
    Extract<SchemaValue, { tag: 'option' }>,
    Extract<SchemaValue, { tag: 'option' }>,
  ];
  const annotations: PartAnnotations = {};
  if (mediaType.value !== undefined)
    annotations.mediaType = (mediaType.value as Extract<SchemaValue, { tag: 'string' }>).value;
  if (filename.value !== undefined)
    annotations.filename = (filename.value as Extract<SchemaValue, { tag: 'string' }>).value;
  if (metadata.value !== undefined) {
    const entries = (metadata.value as Extract<SchemaValue, { tag: 'map' }>).entries;
    const record: Record<string, JsonValue> = {};
    for (const entry of entries) {
      const key = (entry.key as Extract<SchemaValue, { tag: 'string' }>).value;
      // A plain assignment of `__proto__` would replace the prototype instead of adding a key.
      Object.defineProperty(record, key, {
        value: parseJsonValue((entry.value as Extract<SchemaValue, { tag: 'json' }>).value),
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    annotations.metadata = record;
  }
  switch (variant.caseIndex) {
    case TEXT_PART_CASE:
      return {
        tag: 'text',
        text: (first as Extract<SchemaValue, { tag: 'string' }>).value,
        ...annotations,
      };
    case BINARY_PART_CASE: {
      const content = first as Extract<SchemaValue, { tag: 'variant' }>;
      return {
        tag: 'binary',
        content:
          content.caseIndex === BINARY_INLINE_CASE
            ? {
                tag: 'inline',
                val: (content.payload as Extract<SchemaValue, { tag: 'binary' }>).bytes,
              }
            : { tag: 'url', val: (content.payload as Extract<SchemaValue, { tag: 'url' }>).value },
        ...annotations,
      };
    }
    case DATA_PART_CASE:
      return {
        tag: 'data',
        data: parseJsonValue((first as Extract<SchemaValue, { tag: 'json' }>).value),
        ...annotations,
      };
    default:
      throw new Error(`standard multimodal: unknown part case ${variant.caseIndex}`);
  }
}

function standardMultimodalToValue(value: Multimodal): SchemaValue {
  return v.list(value.map(standardPartToValue));
}

function standardMultimodalFromValue(sv: SchemaValue): Multimodal {
  return (sv as Extract<SchemaValue, { tag: 'list' }>).elements.map(standardPartFromValue);
}

function standardMultimodalMarker(): MarkerSchema<Multimodal, 'multimodal'> {
  const validate: Validator<Multimodal> = (value) => {
    const issue = standardMultimodalIssue(value);
    return issue === undefined ? ok(value as Multimodal) : fail(issue);
  };
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: standardMultimodalType() },
    toValue: (value) => standardMultimodalToValue(value as Multimodal),
    fromValue: standardMultimodalFromValue,
  });
  return marker<Multimodal, 'multimodal'>(validate, descriptor);
}

function taskUpdateMarker(): MarkerSchema<TaskUpdate, 'rich'> {
  const validate: Validator<TaskUpdate> = (value) => {
    if (value === null || typeof value !== 'object') return fail('Expected a task update');
    const u = value as Record<string, unknown>;
    if (u.tag === 'artifact') {
      if (typeof u.id !== 'string') return fail('An artifact update needs a string `id`');
      if (typeof u.append !== 'boolean' || typeof u.last !== 'boolean')
        return fail('An artifact update needs boolean `append` and `last`');
    } else if (u.tag !== 'progress') {
      return fail('A task update tag must be `progress` or `artifact`');
    }
    const issue = standardMultimodalIssue(u.parts);
    return issue === undefined ? ok(value as TaskUpdate) : fail(issue);
  };
  const descriptor: MarkerDescriptor = () => ({
    graph: { defs: new Map(), root: taskUpdateType() },
    toValue: (value) => {
      const update = value as TaskUpdate;
      return update.tag === 'progress'
        ? v.variant(PROGRESS_CASE, standardMultimodalToValue(update.parts))
        : v.variant(
            ARTIFACT_CASE,
            v.record([
              v.string(update.id),
              standardMultimodalToValue(update.parts),
              v.bool(update.append),
              v.bool(update.last),
            ]),
          );
    },
    fromValue: (sv) => {
      const variant = sv as Extract<SchemaValue, { tag: 'variant' }>;
      if (variant.caseIndex === PROGRESS_CASE)
        return { tag: 'progress', parts: standardMultimodalFromValue(variant.payload!) };
      const [id, parts, append, last] = (variant.payload as Extract<SchemaValue, { tag: 'record' }>)
        .fields;
      return {
        tag: 'artifact',
        id: (id as Extract<SchemaValue, { tag: 'string' }>).value,
        parts: standardMultimodalFromValue(parts),
        append: (append as Extract<SchemaValue, { tag: 'bool' }>).value,
        last: (last as Extract<SchemaValue, { tag: 'bool' }>).value,
      };
    },
  });
  return marker<TaskUpdate, 'rich'>(validate, descriptor);
}

const WEBSOCKET_MESSAGE_ROLE: Role = { tag: 'other', val: 'web-socket-message' };
const WEBSOCKET_TEXT_CASE = 0;
const WEBSOCKET_BINARY_CASE = 1;

/** The marker of a WebSocket message, `variant { text(string), binary(binary) }` with its role. */
export function webSocketMessageMarker(): MarkerSchema<WebSocketMessage, 'rich'> {
  const validate: Validator<WebSocketMessage> = (value) => {
    const message = value as { tag?: unknown; val?: unknown } | null | undefined;
    return (message?.tag === 'text' && typeof message.val === 'string') ||
      (message?.tag === 'binary' && message.val instanceof Uint8Array)
      ? ok(value as WebSocketMessage)
      : fail(
          'Expected a WebSocket message of { tag: "text", val: string } or { tag: "binary", val: Uint8Array }',
        );
  };
  const type = t.variant([
    variantCase('text', t.string()),
    variantCase('binary', schemaType({ tag: 'binary', restrictions: {} })),
  ]);
  const descriptor: MarkerDescriptor = () => ({
    graph: {
      defs: new Map(),
      root: { body: type.body, metadata: { ...emptyMetadata(), role: WEBSOCKET_MESSAGE_ROLE } },
    },
    toValue: (value) => {
      const message = value as WebSocketMessage;
      return message.tag === 'text'
        ? v.variant(WEBSOCKET_TEXT_CASE, v.string(message.val))
        : v.variant(WEBSOCKET_BINARY_CASE, v.binary(message.val));
    },
    fromValue: (sv) => {
      const { payload } = sv as Extract<SchemaValue, { tag: 'variant' }>;
      return payload!.tag === 'binary'
        ? { tag: 'binary', val: payload!.bytes }
        : { tag: 'text', val: (payload as Extract<SchemaValue, { tag: 'string' }>).value };
    },
  });
  return marker<WebSocketMessage, 'rich'>(validate, descriptor);
}

function multimodal(): MarkerSchema<Multimodal, 'multimodal'>;
function multimodal(cases: MultimodalCase[]): MarkerSchema<MultimodalElement[], 'multimodal'>;
function multimodal(
  cases?: MultimodalCase[],
): MarkerSchema<Multimodal, 'multimodal'> | MarkerSchema<MultimodalElement[], 'multimodal'> {
  return cases === undefined ? standardMultimodalMarker() : multimodalMarker(cases);
}

// ============================================================
// Option (WIT `option<inner>`)
// ============================================================

/**
 * An `option<inner>` marker. Its output type is `Inner | undefined`: `undefined`
 * is `none`, any other value is `some`. It wraps any schema, including markers
 * such as `s.unstructuredBinary()` that vendor `optional` wrappers cannot wrap.
 */
function optionMarker<S extends StandardSchemaV1>(
  innerSchema: S,
): MarkerSchema<StandardSchemaV1.InferOutput<S> | undefined, 'option', S> {
  const validate: Validator<StandardSchemaV1.InferOutput<S> | undefined> = (value) =>
    value === undefined ? ok(undefined) : innerSchema['~standard'].validate(value);
  const descriptor: MarkerDescriptor = (recurse) => {
    const innerCodec = recurse(innerSchema);
    return {
      graph: { defs: innerCodec.graph.defs, root: t.option(innerCodec.graph.root) },
      optionKind: 'optional',
      optionInner: innerCodec,
      toValue: (value) => v.option(value === undefined ? undefined : innerCodec.toValue(value)),
      fromValue: (sv) => {
        const inner = (sv as Extract<SchemaValue, { tag: 'option' }>).value;
        return inner === undefined ? undefined : innerCodec.fromValue(inner);
      },
    };
  };
  return marker<StandardSchemaV1.InferOutput<S> | undefined, 'option', S>(validate, descriptor);
}

// ============================================================
// Result (WIT `result<ok, err>`)
// ============================================================

/** Runtime guard: is `value` an SDK {@link Result} (`Result.ok`/`Result.err`)? */
function isResultValue(value: unknown): value is Result<unknown, unknown> {
  return (
    typeof value === 'object' &&
    value !== null &&
    'tag' in value &&
    ((value as { tag: unknown }).tag === 'ok' || (value as { tag: unknown }).tag === 'err') &&
    'val' in value
  );
}

/**
 * A `result<ok, err>` marker. Its `returns`-schema output type is `Result<Ok, Err>`
 * (the SDK {@link Result}); the descriptor lowers it to a WIT `result-type` via
 * {@link buildResultCodec}. The handler returns `Result.ok(v)` / `Result.err(e)`
 * and the caller receives the decoded `Result<Ok, Err>` — the failure travels as a
 * value inside the success payload (matching the decorator SDK), NOT the WIT
 * `agent-error` channel.
 */
function resultMarker<Ok, Err>(
  okSchema: StandardSchemaV1<Ok>,
  errSchema: StandardSchemaV1<Err>,
): MarkerSchema<Result<Ok, Err>, 'result'> {
  const validate: Validator<Result<Ok, Err>> = (value) =>
    isResultValue(value)
      ? ok(value as Result<Ok, Err>)
      : fail('Expected a Result value (Result.ok(...) / Result.err(...))');
  const descriptor: MarkerDescriptor = (recurse) =>
    buildResultCodec(recurse(okSchema), recurse(errSchema));
  return marker<Result<Ok, Err>, 'result'>(validate, descriptor);
}

// ============================================================
// PrincipalRef (the named record `principal-ref { issuer, subject }`)
// ============================================================

// A `PrincipalRef` is the identity of a principal as plain data: an issuer and a subject.
// Unlike a `Principal` or a `Caller` (live values, never data), it can be a method parameter,
// a result and a field of stored state. Every SDK emits the same named record, so a
// cross-SDK call with a `PrincipalRef` argument decodes the same everywhere.

const PRINCIPAL_REF_TYPE_ID = 'principal-ref' as TypeId;

function principalRefMarker(): MarkerSchema<PrincipalRef, 'scalar'> {
  const validate: Validator<PrincipalRef> = (value) =>
    value instanceof PrincipalRef
      ? ok(value)
      : fail('Expected a PrincipalRef (e.g. ctx.caller.original.ref)');
  const descriptor: MarkerDescriptor = () => ({
    graph: {
      defs: new Map([
        [
          PRINCIPAL_REF_TYPE_ID,
          { body: t.record([field('issuer', t.string()), field('subject', t.string())]) },
        ],
      ]),
      root: t.ref(PRINCIPAL_REF_TYPE_ID),
    },
    toValue: (value) =>
      v.record([
        v.string((value as PrincipalRef).issuer),
        v.string((value as PrincipalRef).subject),
      ]),
    fromValue: (sv) => {
      const fields = (sv as { tag: 'record'; fields: SchemaValue[] }).fields;
      return new PrincipalRef(
        (fields[0] as { tag: 'string'; value: string }).value,
        (fields[1] as { tag: 'string'; value: string }).value,
      );
    },
  });
  return marker<PrincipalRef, 'scalar'>(validate, descriptor);
}

// ============================================================
// Process exit status
// ============================================================

export interface ProcessExitStatus {
  exit_code: number;
}

/** The nominal process status contract shared by command tools. */
export const processExitStatusSchema: StandardSchemaV1<ProcessExitStatus> =
  marker<ProcessExitStatus>(
    (value) => {
      if (typeof value !== 'object' || value === null || !('exit_code' in value)) {
        return fail('Expected a process exit status record');
      }
      const code = value.exit_code;
      return typeof code === 'number' && Number.isInteger(code) && code >= 0 && code <= 255
        ? ok({ exit_code: code })
        : fail('Expected an unsigned 8-bit integer exit_code');
    },
    () => {
      const builder = new SchemaBuilder();
      const root = builder.register(
        'golem.tool.ProcessExitStatus',
        () => t.record([field('exit_code', t.u8())]),
        'ProcessExitStatus',
      );
      return {
        graph: builder.buildGraph(root),
        toValue: (value) => v.record([v.u8((value as ProcessExitStatus).exit_code)]),
        fromValue: (value) => ({
          exit_code: (
            (value as Extract<SchemaValue, { tag: 'record' }>).fields[0] as Extract<
              SchemaValue,
              { tag: 'u8' }
            >
          ).value,
        }),
      };
    },
  );

// ============================================================
// Public `s` namespace
// ============================================================

/**
 * Vendor-neutral marker schemas for WIT kinds Standard Schema can't express on
 * its own: numeric pins, `char`, `datetime`, `duration`, `url`, `bytes`, plus
 * the capability / rich nodes (`secret`, `quota-token`, `permission-card`, `multimodal`,
 * `unstructured*`) and the `option` / `result` wrappers. Each returns a
 * {@link MarkerSchema} usable anywhere a Standard Schema is accepted; `stream`
 * is restricted to agent method inputs and outputs by the agent schema validator.
 */
export const s = {
  /** Named cases with an explicit `{ tag, val }` native carrier, including payloadless cases. */
  variant: <const Cases extends Record<string, StandardSchemaV1 | undefined>>(
    cases: Cases,
  ): MarkerSchema<
    {
      [Name in keyof Cases & string]: Cases[Name] extends StandardSchemaV1
        ? { tag: Name; val: StandardSchemaV1.InferOutput<Cases[Name]> }
        : { tag: Name };
    }[keyof Cases & string],
    'rich'
  > => {
    const entries = Object.entries(cases);
    if (entries.length === 0) throw new TypeError('A variant requires named cases');
    return marker(
      (input) => {
        if (!hasDeclaredField(input, 'tag')) return fail('Expected { tag, val }');
        const entry = entries.find(([name]) => name === readDeclaredField(input, 'tag'));
        if (!entry) return fail('Unknown variant case');
        if (!entry[1])
          return hasDeclaredField(input, 'val')
            ? fail('Payloadless case has a payload')
            : ok(input as never);
        const result = entry[1]['~standard'].validate(readDeclaredField(input, 'val'));
        if (result instanceof Promise) return fail('Variant validation must be synchronous');
        return result.issues ? result : ok({ tag: entry[0], val: result.value } as never);
      },
      (recurse) => {
        const codecs = entries.map(([, schema]) => schema && recurse(schema));
        return {
          graph: {
            defs: mergeGraphDefs(codecs.filter((c) => c !== undefined).map((c) => c.graph)),
            root: t.variant(
              entries.map(([name], index) => variantCase(name, codecs[index]?.graph.root)),
            ),
          },
          variantCases: codecs,
          toValue: (input) => {
            const index = entries.findIndex(([name]) => name === readDeclaredField(input, 'tag'));
            if (index < 0) throw new TypeError('Unknown variant case');
            if (!codecs[index] && hasDeclaredField(input, 'val'))
              throw new TypeError('Unexpected variant payload');
            return v.variant(index, codecs[index]?.toValue(readDeclaredField(input, 'val')));
          },
          fromValue: (value) => {
            if (
              value.tag !== 'variant' ||
              !Number.isInteger(value.caseIndex) ||
              value.caseIndex < 0 ||
              value.caseIndex >= entries.length
            )
              throw new TypeError('Unknown variant case');
            const codec = codecs[value.caseIndex];
            if ((codec === undefined) !== (value.payload === undefined))
              throw new TypeError('Variant payload does not match its case');
            return codec
              ? { tag: entries[value.caseIndex][0], val: codec.fromValue(value.payload!) }
              : { tag: entries[value.caseIndex][0] };
          },
        };
      },
    );
  },

  /** An explicitly payloadless sum, carried as a case-name string. */
  enum: <const Names extends readonly string[]>(names: Names): MarkerSchema<Names[number]> => {
    if (names.length === 0 || new Set(names).size !== names.length)
      throw new TypeError('An enum requires distinct case names');
    const cases = [...names];
    return marker(
      (input) =>
        typeof input === 'string' && cases.includes(input)
          ? ok(input as Names[number])
          : fail('Unknown enum case'),
      () => ({
        graph: { defs: new Map(), root: t.enum([...cases]) },
        toValue: (input) => {
          const index = cases.indexOf(input as string);
          if (index < 0) throw new TypeError('Unknown enum case');
          return v.enum(index);
        },
        fromValue: (value) => {
          if (
            value.tag !== 'enum' ||
            !Number.isInteger(value.caseIndex) ||
            value.caseIndex < 0 ||
            value.caseIndex >= cases.length
          )
            throw new TypeError('Unknown enum case');
          return cases[value.caseIndex];
        },
      }),
    );
  },

  /** A fixed tuple whose elements can be vendor-neutral markers. */
  tuple: <const Items extends readonly StandardSchemaV1[]>(
    items: Items,
  ): MarkerSchema<
    {
      -readonly [K in keyof Items]: StandardSchemaV1.InferOutput<Items[K]>;
    },
    'rich'
  > =>
    marker(
      (input) => {
        if (!Array.isArray(input) || input.length !== items.length)
          return fail('Expected a fixed-length tuple');
        const values: unknown[] = [];
        for (const [index, schema] of items.entries()) {
          const result = schema['~standard'].validate(input[index]);
          if (result instanceof Promise) return fail('Tuple validation must be synchronous');
          if (result.issues) return result;
          values.push(result.value);
        }
        return ok(values as never);
      },
      (recurse) => {
        const codecs = items.map(recurse);
        return {
          graph: {
            defs: mergeGraphDefs(codecs.map((c) => c.graph)),
            root: t.tuple(codecs.map((c) => c.graph.root)),
          },
          tupleItems: codecs,
          toValue: (input) =>
            v.tuple(codecs.map((codec, index) => codec.toValue((input as unknown[])[index]))),
          fromValue: (value) => {
            if (value.tag !== 'tuple' || value.elements.length !== codecs.length)
              throw new TypeError('Expected the declared tuple');
            return value.elements.map((item, index) => codecs[index].fromValue(item));
          },
        };
      },
    ),

  /** A canonical JSON code default. The host applies it only when static config is absent. */
  default: <Schema extends StandardSchemaV1>(
    schema: Schema,
    value: JsonValue,
  ): DefaultMarkerSchema<Schema> => {
    const data = portableDefault(value);
    return marker(
      (input) => schema['~standard'].validate(input),
      (recurse) => ({ ...recurse(schema), configDefault: data }),
    ) as DefaultMarkerSchema<Schema>;
  },

  /** A record with exactly the declared fields, which can be vendor-neutral markers. */
  record: <const Fields extends Record<string, StandardSchemaV1>>(
    fields: Fields,
  ): MarkerSchema<
    {
      -readonly [K in keyof Fields]: StandardSchemaV1.InferOutput<Fields[K]>;
    },
    'rich'
  > =>
    marker(
      (input) => {
        if (input === null || typeof input !== 'object' || Array.isArray(input))
          return fail('Expected a record');
        if (Object.keys(input).some((name) => !Object.hasOwn(fields, name)))
          return fail('Expected the declared record fields');
        const output: [string, unknown][] = [];
        for (const [name, schema] of Object.entries(fields)) {
          const value = readDeclaredField(input, name);
          const result = schema['~standard'].validate(value);
          if (result instanceof Promise) return fail('Record validation must be synchronous');
          if (result.issues) return result;
          output.push([name, result.value]);
        }
        return ok(Object.fromEntries(output) as never);
      },
      (recurse) => {
        const entries = Object.entries(fields).map(([name, schema]) => ({
          name,
          codec: recurse(schema),
        }));
        return {
          graph: {
            defs: mergeGraphDefs(entries.map((entry) => entry.codec.graph)),
            root: t.record(entries.map((entry) => field(entry.name, entry.codec.graph.root))),
          },
          fields: entries,
          toValue: (input) =>
            v.record(
              entries.map((entry) => entry.codec.toValue(readDeclaredField(input, entry.name))),
            ),
          fromValue: (value) => {
            if (value.tag !== 'record' || value.fields.length !== entries.length)
              throw new TypeError('Expected the declared record');
            return Object.fromEntries(
              entries.map((entry, index) => [
                entry.name,
                entry.codec.fromValue(value.fields[index]),
              ]),
            );
          },
        };
      },
    ),

  /** A list whose elements can be vendor-neutral markers. */
  list: <Item extends StandardSchemaV1>(
    item: Item,
  ): MarkerSchema<StandardSchemaV1.InferOutput<Item>[], 'rich'> =>
    marker(
      (input) => {
        if (!Array.isArray(input)) return fail('Expected a list');
        const output: StandardSchemaV1.InferOutput<Item>[] = [];
        for (const value of input) {
          const result = item['~standard'].validate(value);
          if (result instanceof Promise) return fail('List validation must be synchronous');
          if (result.issues) return result;
          output.push(result.value);
        }
        return ok(output);
      },
      (recurse) => {
        const codec = recurse(item);
        return {
          graph: { defs: codec.graph.defs, root: t.list(codec.graph.root) },
          listItem: codec,
          toValue: (input) => v.list((input as unknown[]).map((value) => codec.toValue(value))),
          fromValue: (value) => {
            if (value.tag !== 'list') throw new TypeError('Expected a list');
            return value.elements.map((element) => codec.fromValue(element));
          },
        };
      },
    ),

  /** An unwrapped sum selected by portable rules over canonical JSON. */
  union: <
    const Branches extends readonly {
      tag: string;
      schema: StandardSchemaV1;
      discriminator: DiscriminatorRule;
    }[],
  >(
    inputBranches: Branches,
  ): MarkerSchema<StandardSchemaV1.InferOutput<Branches[number]['schema']>, 'rich'> => {
    const branches = inputBranches.map(({ tag, schema, discriminator }) => ({
      tag,
      schema,
      discriminator:
        discriminator.tag === 'field-equals'
          ? { ...discriminator, val: { ...discriminator.val } }
          : { ...discriminator },
    }));
    if (
      branches.length === 0 ||
      new Set(branches.map((branch) => branch.tag)).size !== branches.length
    )
      throw new TypeError('A union requires distinct branch names');
    // A candidate must not add or remove the field that makes its discriminator match.
    const matchesFieldPresence = (input: unknown, rule: DiscriminatorRule): boolean => {
      if (rule.tag !== 'field-equals' && rule.tag !== 'field-absent') return true;
      if (input === null || typeof input !== 'object' || Array.isArray(input)) return false;
      const name = rule.tag === 'field-equals' ? rule.val.fieldName : rule.val;
      return hasDeclaredField(input, name) === (rule.tag === 'field-equals');
    };
    const authored: MarkerSchema<
      StandardSchemaV1.InferOutput<Branches[number]['schema']>,
      'rich'
    > = marker(
      (input) => {
        const codec = compileSchema(authored);
        const matches: unknown[] = [];
        for (const branch of branches) {
          if (!matchesFieldPresence(input, branch.discriminator)) continue;
          const result = branch.schema['~standard'].validate(input);
          if (result instanceof Promise || result.issues) continue;
          try {
            const encoded = codec.toValue(result.value);
            if (encoded.tag === 'union' && encoded.unionTag === branch.tag)
              matches.push(result.value);
          } catch {
            // A valid native body must also select this branch on the wire.
          }
        }
        return matches.length === 1
          ? ok(matches[0] as never)
          : fail('A union value must match exactly one discriminator');
      },
      (recurse) => {
        const codecs = branches.map((branch) => recurse(branch.schema));
        const selectsBranch = (index: number, body: SchemaValue): boolean => {
          if (!schemaValueConforms(codecs[index].graph, codecs[index].graph.root, body))
            return false;
          const json = toCanonicalJson(codecs[index].graph, codecs[index].graph.root, body);
          const selected = branches.filter((branch) =>
            discriminatorMatches(branch.discriminator, json),
          );
          return selected.length === 1 && selected[0] === branches[index];
        };
        const encode = (input: unknown) => {
          const matches: SchemaValue[] = [];
          branches.forEach((branch, index) => {
            if (!matchesFieldPresence(input, branch.discriminator)) return;
            try {
              const body = codecs[index].toValue(input);
              if (selectsBranch(index, body) && sourceValueIsCanonical(codecs[index], input, body))
                matches.push(v.union(branch.tag, body));
            } catch {
              // A native output can have the shape of a different branch.
            }
          });
          if (matches.length !== 1)
            throw new TypeError('A union value must match exactly one discriminator');
          return matches[0];
        };
        return {
          graph: {
            defs: mergeGraphDefs(codecs.map((codec) => codec.graph)),
            root: schemaType({
              tag: 'union',
              branches: branches.map((branch, index) => ({
                tag: branch.tag,
                body: codecs[index].graph.root,
                discriminator: branch.discriminator,
                metadata: emptyMetadata(),
              })),
            }),
          },
          unionBranches: codecs.map((codec, index) => ({ tag: branches[index].tag, codec })),
          toValue: encode,
          fromValue: (value) => {
            if (value.tag !== 'union') throw new TypeError('Expected a union value');
            const index = branches.findIndex((branch) => branch.tag === value.unionTag);
            if (index < 0) throw new TypeError('Unknown union branch');
            if (!selectsBranch(index, value.body))
              throw new TypeError('Union tag does not match its discriminator');
            let output = codecs[index].fromValue(value.body);
            const rule = branches[index].discriminator;
            const fields = codecs[index].fields;
            // Vendor record decoders can omit an undefined field that selects this Union.
            if (
              rule.tag === 'field-equals' &&
              value.body.tag === 'record' &&
              fields &&
              output !== null &&
              typeof output === 'object' &&
              !Object.hasOwn(output, rule.val.fieldName)
            ) {
              const fieldIndex = fields.findIndex((field) => field.name === rule.val.fieldName);
              if (fieldIndex >= 0)
                output = {
                  ...output,
                  [rule.val.fieldName]: fields[fieldIndex].codec.fromValue(
                    value.body.fields[fieldIndex],
                  ),
                };
            }
            const encoded = encode(output);
            if (encoded.tag !== 'union' || encoded.unionTag !== value.unionTag)
              throw new TypeError('Union tag does not match its discriminator');
            return output;
          },
        };
      },
    );
    return authored;
  },

  // Numeric pins (f64 is the default `number`, so it is intentionally absent).
  u8: (opts?: NumericOpts) => intMarker({ tag: 'u8', min: 0n, max: 255n, big: false }, opts),
  u16: (opts?: NumericOpts) => intMarker({ tag: 'u16', min: 0n, max: 65535n, big: false }, opts),
  u32: (opts?: NumericOpts) =>
    intMarker({ tag: 'u32', min: 0n, max: 4294967295n, big: false }, opts),
  u64: (opts?: NumericOpts) =>
    intMarker({ tag: 'u64', min: 0n, max: 18446744073709551615n, big: true }, opts),
  s8: (opts?: NumericOpts) => intMarker({ tag: 's8', min: -128n, max: 127n, big: false }, opts),
  s16: (opts?: NumericOpts) =>
    intMarker({ tag: 's16', min: -32768n, max: 32767n, big: false }, opts),
  s32: (opts?: NumericOpts) =>
    intMarker({ tag: 's32', min: -2147483648n, max: 2147483647n, big: false }, opts),
  s64: (opts?: NumericOpts) =>
    intMarker(
      { tag: 's64', min: -9223372036854775808n, max: 9223372036854775807n, big: true },
      opts,
    ),
  f32: (opts?: NumericOpts) => f32Marker(opts),

  // Scalars Standard Schema can't pin.
  char: () => charMarker(),
  uuid: () => uuidMarker(),
  json: () => jsonMarker(),
  datetime: () => datetimeMarker(),
  duration: () => durationMarker(),
  url: () => urlMarker(),
  text: (opts?: TextRestrictions) => textMarker(opts),
  bytes: () => typedArrayMarker({ ctor: Uint8Array, elemType: t.u8, elemValue: v.u8 }),
  binary: (opts?: BinaryRestrictions) => binaryMarker(opts),

  // Typed arrays: each JS TypedArray kind → WIT `list<primN>`, decoded to the
  // concrete subclass. `s.bytes()` above is the `Uint8Array` alias.
  int8Array: () => typedArrayMarker({ ctor: Int8Array, elemType: t.s8, elemValue: v.s8 }),
  uint8Array: () => typedArrayMarker({ ctor: Uint8Array, elemType: t.u8, elemValue: v.u8 }),
  int16Array: () => typedArrayMarker({ ctor: Int16Array, elemType: t.s16, elemValue: v.s16 }),
  uint16Array: () => typedArrayMarker({ ctor: Uint16Array, elemType: t.u16, elemValue: v.u16 }),
  int32Array: () => typedArrayMarker({ ctor: Int32Array, elemType: t.s32, elemValue: v.s32 }),
  uint32Array: () => typedArrayMarker({ ctor: Uint32Array, elemType: t.u32, elemValue: v.u32 }),
  float32Array: () => typedArrayMarker({ ctor: Float32Array, elemType: t.f32, elemValue: v.f32 }),
  float64Array: () => typedArrayMarker({ ctor: Float64Array, elemType: t.f64, elemValue: v.f64 }),
  bigInt64Array: () => typedArrayMarker({ ctor: BigInt64Array, elemType: t.s64, elemValue: v.s64 }),
  bigUint64Array: () =>
    typedArrayMarker({ ctor: BigUint64Array, elemType: t.u64, elemValue: v.u64 }),

  // Capability wrappers / nodes.
  secret: <Output>(inner: StandardSchemaV1<Output>) => secretMarker(inner),
  quotaToken: () => quotaTokenMarker(),
  stream: <Output>(inner: StandardSchemaV1<Output>) => streamMarker(inner),
  permissionCard: permissionCardMarker,

  // A principal's identity carried as data (the named record `principal-ref`).
  principalRef: () => principalRefMarker(),

  // Rich nodes. `s.multimodal()` is the standard value that A2A, MCP and the
  // other protocols share; `s.multimodal(cases)` is a custom multimodal.
  multimodal,
  taskUpdate: () => taskUpdateMarker(),
  unstructuredText: (opts?: UnstructuredTextOpts) => unstructuredTextMarker(opts),
  unstructuredBinary: (opts?: UnstructuredBinaryOpts) => unstructuredBinaryMarker(opts),

  // Optional value: `s.option(inner)` → WIT `option<inner>`, `undefined` is `none`.
  option: <S extends StandardSchemaV1>(innerSchema: S) => optionMarker(innerSchema),

  // Typed method result: `returns: s.result(ok, err)` → WIT `result<ok, err>`.
  result: <Ok, Err>(okSchema: StandardSchemaV1<Ok>, errSchema: StandardSchemaV1<Err>) =>
    resultMarker(okSchema, errSchema),
};
