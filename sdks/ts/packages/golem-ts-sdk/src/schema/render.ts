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

import {
  cloneSchemaValue,
  floatFromBits,
  type NumericRestrictions,
  type SchemaGraph,
  type SchemaType,
  type SchemaTypeBody,
  type SchemaValue,
} from '../internal/schema-model';
import { Uuid } from '../uuid';
import { Datetime } from '../datetime';
import { SchemaRenderError, type JsonValue } from './ref';
import { parseJsonValue, stringifyJsonValue } from '../internal/schema-model/json';

type Path = readonly (string | number)[];

/** Values substituted for fields omitted from a record's canonical JSON object. */
export type RecordFieldDefaults = ReadonlyMap<string, SchemaValue>;

function fail(path: Path, message: string): never {
  throw new SchemaRenderError(message, path);
}

function resolve(graph: SchemaGraph, type: SchemaType, seen = new Set<string>()): SchemaType {
  if (type.body.tag !== 'ref') return type;
  if (seen.has(type.body.id))
    throw new SchemaRenderError(`reference cycle through '${type.body.id}'`);
  const definition = graph.defs.get(type.body.id);
  if (!definition) throw new SchemaRenderError(`dangling reference '${type.body.id}'`);
  seen.add(type.body.id);
  return resolve(graph, definition.body, seen);
}

/**
 * The element type `option<T>` of a type `option<option<T>>`, else `undefined`.
 * With `nestedOptionKeys`, a record field of such a type writes its outer `None`
 * as a missing key, so that `null` holds only the inner `None`.
 */
export function nestedOptionElement(graph: SchemaGraph, type: SchemaType): SchemaType | undefined {
  const outer = resolve(graph, type).body;
  if (outer.tag !== 'option') return undefined;
  return resolve(graph, outer.element).body.tag === 'option' ? outer.element : undefined;
}

export function fromCanonicalJson(
  graph: SchemaGraph,
  type: SchemaType,
  json: JsonValue,
  path: Path = [],
  fieldDefaults?: RecordFieldDefaults,
  nestedOptionKeys = false,
): SchemaValue {
  const body = resolve(graph, type).body;
  switch (body.tag) {
    case 'bool':
      return { tag: 'bool', value: expectBoolean(json, path) };
    case 's8':
      return { tag: 's8', value: expectInteger(json, path, -128, 127) };
    case 's16':
      return { tag: 's16', value: expectInteger(json, path, -32768, 32767) };
    case 's32':
      return { tag: 's32', value: expectInteger(json, path, -(2 ** 31), 2 ** 31 - 1) };
    case 'u8':
      return { tag: 'u8', value: expectInteger(json, path, 0, 255) };
    case 'u16':
      return { tag: 'u16', value: expectInteger(json, path, 0, 65535) };
    case 'u32':
      return { tag: 'u32', value: expectInteger(json, path, 0, 2 ** 32 - 1) };
    case 's64':
      return { tag: 's64', value: expectCanonicalInteger(json, path, I64_MIN, I64_MAX, 's64') };
    case 'u64':
      return { tag: 'u64', value: expectCanonicalInteger(json, path, 0n, U64_MAX, 'u64') };
    case 'f32': {
      const value = Math.fround(expectNumber(json, path));
      if (!Number.isFinite(value)) fail(path, 'number is outside the f32 range');
      return { tag: 'f32', value };
    }
    case 'f64':
      return { tag: 'f64', value: expectNumber(json, path) };
    case 'char': {
      const value = expectString(json, path);
      if ([...value].length !== 1) fail(path, 'expected one Unicode scalar');
      return { tag: 'char', value };
    }
    case 'string':
      return { tag: 'string', value: expectString(json, path) };
    case 'json':
      try {
        return { tag: 'json', value: stringifyJsonValue(json) };
      } catch (error) {
        fail(path, String(error));
      }
    case 'uuid': {
      const input = expectString(json, path);
      try {
        return { tag: 'uuid', value: Uuid.parse(input) };
      } catch {
        fail(path, 'expected a UUID');
      }
    }
    case 'text':
      return decodeText(json, path);
    case 'binary':
      return decodeBinary(json, path);
    case 'path':
      return { tag: 'path', value: expectNonEmptyString(json, path) };
    case 'url':
      return { tag: 'url', value: expectNonEmptyString(json, path) };
    case 'datetime':
      return { tag: 'datetime', value: Datetime.parse(expectString(json, path)) };
    case 'duration':
      return { tag: 'duration', nanoseconds: decodeDuration(json, path) };
    case 'quantity':
      return decodeQuantity(json, path);
    case 'record': {
      const object = expectObject(json, path);
      const expected = new Set(body.fields.map((field) => field.name));
      for (const key of Object.keys(object))
        if (!expected.has(key)) fail([...path, key], 'unknown field');
      return {
        tag: 'record',
        fields: body.fields.map((field) => {
          if (!Object.prototype.hasOwnProperty.call(object, field.name)) {
            const fallback = fieldDefaults?.get(field.name);
            if (fallback !== undefined) return cloneSchemaValue(fallback);
            if (resolve(graph, field.body).body.tag === 'option') return { tag: 'option' };
            fail([...path, field.name], `missing field '${field.name}'`);
          }
          const nested = nestedOptionKeys ? nestedOptionElement(graph, field.body) : undefined;
          if (nested !== undefined)
            return {
              tag: 'option',
              value: fromCanonicalJson(
                graph,
                nested,
                object[field.name],
                [...path, field.name],
                undefined,
                nestedOptionKeys,
              ),
            };
          return fromCanonicalJson(
            graph,
            field.body,
            object[field.name],
            [...path, field.name],
            undefined,
            nestedOptionKeys,
          );
        }),
      };
    }
    case 'variant': {
      if (typeof json === 'string') {
        const caseIndex = body.cases.findIndex((entry) => entry.name === json && !entry.payload);
        if (caseIndex < 0) fail(path, `unknown payload-free variant case '${json}'`);
        return { tag: 'variant', caseIndex };
      }
      const object = expectObject(json, path);
      const entries = Object.entries(object);
      if (entries.length !== 1) fail(path, 'expected a single-key variant object');
      const [name, payload] = entries[0];
      const caseIndex = body.cases.findIndex((entry) => entry.name === name);
      const variantCase = body.cases[caseIndex];
      if (!variantCase?.payload) fail(path, `unknown payload variant case '${name}'`);
      return {
        tag: 'variant',
        caseIndex,
        payload: fromCanonicalJson(
          graph,
          variantCase.payload,
          payload,
          [...path, name],
          undefined,
          nestedOptionKeys,
        ),
      };
    }
    case 'enum': {
      const name = expectString(json, path);
      const caseIndex = body.cases.indexOf(name);
      if (caseIndex < 0) fail(path, `unknown enum case '${name}'`);
      return { tag: 'enum', caseIndex };
    }
    case 'flags': {
      const selected = expectArray(json, path).map((entry, index) =>
        expectString(entry, [...path, index]),
      );
      const seen = new Set<string>();
      selected.forEach((name, index) => {
        if (!body.names.includes(name)) fail([...path, index], `unknown flag '${name}'`);
        if (seen.has(name)) fail([...path, index], `duplicate flag '${name}'`);
        seen.add(name);
      });
      return { tag: 'flags', flags: body.names.map((name) => selected.includes(name)) };
    }
    case 'tuple': {
      const values = expectArray(json, path);
      if (values.length !== body.elements.length)
        fail(path, `expected ${body.elements.length} tuple elements`);
      return {
        tag: 'tuple',
        elements: body.elements.map((entry, index) =>
          fromCanonicalJson(
            graph,
            entry,
            values[index],
            [...path, index],
            undefined,
            nestedOptionKeys,
          ),
        ),
      };
    }
    case 'list':
    case 'fixed-list': {
      const values = expectArray(json, path);
      if (body.tag === 'fixed-list' && values.length !== body.length)
        fail(path, `expected ${body.length} elements`);
      const elements = values.map((entry, index) =>
        fromCanonicalJson(
          graph,
          body.element,
          entry,
          [...path, index],
          undefined,
          nestedOptionKeys,
        ),
      );
      return body.tag === 'list' ? { tag: 'list', elements } : { tag: 'fixed-list', elements };
    }
    case 'map': {
      const entries = expectArray(json, path).map((entry, index) => {
        const pair = expectArray(entry, [...path, index]);
        if (pair.length !== 2) fail([...path, index], 'expected a two-element map entry');
        return {
          key: fromCanonicalJson(
            graph,
            body.key,
            pair[0],
            [...path, index, 0],
            undefined,
            nestedOptionKeys,
          ),
          value: fromCanonicalJson(
            graph,
            body.value,
            pair[1],
            [...path, index, 1],
            undefined,
            nestedOptionKeys,
          ),
        };
      });
      return { tag: 'map', entries };
    }
    case 'option':
      return json === null
        ? { tag: 'option' }
        : {
            tag: 'option',
            value: fromCanonicalJson(graph, body.element, json, path, undefined, nestedOptionKeys),
          };
    case 'result': {
      const object = expectObject(json, path);
      const keys = Object.keys(object);
      if (keys.length !== 1 || (keys[0] !== 'ok' && keys[0] !== 'err'))
        fail(path, "expected {'ok': ...} or {'err': ...}");
      const tag = keys[0] as 'ok' | 'err';
      const expected = tag === 'ok' ? body.ok : body.err;
      const payload = object[tag];
      if (!expected) {
        if (payload !== null) fail([...path, tag], 'expected null unit payload');
        return { tag: 'result', result: { tag } };
      }
      return {
        tag: 'result',
        result: {
          tag,
          value: fromCanonicalJson(
            graph,
            expected,
            payload,
            [...path, tag],
            undefined,
            nestedOptionKeys,
          ),
        },
      };
    }
    case 'union': {
      const matches = body.branches.filter((branch) =>
        discriminatorMatches(branch.discriminator, json),
      );
      if (matches.length !== 1)
        fail(path, `expected exactly one matching union branch, found ${matches.length}`);
      return {
        tag: 'union',
        unionTag: matches[0].tag,
        body: fromCanonicalJson(graph, matches[0].body, json, path, undefined, nestedOptionKeys),
      };
    }
    case 'secret':
    case 'quota-token':
    case 'permission-card':
      fail(path, `${body.tag} values cannot be constructed from JSON`);
    case 'future':
    case 'stream':
      fail(path, `${body.tag} values have no JSON representation`);
    case 'ref':
      throw new Error('unreachable');
  }
}

export function toCanonicalJson(
  graph: SchemaGraph,
  type: SchemaType,
  value: SchemaValue,
  path: Path = [],
  nestedOptionKeys = false,
): JsonValue {
  const body = resolve(graph, type).body;
  if (body.tag === 'secret' || body.tag === 'quota-token' || body.tag === 'permission-card')
    fail(path, `${body.tag} values cannot be exposed as JSON`);
  if (body.tag === 'future' || body.tag === 'stream')
    fail(path, `${body.tag} values have no JSON representation`);
  if (body.tag !== value.tag && !(body.tag === 'ref'))
    fail(path, `expected ${body.tag} schema value, found ${value.tag}`);
  switch (value.tag) {
    case 'bool':
      return value.value;
    case 's8':
    case 's16':
    case 's32':
    case 'u8':
    case 'u16':
    case 'u32':
    case 'f32':
    case 'f64':
      if (!Number.isFinite(value.value)) fail(path, 'expected a finite JSON number');
      return value.value;
    case 's64':
      return checkedIntegerString(value.value, path, I64_MIN, I64_MAX, 's64');
    case 'u64':
      return checkedIntegerString(value.value, path, 0n, U64_MAX, 'u64');
    case 'char':
    case 'string':
    case 'path':
    case 'url':
      return value.value;
    case 'uuid':
      return value.value.toString();
    case 'json':
      try {
        return parseJsonValue(value.value);
      } catch (error) {
        fail(path, `invalid JSON: ${String(error)}`);
      }
    case 'text':
      return {
        text: value.text,
        ...(value.language === undefined ? {} : { language: value.language }),
      };
    case 'binary': {
      if (value.mimeType !== undefined && !MIME_TYPE_PATTERN.test(value.mimeType))
        fail([...path, 'mimeType'], 'invalid MIME type');
      return {
        bytes: bytesToBase64(value.bytes),
        ...(value.mimeType === undefined ? {} : { mimeType: value.mimeType }),
      };
    }
    case 'datetime':
      return Datetime.toISOString(value.value);
    case 'duration':
      return {
        nanoseconds: checkedIntegerString(
          value.nanoseconds,
          [...path, 'nanoseconds'],
          I64_MIN,
          I64_MAX,
          'duration nanoseconds',
        ),
      };
    case 'quantity':
      return {
        mantissa: checkedIntegerString(
          value.value.mantissa,
          [...path, 'mantissa'],
          I64_MIN,
          I64_MAX,
          'quantity mantissa',
        ),
        scale: value.value.scale,
        unit: value.value.unit,
      };
    case 'record': {
      const fields = (body as Extract<SchemaTypeBody, { tag: 'record' }>).fields;
      if (value.fields.length !== fields.length)
        fail(path, `expected ${fields.length} record fields, found ${value.fields.length}`);
      return Object.fromEntries(
        fields.flatMap((field, index) => {
          const fieldValue = value.fields[index];
          const fieldPath = [...path, field.name];
          const nested = nestedOptionKeys ? nestedOptionElement(graph, field.body) : undefined;
          if (nested !== undefined && fieldValue.tag === 'option') {
            if (fieldValue.value === undefined) return [];
            return [
              [
                field.name,
                toCanonicalJson(graph, nested, fieldValue.value, fieldPath, nestedOptionKeys),
              ],
            ];
          }
          return [
            [
              field.name,
              toCanonicalJson(graph, field.body, fieldValue, fieldPath, nestedOptionKeys),
            ],
          ];
        }),
      );
    }
    case 'variant': {
      const entry = (body as Extract<SchemaTypeBody, { tag: 'variant' }>).cases[value.caseIndex];
      if (!entry) fail(path, `variant case index ${value.caseIndex} is out of range`);
      return value.payload === undefined
        ? entry.name
        : {
            [entry.name]: toCanonicalJson(
              graph,
              entry.payload!,
              value.payload,
              [...path, entry.name],
              nestedOptionKeys,
            ),
          };
    }
    case 'enum':
      return (
        (body as Extract<SchemaTypeBody, { tag: 'enum' }>).cases[value.caseIndex] ??
        fail(path, 'enum case index is out of range')
      );
    case 'flags': {
      const names = (body as Extract<SchemaTypeBody, { tag: 'flags' }>).names;
      if (value.flags.length !== names.length)
        fail(path, `expected ${names.length} flag values, found ${value.flags.length}`);
      return names.filter((_, index) => value.flags[index]);
    }
    case 'tuple': {
      const elements = (body as Extract<SchemaTypeBody, { tag: 'tuple' }>).elements;
      if (value.elements.length !== elements.length)
        fail(path, `expected ${elements.length} tuple elements, found ${value.elements.length}`);
      return value.elements.map((entry, index) =>
        toCanonicalJson(graph, elements[index], entry, [...path, index], nestedOptionKeys),
      );
    }
    case 'list':
    case 'fixed-list':
      if (body.tag === 'fixed-list' && value.elements.length !== body.length)
        fail(path, `expected ${body.length} elements, found ${value.elements.length}`);
      return value.elements.map((entry, index) =>
        toCanonicalJson(
          graph,
          (body as Extract<SchemaTypeBody, { tag: 'list' | 'fixed-list' }>).element,
          entry,
          [...path, index],
          nestedOptionKeys,
        ),
      );
    case 'map':
      return value.entries.map((entry, index) => [
        toCanonicalJson(
          graph,
          (body as Extract<SchemaTypeBody, { tag: 'map' }>).key,
          entry.key,
          [...path, index, 0],
          nestedOptionKeys,
        ),
        toCanonicalJson(
          graph,
          (body as Extract<SchemaTypeBody, { tag: 'map' }>).value,
          entry.value,
          [...path, index, 1],
          nestedOptionKeys,
        ),
      ]);
    case 'option':
      return value.value === undefined
        ? null
        : toCanonicalJson(
            graph,
            (body as Extract<SchemaTypeBody, { tag: 'option' }>).element,
            value.value,
            path,
            nestedOptionKeys,
          );
    case 'result': {
      const expected =
        value.result.tag === 'ok'
          ? (body as Extract<SchemaTypeBody, { tag: 'result' }>).ok
          : (body as Extract<SchemaTypeBody, { tag: 'result' }>).err;
      return {
        [value.result.tag]:
          value.result.value === undefined
            ? null
            : toCanonicalJson(
                graph,
                expected!,
                value.result.value,
                [...path, value.result.tag],
                nestedOptionKeys,
              ),
      };
    }
    case 'union':
      return toCanonicalJson(
        graph,
        (body as Extract<SchemaTypeBody, { tag: 'union' }>).branches.find(
          (entry) => entry.tag === value.unionTag,
        )?.body ?? fail(path, `unknown union tag '${value.unionTag}'`),
        value.body,
        path,
        nestedOptionKeys,
      );
    case 'secret':
    case 'quota-token':
    case 'permission-card':
      fail(path, `${value.tag} values cannot be exposed as JSON`);
    case 'stream':
      fail(path, 'stream values have no JSON representation');
  }
}

export function toCanonicalJsonSchema(
  graph: SchemaGraph,
  type: SchemaType,
  includeDraftMarker: boolean,
  fieldDefaults?: RecordFieldDefaults,
): JsonValue {
  const root =
    fieldDefaults === undefined
      ? renderSchema(graph, type)
      : withFieldDefaults(graph, type, renderSchema(graph, type), fieldDefaults);
  const defs = Object.fromEntries(
    [...graph.defs].map(([id, definition]) => {
      const rendered = renderSchema(graph, definition.body);
      return [
        id,
        definition.name === undefined || rendered.title !== undefined
          ? rendered
          : { ...rendered, title: definition.name },
      ];
    }),
  );
  return {
    ...(includeDraftMarker ? { $schema: 'https://json-schema.org/draft/2020-12/schema' } : {}),
    ...root,
    ...(Object.keys(defs).length ? { $defs: defs } : {}),
  };
}

function withFieldDefaults(
  graph: SchemaGraph,
  type: SchemaType,
  rendered: Record<string, JsonValue>,
  fieldDefaults: RecordFieldDefaults,
): Record<string, JsonValue> {
  const body = resolve(graph, type).body;
  if (body.tag !== 'record' || type.body.tag === 'ref') return rendered;
  const properties = { ...(rendered.properties as Record<string, JsonValue>) };
  for (const field of body.fields) {
    const fallback = fieldDefaults.get(field.name);
    if (fallback === undefined) continue;
    let json: JsonValue;
    try {
      json = toCanonicalJson(graph, field.body, fallback);
    } catch {
      continue;
    }
    properties[field.name] = {
      ...(properties[field.name] as Record<string, JsonValue>),
      default: json,
    };
  }
  return {
    ...rendered,
    properties,
    required: (rendered.required as string[]).filter((name) => !fieldDefaults.has(name)),
  };
}

function renderSchema(graph: SchemaGraph, type: SchemaType): Record<string, JsonValue> {
  const body = type.body;
  if (body.tag === 'ref')
    return { $ref: `#/$defs/${body.id.replaceAll('~', '~0').replaceAll('/', '~1')}` };
  let rendered: Record<string, JsonValue>;
  switch (body.tag) {
    case 'bool':
      rendered = { type: 'boolean' };
      break;
    case 's8':
      rendered = integerSchema(-128, 127);
      break;
    case 's16':
      rendered = integerSchema(-32768, 32767);
      break;
    case 's32':
      rendered = integerSchema(-(2 ** 31), 2 ** 31 - 1);
      break;
    case 's64':
      rendered = integerStringSchema(
        restrictedIntegerBound(body.restrictions?.min, I64_MIN, 'min'),
        restrictedIntegerBound(body.restrictions?.max, I64_MAX, 'max'),
        true,
        'int64',
      );
      break;
    case 'u8':
      rendered = integerSchema(0, 255);
      break;
    case 'u16':
      rendered = integerSchema(0, 65535);
      break;
    case 'u32':
      rendered = integerSchema(0, 2 ** 32 - 1);
      break;
    case 'u64':
      rendered = integerStringSchema(
        restrictedIntegerBound(body.restrictions?.min, 0n, 'min'),
        restrictedIntegerBound(body.restrictions?.max, U64_MAX, 'max'),
        false,
        'uint64',
      );
      break;
    case 'f32':
    case 'f64':
      rendered = { type: 'number' };
      break;
    case 'char':
      rendered = { type: 'string', minLength: 1, maxLength: 1 };
      break;
    case 'string':
      rendered = { type: 'string' };
      break;
    case 'uuid':
      rendered = { type: 'string', format: 'uuid' };
      break;
    case 'json':
      rendered = {};
      break;
    case 'text': {
      const text: Record<string, JsonValue> = { type: 'string' };
      if (body.restrictions.minLength !== undefined) text.minLength = body.restrictions.minLength;
      if (body.restrictions.maxLength !== undefined) text.maxLength = body.restrictions.maxLength;
      if (body.restrictions.regex !== undefined) text.pattern = body.restrictions.regex;
      rendered = {
        type: 'object',
        properties: {
          text,
          language: {
            type: 'string',
            ...(body.restrictions.languages === undefined
              ? {}
              : { enum: body.restrictions.languages }),
          },
        },
        required: ['text'],
        additionalProperties: false,
      };
      break;
    }
    case 'binary':
      rendered = {
        type: 'object',
        required: ['bytes'],
        properties: {
          bytes: {
            type: 'string',
            contentEncoding: 'base64url',
            pattern: BASE64URL_PATTERN,
            ...(body.restrictions.minBytes === undefined
              ? {}
              : { minLength: base64UrlLength(body.restrictions.minBytes) }),
            ...(body.restrictions.maxBytes === undefined
              ? {}
              : { maxLength: base64UrlLength(body.restrictions.maxBytes) }),
          },
          mimeType: {
            type: 'string',
            pattern: MIME_TYPE_PATTERN.source,
            ...(body.restrictions.mimeTypes === undefined
              ? {}
              : { enum: body.restrictions.mimeTypes }),
          },
        },
        additionalProperties: false,
      };
      break;
    case 'path': {
      const direction = body.spec.direction === 'in-out' ? 'inout' : body.spec.direction;
      const descriptions = [
        body.spec.allowedExtensions === undefined
          ? undefined
          : `Allowed extensions: ${body.spec.allowedExtensions.join(', ')}`,
        body.spec.allowedMimeTypes === undefined
          ? undefined
          : `Allowed MIME types: ${body.spec.allowedMimeTypes.join(', ')}`,
      ].filter((entry): entry is string => entry !== undefined);
      rendered = {
        type: 'string',
        format: 'file-path',
        title: `${direction} ${body.spec.kind} path`,
        ...(descriptions.length ? { description: descriptions.join('; ') } : {}),
      };
      break;
    }
    case 'url': {
      const descriptions = [
        body.restrictions.allowedSchemes === undefined
          ? undefined
          : `Allowed schemes: ${body.restrictions.allowedSchemes.join(', ')}`,
        body.restrictions.allowedHosts === undefined
          ? undefined
          : `Allowed hosts: ${body.restrictions.allowedHosts.join(', ')}`,
      ].filter((entry): entry is string => entry !== undefined);
      rendered = {
        type: 'string',
        format: 'uri',
        title: 'URL',
        ...(descriptions.length ? { description: descriptions.join('; ') } : {}),
      };
      break;
    }
    case 'datetime':
      rendered = { type: 'string', format: 'date-time' };
      break;
    case 'duration':
      rendered = {
        type: 'object',
        required: ['nanoseconds'],
        properties: {
          nanoseconds: integerStringSchema(I64_MIN, I64_MAX, true, 'int64'),
        },
        additionalProperties: false,
        title: 'Duration in nanoseconds',
      };
      break;
    case 'quantity':
      rendered = {
        type: 'object',
        required: ['mantissa', 'scale', 'unit'],
        properties: {
          mantissa: integerStringSchema(I64_MIN, I64_MAX, true, 'int64'),
          scale: { type: 'integer' },
          unit: { type: 'string' },
        },
        additionalProperties: false,
        title: `Quantity (${body.spec.baseUnit})`,
      };
      break;
    case 'record':
      rendered = {
        type: 'object',
        properties: Object.fromEntries(
          body.fields.map((field) => [
            field.name,
            attachMetadata(renderSchema(graph, field.body), field.metadata),
          ]),
        ),
        required: body.fields
          .filter((field) => resolve(graph, field.body).body.tag !== 'option')
          .map((field) => field.name),
        additionalProperties: false,
      };
      break;
    case 'variant':
      rendered = {
        oneOf: body.cases.map<JsonValue>((entry) => {
          if (!entry.payload) return { const: entry.name } as JsonValue;
          return {
            type: 'object',
            required: [entry.name],
            properties: { [entry.name]: renderSchema(graph, entry.payload) },
            additionalProperties: false,
          } as JsonValue;
        }),
      };
      break;
    case 'enum':
      rendered = { type: 'string', enum: body.cases };
      break;
    case 'flags':
      rendered = { type: 'array', items: { type: 'string', enum: body.names }, uniqueItems: true };
      break;
    case 'tuple':
      rendered =
        body.elements.length === 0
          ? { type: 'array', minItems: 0, maxItems: 0 }
          : {
              type: 'array',
              prefixItems: body.elements.map((entry) => renderSchema(graph, entry)),
              items: false,
              minItems: body.elements.length,
            };
      break;
    case 'list':
      rendered = { type: 'array', items: renderSchema(graph, body.element) };
      break;
    case 'fixed-list':
      rendered = {
        type: 'array',
        items: renderSchema(graph, body.element),
        minItems: body.length,
        maxItems: body.length,
      };
      break;
    case 'map':
      rendered = {
        type: 'array',
        items: {
          type: 'array',
          prefixItems: [renderSchema(graph, body.key), renderSchema(graph, body.value)],
          items: false,
          minItems: 2,
          maxItems: 2,
        },
      };
      break;
    case 'option':
      rendered = {
        [resolve(graph, body.element).body.tag === 'json' ? 'anyOf' : 'oneOf']: [
          { type: 'null' },
          renderSchema(graph, body.element),
        ],
      };
      break;
    case 'result':
      rendered = {
        oneOf: [
          {
            type: 'object',
            required: ['ok'],
            properties: { ok: body.ok ? renderSchema(graph, body.ok) : { type: 'null' } },
            additionalProperties: false,
          },
          {
            type: 'object',
            required: ['err'],
            properties: { err: body.err ? renderSchema(graph, body.err) : { type: 'null' } },
            additionalProperties: false,
          },
        ],
      };
      break;
    case 'union':
      rendered = {
        oneOf: body.branches.map((entry) =>
          applyDiscriminator(renderSchema(graph, entry.body), entry.discriminator),
        ),
      };
      break;
    case 'secret':
    case 'quota-token':
    case 'permission-card':
    case 'future':
    case 'stream':
      rendered = { not: {} };
      break;
  }
  if ((rendered.type === 'integer' || rendered.type === 'number') && 'restrictions' in body) {
    const bounds = body.restrictions as NumericRestrictions | undefined;
    if (bounds?.min !== undefined)
      rendered.minimum = Math.max(
        bounds.min.tag === 'float-bits' ? floatFromBits(bounds.min.val)! : Number(bounds.min.val),
        body.tag === 'f32' ? -F32_MAX : ((rendered.minimum as number | undefined) ?? -Infinity),
      );
    if (bounds?.max !== undefined)
      rendered.maximum = Math.min(
        bounds.max.tag === 'float-bits' ? floatFromBits(bounds.max.val)! : Number(bounds.max.val),
        body.tag === 'f32' ? F32_MAX : ((rendered.maximum as number | undefined) ?? Infinity),
      );
  }
  return attachMetadata(rendered, type.metadata);
}

function integerSchema(minimum: number, maximum: number): Record<string, JsonValue> {
  return { type: 'integer', minimum, maximum };
}

function base64UrlLength(bytes: number): number {
  return 4 * Math.floor(bytes / 3) + (bytes % 3 === 0 ? 0 : bytes % 3 === 1 ? 2 : 3);
}

function attachMetadata(
  schema: Record<string, JsonValue>,
  metadata: SchemaType['metadata'],
): Record<string, JsonValue> {
  const examples = metadata.examples.map(parseJsonValue);
  return {
    ...schema,
    ...(metadata.doc === undefined || schema.description !== undefined
      ? {}
      : { description: metadata.doc }),
    ...(examples.length === 0 || schema.examples !== undefined ? {} : { examples }),
    ...(metadata.deprecated === undefined
      ? {}
      : {
          deprecated: true,
          'x-golem-deprecation-note': metadata.deprecated,
        }),
  };
}

function applyDiscriminator(
  schema: Record<string, JsonValue>,
  rule: { tag: string; val?: unknown },
): Record<string, JsonValue> {
  let condition: Record<string, JsonValue>;
  switch (rule.tag) {
    case 'prefix':
      condition = { type: 'string', pattern: `^${escapeRegex(rule.val as string)}` };
      break;
    case 'suffix':
      condition = { type: 'string', pattern: `${escapeRegex(rule.val as string)}$` };
      break;
    case 'contains':
      condition = { type: 'string', pattern: escapeRegex(rule.val as string) };
      break;
    case 'regex':
      condition = { type: 'string', pattern: rule.val as string };
      break;
    case 'field-equals': {
      const field = rule.val as { fieldName: string; literal?: string };
      condition = {
        type: 'object',
        required: [field.fieldName],
        ...(field.literal === undefined
          ? {}
          : { properties: { [field.fieldName]: { const: field.literal } } }),
      };
      break;
    }
    case 'field-absent':
      condition = { type: 'object', not: { required: [rule.val as string] } };
      break;
    default:
      return schema;
  }
  return { allOf: [schema, condition] };
}

function escapeRegex(value: string): string {
  return value.replace(/[\\^$.*+?()[\]{}|]/gu, '\\$&');
}

function expectBoolean(value: JsonValue, path: Path): boolean {
  if (typeof value !== 'boolean') fail(path, 'expected a JSON boolean');
  return value;
}
function expectNumber(value: JsonValue, path: Path): number {
  if (typeof value !== 'number' || !Number.isFinite(value))
    fail(path, 'expected a finite JSON number');
  return value;
}
function expectSafeInteger(value: JsonValue, path: Path): number {
  const n = expectNumber(value, path);
  if (!Number.isSafeInteger(n)) fail(path, 'expected a safe JSON integer');
  return n;
}
function expectInteger(value: JsonValue, path: Path, min: number, max: number): number {
  const n = expectSafeInteger(value, path);
  if (n < min || n > max) fail(path, `integer outside ${min}..${max}`);
  return n;
}
function expectString(value: JsonValue, path: Path): string {
  if (typeof value !== 'string') fail(path, 'expected a JSON string');
  return value;
}
function expectNonEmptyString(value: JsonValue, path: Path): string {
  const string = expectString(value, path);
  if (string.length === 0) fail(path, 'expected a non-empty JSON string');
  return string;
}
function expectArray(value: JsonValue, path: Path): JsonValue[] {
  if (!Array.isArray(value)) fail(path, 'expected a JSON array');
  return value as JsonValue[];
}
function expectObject(value: JsonValue, path: Path): Record<string, JsonValue> {
  if (value === null || Array.isArray(value) || typeof value !== 'object')
    fail(path, 'expected a JSON object');
  return value as Record<string, JsonValue>;
}
function decodeText(value: JsonValue, path: Path): SchemaValue {
  const object = expectObject(value, path);
  rejectUnknownFields(object, ['text', 'language'], path);
  return {
    tag: 'text',
    text: expectString(object.text, [...path, 'text']),
    ...(object.language === undefined
      ? {}
      : { language: expectString(object.language, [...path, 'language']) }),
  };
}
function decodeBinary(value: JsonValue, path: Path): SchemaValue {
  const object = expectObject(value, path);
  rejectUnknownFields(object, ['bytes', 'mimeType'], path);
  const mimeType =
    object.mimeType === undefined
      ? undefined
      : expectString(object.mimeType, [...path, 'mimeType']);
  if (mimeType !== undefined && !MIME_TYPE_PATTERN.test(mimeType)) {
    fail([...path, 'mimeType'], 'invalid MIME type');
  }
  return {
    tag: 'binary',
    bytes: base64UrlToBytes(expectString(object.bytes, [...path, 'bytes']), [...path, 'bytes']),
    ...(mimeType === undefined ? {} : { mimeType }),
  };
}
function decodeQuantity(value: JsonValue, path: Path): SchemaValue {
  const object = expectObject(value, path);
  rejectUnknownFields(object, ['mantissa', 'scale', 'unit'], path);
  return {
    tag: 'quantity',
    value: {
      mantissa: expectCanonicalInteger(
        object.mantissa,
        [...path, 'mantissa'],
        I64_MIN,
        I64_MAX,
        'quantity mantissa',
      ),
      scale: expectInteger(object.scale, [...path, 'scale'], -2147483648, 2147483647),
      unit: expectString(object.unit, [...path, 'unit']),
    },
  };
}

const I64_MIN = -(2n ** 63n);
const I64_MAX = 2n ** 63n - 1n;
const U64_MAX = 2n ** 64n - 1n;
const F32_MAX = 3.4028234663852886e38;
const CANONICAL_SIGNED_PATTERN = '^(?:0|-[1-9][0-9]*|[1-9][0-9]*)$';
const CANONICAL_UNSIGNED_PATTERN = '^(?:0|[1-9][0-9]*)$';

function decodeDuration(value: JsonValue, path: Path): bigint {
  const object = expectObject(value, path);
  rejectUnknownFields(object, ['nanoseconds'], path);
  if (!('nanoseconds' in object)) fail([...path, 'nanoseconds'], "missing field 'nanoseconds'");
  return expectCanonicalInteger(
    object.nanoseconds,
    [...path, 'nanoseconds'],
    I64_MIN,
    I64_MAX,
    'duration nanoseconds',
  );
}

export function discriminatorMatches(
  rule: { tag: string; val?: unknown },
  value: JsonValue,
): boolean {
  if (rule.tag === 'prefix')
    return typeof value === 'string' && value.startsWith(rule.val as string);
  if (rule.tag === 'suffix') return typeof value === 'string' && value.endsWith(rule.val as string);
  if (rule.tag === 'contains')
    return typeof value === 'string' && value.includes(rule.val as string);
  if (rule.tag === 'regex')
    return typeof value === 'string' && new RegExp(rule.val as string, 'u').test(value);
  if (rule.tag === 'field-equals') {
    const field = rule.val as { fieldName: string; literal?: string };
    return (
      value !== null &&
      !Array.isArray(value) &&
      typeof value === 'object' &&
      Object.hasOwn(value, field.fieldName) &&
      (field.literal === undefined ||
        (value as Record<string, JsonValue>)[field.fieldName] === field.literal)
    );
  }
  if (rule.tag === 'field-absent') {
    return (
      value !== null &&
      !Array.isArray(value) &&
      typeof value === 'object' &&
      !Object.hasOwn(value, rule.val as string)
    );
  }
  return false;
}
const MIME_TYPE_PATTERN = /^[A-Za-z0-9!#$&^_.+\-]+\/[A-Za-z0-9!#$&^_.+\-]+$/u;
const BASE64URL_PATTERN =
  '^(?:[A-Za-z0-9_-]{4})*(?:[A-Za-z0-9_-][AQgw]|[A-Za-z0-9_-]{2}[AEIMQUYcgkosw048])?$';

function bytesToBase64(bytes: Uint8Array): string {
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
  let result = '';
  for (let index = 0; index < bytes.length; index += 3) {
    const first = bytes[index];
    const second = bytes[index + 1];
    const third = bytes[index + 2];
    result += alphabet[first >> 2];
    result += alphabet[((first & 3) << 4) | ((second ?? 0) >> 4)];
    if (second !== undefined) result += alphabet[((second & 15) << 2) | ((third ?? 0) >> 6)];
    if (third !== undefined) result += alphabet[third & 63];
  }
  return result;
}
function base64UrlToBytes(value: string, path: Path): Uint8Array {
  const alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
  if (!/^[A-Za-z0-9_-]*$/u.test(value) || value.length % 4 === 1) {
    fail(path, 'invalid base64url without padding');
  }
  const bytes: number[] = [];
  for (let index = 0; index < value.length; index += 4) {
    const a = alphabet.indexOf(value[index]);
    const b = alphabet.indexOf(value[index + 1]);
    const c = value[index + 2] === undefined ? 0 : alphabet.indexOf(value[index + 2]);
    const d = value[index + 3] === undefined ? 0 : alphabet.indexOf(value[index + 3]);
    bytes.push((a << 2) | (b >> 4));
    if (value[index + 2] !== undefined) bytes.push(((b & 15) << 4) | (c >> 2));
    if (value[index + 3] !== undefined) bytes.push(((c & 3) << 6) | d);
  }
  const result = Uint8Array.from(bytes);
  if (bytesToBase64(result) !== value) fail(path, 'invalid base64url without padding');
  return result;
}

function rejectUnknownFields(
  object: Record<string, JsonValue>,
  allowed: readonly string[],
  path: Path,
): void {
  Object.keys(object).forEach((key) => {
    if (!allowed.includes(key)) fail([...path, key], 'unknown field');
  });
}

function expectCanonicalInteger(
  value: JsonValue,
  path: Path,
  min: bigint,
  max: bigint,
  label: string,
): bigint {
  const text = expectString(value, path);
  const pattern = min < 0n ? CANONICAL_SIGNED_PATTERN : CANONICAL_UNSIGNED_PATTERN;
  if (!new RegExp(pattern, 'u').test(text))
    fail(path, `${label} must be a canonical decimal string`);
  const parsed = BigInt(text);
  if (parsed < min || parsed > max) fail(path, `${label} is out of range`);
  return parsed;
}

function checkedIntegerString(
  value: bigint,
  path: Path,
  min: bigint,
  max: bigint,
  label: string,
): string {
  if (value < min || value > max) fail(path, `${label} is out of range`);
  return value.toString();
}

function integerStringSchema(
  min: bigint,
  max: bigint,
  signed: boolean,
  format: string,
): Record<string, JsonValue> {
  return {
    type: 'string',
    format,
    pattern: signed ? CANONICAL_SIGNED_PATTERN : CANONICAL_UNSIGNED_PATTERN,
    'x-golem-minimum': min.toString(),
    'x-golem-maximum': max.toString(),
  };
}

function restrictedIntegerBound(
  bound: NumericRestrictions['min'] | undefined,
  fallback: bigint,
  side: 'min' | 'max',
): bigint {
  if (bound === undefined || bound.tag === 'float-bits') return fallback;
  const value = bound.val;
  return side === 'min'
    ? value > fallback
      ? value
      : fallback
    : value < fallback
      ? value
      : fallback;
}
