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

// Zod schema walker (vendor `"zod"`). Walks the schema's runtime structure once
// to produce a `SchemaCodec` — a `SchemaType` (new model) plus a `SchemaValue`
// encode/decode pair. It duck-types Zod's internals (v4 `._zod.def`, v3 `._def`)
// and does NOT `import 'zod'`, so Zod is never baked into the SDK/WASM. No
// `Type.Type`.

import {
  field,
  mergeGraphDefs,
  NamedFieldType,
  type NumericBound,
  type NumericRestrictions,
  SchemaType,
  SchemaValue,
  t,
  v,
} from '../internal/schema-model';
import { readDeclaredField, SchemaCodec, SchemaWalker } from './codec';
import { StandardSchemaV1 } from './standardSchema';
import { buildDiscriminatedVariantCodec } from './union';

const F64_BITS_VIEW = new DataView(new ArrayBuffer(8));
function f64Bits(x: number): bigint {
  // Canonicalize -0.0 to +0.0 so equal bounds compare equal (mirrors the codec).
  F64_BITS_VIEW.setFloat64(0, x === 0 ? 0 : x);
  return F64_BITS_VIEW.getBigUint64(0);
}

/**
 * Read inclusive min/max bounds off a Zod number schema (v3 `_def.checks` / v4
 * `_zod.def.checks`) into f64 `NumericRestrictions`; the tightest bound wins.
 * The model has only inclusive bounds, so exclusive `.gt` / `.lt` bounds are not
 * published. `undefined` when unconstrained.
 */
function numberRestrictions(schema: any): NumericRestrictions | undefined {
  const def = schema?._zod?.def ?? schema?._def;
  const checks: any[] = def?.checks ?? [];
  let min: number | undefined;
  let max: number | undefined;
  for (const c of checks) {
    const cd = c?._zod?.def ?? c?._def ?? c;
    const kind = cd?.check ?? cd?.kind;
    const value = cd?.value;
    if (typeof value !== 'number' || cd?.inclusive === false) continue;
    if (kind === 'greater_than' || kind === 'min')
      min = min === undefined ? value : Math.max(min, value);
    else if (kind === 'less_than' || kind === 'max')
      max = max === undefined ? value : Math.min(max, value);
  }
  if (min === undefined && max === undefined) return undefined;
  const bound = (x: number): NumericBound => ({ tag: 'float-bits', val: f64Bits(x) });
  return {
    min: min !== undefined ? bound(min) : undefined,
    max: max !== undefined ? bound(max) : undefined,
    unit: undefined,
  };
}
import { noteObjectKeepingUnknownKeys } from './adapter';
import { registerSchemaWalker } from './registry';

interface NormalizedDef {
  kind: string;
  inner?: unknown;
  element?: unknown;
  shape?: Record<string, unknown>;
  /** Tuple element schemas (fixed-length). */
  items?: unknown[];
  /** Union / discriminated-union member schemas. */
  options?: unknown[];
  /** Discriminated-union discriminator key. */
  discriminator?: string;
  /** Record key / value schemas (`z.record(k, v)`). */
  keyType?: unknown;
  valueType?: unknown;
  /** Enum string cases (in declaration order). */
  enumCases?: string[];
  /** Literal value(s). */
  literalValues?: unknown[];
  /** `z.lazy(() => S)` thunk returning the (stable) inner schema. */
  getter?: () => unknown;
}

const V3_TYPE_NAMES: Record<string, string> = {
  ZodString: 'string',
  ZodNumber: 'number',
  ZodBoolean: 'boolean',
  ZodBigInt: 'bigint',
  ZodArray: 'array',
  ZodObject: 'object',
  ZodOptional: 'optional',
  ZodNullable: 'nullable',
  ZodDefault: 'default',
  ZodReadonly: 'readonly',
  ZodCatch: 'catch',
  ZodEffects: 'effects',
  ZodPipeline: 'pipe',
  ZodVoid: 'void',
  ZodUndefined: 'undefined',
  ZodNull: 'null',
  ZodTuple: 'tuple',
  ZodEnum: 'enum',
  ZodNativeEnum: 'enum',
  ZodUnion: 'union',
  ZodDiscriminatedUnion: 'discriminatedUnion',
  ZodRecord: 'record',
  ZodMap: 'map',
  ZodLiteral: 'literal',
  ZodLazy: 'lazy',
};

/** Coerce a Zod enum's `entries`/`values` (object or array) to ordered string cases. */
function enumCasesOf(raw: unknown): string[] {
  if (Array.isArray(raw)) return raw.map(String);
  if (raw && typeof raw === 'object') {
    // v4 `entries` / v3 nativeEnum `values`: { KEY: value }. Numeric enums also
    // carry reverse mappings (value→key); keep only the string-valued forward keys.
    return Object.values(raw as Record<string, unknown>).filter(
      (x) => typeof x === 'string',
    ) as string[];
  }
  return [];
}

/** Normalize a Zod schema (v3 or v4) to a kind + child accessors. */
function normalize(schema: any): NormalizedDef {
  if (schema?._zod?.def) {
    // Zod v4
    const def = schema._zod.def;
    return {
      // In Zod v4 a discriminated union reports `type: 'union'` but carries a
      // `discriminator`; distinguish it from a plain union here.
      kind: def.type === 'union' && def.discriminator ? 'discriminatedUnion' : def.type,
      inner:
        def.innerType ??
        (def.type === 'pipe' && def.out?._zod?.def?.type !== 'transform' ? def.out : def.in),
      element: def.element,
      shape: def.shape,
      items: def.items,
      options: def.options,
      discriminator: def.discriminator,
      keyType: def.keyType,
      valueType: def.valueType,
      enumCases: def.type === 'enum' ? enumCasesOf(def.entries) : undefined,
      literalValues: def.type === 'literal' ? def.values : undefined,
      // Zod v4 `z.lazy(() => S)` stores the thunk on `def.getter`.
      getter: def.type === 'lazy' ? def.getter : undefined,
    };
  }
  if (schema?._def?.typeName) {
    // Zod v3
    const def = schema._def;
    const shape = typeof def.shape === 'function' ? def.shape() : def.shape;
    const kind = V3_TYPE_NAMES[def.typeName] ?? def.typeName;
    return {
      kind,
      inner: def.innerType ?? def.schema ?? def.out,
      element: def.type,
      shape,
      items: def.items,
      options: def.options,
      discriminator: def.discriminator,
      keyType: def.keyType,
      valueType: def.valueType,
      enumCases: kind === 'enum' ? enumCasesOf(def.values) : undefined,
      literalValues: def.typeName === 'ZodLiteral' ? [def.value] : undefined,
      // Zod v3 `z.lazy(() => S)` stores the thunk on `_def.getter`.
      getter: def.typeName === 'ZodLazy' ? def.getter : undefined,
    };
  }
  throw new Error('Unrecognised Zod schema shape (expected Zod v3 or v4 internals)');
}

/** Whether a Zod (v3 or v4) object schema keeps keys that its shape does not declare. */
function keepsUnknownKeys(schema: any): boolean {
  const v4Catchall = schema?._zod?.def?.catchall;
  if (v4Catchall !== undefined) return v4Catchall?._zod?.def?.type !== 'never';
  const v3 = schema?._def;
  return (
    v3?.unknownKeys === 'passthrough' ||
    (v3?.catchall !== undefined && v3.catchall?._def?.typeName !== 'ZodNever')
  );
}

/** Wrappers that pass through their inner schema unchanged. */
const TRANSPARENT = new Set(['default', 'readonly', 'catch', 'effects', 'nonoptional', 'pipe']);
/** Wrappers that make the value optional. */
const OPTIONAL = new Set(['optional', 'nullable']);

function leaf(
  root: SchemaType,
  toValue: SchemaCodec['toValue'],
  fromValue: SchemaCodec['fromValue'],
): SchemaCodec {
  return { graph: { defs: new Map(), root }, toValue, fromValue };
}

function validateConfigContainer(schema: any, value: unknown): void {
  const payload = { value, issues: [] };
  if (schema._def?.effect?.type === 'refinement') {
    const result = schema._def.effect.refinement(value, {
      addIssue: () => {
        throw new TypeError('Invalid static config default');
      },
      path: [],
    });
    if (result instanceof Promise) {
      void result.catch(() => {});
      throw new TypeError('Static config defaults cannot use asynchronous validation');
    }
  }
  for (const check of schema._zod?.def.checks ?? []) {
    if (check._zod.def.check === 'overwrite')
      throw new TypeError('Static config defaults cannot use Zod overwrites');
    if (check._zod.def.when && !check._zod.def.when(payload)) continue;
    const result = check._zod.check(payload);
    if (result instanceof Promise) {
      void result.catch(() => {});
      throw new TypeError('Static config defaults cannot use asynchronous validation');
    }
    if (payload.issues.length > 0) throw new TypeError('Invalid static config default');
  }
  if (!schema._zod && Array.isArray(value)) {
    const def = schema._def;
    if (
      (def.minLength && value.length < def.minLength.value) ||
      (def.maxLength && value.length > def.maxLength.value) ||
      (def.exactLength && value.length !== def.exactLength.value)
    )
      throw new TypeError('Invalid static config default');
  }
}

function rejectConfigTransformations(schema: any): void {
  const def = schema._zod?.def ?? schema._def;
  for (const check of def.checks ?? []) {
    if (
      check._zod?.def.check === 'overwrite' ||
      ['trim', 'toLowerCase', 'toUpperCase'].includes(check.kind)
    ) {
      throw new TypeError('Static config cannot use Zod transformations or overwrites');
    }
  }
}

const zodWalker: SchemaWalker = (schema, recurse, context): SchemaCodec => {
  const validateContainer = context?.config
    ? (value: unknown) => validateConfigContainer(schema, value)
    : undefined;
  const withWrapperChecks = (codec: SchemaCodec): SchemaCodec => {
    if (!validateContainer || (!codec.validateConfigContainer && !codec.resolveRef)) return codec;
    return {
      ...codec,
      validateConfigContainer: (value) => {
        codec.validateConfigContainer?.(value);
        validateContainer(value);
      },
    };
  };
  const {
    kind,
    inner,
    element,
    shape,
    items,
    options,
    discriminator,
    keyType,
    valueType,
    enumCases,
    literalValues,
    getter,
  } = normalize(schema);

  if (
    context?.config &&
    (['default', 'prefault', 'catch', 'pipe'].includes(kind) ||
      (kind === 'effects' && (schema as any)._def?.effect?.type !== 'refinement'))
  ) {
    throw new TypeError(
      `Cannot extract Zod ${kind} as static config; use s.default(schema, JSON data)`,
    );
  }

  if (context?.config) rejectConfigTransformations(schema);

  if (kind === 'lazy') {
    // `z.lazy(() => S)` defers to its (stable) inner schema. Recursion is handled
    // by the cycle-aware `recurse`: a self-reference resolves to the same schema
    // object and closes to a `ref`.
    if (typeof getter !== 'function') throw new Error('Zod lazy schema has no getter thunk');
    return withWrapperChecks(recurse(getter()));
  }

  if (OPTIONAL.has(kind)) {
    let mode = kind as 'optional' | 'nullable' | 'nullish';
    let valueSchema = inner;
    let nested = normalize(valueSchema);
    const wrappers = context?.config ? [{ schema, kind }] : [];
    // Zod represents nullish values with adjacent optional/nullable wrappers,
    // not distinct nested option states.
    while (OPTIONAL.has(nested.kind)) {
      if (context?.config) {
        rejectConfigTransformations(valueSchema);
        wrappers.push({ schema: valueSchema, kind: nested.kind });
      }
      if (nested.kind !== kind) mode = 'nullish';
      valueSchema = nested.inner;
      nested = normalize(valueSchema);
    }
    const innerCodec = recurse(valueSchema);
    const root: SchemaType = t.option(innerCodec.graph.root);
    const noneValue = mode === 'nullable' ? null : undefined;
    const isNone = (value: unknown) =>
      value === noneValue ||
      ((value === null || value === undefined) && innerCodec.graph.root.body.tag !== 'option');
    const optionCodec: SchemaCodec = {
      graph: { defs: innerCodec.graph.defs, root },
      validateConfigContainer: context?.config
        ? (value) => {
            let last = 0;
            while (
              last + 1 < wrappers.length &&
              value !== (wrappers[last].kind === 'nullable' ? null : undefined)
            )
              last++;
            for (; last >= 0; last--) validateConfigContainer(wrappers[last].schema, value);
          }
        : undefined,
      optionKind: mode,
      optionInner: innerCodec,
      toValue: (value) =>
        isNone(value) ? v.option(undefined) : v.option(innerCodec.toValue(value)),
      fromValue: (sv) => {
        const opt = (sv as Extract<SchemaValue, { tag: 'option' }>).value;
        return opt === undefined ? noneValue : innerCodec.fromValue(opt);
      },
    };
    // An OPTIONAL object group (`z.object({...}).optional()`): still round-trips
    // as `option<record>` at the whole-group level, but ALSO expose the inner
    // object's per-field codecs so the config surface can descend it into
    // per-leaf declarations, and flag it optional so descended leaves are
    // declared as `option<leaf>` (safe unset reads) with required-child presence.
    if (mode !== 'nullable' && innerCodec.fields !== undefined) {
      return { ...optionCodec, fields: innerCodec.fields, optionalGroup: true };
    }
    return optionCodec;
  }

  if (TRANSPARENT.has(kind)) {
    return withWrapperChecks(recurse(inner));
  }

  switch (kind) {
    case 'void':
    case 'undefined':
      // Unit/void: maps to WIT `output-schema.unit`; `graph` is a placeholder.
      return {
        graph: { defs: new Map(), root: t.record([]) },
        toValue: () => v.record([]),
        fromValue: () => undefined,
        isUnit: true,
      };
    case 'string':
      return leaf(
        t.string(),
        (value) => v.string(value as string),
        (sv) => (sv as Extract<SchemaValue, { tag: 'string' }>).value,
      );
    case 'number':
    case 'int':
    case 'float':
      return leaf(
        t.f64(numberRestrictions(schema)),
        (value) => v.f64(value as number),
        (sv) => (sv as Extract<SchemaValue, { tag: 'f64' }>).value,
      );
    case 'boolean':
      return leaf(
        t.bool(),
        (value) => v.bool(value as boolean),
        (sv) => (sv as Extract<SchemaValue, { tag: 'bool' }>).value,
      );
    case 'bigint':
      return leaf(
        t.s64(),
        (value) => v.s64(value as bigint),
        (sv) => (sv as Extract<SchemaValue, { tag: 's64' }>).value,
      );
    case 'array': {
      const elemCodec = recurse(element);
      return {
        graph: { defs: elemCodec.graph.defs, root: t.list(elemCodec.graph.root) },
        validateConfigContainer: validateContainer,
        listItem: elemCodec,
        toValue: (value) => v.list((value as unknown[]).map((e) => elemCodec.toValue(e))),
        fromValue: (sv) =>
          (sv as Extract<SchemaValue, { tag: 'list' }>).elements.map((e) => elemCodec.fromValue(e)),
      };
    }
    case 'object': {
      if (!shape) throw new Error('Zod object schema has no shape');
      if (keepsUnknownKeys(schema)) noteObjectKeepingUnknownKeys();
      const keys = Object.keys(shape); // declaration order = authoritative field order
      const fieldCodecs = keys.map((k) => ({ name: k, codec: recurse(shape[k]) }));
      const fields: NamedFieldType[] = fieldCodecs.map((f) => field(f.name, f.codec.graph.root));
      const defs = mergeGraphDefs(fieldCodecs.map((f) => f.codec.graph));
      return {
        graph: { defs, root: t.record(fields) },
        validateConfigContainer: validateContainer,
        toValue: (value) =>
          v.record(fieldCodecs.map((f) => f.codec.toValue(readDeclaredField(value, f.name)))),
        fromValue: (sv) => {
          const recFields = (sv as Extract<SchemaValue, { tag: 'record' }>).fields;
          return Object.fromEntries(
            fieldCodecs.map((f, i) => [f.name, f.codec.fromValue(recFields[i])]),
          );
        },
        // Expose per-field codecs so the config surface can flatten nested config.
        fields: fieldCodecs,
      };
    }
    case 'tuple': {
      const itemCodecs = (items ?? []).map((it) => recurse(it));
      const defs = mergeGraphDefs(itemCodecs.map((c) => c.graph));
      return {
        graph: { defs, root: t.tuple(itemCodecs.map((c) => c.graph.root)) },
        validateConfigContainer: validateContainer,
        tupleItems: itemCodecs,
        toValue: (value) => v.tuple((value as unknown[]).map((e, i) => itemCodecs[i].toValue(e))),
        fromValue: (sv) =>
          (sv as Extract<SchemaValue, { tag: 'tuple' }>).elements.map((e, i) =>
            itemCodecs[i].fromValue(e),
          ),
      };
    }
    case 'enum': {
      const cases = enumCases ?? [];
      return leaf(
        t.enum(cases),
        (value) => v.enum(cases.indexOf(value as string)),
        (sv) => cases[(sv as Extract<SchemaValue, { tag: 'enum' }>).caseIndex],
      );
    }
    case 'literal': {
      // A single-value literal travels as its base primitive on the wire; the
      // Standard Schema validate already pinned the value, so encode/decode are
      // constant. Multi-value string literals behave like an enum.
      const lits = literalValues ?? [];
      if (lits.length > 1 && lits.every((l) => typeof l === 'string')) {
        const cases = lits as string[];
        return leaf(
          t.enum(cases),
          (value) => v.enum(cases.indexOf(value as string)),
          (sv) => cases[(sv as Extract<SchemaValue, { tag: 'enum' }>).caseIndex],
        );
      }
      const lit = lits[0];
      switch (typeof lit) {
        case 'string':
          return leaf(
            t.string(),
            () => v.string(lit as string),
            () => lit,
          );
        case 'number':
          return leaf(
            t.f64(),
            () => v.f64(lit as number),
            () => lit,
          );
        case 'boolean':
          return leaf(
            t.bool(),
            () => v.bool(lit as boolean),
            () => lit,
          );
        case 'bigint':
          return leaf(
            t.s64(),
            () => v.s64(lit as bigint),
            () => lit,
          );
        default:
          throw new Error(
            `Zod literal of type '${typeof lit}' is not supported by the TypeScript SDK schema walker.`,
          );
      }
    }
    case 'record': {
      // `z.record(k, v)` over a plain object → WIT `map`.
      const keyCodec = recurse(keyType);
      const valCodec = recurse(valueType);
      const defs = mergeGraphDefs([keyCodec.graph, valCodec.graph]);
      return {
        graph: { defs, root: t.map(keyCodec.graph.root, valCodec.graph.root) },
        mapKind: 'record',
        mapKey: keyCodec,
        mapValue: valCodec,
        validateConfigContainer: validateContainer,
        toValue: (value) =>
          v.map(
            Object.entries(value as Record<string, unknown>).map(([k, val]) => ({
              key: keyCodec.toValue(k),
              value: valCodec.toValue(val),
            })),
          ),
        fromValue: (sv) => {
          const out: Record<string, unknown> = {};
          (sv as Extract<SchemaValue, { tag: 'map' }>).entries.forEach((e) => {
            out[keyCodec.fromValue(e.key) as string] = valCodec.fromValue(e.value);
          });
          return out;
        },
      };
    }
    case 'map': {
      // `z.map(k, v)` over a JS `Map` → WIT `map` (arbitrary key types).
      const keyCodec = recurse(keyType);
      const valCodec = recurse(valueType);
      const defs = mergeGraphDefs([keyCodec.graph, valCodec.graph]);
      return {
        graph: { defs, root: t.map(keyCodec.graph.root, valCodec.graph.root) },
        mapKind: 'map',
        mapKey: keyCodec,
        mapValue: valCodec,
        validateConfigContainer: validateContainer,
        toValue: (value) =>
          v.map(
            Array.from((value as Map<unknown, unknown>).entries()).map(([k, val]) => ({
              key: keyCodec.toValue(k),
              value: valCodec.toValue(val),
            })),
          ),
        fromValue: (sv) =>
          new Map(
            (sv as Extract<SchemaValue, { tag: 'map' }>).entries.map((e) => [
              keyCodec.fromValue(e.key),
              valCodec.fromValue(e.value),
            ]),
          ),
      };
    }
    case 'discriminatedUnion':
    case 'union': {
      const opts = (options ?? []) as StandardSchemaV1[];
      if (opts.length === 0) throw new Error('z.union(...) has no members');
      const literals = opts.map((o) => normalize(o).literalValues);
      if (
        literals.every(
          (values) => values && values.length > 0 && values.every((v) => typeof v === 'string'),
        )
      ) {
        const cases = [...new Set(literals.flat() as string[])];
        return leaf(
          t.enum(cases),
          (value) => v.enum(cases.indexOf(value as string)),
          (sv) => cases[(sv as Extract<SchemaValue, { tag: 'enum' }>).caseIndex],
        );
      }
      const memberCodecs = opts.map((o) => recurse(o));
      return buildDiscriminatedVariantCodec(
        memberCodecs,
        opts.map((o) =>
          Object.fromEntries(
            Object.entries(normalize(o).shape ?? {}).map(([name, schema]) => {
              const values =
                (schema as StandardSchemaV1)?.['~standard']?.vendor === 'zod'
                  ? normalize(schema).literalValues
                  : undefined;
              return [name, values?.length === 1 ? values[0] : undefined];
            }),
          ),
        ),
        discriminator,
        validateContainer,
      );
    }
    default:
      throw new Error(
        `Zod schema of kind '${kind}' is not yet supported by the TypeScript SDK schema walker ` +
          `(supported: string, number, boolean, bigint, array, object, tuple, enum, literal, record, map, ` +
          `discriminatedUnion, and optional/nullable/default wrappers).`,
      );
  }
};

registerSchemaWalker('zod', zodWalker);
