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

import { readDeclaredField, SchemaCodec } from './codec';
import { field, mergeGraphDefs, SchemaValue, t, v, variantCase } from '../internal/schema-model';

/** A literal discriminator names the case; all other properties remain a record payload. */
export function buildDiscriminatedVariantCodec(
  members: readonly SchemaCodec[],
  literals: readonly Readonly<Record<string, unknown>>[],
  discriminator?: string,
  validateContainer?: (value: unknown) => void,
): SchemaCodec {
  const candidates = (discriminator ? [discriminator] : Object.keys(literals[0] ?? {})).filter(
    (key) =>
      literals.every((entry) => typeof entry[key] === 'string') &&
      new Set(literals.map((entry) => entry[key])).size === members.length,
  );
  if (members.length === 0 || candidates.length !== 1) {
    throw new TypeError(
      'A sum requires distinct string literal names; use s.variant or s.union explicitly',
    );
  }
  const key = candidates[0];
  const names = literals.map((entry) => entry[key] as string);
  const payloads = members.map((member) => {
    if (!member.fields) throw new TypeError('A tagged sum member must be an object');
    const fields = member.fields.filter((entry) => entry.name !== key);
    return fields.length === 0 ? undefined : fields;
  });
  const isEnum = payloads.every((payload) => payload === undefined);
  return {
    graph: {
      defs: mergeGraphDefs(members.map((member) => member.graph)),
      root: isEnum
        ? t.enum([...names])
        : t.variant(
            names.map((name, index) =>
              variantCase(
                name,
                payloads[index] &&
                  t.record(
                    payloads[index]!.map((entry) => field(entry.name, entry.codec.graph.root)),
                  ),
              ),
            ),
          ),
    },
    variantCases: isEnum
      ? undefined
      : payloads.map(
          (fields, index): SchemaCodec | undefined =>
            fields && {
              graph: {
                defs: members[index].graph.defs,
                root: t.record(fields.map((entry) => field(entry.name, entry.codec.graph.root))),
              },
              fields,
              toValue: (input) =>
                v.record(
                  fields.map((entry) => entry.codec.toValue(readDeclaredField(input, entry.name))),
                ),
              fromValue: (value) =>
                Object.fromEntries(
                  fields.map((entry, position) => [
                    entry.name,
                    entry.codec.fromValue(
                      (value as Extract<SchemaValue, { tag: 'record' }>).fields[position],
                    ),
                  ]),
                ),
            },
        ),
    validateConfigContainer: (value) => {
      const index = names.indexOf(readDeclaredField(value, key) as string);
      const source = members[index]?.fields?.find((field) => field.name === key)?.codec
        .sourceSchema;
      if (source) {
        const result = source['~standard'].validate(readDeclaredField(value, key));
        if (result instanceof Promise || result?.issues)
          throw new TypeError('Invalid static config default');
      }
      members[index]?.validateConfigContainer?.(value);
      validateContainer?.(value);
    },
    toValue: (input) => {
      if (input === null || typeof input !== 'object')
        throw new TypeError('Expected a tagged object');
      const value = input as Record<string, unknown>;
      const index = names.indexOf(readDeclaredField(value, key) as string);
      if (index < 0) throw new TypeError(`Unknown ${key} case`);
      return isEnum
        ? v.enum(index)
        : v.variant(
            index,
            payloads[index] &&
              v.record(
                payloads[index]!.map((entry) =>
                  entry.codec.toValue(readDeclaredField(value, entry.name)),
                ),
              ),
          );
    },
    fromValue: (value) => {
      if (value.tag !== (isEnum ? 'enum' : 'variant'))
        throw new TypeError('Expected the declared sum kind');
      const index = (value as Extract<SchemaValue, { tag: 'variant' | 'enum' }>).caseIndex;
      if (!Number.isInteger(index) || index < 0 || index >= names.length)
        throw new TypeError('Unknown sum case');
      const payload = value.tag === 'variant' ? value.payload : undefined;
      const fields = payloads[index];
      if (fields && payload?.tag !== 'record') throw new TypeError('Expected a record payload');
      if (fields && payload?.tag === 'record' && fields.length !== payload.fields.length)
        throw new TypeError('Expected the declared record fields');
      if (!fields && payload !== undefined) throw new TypeError('Unexpected payload');
      return {
        [key]: names[index],
        ...Object.fromEntries(
          (fields ?? []).map((entry, position) => [
            entry.name,
            entry.codec.fromValue(
              (payload as Extract<SchemaValue, { tag: 'record' }>).fields[position],
            ),
          ]),
        ),
      };
    },
  };
}
