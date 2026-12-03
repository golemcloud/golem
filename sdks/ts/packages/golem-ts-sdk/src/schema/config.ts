import {
  type MetadataEnvelope,
  type SchemaGraph,
  type SchemaType,
  type SchemaTypeBody,
} from '../internal/schema-model';
import { parseJsonValue, stringifyJsonValue } from '../internal/schema-model/json';
import { SchemaRef } from './ref';

/** Config names are canonical; catalog selectors are values and never pass through this function. */
export function canonicalConfigName(name: string): string {
  if (name.startsWith('$')) throw new TypeError("Config field names cannot have a leading '$'");
  // Match heck 0.5's word boundaries: uncased characters retain the preceding case mode.
  const words: string[][] = [];
  for (const word of name.split(/[^\p{Alphabetic}\p{N}]+/u)) {
    const chars = Array.from(word);
    let start = 0;
    let mode: 'boundary' | 'lower' | 'upper' = 'boundary';
    for (let i = 0; i < chars.length; i++) {
      const char = chars[i];
      const next = chars[i + 1];
      if (next === undefined) {
        words.push(chars.slice(start));
        break;
      }
      const upper = /\p{Uppercase}/u.test(char);
      const nextMode: 'boundary' | 'lower' | 'upper' = /\p{Lowercase}/u.test(char)
        ? 'lower'
        : upper
          ? 'upper'
          : mode;
      if (nextMode === 'lower' && /\p{Uppercase}/u.test(next)) {
        words.push(chars.slice(start, i + 1));
        start = i + 1;
        mode = 'boundary';
      } else if (mode === 'upper' && upper && /\p{Lowercase}/u.test(next)) {
        words.push(chars.slice(start, i));
        start = i;
        mode = 'boundary';
      } else {
        mode = nextMode;
      }
    }
  }
  const canonical = words
    .map((word, index) =>
      word
        .map((char, i) =>
          index > 0 && i === 0
            ? char.toUpperCase()
            : char === 'Σ' && i === word.length - 1
              ? 'ς'
              : char.toLowerCase(),
        )
        .join(''),
    )
    .join('');
  if (canonical.length === 0)
    throw new TypeError('Config names must contain an alphanumeric character');
  return canonical;
}

/** Keep source codecs positional while projecting record, case and discriminator names. */
export function canonicalConfigGraph(source: SchemaGraph): SchemaGraph {
  const examples: {
    metadata: MetadataEnvelope;
    sourceType: SchemaType;
    projectedType: SchemaType;
  }[] = [];
  const metadata = (
    original: MetadataEnvelope,
    sourceType: SchemaType,
    projectedType: SchemaType,
  ): MetadataEnvelope => {
    const copy = { ...original };
    if (copy.examples.length) examples.push({ metadata: copy, sourceType, projectedType });
    return copy;
  };
  const visit = (type: SchemaType): SchemaType => {
    const body = type.body;
    let projected: SchemaTypeBody = body;
    switch (body.tag) {
      case 'ref':
        projected = { ...body, id: `config:${body.id}` };
        break;
      case 'record': {
        const names = new Set<string>();
        projected = {
          ...body,
          fields: body.fields.map((field) => {
            const name = canonicalConfigName(field.name);
            if (names.has(name)) throw new TypeError(`Duplicate canonical config field '${name}'`);
            names.add(name);
            const body = visit(field.body);
            return { ...field, name, body, metadata: metadata(field.metadata, field.body, body) };
          }),
        };
        break;
      }
      case 'union':
        projected = {
          ...body,
          branches: body.branches.map((branch) => {
            const rule = branch.discriminator;
            const discriminator =
              rule.tag === 'field-equals'
                ? {
                    ...rule,
                    val: { ...rule.val, fieldName: canonicalConfigName(rule.val.fieldName) },
                  }
                : rule.tag === 'field-absent'
                  ? { ...rule, val: canonicalConfigName(rule.val) }
                  : rule;
            const body = visit(branch.body);
            return {
              ...branch,
              discriminator,
              body,
              metadata: metadata(branch.metadata, branch.body, body),
            };
          }),
        };
        break;
      case 'tuple':
        projected = { ...body, elements: body.elements.map(visit) };
        break;
      case 'enum': {
        const names = new Set<string>();
        projected = {
          ...body,
          cases: body.cases.map((entry) => {
            const name = canonicalConfigName(entry);
            if (names.has(name)) throw new TypeError(`Duplicate canonical config case '${name}'`);
            names.add(name);
            return name;
          }),
        };
        break;
      }
      case 'variant': {
        const names = new Set<string>();
        projected = {
          ...body,
          cases: body.cases.map((entry) => {
            const name = canonicalConfigName(entry.name);
            if (names.has(name)) throw new TypeError(`Duplicate canonical config case '${name}'`);
            names.add(name);
            return { ...entry, name, payload: entry.payload && visit(entry.payload) };
          }),
        };
        break;
      }
      case 'map':
        projected = { ...body, key: visit(body.key), value: visit(body.value) };
        break;
      case 'option':
      case 'list':
      case 'fixed-list':
        projected = { ...body, element: visit(body.element) };
        break;
      case 'result':
        projected = { ...body, ok: body.ok && visit(body.ok), err: body.err && visit(body.err) };
        break;
      case 'secret':
      case 'quota-token':
      case 'permission-card':
      case 'stream':
      case 'future':
        throw new TypeError(`Static config cannot contain '${body.tag}' capabilities`);
    }
    const result = { ...type, body: projected, metadata: { ...type.metadata } };
    result.metadata = metadata(type.metadata, type, result);
    if (body.tag === 'variant' && projected.tag === 'variant') {
      projected.cases.forEach((entry, index) => {
        entry.metadata = metadata(body.cases[index].metadata, type, result);
      });
    }
    return result;
  };
  const graph = {
    root: visit(source.root),
    defs: new Map(
      [...source.defs].map(([id, definition]) => [
        `config:${id}`,
        { ...definition, body: visit(definition.body) },
      ]),
    ),
  };
  // Definitions must be complete before packing examples that traverse recursive refs.
  // Canonical values are positional, so changing schema names needs no native codec calls.
  for (const { metadata, sourceType, projectedType } of examples) {
    const original = new SchemaRef(source, sourceType);
    const canonical = new SchemaRef(graph, projectedType);
    metadata.examples = metadata.examples.map((example) => {
      try {
        const value = original.packJson(parseJsonValue(example));
        const json = canonical.unpackJson(value);
        canonical.packJson(json);
        return stringifyJsonValue(json);
      } catch (error) {
        throw new TypeError('Invalid static config schema example', { cause: error });
      }
    });
  }
  return graph;
}
