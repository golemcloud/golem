import { readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { z } from 'zod';
import * as valibot from 'valibot';
import { type } from 'arktype';
import { compileConfig } from '../src/config';
import { KeyValue, s } from '../src/schema/markers';
import { Result } from '../src/host/result';
import {
  SchemaRef,
  compileSchema,
  field,
  schemaGraphsEquivalent,
  schemaGraphFromWit,
  schemaGraphToWit,
  schemaType,
  schemaValueFromWit,
  schemaValueToWit,
  t,
  v,
  variantCase,
  type DiscriminatorRule,
  type JsonValue,
  type SchemaGraph,
  type SchemaType,
  type SchemaValue,
  type StandardSchemaV1,
} from '../src/schema/public';
import '../src/schema/valibot';
import '../src/schema/arktype';

interface CorpusRow {
  id: string;
  type: string;
  json: JsonValue;
  wire?: unknown;
}

const corpus = JSON.parse(
  readFileSync(
    new URL('../../../../../test-data/schema-conformance/types-v1.json', import.meta.url),
    'utf8',
  ),
) as {
  version: number;
  defs: { id: string; body: any }[];
  types: Record<string, any>;
  values: CorpusRow[];
  errors: CorpusRow[];
};

// These are authoring gaps, not successful native-value checks. In particular,
// replacing the named Variant with a Union would change the shared contract.
const unsupported: Record<string, string> = {
  flags: 'No public flags authoring form.',
  'fixed-list': 'No public fixed-list authoring form; a tuple has a different schema.',
};

function discriminator(raw: any): DiscriminatorRule {
  const { rule, value } = raw;
  switch (rule) {
    case 'field-equals':
      return { tag: rule, val: value };
    case 'field-absent':
      return { tag: rule, val: value.fieldName };
    case 'prefix':
      return { tag: rule, val: value.prefix };
    case 'suffix':
      return { tag: rule, val: value.suffix };
    case 'contains':
      return { tag: rule, val: value.substring };
    case 'regex':
      return { tag: rule, val: value.regex };
    default:
      throw new Error(`unhandled corpus discriminator: ${rule}`);
  }
}

// Translate only the independent expectations, never native declarations/values.
function expectedType(raw: any): SchemaType {
  const { kind, value } = raw;
  switch (kind) {
    case 'ref':
      return t.ref(value.id);
    case 'record':
      return t.record(value.fields.map((f: any) => field(f.name, expectedType(f.body))));
    case 'variant':
      return t.variant(
        value.cases.map((c: any) => variantCase(c.name, c.payload && expectedType(c.payload))),
      );
    case 'union':
      return schemaType({
        tag: 'union',
        branches: value.spec.branches.map((b: any) => ({
          tag: b.tag,
          body: expectedType(b.body),
          discriminator: discriminator(b.discriminator),
          metadata: {},
        })),
      });
    case 'enum':
      return t.enum(value.cases);
    case 'flags':
      return t.flags(value.flags);
    case 'tuple':
      return t.tuple(value.elements.map(expectedType));
    case 'option':
      return t.option(expectedType(value.inner));
    case 'list':
      return t.list(expectedType(value.element));
    case 'fixed-list':
      return t.fixedList(expectedType(value.element), value.length);
    case 'map':
      return t.map(expectedType(value.key), expectedType(value.value));
    case 'result':
      return t.result(expectedType(value.spec.ok), expectedType(value.spec.err));
    case 'bool':
    case 's8':
    case 's16':
    case 's32':
    case 's64':
    case 'u8':
    case 'u16':
    case 'u32':
    case 'u64':
    case 'f32':
    case 'f64':
    case 'char':
    case 'string':
      return schemaType({ tag: kind });
    default:
      throw new Error(`unhandled corpus type: ${kind}`);
  }
}

function expectedGraph(name: string): SchemaGraph {
  return {
    defs: new Map(corpus.defs.map((def: any) => [def.id, { body: expectedType(def.body) }])),
    root: expectedType(corpus.types[name]),
  };
}

// Compare portable field meanings without changing a codec's native positional layout.
function portableGraph(graph: SchemaGraph): SchemaGraph {
  const normalized = structuredClone(graph);
  const visit = (type: SchemaType): void => {
    const body = type.body;
    switch (body.tag) {
      case 'record':
        body.fields.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
        body.fields.forEach((field) => visit(field.body));
        break;
      case 'variant':
        body.cases.forEach((item) => item.payload && visit(item.payload));
        break;
      case 'union':
        body.branches.forEach((branch) => visit(branch.body));
        break;
      case 'tuple':
        body.elements.forEach(visit);
        break;
      case 'option':
      case 'list':
      case 'fixed-list':
        visit(body.element);
        break;
      case 'map':
        visit(body.key);
        visit(body.value);
        break;
      case 'result':
        if (body.ok) visit(body.ok);
        if (body.err) visit(body.err);
        break;
    }
  };
  normalized.defs.forEach((def) => visit(def.body));
  visit(normalized.root);
  return normalized;
}

function structural(value: SchemaValue): unknown {
  const kind = value.tag;
  switch (value.tag) {
    case 'record':
      return { kind, value: { fields: value.fields.map(structural) } };
    case 'tuple':
    case 'list':
    case 'fixed-list':
      return { kind, value: { elements: value.elements.map(structural) } };
    case 'option':
      return { kind, value: { inner: value.value === undefined ? null : structural(value.value) } };
    case 'union':
      return { kind, value: { tag: value.unionTag, body: structural(value.body) } };
    case 'variant':
      return {
        kind,
        value: {
          case: value.caseIndex,
          ...(value.payload === undefined ? {} : { payload: structural(value.payload) }),
        },
      };
    case 'enum':
      return { kind, value: { case: value.caseIndex } };
    case 'map':
      return {
        kind,
        value: {
          entries: value.entries.map((entry) => [structural(entry.key), structural(entry.value)]),
        },
      };
    case 'result':
      return {
        kind,
        value: { tag: value.result.tag, value: structural(value.result.value!) },
      };
    case 's64':
    case 'u64':
      return { kind, value: String(value.value) };
    case 'bool':
    case 's8':
    case 's16':
    case 's32':
    case 'u8':
    case 'u16':
    case 'u32':
    case 'f32':
    case 'f64':
    case 'char':
    case 'string':
      return { kind, value: value.value };
    default:
      throw new Error(`unhandled native value: ${kind}`);
  }
}

type Node = { displayName: string; next?: Node | undefined };

function schemas(vendor: string): Record<string, StandardSchemaV1> {
  const recordUnion = (mail: StandardSchemaV1, queue: StandardSchemaV1) =>
    s.union([
      {
        tag: 'mail',
        schema: mail,
        discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'mail' } },
      },
      {
        tag: 'queue',
        schema: queue,
        discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'queue' } },
      },
    ]);
  let vendorSchemas: Record<string, StandardSchemaV1>;
  switch (vendor) {
    case 'Zod': {
      const node: z.ZodType<Node> = z.lazy(() =>
        z.object({ displayName: z.string(), next: node.optional() }),
      );
      vendorSchemas = {
        bool: z.boolean(),
        f64: z.number(),
        string: z.string(),
        enum: z.enum(['disabled', 'enabled']),
        'optional-list': z.array(z.string()).optional(),
        recursive: node,
        'record-union': recordUnion(
          z.object({ kind: z.literal('mail'), address: z.string() }),
          z.object({ kind: z.literal('queue'), queueName: z.string() }),
        ),
      };
      break;
    }
    case 'Valibot': {
      const node: valibot.GenericSchema<Node> = valibot.lazy(() =>
        valibot.object({ displayName: valibot.string(), next: valibot.optional(node) }),
      );
      vendorSchemas = {
        bool: valibot.boolean(),
        f64: valibot.number(),
        string: valibot.string(),
        enum: valibot.picklist(['disabled', 'enabled']),
        'optional-list': valibot.optional(valibot.array(valibot.string())),
        recursive: node,
        'record-union': recordUnion(
          valibot.object({ kind: valibot.literal('mail'), address: valibot.string() }),
          valibot.object({ kind: valibot.literal('queue'), queueName: valibot.string() }),
        ),
      };
      break;
    }
    case 'ArkType':
      vendorSchemas = {
        bool: type('boolean'),
        f64: type('number'),
        string: type('string'),
        enum: s.enum(['disabled', 'enabled']),
        'optional-list': type('string[] | undefined'),
        recursive: type
          .scope({ node: { displayName: 'string', next: 'node | undefined' } })
          .export().node,
        'record-union': recordUnion(
          type({ kind: "'mail'", address: 'string' }),
          type({ kind: "'queue'", queueName: 'string' }),
        ),
      };
      break;
    default:
      throw new Error(`unknown vendor: ${vendor}`);
  }
  const stringUnion = (branches: [string, DiscriminatorRule][]) =>
    s.union(
      branches.map(([tag, rule]) => ({
        tag,
        schema: vendorSchemas.string,
        discriminator: rule,
      })),
    );
  const delivery = s.variant({
    disabled: undefined,
    mail:
      vendor === 'Zod'
        ? z.object({ address: z.string() })
        : vendor === 'Valibot'
          ? valibot.object({ address: valibot.string() })
          : type({ address: 'string' }),
    retry: s.u32(),
  });
  const recordValue = s.record({ value: s.s32() });
  const emptyRecord =
    vendor === 'Zod' ? z.object({}) : vendor === 'Valibot' ? valibot.object({}) : type({});
  return {
    ...vendorSchemas,
    variant: delivery,
    'unit-variant': s.variant({ disabled: undefined, enabled: undefined }),
    'payload-variant': s.variant({
      none: undefined,
      scalar: s.s32(),
      record: recordValue,
      emptyRecord,
      emptyTuple: s.tuple([]),
      tuple: s.tuple([s.s32()]),
      pair: s.tuple([s.s32(), vendorSchemas.string]),
      other: s.s32(),
    }),
    list: s.list(s.option(delivery)),
    record: s.record({
      displayName: vendorSchemas.string,
      delivery,
      fallback: s.option(vendorSchemas['record-union']),
    }),
    'nested-union': s.union([
      {
        tag: 'mail',
        schema: s.record({ kind: vendorSchemas.string, delivery }),
        discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'mail' } },
      },
    ]),
    'presence-union': s.union([
      {
        tag: 'configured',
        schema: s.record({ timeout: s.option(s.u32()) }),
        discriminator: { tag: 'field-equals', val: { fieldName: 'timeout' } },
      },
      {
        tag: 'inherited',
        schema: s.record({}),
        discriminator: { tag: 'field-absent', val: 'timeout' },
      },
    ]),
    s8: s.s8(),
    s16: s.s16(),
    s32: s.s32(),
    s64: s.s64(),
    u8: s.u8(),
    u16: s.u16(),
    u32: s.u32(),
    u64: s.u64(),
    f32: s.f32(),
    char: s.char(),
    tuple: s.tuple([s.option(s.u32()), vendorSchemas.string]),
    map: KeyValue(s.u32(), { keySchema: vendorSchemas.string }),
    result: s.result(vendorSchemas.string, s.u32()),
    'prefix-union': stringUnion([
      ['mail', { tag: 'prefix', val: 'mail:' }],
      ['queue', { tag: 'prefix', val: 'queue:' }],
    ]),
    'suffix-union': stringUnion([['queue', { tag: 'suffix', val: '.queue' }]]),
    'contains-union': stringUnion([['cache', { tag: 'contains', val: ':cache:' }]]),
    'regex-union': stringUnion([['job', { tag: 'regex', val: '^job-[0-9]+$' }]]),
    'overlap-union': stringUnion([
      ['mail', { tag: 'regex', val: '^mail:.*$' }],
      ['queue', { tag: 'suffix', val: '.queue' }],
    ]),
  };
}

const nativeValues: Record<string, unknown> = {
  'variant/unit': { tag: 'disabled' },
  'variant/record': { tag: 'mail', val: { address: 'ops@example.test' } },
  'variant/zero': { tag: 'retry', val: 0 },
  'unit-variant/second': { tag: 'enabled' },
  'payload-variant/none': { tag: 'none' },
  'payload-variant/scalar': { tag: 'scalar', val: 3 },
  'payload-variant/record': { tag: 'record', val: { value: 5 } },
  'payload-variant/empty-record': { tag: 'emptyRecord', val: {} },
  'payload-variant/empty-tuple': { tag: 'emptyTuple', val: [] },
  'payload-variant/tuple': { tag: 'tuple', val: [7] },
  'payload-variant/pair': { tag: 'pair', val: [-2, 'retained'] },
  'payload-variant/other': { tag: 'other', val: 3 },
  'list/optional-slots': [{ tag: 'disabled' }, undefined, { tag: 'retry', val: 7 }],
  'list/empty': [],
  'record/nested-sums': {
    displayName: 'nested',
    delivery: { tag: 'retry', val: 9 },
    fallback: { kind: 'queue', queueName: 'backup' },
  },
  'nested-union/variant': { kind: 'mail', delivery: { tag: 'retry', val: 13 } },
  'bool/false': false,
  's8/min': -128,
  's16/max': 32767,
  's32/min': -2147483648,
  's64/beyond-js-integer': -9007199254740993n,
  'u8/max': 255,
  'u16/max': 65535,
  'u32/max': 4294967295,
  'u64/max': 18446744073709551615n,
  'f32/fraction': 1.25,
  'f64/fraction': -19.625,
  'char/unicode': '中',
  'string/yaml-boolean-looking': 'true',
  'string/empty': '',
  'union/mail': { kind: 'mail', address: 'ops@example.test' },
  'union/queue': { kind: 'queue', queueName: 'jobs' },
  'enum/second': 'enabled',
  'tuple/absent-first-slot': [undefined, 'retained'],
  'optional-list/absent': undefined,
  'optional-list/present-empty': [],
  'map/entry': new Map([['jobs', 7]]),
  'result/ok': Result.ok('ready'),
  'result/err': Result.err(7),
  'recursive/finite': {
    displayName: 'outer',
    next: { displayName: 'inner', next: undefined },
  },
  'union/prefix-mail': 'mail:ops',
  'union/prefix-queue': 'queue:jobs',
  'union/suffix': 'jobs.queue',
  'union/contains': 'app:cache:primary',
  'union/regex': 'job-17',
  'union/overlap-mail-only': 'mail:ops',
  'union/overlap-queue-only': 'jobs.queue',
  'union/presence-null': { timeout: undefined },
  'union/presence-zero': { timeout: 0 },
  'union/field-absent': {},
};

describe.each(['Zod', 'Valibot', 'ArkType'])('%s native type/value corpus', (vendor) => {
  const authored = schemas(vendor);
  const supportedValues = corpus.values.filter((row: any) => Object.hasOwn(authored, row.type));

  it('accounts for every root and value, with authoring gaps kept explicit', () => {
    expect(corpus.version).toBe(1);
    expect(Object.keys(authored).filter((name) => Object.hasOwn(unsupported, name))).toEqual([]);
    expect([...Object.keys(authored), ...Object.keys(unsupported)].sort()).toEqual(
      Object.keys(corpus.types).sort(),
    );
    expect(supportedValues.map((row: any) => row.id).sort()).toEqual(
      Object.keys(nativeValues).sort(),
    );
    expect(Object.values(unsupported).every((reason) => reason.length > 0)).toBe(true);
  });

  describe.each(['schema', 'config'])('%s consumer', (consumer) => {
    const declarations = new Map(
      Object.entries(authored).map(([name, schema]) => {
        if (consumer === 'config') return [name, compileConfig({ setting: schema })[0]];
        const codec = compileSchema(schema);
        return [name, { graph: codec.graph, codec }];
      }),
    );

    it.each(Object.keys(authored))(
      '%s emits the independent portable schema, including WIT encoding',
      (name) => {
        const graph = declarations.get(name)!.graph;
        const expected = portableGraph(expectedGraph(name));
        expect.soft(schemaGraphsEquivalent(portableGraph(graph), expected)).toBe(true);
        expect
          .soft(schemaGraphsEquivalent(schemaGraphFromWit(schemaGraphToWit(graph)), graph))
          .toBe(true);
      },
    );

    it('preserves native record slots and rejects raw schema reinterpretation', () => {
      const { graph, codec } = declarations.get('record-union')!;
      const nativeFields =
        vendor === 'ArkType'
          ? [v.string('ops@example.test'), v.string('mail')]
          : [v.string('mail'), v.string('ops@example.test')];
      expect(codec.toValue(nativeValues['union/mail'])).toEqual(
        v.union('mail', v.record(nativeFields)),
      );
      expect(schemaGraphsEquivalent(graph, expectedGraph('record-union'))).toBe(
        vendor !== 'ArkType',
      );
    });

    it.each(supportedValues)(
      '$id encodes and decodes the independently authored native value',
      (row: any) => {
        const { graph, codec } = declarations.get(row.type)!;
        const ref = new SchemaRef(graph);
        const reference = new SchemaRef(expectedGraph(row.type));
        const native = nativeValues[row.id];
        const encoded = codec.toValue(native);
        const json = ref.unpackJson(encoded);
        expect(json).toEqual(row.json);
        expect(structural(reference.packJson(json))).toEqual(row.wire);
        const referenceJson = reference.unpackJson(reference.packJson(row.json as JsonValue));
        expect(codec.fromValue(ref.packJson(referenceJson))).toEqual(native);
        expect(codec.fromValue(schemaValueFromWit(schemaValueToWit(encoded)))).toEqual(native);
        for (const peer of ['Zod', 'Valibot', 'ArkType']) {
          const schema = schemas(peer)[row.type];
          const target =
            consumer === 'config'
              ? compileConfig({ setting: schema })[0].codec
              : compileSchema(schema);
          const transferred = new SchemaRef(target.graph).packJson(json);
          expect(target.fromValue(schemaValueFromWit(schemaValueToWit(transferred)))).toEqual(
            native,
          );
        }
      },
    );

    it.each(corpus.errors.filter((row: any) => Object.hasOwn(authored, row.type)))(
      '$id rejects the noncanonical input',
      (row: any) => {
        const { graph } = declarations.get(row.type)!;
        expect(() => new SchemaRef(graph).packJson(row.json)).toThrow();
      },
    );
  });
});
