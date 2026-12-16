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
// in golem-schema's `multimodal` module. Every SDK is checked against the same
// shapes.

import {
  emptyMetadata,
  field,
  Role,
  schemaType,
  SchemaGraph,
  SchemaType,
  t,
  TypeId,
  variantCase,
} from './model';

export const STANDARD_MULTIMODAL_ROLE: Role = { tag: 'standard-multimodal' };
export const TASK_UPDATE_ROLE: Role = { tag: 'task-update' };

export const TEXT_PART_CASE = 0;
export const BINARY_PART_CASE = 1;
export const DATA_PART_CASE = 2;
export const BINARY_INLINE_CASE = 0;
export const BINARY_URL_CASE = 1;
export const PROGRESS_CASE = 0;
export const ARTIFACT_CASE = 1;

function partRecord(name: string, first: SchemaType): SchemaType {
  return t.record([
    field(name, first),
    field('media-type', t.option(t.string())),
    field('filename', t.option(t.string())),
    field('metadata', t.option(t.map(t.string(), t.json()))),
  ]);
}

function withRole(type: SchemaType, role: Role): SchemaType {
  return { body: type.body, metadata: { ...emptyMetadata(), role } };
}

/** One part of the standard multimodal value. */
export function standardPartType(): SchemaType {
  return t.variant([
    variantCase('text', partRecord('text', t.string())),
    variantCase(
      'binary',
      partRecord(
        'content',
        t.variant([
          variantCase('inline', schemaType({ tag: 'binary', restrictions: {} })),
          variantCase('url', t.url({})),
        ]),
      ),
    ),
    variantCase('data', partRecord('data', t.json())),
  ]);
}

/** The standard multimodal value: a list of parts with the `standard-multimodal` role. */
export function standardMultimodalType(): SchemaType {
  return withRole(t.list(standardPartType()), STANDARD_MULTIMODAL_ROLE);
}

/** The task update: a progress or artifact variant with the `task-update` role. */
export function taskUpdateType(): SchemaType {
  return withRole(
    t.variant([
      variantCase('progress', standardMultimodalType()),
      variantCase(
        'artifact',
        t.record([
          field('id', t.string()),
          field('parts', standardMultimodalType()),
          field('append', t.bool()),
          field('last', t.bool()),
        ]),
      ),
    ]),
    TASK_UPDATE_ROLE,
  );
}

/**
 * Check that a type with the `standard-multimodal` or `task-update` role has
 * that role's shape. Returns the first difference, or `undefined` for a match
 * or any other role. Restrictions and metadata other than the role are not
 * compared.
 */
export function checkRoleShape(graph: SchemaGraph, type: SchemaType): string | undefined {
  const role = type.metadata.role?.tag;
  const expected =
    role === 'standard-multimodal'
      ? standardMultimodalType()
      : role === 'task-update'
        ? taskUpdateType()
        : undefined;
  if (expected === undefined) return undefined;
  return compareShape(graph, expected, type, []);
}

function resolve(graph: SchemaGraph, type: SchemaType): SchemaType | undefined {
  let current = type;
  const visited = new Set<TypeId>();
  while (current.body.tag === 'ref') {
    const id = current.body.id;
    if (visited.has(id)) return undefined;
    visited.add(id);
    const definition = graph.defs.get(id);
    if (definition === undefined) return undefined;
    current = definition.body;
  }
  return current;
}

function compareShape(
  graph: SchemaGraph,
  expected: SchemaType,
  actualType: SchemaType,
  path: string[],
): string | undefined {
  const at = path.length === 0 ? 'the root' : `\`${path.join('.')}\``;
  const actual = resolve(graph, actualType);
  if (actual === undefined) return `${at} has an unresolvable reference`;
  const actualRole = actualType.metadata.role?.tag ?? actual.metadata.role?.tag;
  const expectedRole = expected.metadata.role?.tag;
  if (path.length > 0 && expectedRole !== actualRole) {
    return `${at} must have role ${expectedRole ?? 'none'}, found ${actualRole ?? 'none'}`;
  }
  const e = expected.body;
  const a = actual.body;
  if (e.tag !== a.tag) return `${at} must be ${e.tag}, found ${a.tag}`;
  switch (e.tag) {
    case 'record': {
      const fields = (a as typeof e).fields;
      const eNames = e.fields.map((f) => f.name).join(', ');
      const aNames = fields.map((f) => f.name).join(', ');
      if (eNames !== aNames) return `${at} must have the fields [${eNames}], found [${aNames}]`;
      for (let i = 0; i < e.fields.length; i++) {
        const diff = compareShape(graph, e.fields[i].body, fields[i].body, [
          ...path,
          e.fields[i].name,
        ]);
        if (diff !== undefined) return diff;
      }
      return undefined;
    }
    case 'variant': {
      const cases = (a as typeof e).cases;
      const eNames = e.cases.map((c) => c.name).join(', ');
      const aNames = cases.map((c) => c.name).join(', ');
      if (eNames !== aNames) return `${at} must have the cases [${eNames}], found [${aNames}]`;
      for (let i = 0; i < e.cases.length; i++) {
        const ep = e.cases[i].payload;
        const ap = cases[i].payload;
        const casePath = [...path, e.cases[i].name];
        if (ep === undefined || ap === undefined) {
          if (ep !== ap) return `\`${casePath.join('.')}\` has a different payload`;
          continue;
        }
        const diff = compareShape(graph, ep, ap, casePath);
        if (diff !== undefined) return diff;
      }
      return undefined;
    }
    case 'list':
    case 'option':
      return compareShape(graph, e.element, (a as typeof e).element, path);
    case 'map':
      return (
        compareShape(graph, e.key, (a as typeof e).key, path) ??
        compareShape(graph, e.value, (a as typeof e).value, path)
      );
    default:
      return undefined;
  }
}
