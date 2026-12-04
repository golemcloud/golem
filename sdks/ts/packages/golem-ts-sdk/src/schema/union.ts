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

// Shared support for plain (non-discriminated) unions across the vendor
// walkers. A plain union compiles to a WIT `variant` with auto-named cases
// `case0`/`case1`/… (structurally compatible with the discriminated-union
// variants, which use the same `case${i}` naming and index-based decode).
//
// Decode is unambiguous (the value carries its `caseIndex`). Encode disambiguates
// STRUCTURALLY: try each member in declaration order and emit the first that
// accepts the JS value. Two acceptance strategies are provided; each walker uses
// whichever fits its member representation:
//   - `matchesStandard` — for vendors whose union members are directly available
//     as Standard Schema values (Zod / Valibot `.options`): runs the member's
//     own `~standard.validate` synchronously. A member that contains an SDK
//     marker uses `matchesSchemaType` and an encode-decode trial instead (see
//     `standardMemberPicker`).
//   - `matchesSchemaType` — a vendor-agnostic structural predicate over the
//     compiled schema-model type, for vendors whose members are internal nodes
//     (ArkType branch nodes / Effect AST members) rather than Standard Schemas.

import { SchemaCodec } from './codec';
import { Uuid } from '../uuid';
import {
  mergeGraphDefs,
  SchemaType,
  SchemaTypeDef,
  SchemaValue,
  t,
  TypeId,
  v,
  variantCase,
  VariantCaseType,
} from '../internal/schema-model';
import { StandardSchemaV1 } from './standardSchema';
import { containsMarker } from './markers';
import { valueDifference } from '../internal/valueDifference';

/**
 * Structural acceptance via a member's Standard Schema: runs
 * `schema['~standard'].validate(value)` and returns `true` when it completes
 * SYNCHRONOUSLY with no issues. A `Promise` result (async validation) is treated
 * as a non-match so encode disambiguation stays synchronous — matching the
 * "try each member synchronously" behaviour of effect's `Schema.Union`.
 */
export function matchesStandard(schema: StandardSchemaV1, value: unknown): boolean {
  const result = schema['~standard'].validate(value);
  if (result instanceof Promise) {
    result.catch(() => undefined);
    return false;
  }
  return (result as { issues?: unknown }).issues === undefined;
}

/**
 * Encode branch choice for the members of a Zod or Valibot plain union: the
 * index of the first member that accepts `value`. A vendor validator cannot run
 * a nested SDK marker, so a member that contains one must match structurally
 * with {@link matchesSchemaType}, and must encode and decode `value` without a
 * difference, so that a literal tag selects its own member. A member that holds
 * a capability skips that trial, because its encode adopts owned handles; two
 * such object members whose required keys would make the first one accept
 * every value of the second are refused. Every other member runs its own
 * validator.
 */
export function standardMemberPicker(
  members: readonly StandardSchemaV1[],
  memberCodecs: readonly SchemaCodec[],
): (value: unknown) => number {
  const marked = members.map((member) => containsMarker(member));
  const capability = memberCodecs.map((codec) =>
    holdsCapability(codec.graph.defs, codec.graph.root),
  );
  refuseShadowedCapabilityMembers(memberCodecs, marked, capability);
  return (value) =>
    members.findIndex((member, index) => {
      if (!marked[index]) return matchesStandard(member, value);
      const codec = memberCodecs[index];
      if (!matchesSchemaType(codec.graph.defs, codec.graph.root, value)) return false;
      return capability[index] || roundTrips(codec, value);
    });
}

function roundTrips(codec: SchemaCodec, value: unknown): boolean {
  try {
    return valueDifference(value, codec.fromValue(codec.toValue(value)), []) === undefined;
  } catch {
    return false;
  }
}

const CAPABILITY_TAGS = new Set(['secret', 'quota-token', 'permission-card', 'future', 'stream']);

/** Whether a value of `type` can hold an owned capability handle. */
function holdsCapability(
  defs: ReadonlyMap<TypeId, SchemaTypeDef>,
  type: SchemaType,
  seen = new Set<TypeId>(),
): boolean {
  const body = type.body;
  if (CAPABILITY_TAGS.has(body.tag)) return true;
  const visit = (child: SchemaType | undefined) =>
    child !== undefined && holdsCapability(defs, child, seen);
  switch (body.tag) {
    case 'ref': {
      if (seen.has(body.id)) return false;
      seen.add(body.id);
      const def = defs.get(body.id);
      return def !== undefined && visit(def.body);
    }
    case 'record':
      return body.fields.some((field) => visit(field.body));
    case 'variant':
      return body.cases.some((entry) => visit(entry.payload));
    case 'union':
      return body.branches.some((branch) => visit(branch.body));
    case 'tuple':
      return body.elements.some(visit);
    case 'list':
    case 'fixed-list':
    case 'option':
      return visit(body.element);
    case 'map':
      return visit(body.key) || visit(body.value);
    case 'result':
      return visit(body.ok) || visit(body.err);
    default:
      return false;
  }
}

/** The required (non-`option`) field names of a member whose root is a record. */
function requiredRecordFields(codec: SchemaCodec): Set<string> | undefined {
  let type = codec.graph.root;
  const seen = new Set<TypeId>();
  while (type.body.tag === 'ref' && !seen.has(type.body.id)) {
    seen.add(type.body.id);
    const def = codec.graph.defs.get(type.body.id);
    if (def === undefined) return undefined;
    type = def.body;
  }
  if (type.body.tag !== 'record') return undefined;
  return new Set(type.body.fields.filter((f) => f.body.body.tag !== 'option').map((f) => f.name));
}

function refuseShadowedCapabilityMembers(
  memberCodecs: readonly SchemaCodec[],
  marked: readonly boolean[],
  capability: readonly boolean[],
): void {
  const required = memberCodecs.map(requiredRecordFields);
  for (let first = 0; first < memberCodecs.length; first++) {
    const shadowing = required[first];
    if (!marked[first] || !capability[first] || shadowing === undefined) continue;
    for (let later = first + 1; later < memberCodecs.length; later++) {
      const shadowed = required[later];
      if (!capability[later] || shadowed === undefined) continue;
      if ([...shadowing].every((name) => shadowed.has(name))) {
        throw new Error(
          `Plain union member ${first} holds a capability and accepts every value of member ` +
            `${later}, so the SDK cannot choose between them. Give the members different ` +
            'required keys, or use a discriminated union.',
        );
      }
    }
  }
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return (
    value !== null &&
    typeof value === 'object' &&
    !Array.isArray(value) &&
    !(value instanceof Map) &&
    !(value instanceof Uint8Array)
  );
}

function isDatetimeLike(value: unknown): boolean {
  return (
    value !== null &&
    typeof value === 'object' &&
    typeof (value as { seconds?: unknown }).seconds === 'bigint'
  );
}

/**
 * Vendor-agnostic structural acceptance over a compiled schema-model type: does
 * the JS runtime shape of `value` match the WIT type kind of `type`? Used for
 * union members that are not available as Standard Schema values. `defs` resolves
 * `ref` nodes; each member's self-contained `graph.defs` is sufficient.
 */
export function matchesSchemaType(
  defs: ReadonlyMap<TypeId, SchemaTypeDef>,
  type: SchemaType,
  value: unknown,
): boolean {
  const body = type.body;
  switch (body.tag) {
    case 'ref': {
      const def = defs.get(body.id);
      return def ? matchesSchemaType(defs, def.body, value) : true;
    }
    case 'bool':
      return typeof value === 'boolean';
    case 's8':
    case 's16':
    case 's32':
    case 'u8':
    case 'u16':
    case 'u32':
    case 'f32':
    case 'f64':
      return typeof value === 'number';
    case 's64':
    case 'u64':
    case 'duration':
      return typeof value === 'bigint' || (typeof value === 'number' && Number.isInteger(value));
    case 'char':
    case 'string':
    case 'url':
      return typeof value === 'string';
    case 'uuid':
      return value instanceof Uuid;
    case 'enum':
      return typeof value === 'string';
    case 'binary':
      return value instanceof Uint8Array || Array.isArray(value);
    case 'list':
    case 'fixed-list':
      return Array.isArray(value);
    case 'tuple':
      return Array.isArray(value) && value.length === body.elements.length;
    case 'map':
      return value instanceof Map || isPlainObject(value);
    case 'option':
      return value === undefined || value === null || matchesSchemaType(defs, body.element, value);
    case 'datetime':
      return isDatetimeLike(value);
    case 'record':
      // A record accepts an object where every REQUIRED field (a non-`option`
      // field) is present — enough to disambiguate a union of objects with
      // distinct required keys.
      return (
        isPlainObject(value) &&
        body.fields.every(
          (f) =>
            f.body.body.tag === 'option' || Object.prototype.hasOwnProperty.call(value, f.name),
        )
      );
    case 'secret':
    case 'quota-token':
    case 'permission-card':
    case 'variant':
      return value !== null && typeof value === 'object';
    default:
      // Unknown / exotic kinds: accept, deferring to declaration order.
      return true;
  }
}

function runtimeType(value: unknown): string {
  if (value === null) return 'null';
  if (Array.isArray(value)) return 'array';
  return typeof value;
}

/**
 * Build a WIT `variant` codec for a plain (non-discriminated) union: cases are
 * auto-named `case0..caseN-1`, decode is by `caseIndex`, and encode picks the
 * first member for which `pick(value)` returns its index. `pick` returns `-1`
 * when no member accepts the value, which surfaces a clear encode error.
 */
export function buildUnionVariantCodec(
  memberCodecs: readonly SchemaCodec[],
  pick: (value: unknown) => number,
  label: string,
): SchemaCodec {
  const defs = mergeGraphDefs(memberCodecs.map((c) => c.graph));
  const cases: VariantCaseType[] = memberCodecs.map((c, i) =>
    variantCase(`case${i}`, c.graph.root),
  );
  return {
    graph: { defs, root: t.variant(cases) },
    toValue: (value) => {
      const i = pick(value);
      if (i < 0 || i >= memberCodecs.length) {
        throw new Error(
          `No ${label} member accepts a value of runtime type '${runtimeType(value)}'. ` +
            `A plain union encodes by trying each member in declaration order; none matched.`,
        );
      }
      return v.variant(i, memberCodecs[i].toValue(value));
    },
    fromValue: (sv) => {
      const vv = sv as Extract<SchemaValue, { tag: 'variant' }>;
      return memberCodecs[vv.caseIndex].fromValue(vv.payload!);
    },
  };
}
