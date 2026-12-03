import { readFileSync } from 'node:fs';
import { describe, expect, it, vi } from 'vitest';
import { z } from 'zod';
import { z as z3 } from 'zod3';
import * as valibot from 'valibot';
import { type } from 'arktype';
import { Schema as EffectSchema } from 'effect';
import { getConfigValue } from 'golem:agent/host@2.0.0';
import { buildConfigAccessor, compileConfig, compileConfigTree } from '../src/config';
import { s, processExitStatusSchema } from '../src/schema/markers';
import { SchemaRef, type JsonValue } from '../src/schema/ref';
import { compileSchema, registerSchemaWalker } from '../src/schema/adapter';
import { canonicalConfigGraph } from '../src/schema/config';
import { defineAgent } from '../src/defineAgent';
import { method } from '../src/method';
import { AgentTypeRegistry } from '../src/internal/registry/agentTypeRegistry';
import { AgentClassName } from '../src/agentClassName';
import {
  schemaValueToWit,
  schemaValueFromWit,
  schemaGraphFromWit,
  resolveShapeType,
  field,
  t,
  type SchemaType,
} from '../src/internal/schema-model';
import '../src/schema/valibot';
import '../src/schema/arktype';
import '../src/schema/effect';

const corpus = JSON.parse(
  readFileSync(
    new URL('../../../../../test-data/config-conformance/v1.json', import.meta.url),
    'utf8',
  ),
);

const choice = s.union([
  { tag: 'Text', schema: z.string(), discriminator: { tag: 'prefix', val: 'selected:' } },
  { tag: 'Other', schema: z.string(), discriminator: { tag: 'prefix', val: 'other:' } },
]);

describe('static config', () => {
  it('exports the independent reference defaults, names, widths, tags and tuple positions', () => {
    const config = {
      settings: s.default(z.object({ label: z.string(), count: s.u32() }), {
        label: 'code-default',
        count: 31,
      }),
      choice: s.default(choice, 'selected:value'),
      slots: s.default(s.tuple([s.option(s.s32()), s.option(s.s32()), z.string()]), [
        null,
        7,
        'retained',
      ]),
      omitted: z.string().optional(),
    };
    defineAgent({ name: 'StaticConfigMetadata', id: {}, methods: {}, config });
    const agent = AgentTypeRegistry.get(new AgentClassName('StaticConfigMetadata'))!;
    const expected = corpus.schemas.reference;
    expect(
      agent.config.map((entry) => ({
        path: entry.path,
        source: entry.source,
        default:
          entry.defaultValue &&
          new SchemaRef(schemaGraphFromWit({ ...agent.schema, root: entry.valueType })).unpackJson(
            schemaValueFromWit(entry.defaultValue),
          ),
      })),
    ).toEqual(
      expected.declarations.map((entry: any) => ({
        path: entry.path,
        source: 'local',
        default: entry.default_value && JSON.parse(entry.default_value),
      })),
    );
    const declarations = compileConfig(config);
    const settings = declarations[0].graph.root.body;
    expect(settings.tag).toBe('record');
    if (settings.tag !== 'record') throw new Error('expected record');
    const expectedSettings = expected.graph.defs.find((def: any) => def.id === 'Settings').body
      .value.fields;
    expect(settings.fields.map((field) => [field.name, field.body.body.tag])).toEqual(
      expectedSettings.map((field: any) => [field.name, field.body.kind]),
    );
    const union = declarations[1].graph.root.body;
    if (union.tag !== 'union') throw new Error('expected union');
    expect(
      union.branches.map((branch) => ({
        tag: branch.tag,
        type: branch.body.body.tag,
        discriminator: branch.discriminator,
      })),
    ).toEqual(
      expected.graph.defs
        .find((def: any) => def.id === 'Choice')
        .body.value.spec.branches.map((branch: any) => ({
          tag: branch.tag,
          type: branch.body.kind,
          discriminator: { tag: branch.discriminator.rule, val: branch.discriminator.value.prefix },
        })),
    );
    const tuple = declarations[2].graph.root.body;
    if (tuple.tag !== 'tuple') throw new Error('expected tuple');
    expect(
      tuple.elements.map((item) =>
        item.body.tag === 'option' ? ['option', item.body.element.body.tag] : [item.body.tag],
      ),
    ).toEqual(
      expected.declarations[2].value_type.value.elements.map((item: any) =>
        item.kind === 'option' ? ['option', item.value.inner.kind] : [item.kind],
      ),
    );
    const slots = new SchemaRef(declarations[2].graph).packJson([null, 7, 'retained']);
    expect(declarations[2].codec.fromValue(slots)).toEqual([undefined, 7, 'retained']);
  });

  it.each([
    ['Zod', () => z.object({ max_chars: z.number(), labels: z.array(z.string().optional()) })],
    [
      'Valibot',
      () =>
        valibot.object({
          max_chars: valibot.number(),
          labels: valibot.array(valibot.optional(valibot.string())),
        }),
    ],
    ['ArkType', () => type({ max_chars: 'number', labels: '(string | undefined)[]' })],
  ] as const)(
    '%s keeps static records whole and projects names without recasing values',
    (_, schema) => {
      const [declaration] = compileConfig({
        MaxChars: s.default(schema(), {
          maxChars: 13,
          labels: ['labels.Support_default', null, ''],
        }),
      });
      expect(declaration.path).toEqual(corpus.schemas.canonicalName.declarations[0].path);
      expect(new SchemaRef(declaration.graph).unpackJson(declaration.defaultValue!)).toEqual({
        maxChars: 13,
        labels: ['labels.Support_default', null, ''],
      });
      const value = declaration.defaultValue!;
      expect(declaration.codec.fromValue(value)).toEqual({
        max_chars: 13,
        labels: ['labels.Support_default', undefined, ''],
      });
    },
  );

  it.each([
    [
      'Zod',
      () => {
        const Node: z.ZodType = z.lazy(() =>
          z.object({ label: z.string(), children: z.array(Node) }),
        );
        return Node;
      },
    ],
    [
      'Valibot',
      () => {
        const Node: any = valibot.lazy(() =>
          valibot.object({ label: valibot.string(), children: valibot.array(Node) }),
        );
        return Node;
      },
    ],
    ['ArkType', () => type.scope({ node: { label: 'string', children: 'node[]' } }).export().node],
  ] as const)('%s retains recursive graphs and values', (_, schema) => {
    const data = { label: 'root', children: [{ label: 'child', children: [] }] };
    const [declaration] = compileConfig({ node: s.default(schema(), data) });
    expect(declaration.graph.defs.size).toBeGreaterThan(0);
    expect(declaration.codec.fromValue(new SchemaRef(declaration.graph).packJson(data))).toEqual(
      data,
    );
  });

  it.each([
    [
      'Zod',
      () => {
        const Node: z.ZodType = z.lazy(() =>
          z.object({ count: s.u32(), label: z.string().min(3), children: z.array(Node) }),
        );
        return Node;
      },
    ],
    [
      'Zod 3',
      () => {
        const Node: z3.ZodType = z3.lazy(() =>
          z3.object({ count: s.u32() as any, label: z3.string().min(3), children: z3.array(Node) }),
        );
        return Node;
      },
    ],
    [
      'Valibot',
      () => {
        const Node: any = valibot.lazy(() =>
          valibot.object({
            count: s.u32(),
            label: valibot.pipe(valibot.string(), valibot.minLength(3)),
            children: valibot.array(Node),
          }),
        );
        return Node;
      },
    ],
  ] as const)('%s validates recursive defaults containing SDK markers', (_, schema) => {
    const Node = schema();
    const child = { count: 2, label: 'child', children: [] };
    const data = { count: 1, label: 'root', children: [child] };
    const [declaration] = compileConfig({ node: s.default(Node, data) });
    expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual(data);
    expect(() =>
      compileConfig({
        node: s.default(Node, { ...data, children: [{ ...child, label: 'x' }] }),
      }),
    ).toThrow(/Invalid static config default/);
  });

  it.each([
    [
      'Zod',
      () => {
        const Node: z.ZodType = z.object({
          count: z.number(),
          children: z.array(z.lazy(() => Node).refine((node: any) => node.count > 10)),
        });
        return Node;
      },
    ],
    [
      'Zod 3',
      () => {
        const Node: z3.ZodType = z3.object({
          count: z3.number(),
          children: z3.array(z3.lazy(() => Node).refine((node: any) => node.count > 10)),
        });
        return Node;
      },
    ],
    [
      'Valibot',
      () => {
        const Node: any = valibot.object({
          count: valibot.number(),
          children: valibot.array(
            valibot.pipe(
              valibot.lazy(() => Node),
              valibot.check((node: any) => node.count > 10),
            ),
          ),
        });
        return Node;
      },
    ],
  ] as const)('%s retains refinements on recursive child wrappers', (_, schema) => {
    const Node = schema();
    const leaf = { count: 12, children: [] };
    const child = { count: 11, children: [leaf] };
    const data = { count: 1, children: [child] };
    const [declaration] = compileConfig({ node: s.default(Node, data) });
    expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual(data);
    for (const invalidChild of [
      { ...child, count: 10 },
      { ...child, children: [{ ...leaf, count: 10 }] },
    ]) {
      expect(() =>
        compileConfig({ node: s.default(Node, { ...data, children: [invalidChild] }) }),
      ).toThrow(/Invalid static config default/);
    }
  });

  it('retains inner and lazy-wrapper Valibot checks on static defaults', () => {
    let calls = 0;
    const scalar = valibot.pipe(
      valibot.lazy(() => valibot.string()),
      valibot.check(() => ++calls === 1),
    );
    const [scalarDeclaration] = compileConfig({ value: s.default(scalar, 'ready') });
    expect(scalarDeclaration.codec.fromValue(scalarDeclaration.defaultValue!)).toBe('ready');

    const schema = valibot.pipe(
      valibot.lazy(() =>
        valibot.pipe(
          valibot.object({ count: s.u32() }),
          valibot.check((value) => value.count < 20),
        ),
      ),
      valibot.check((value) => value.count > 10),
    );
    const [declaration] = compileConfig({ value: s.default(schema, { count: 11 }) });
    expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual({ count: 11 });
    for (const count of [1, 21]) {
      expect(() => compileConfig({ value: s.default(schema, { count }) })).toThrow(
        /Invalid static config default/,
      );
    }
  });

  it.each([
    [
      'Zod',
      () =>
        z.discriminatedUnion('delivery_kind', [
          z.object({ delivery_kind: z.literal('mail'), address: z.string() }),
          z.object({ delivery_kind: z.literal('queue'), queue_name: z.string() }),
        ]),
    ],
    [
      'Valibot',
      () =>
        valibot.variant('delivery_kind', [
          valibot.object({ delivery_kind: valibot.literal('mail'), address: valibot.string() }),
          valibot.object({ delivery_kind: valibot.literal('queue'), queue_name: valibot.string() }),
        ]),
    ],
    [
      'ArkType',
      () =>
        type({ delivery_kind: "'mail'", address: 'string' }).or({
          delivery_kind: "'queue'",
          queue_name: 'string',
        }),
    ],
  ] as const)('%s infers named Variant cases with canonical record payloads', (_, schema) => {
    const [declaration] = compileConfig({
      delivery: s.default(schema(), { queue: { queueName: 'work' } }),
    });
    const body = declaration.graph.root.body;
    if (body.tag !== 'variant') throw new Error('expected variant');
    expect(new Set(body.cases.map((entry) => entry.name))).toEqual(new Set(['mail', 'queue']));
    expect(
      declaration.codec.fromValue(
        new SchemaRef(declaration.graph).packJson({ queue: { queueName: 'work' } }),
      ),
    ).toEqual({ delivery_kind: 'queue', queue_name: 'work' });
  });

  it.each([
    [
      'Zod',
      () =>
        z.discriminatedUnion('delivery_kind', [
          z.object({ delivery_kind: z.literal('SendMail') }),
          z.object({ delivery_kind: z.literal('NoDelivery') }),
        ]),
    ],
    [
      'Zod plain union',
      () =>
        z.union([
          z.object({ delivery_kind: z.literal('SendMail') }),
          z.object({ delivery_kind: z.literal('NoDelivery') }),
        ]),
    ],
    [
      'Valibot',
      () =>
        valibot.variant('delivery_kind', [
          valibot.object({ delivery_kind: valibot.literal('SendMail') }),
          valibot.object({ delivery_kind: valibot.literal('NoDelivery') }),
        ]),
    ],
    [
      'Valibot plain union',
      () =>
        valibot.union([
          valibot.object({ delivery_kind: valibot.literal('SendMail') }),
          valibot.object({ delivery_kind: valibot.literal('NoDelivery') }),
        ]),
    ],
    ['ArkType', () => type({ delivery_kind: "'SendMail'" }).or({ delivery_kind: "'NoDelivery'" })],
  ] as const)(
    '%s infers Enum for payloadless object sums while retaining native tags',
    (_, schema) => {
      const source = schema();
      const [declaration] = compileConfig({ delivery: s.default(source, 'noDelivery') });
      const body = declaration.graph.root.body;
      if (body.tag !== 'enum') throw new Error('expected enum');
      expect(new Set(body.cases)).toEqual(new Set(['sendMail', 'noDelivery']));
      const ref = new SchemaRef(declaration.graph);
      expect(ref.unpackJson(declaration.defaultValue!)).toBe('noDelivery');
      expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual({
        delivery_kind: 'NoDelivery',
      });
      expect(ref.unpackJson(declaration.codec.toValue({ delivery_kind: 'SendMail' }))).toBe(
        'sendMail',
      );
      const ordinary = compileSchema(source);
      expect(
        new SchemaRef(ordinary.graph).unpackJson(ordinary.toValue({ delivery_kind: 'SendMail' })),
      ).toBe('SendMail');
    },
  );

  it.each([
    [{ _tag: 'SendMail', max_chars: 13 }, { sendMail: { maxChars: 13 } }],
    [{ _tag: 'NoDelivery' }, 'noDelivery'],
  ])('projects named Variant cases without changing native values: %j', (native, json) => {
    const schema = EffectSchema.standardSchemaV1(
      EffectSchema.Union(
        EffectSchema.TaggedStruct('SendMail', { max_chars: EffectSchema.Number }),
        EffectSchema.TaggedStruct('NoDelivery', {}),
      ),
    );
    const ordinary = compileSchema(schema);
    const [declaration] = compileConfig({ delivery: s.default(schema, json) });
    const ref = new SchemaRef(declaration.graph);
    expect(ref.unpackJson(declaration.defaultValue!)).toEqual(json);
    expect(ref.unpackJson(declaration.codec.toValue(native))).toEqual(json);
    expect(declaration.codec.fromValue(ref.packJson(json))).toEqual(native);
    expect(
      declaration.codec.fromValue(
        schemaValueFromWit(schemaValueToWit(declaration.codec.toValue(native))),
      ),
    ).toEqual(native);
    expect(new SchemaRef(ordinary.graph).unpackJson(ordinary.toValue(native))).toEqual(
      native._tag === 'SendMail' ? { SendMail: { max_chars: 13 } } : 'NoDelivery',
    );
  });

  it('rejects Enum and Variant case names that collide after config projection', () => {
    const schema = EffectSchema.standardSchemaV1(
      EffectSchema.Union(
        EffectSchema.TaggedStruct('APIKey', {}),
        EffectSchema.TaggedStruct('api_key', {}),
      ),
    );
    expect(() => compileConfig({ credential: schema })).toThrow(/Duplicate canonical config case/);
    expect(() => compileSchema(schema)).not.toThrow();
    expect(() =>
      compileConfig({ credential: s.variant({ APIKey: undefined, api_key: undefined }) }),
    ).toThrow(/Duplicate canonical config case/);
  });

  it('can reuse a recursive schema in config and methods without merging different field names', () => {
    const Node: z.ZodType = z.lazy(() =>
      z.object({ display_name: z.string(), children: z.array(Node) }),
    );
    defineAgent({
      name: 'ConfigAndMethodGraph',
      id: {},
      config: { node: Node },
      methods: { echo: method({ input: { value: Node }, returns: Node }) },
    });
    expect(AgentTypeRegistry.get(new AgentClassName('ConfigAndMethodGraph'))).toBeDefined();
  });

  it('isolates projected nominal and recursive graphs from ordinary and Secret graphs', () => {
    const Node: z.ZodType = z.lazy(() =>
      z.object({ display_name: z.string(), children: z.array(Node) }),
    );
    const EffectNode: any = EffectSchema.Struct({
      display_name: EffectSchema.String,
      children: EffectSchema.Array(EffectSchema.suspend(() => EffectNode)),
    });
    const effect = EffectSchema.standardSchemaV1(EffectNode);
    for (const [index, schema] of [processExitStatusSchema, Node, effect].entries()) {
      const ordinary = compileSchema(schema).graph;
      defineAgent({
        name: `IsolatedConfigGraph${index}`,
        id: {},
        config: { value: schema, secret: s.secret(schema) },
        methods: { echo: method({ input: { value: schema }, returns: schema }) },
      });
      expect(
        AgentTypeRegistry.get(new AgentClassName(`IsolatedConfigGraph${index}`)),
      ).toBeDefined();
      expect(compileSchema(schema).graph).toEqual(ordinary);
      const secret = compileConfig({ secret: s.secret(schema) })[0];
      expect(secret.codec.graph).toEqual(ordinary);
    }
  });

  it('preserves ordinary Secret payload wrappers without running defaults or transforms', () => {
    const callback = vi.fn(() => 'fallback');
    const Node: z.ZodType = z.lazy(() =>
      z.object({ children: z.array(Node), label: z.string().default(callback) }),
    );
    for (const payload of [
      z.string().default(callback),
      z.string().transform(callback),
      z.object({ label: z.string().default(callback), value: z.string().transform(callback) }),
      Node,
      s.multimodal([{ name: 'text', schema: z.string().default(callback) }]),
      valibot.fallback(valibot.string(), callback),
      valibot.pipe(valibot.string(), valibot.transform(callback)),
    ]) {
      const [secret] = compileConfig({ token: s.secret(payload) });
      expect(secret.source).toBe('secret');
      expect(secret.defaultValue).toBeUndefined();
      expect(secret.codec.graph).toEqual(compileSchema(payload).graph);
    }
    expect(callback).not.toHaveBeenCalled();
  });

  it('rejects SDK defaults anywhere inside ordinary Secret payload codecs', () => {
    const defaulted = s.default(z.string(), 'dev-key');
    const Node: z.ZodType = z.lazy(() => z.object({ children: z.array(Node), user: defaulted }));
    for (const payload of [
      s.multimodal([{ name: 'text', schema: defaulted }]),
      defaulted,
      z.object({ user: defaulted }),
      s.option(defaulted),
      z.array(defaulted),
      s.tuple([z.string(), defaulted]),
      z.map(defaulted, z.string()),
      z.map(z.string(), defaulted),
      s.result(defaulted, z.string()),
      s.result(z.string(), defaulted),
      s.variant({ empty: undefined, present: defaulted }),
      s.union([
        { tag: 'plain', schema: z.string(), discriminator: { tag: 'prefix', val: 'plain:' } },
        { tag: 'defaulted', schema: defaulted, discriminator: { tag: 'prefix', val: 'key:' } },
      ]),
      Node,
    ]) {
      const ordinary = compileSchema(payload).graph;
      expect(() => compileConfig({ token: s.secret(payload) })).toThrow(
        'Secret config cannot have a code default',
      );
      expect(compileSchema(payload).graph).toEqual(ordinary);
    }
  });

  it('projects root and nested examples at the exported config boundary without native execution', () => {
    const nativeSchema = z.object({
      delivery_mode: z.enum(['FastMode', 'Slow_mode']),
      delivery: z.discriminatedUnion('delivery_kind', [
        z.object({ delivery_kind: z.literal('SendMail'), mail_address: z.string() }),
        z.object({ delivery_kind: z.literal('NoDelivery') }),
      ]),
      lookup_values: z.record(z.string(), z.object({ display_name: z.string() })),
      optional_items: z.array(z.object({ HTTP_status: z.string() }).nullable()),
    });
    const native = {
      delivery_mode: 'FastMode',
      delivery: { delivery_kind: 'SendMail', mail_address: 'Keep_Me.Exact' },
      lookup_values: { 'API_KEY.with\\punctuation': { display_name: 'NoDelivery' } },
      optional_items: [null, { HTTP_status: 'HTTP_status' }],
    };
    const expected = {
      deliveryMode: 'fastMode',
      delivery: { sendMail: { mailAddress: 'Keep_Me.Exact' } },
      lookupValues: [['API_KEY.with\\punctuation', { displayName: 'NoDelivery' }]],
      optionalItems: [null, { httpStatus: 'HTTP_status' }],
    };
    const codec = compileSchema(nativeSchema);
    const graph = structuredClone(codec.graph);
    const sourceJson = new SchemaRef(graph).unpackJson(codec.toValue(native));
    graph.root.metadata.examples = [JSON.stringify(sourceJson)];
    const root = resolveShapeType(graph, graph.root);
    if (root?.tag !== 'record') throw new Error('expected record');
    const [mode, delivery, lookup, items] = root.fields;
    mode.body.metadata.examples = ['"FastMode"', '"Slow_mode"'];
    delivery.body.metadata.examples = [
      '{"SendMail":{"mail_address":"Keep_Me.Exact"}}',
      '"NoDelivery"',
    ];
    delivery.metadata.examples = ['"NoDelivery"'];
    const variant = resolveShapeType(graph, delivery.body);
    if (variant?.tag !== 'variant') throw new Error('expected variant');
    variant.cases[0].payload!.metadata.examples = ['{"mail_address":"Payload_Only"}'];
    variant.cases[1].metadata.examples = ['"NoDelivery"'];
    lookup.metadata.examples = ['[["Keep_Key",{"display_name":"Keep_Value"}]]'];
    const map = resolveShapeType(graph, lookup.body);
    if (map?.tag !== 'map') throw new Error('expected map');
    map.value.metadata.examples = ['{"display_name":"Nested_Node"}'];
    items.body.metadata.examples = ['[null,{"HTTP_status":"Keep_Data"}]'];
    const snapshot = structuredClone(graph);
    const encode = vi.fn(codec.toValue);
    const decode = vi.fn(codec.fromValue);
    const validate = vi.fn((value: unknown) => ({ value }));
    registerSchemaWalker('config-example-test', () => ({
      ...codec,
      graph,
      toValue: encode,
      fromValue: decode,
    }));
    const schema = {
      '~standard': { version: 1 as const, vendor: 'config-example-test', validate },
    };
    defineAgent({
      name: 'ConfigExamples',
      id: {},
      config: { Settings: schema },
      methods: { echo: method({ input: { value: schema }, returns: schema }) },
    });
    const agent = AgentTypeRegistry.get(new AgentClassName('ConfigExamples'))!;
    const exported = schemaGraphFromWit({ ...agent.schema, root: agent.config[0].valueType });
    const ref = new SchemaRef(exported);
    expect(agent.config[0].path).toEqual(['settings']);
    expect(ref.root.metadata.examples.map((example) => JSON.parse(example))).toEqual([expected]);
    const projected = resolveShapeType(exported, exported.root);
    if (projected?.tag !== 'record') throw new Error('expected record');
    const [projectedMode, projectedDelivery, projectedLookup, projectedItems] = projected.fields;
    for (const node of [exported.root, ...projected.fields.map((entry) => entry.body)]) {
      for (const example of node.metadata.examples) {
        expect(new SchemaRef(exported, node).validateJson(JSON.parse(example)).success).toBe(true);
      }
    }
    expect(projectedMode.body.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      'fastMode',
      'slowMode',
    ]);
    expect(projectedDelivery.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      'noDelivery',
    ]);
    const projectedVariant = resolveShapeType(exported, projectedDelivery.body);
    if (projectedVariant?.tag !== 'variant') throw new Error('expected variant');
    const payload = projectedVariant.cases[0].payload!;
    expect(payload.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      { mailAddress: 'Payload_Only' },
    ]);
    expect(
      projectedVariant.cases[1].metadata.examples.map((example) => JSON.parse(example)),
    ).toEqual(['noDelivery']);
    expect(
      new SchemaRef(exported, payload).validateJson(JSON.parse(payload.metadata.examples[0]))
        .success,
    ).toBe(true);
    expect(projectedLookup.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      [['Keep_Key', { displayName: 'Keep_Value' }]],
    ]);
    const projectedMap = resolveShapeType(exported, projectedLookup.body);
    if (projectedMap?.tag !== 'map') throw new Error('expected map');
    expect(projectedMap.value.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      { displayName: 'Nested_Node' },
    ]);
    expect(projectedItems.body.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      [null, { httpStatus: 'Keep_Data' }],
    ]);
    expect(ref.toJsonSchema()).toMatchObject({
      examples: [expected],
      properties: {
        deliveryMode: { examples: ['fastMode', 'slowMode'] },
        delivery: { examples: [{ sendMail: { mailAddress: 'Keep_Me.Exact' } }, 'noDelivery'] },
        lookupValues: { examples: [[['Keep_Key', { displayName: 'Keep_Value' }]]] },
      },
    });
    expect(encode).not.toHaveBeenCalled();
    expect(decode).not.toHaveBeenCalled();
    expect(validate).not.toHaveBeenCalled();
    expect(graph).toEqual(snapshot);
    const output = agent.methods[0].outputSchema;
    if (output.tag !== 'single') throw new Error('expected single output');
    const methodGraph = schemaGraphFromWit({ ...agent.schema, root: output.val });
    expect(new SchemaRef(methodGraph).toJsonSchema()).toMatchObject({ examples: [sourceJson] });
    const ordinary = compileSchema(schema);
    expect(ordinary.graph).toEqual(graph);
    expect(new SchemaRef(ordinary.graph).toJsonSchema()).toMatchObject({ examples: [sourceJson] });
    const [declaration] = compileConfig({ settings: schema });
    expect(ref.unpackJson(declaration.codec.toValue(native))).toEqual(expected);
    expect(declaration.codec.fromValue(ref.packJson(expected))).toEqual(native);
  });

  it('projects examples through recursive definitions, tuples, results and explicit Union rules', () => {
    const node = t.record([
      field('display_name', t.string()),
      field('child_nodes', t.list(t.ref('Node'))),
    ]);
    node.metadata.examples = [
      '{"display_name":"Root_Exact","child_nodes":[{"display_name":"Child_Exact","child_nodes":[]}]}',
    ];
    const branch = t.record([field('delivery_kind', t.string()), field('HTTP_status', t.string())]);
    branch.metadata.examples = ['{"delivery_kind":"Mail_Exact","HTTP_status":"Keep_Exact"}'];
    const union: SchemaType = {
      body: {
        tag: 'union',
        branches: [
          {
            tag: 'Mail_Tag',
            body: branch,
            discriminator: {
              tag: 'field-equals',
              val: { fieldName: 'delivery_kind', literal: 'Mail_Exact' },
            },
            metadata: { aliases: [], examples: [...branch.metadata.examples] },
          },
        ],
      },
      metadata: { aliases: [], examples: [...branch.metadata.examples] },
    };
    const root = t.tuple([
      t.ref('Node'),
      t.result(t.fixedList(union, 1), t.option(t.enum(['NoDelivery']))),
    ]);
    root.metadata.examples = [
      JSON.stringify([
        JSON.parse(node.metadata.examples[0]),
        { ok: [JSON.parse(branch.metadata.examples[0])] },
      ]),
      JSON.stringify([{ display_name: 'Other', child_nodes: [] }, { err: 'NoDelivery' }]),
    ];
    const graph = { root, defs: new Map([['Node', { body: node }]]) };
    const projected = canonicalConfigGraph(graph);
    const ref = new SchemaRef(projected);
    const expected: JsonValue[] = [
      [
        { displayName: 'Root_Exact', childNodes: [{ displayName: 'Child_Exact', childNodes: [] }] },
        { ok: [{ deliveryKind: 'Mail_Exact', httpStatus: 'Keep_Exact' }] },
      ],
      [{ displayName: 'Other', childNodes: [] }, { err: 'noDelivery' }],
    ];
    expect(projected.root.metadata.examples.map((example) => JSON.parse(example))).toEqual(
      expected,
    );
    for (const example of expected) expect(ref.validateJson(example).success).toBe(true);
    if (projected.root.body.tag !== 'tuple') throw new Error('expected tuple');
    const nodeRef = projected.root.body.elements[0].body;
    if (nodeRef.tag !== 'ref') throw new Error('expected ref');
    const definition = projected.defs.get(nodeRef.id)!.body;
    expect(definition.metadata.examples.map((example) => JSON.parse(example))).toEqual([
      (expected[0] as JsonValue[])[0],
    ]);
    expect(
      new SchemaRef(projected, definition).validateJson(JSON.parse(definition.metadata.examples[0]))
        .success,
    ).toBe(true);
    const result = projected.root.body.elements[1].body;
    if (result.tag !== 'result' || result.ok?.body.tag !== 'fixed-list')
      throw new Error('expected result');
    const projectedUnion = result.ok.body.element;
    if (projectedUnion.body.tag !== 'union') throw new Error('expected union');
    expect(projectedUnion.body.branches[0].tag).toBe('Mail_Tag');
    expect(
      projectedUnion.body.branches[0].metadata.examples.map((example) => JSON.parse(example)),
    ).toEqual([{ deliveryKind: 'Mail_Exact', httpStatus: 'Keep_Exact' }]);
    expect(() =>
      canonicalConfigGraph({
        root: {
          ...node,
          metadata: { aliases: [], examples: ['{"display_name":7,"child_nodes":[]}'] },
        },
        defs: graph.defs,
      }),
    ).toThrow(/Invalid static config schema example/);
    expect(() =>
      canonicalConfigGraph({
        root: { ...node, metadata: { aliases: [], examples: ['not JSON'] } },
        defs: graph.defs,
      }),
    ).toThrow(/Invalid static config schema example/);
  });

  it('rejects config examples outside the shared JSON Unicode and nesting limits', () => {
    const string = t.string();
    string.metadata.examples = ['"\\ud800"'];
    expect(() => canonicalConfigGraph({ root: string, defs: new Map() })).toThrow(
      /Invalid static config schema example/,
    );
    const node = t.record([field('child_nodes', t.list(t.ref('Node')))]);
    const graph = { root: node, defs: new Map([['Node', { body: node }]]) };
    const nested = (levels: number): JsonValue =>
      levels === 0 ? { child_nodes: [] } : { child_nodes: [nested(levels - 1)] };
    graph.root.metadata.examples = [JSON.stringify(nested(64))];
    expect(() => canonicalConfigGraph(graph)).toThrow(/Invalid static config schema example/);
    graph.root.metadata.examples = [JSON.stringify(nested(2))];
    const projected = canonicalConfigGraph(graph);
    expect(new SchemaRef(projected).toJsonSchema()).toHaveProperty('examples', [
      { childNodes: [{ childNodes: [{ childNodes: [] }] }] },
    ]);
    string.metadata.examples = ['"\\ud83d\\ude00"'];
    expect(
      new SchemaRef(canonicalConfigGraph({ root: string, defs: new Map() })).toJsonSchema(),
    ).toHaveProperty('examples', ['😀']);
  });

  it('extracts data-only Valibot and ArkType defaults, including false, empty and null', () => {
    const declarations = compileConfig({
      disabled: valibot.optional(valibot.boolean(), false),
      text: valibot.optional(valibot.string(), ''),
      absent: valibot.nullable(valibot.string(), null),
      object: type({ count: 'number = 31', label: 'string = "code-default"' }),
    });
    expect(
      declarations.map((declaration) =>
        new SchemaRef(declaration.graph).unpackJson(declaration.defaultValue!),
      ),
    ).toEqual([false, '', null, { count: 31, label: 'code-default' }]);
    expect(compileConfig({ omitted: z.string().optional() })[0].defaultValue).toBeUndefined();
  });

  it('projects native record defaults to canonical names, including nested Variant fields', () => {
    const [declaration] = compileConfig({
      settings: valibot.optional(
        valibot.object({
          max_chars: valibot.number(),
          delivery: valibot.variant('delivery_kind', [
            valibot.object({
              delivery_kind: valibot.literal('mail'),
              mail_address: valibot.string(),
            }),
            valibot.object({
              delivery_kind: valibot.literal('queue'),
              queue_name: valibot.string(),
            }),
          ]),
        }),
        { max_chars: 13, delivery: { delivery_kind: 'queue', queue_name: 'work' } },
      ),
    });
    expect(new SchemaRef(declaration.graph).unpackJson(declaration.defaultValue!)).toEqual({
      maxChars: 13,
      delivery: { queue: { queueName: 'work' } },
    });
    expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual({
      max_chars: 13,
      delivery: { delivery_kind: 'queue', queue_name: 'work' },
    });
    const [ark] = compileConfig({
      settings: type({ limits: { max_chars: 'number = 13' } }),
    });
    expect(new SchemaRef(ark.graph).unpackJson(ark.defaultValue!)).toEqual({
      limits: { maxChars: 13 },
    });
  });

  it('rejects native defaults that lose or rewrite source data', () => {
    for (const value of [{ kind: 'wrong' }, {}, { kind: 'fixed', extra: 7 }]) {
      expect(() =>
        compileConfig({
          value: valibot.optional(valibot.object({ kind: valibot.literal('fixed') }), value as any),
        }),
      ).toThrow(/default/);
    }
  });

  it('canonicalizes acronym paths and rejects collisions', () => {
    expect(
      compileConfig({ API_KEY: z.string(), HTTPServer: z.string(), baseURL: z.string() }).map(
        (entry) => entry.path,
      ),
    ).toEqual([['apiKey'], ['httpServer'], ['baseUrl']]);
    expect(() => compileConfig({ API_KEY: z.string(), apiKey: z.string() })).toThrow(
      /Duplicate canonical/,
    );
  });

  it('normalizes path punctuation and rejects nested field and Enum collisions only in config', () => {
    for (const name of ['DB.Host', 'DB"Host', 'DB\\Host', 'DB/Host']) {
      const [entry] = compileConfig({ [name]: z.object({ 'API.Key': z.string() }) });
      expect(entry.path).toEqual(['dbHost']);
      const ref = new SchemaRef(entry.graph);
      expect(ref.unpackJson(entry.codec.toValue({ 'API.Key': 'Keep_Exact.$Value' }))).toEqual({
        apiKey: 'Keep_Exact.$Value',
      });
      expect(() => compileConfig({ [name]: z.string(), dbHost: z.string() })).toThrow(
        /Duplicate canonical/,
      );
    }
    for (const schema of [
      z.object({ nested: z.object({ 'API.Key': z.string(), api_key: z.string() }) }),
      z.object({ nested: z.enum(['API.Key', 'api_key']) }),
      s.variant({ 'API.Key': z.object({ display_name: z.string() }), api_key: undefined }),
    ]) {
      expect(() => compileSchema(schema)).not.toThrow();
      expect(() => compileConfig({ settings: schema })).toThrow(
        /Duplicate canonical config (field|case)/,
      );
    }
  });

  it.each([
    ['api_2FA_code', 'api2faCode'],
    ['2FA', '2fa'],
    ['Use2FA', 'use2Fa'],
    ['naïveÜber', 'naïveÜber'],
    ['fooÄrger', 'fooÄrger'],
    ['XΣXΣ baﬄe', 'xσxςBaﬄe'],
    ['XMLHttpRequest', 'xmlHttpRequest'],
    ['AB1Cd', 'ab1Cd'],
    ['foo_Σ', 'fooΣ'],
    ['foo_ß', 'fooSS'],
    ['foo_ⅧBar', 'fooⅧBar'],
    ['foo_a\u0345B', 'fooA\u0345B'],
    ['foo_𐐀𐐨', 'foo𐐀𐐨'],
  ])('matches heck 0.5 config names for %s', (native, canonical) => {
    const [record] = compileConfig({ [native]: z.object({ [native]: z.string() }) });
    expect(record.path).toEqual([canonical]);
    expect(
      new SchemaRef(record.graph).unpackJson(record.codec.toValue({ [native]: 'value' })),
    ).toEqual({ [canonical]: 'value' });
    const schema = EffectSchema.standardSchemaV1(
      EffectSchema.Union(
        EffectSchema.TaggedStruct(native, {}),
        EffectSchema.TaggedStruct('Other', {}),
      ),
    );
    const [variant] = compileConfig({ choice: s.default(schema, canonical) });
    expect(new SchemaRef(variant.graph).unpackJson(variant.defaultValue!)).toEqual(canonical);
    expect(variant.codec.fromValue(variant.defaultValue!)).toEqual({ _tag: native });
  });

  it.each(['_', '__', '---'])('rejects an empty projected config name: %s', (name) => {
    expect(() => compileConfig({ [name]: z.string() })).toThrow(/empty|alphanumeric/);
    expect(() => compileConfig({ value: z.object({ [name]: z.string() }) })).toThrow(
      /empty|alphanumeric/,
    );
    const schema = EffectSchema.standardSchemaV1(
      EffectSchema.Union(
        EffectSchema.TaggedStruct(name, {}),
        EffectSchema.TaggedStruct('Other', {}),
      ),
    );
    expect(() => compileConfig({ choice: schema })).toThrow(/empty|alphanumeric/);
  });

  it('validates selected union branches and container constraints with SDK markers', () => {
    const schemas = [
      z
        .discriminatedUnion('kind', [
          z.object({ kind: z.literal('a'), count: s.u32() }),
          z.object({ kind: z.literal('b'), label: z.string() }),
        ])
        .refine((value) => value.kind !== 'a' || value.count > 10),
      z3
        .discriminatedUnion('kind', [
          z3.object({ kind: z3.literal('a'), count: s.u32() as any }),
          z3.object({ kind: z3.literal('b'), label: z3.string() }),
        ])
        .refine((value) => value.kind !== 'a' || value.count > 10),
      valibot.pipe(
        valibot.variant('kind', [
          valibot.object({ kind: valibot.literal('a'), count: s.u32() as any }),
          valibot.object({ kind: valibot.literal('b'), label: valibot.string() }),
        ]),
        valibot.check((value) => value.kind !== 'a' || value.count > 10),
      ),
      ...[
        z.object({ kind: z.literal('a'), count: s.u32() }).refine((value) => value.count > 10),
        z3
          .object({ kind: z3.literal('a'), count: s.u32() as any })
          .refine((value) => value.count > 10),
        valibot.pipe(
          valibot.object({ kind: valibot.literal('a'), count: s.u32() as any }),
          valibot.check((value) => value.count > 10),
        ),
      ].map((schema) =>
        s.union([
          {
            tag: 'a',
            schema,
            discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'a' } },
          },
          {
            tag: 'b',
            schema: z.object({ kind: z.literal('b'), label: z.string() }),
            discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'b' } },
          },
        ]),
      ),
    ];
    for (const [index, schema] of schemas.entries()) {
      for (const [native, variant] of [
        [{ kind: 'a', count: 11 }, { a: { count: 11 } }],
        [{ kind: 'b', label: 'other' }, { b: { label: 'other' } }],
      ]) {
        const value = index < 3 ? variant : native;
        const [entry] = compileConfig({ choice: s.default(schema, value) });
        expect(new SchemaRef(entry.graph).unpackJson(entry.defaultValue!)).toEqual(value);
        expect(entry.codec.fromValue(entry.defaultValue!)).toEqual(native);
      }
      for (const count of [10, -1]) {
        const value = index < 3 ? { a: { count } } : { kind: 'a', count };
        expect(() => compileConfig({ choice: s.default(schema, value) })).toThrow();
      }
    }
  });

  it('rejects nullable leaves below optional managed groups instead of emitting nested options', () => {
    for (const value of [z.string().nullable(), s.default(z.string().nullable(), null)]) {
      expect(() =>
        compileConfig({
          service: z.object({ value, key: s.secret(z.string()) }).optional(),
        }),
      ).toThrow(/static config.*service.value.*optional group/i);
    }
    for (const value of [s.option(z.string().nullable()), s.option(s.option(z.string()))]) {
      expect(() => compileConfig({ value })).toThrow(/nullable-nesting/);
    }
    for (const value of [
      z.string().nullable().optional(),
      valibot.optional(valibot.nullable(valibot.string())),
    ]) {
      expect(() =>
        compileConfig({
          service: z.object({ value, key: s.secret(z.string()) }).optional(),
        }),
      ).not.toThrow();
    }
    expect(() =>
      compileConfig({
        service: z.object({ value: z.string().optional(), key: s.secret(z.string()) }).optional(),
      }),
    ).not.toThrow();
    const [entry] = compileConfig({ value: s.default(z.string().nullable(), null) });
    expect(entry.defaultValue).toEqual({ tag: 'option', value: undefined });
    expect(entry.codec.fromValue(entry.defaultValue!)).toBeNull();
  });

  it('validates native constraints in inferred and explicit Variant default payloads', () => {
    const payload = z
      .object({ count: s.u32(), label: z.string().min(3) })
      .refine((value) => value.count > 10);
    const inferred = z.discriminatedUnion('kind', [
      z
        .object({ kind: z.literal('send'), count: s.u32(), label: z.string().min(3) })
        .refine((value) => value.count > 10),
      z.object({ kind: z.literal('none') }).refine(() => false),
    ]);
    for (const schema of [inferred, s.variant({ send: payload, none: undefined })]) {
      const [entry] = compileConfig({
        choice: s.default(schema, { send: { count: 11, label: 'good' } }),
      });
      expect(new SchemaRef(entry.graph).unpackJson(entry.defaultValue!)).toEqual({
        send: { count: 11, label: 'good' },
      });
      for (const value of [
        { count: 10, label: 'good' },
        { count: 11, label: 'x' },
      ]) {
        expect(() => compileConfig({ choice: s.default(schema, { send: value }) })).toThrow(
          /Invalid static config default/,
        );
      }
    }
    expect(() => compileConfig({ choice: s.default(inferred, 'none') })).toThrow(
      /Invalid static config default/,
    );
  });

  it('rejects transforming scalar checks before validating static defaults', () => {
    let overwriteCalls = 0;
    const overwrite = z.string().overwrite((value) => {
      overwriteCalls++;
      return value.trim();
    });
    for (const schema of [
      z3
        .string()
        .trim()
        .refine((value) => value === 'x'),
      z3.string().toLowerCase(),
      z3.string().toUpperCase(),
      z
        .string()
        .trim()
        .refine((value) => value === 'x'),
      overwrite,
    ]) {
      expect(() => compileConfig({ value: s.default(schema, ' x ') })).toThrow(
        /transformations|overwrites/,
      );
      expect(() => compileConfig({ value: schema })).toThrow(/transformations|overwrites/);
    }
    expect(overwriteCalls).toBe(0);
  });

  it('allows refinement and identity wrappers without executing transformations', () => {
    const calls = vi.fn((value: string) => value);
    expect(() =>
      compileConfig({
        value: s.default(
          valibot.pipe(
            valibot.pipe(valibot.string(), valibot.transform(calls)),
            valibot.minLength(1),
          ),
          'valid',
        ),
      }),
    ).toThrow(/transformation/);
    expect(calls).not.toHaveBeenCalled();
    for (const schema of [
      z3.string().refine((value) => value.length > 2),
      valibot.pipe(valibot.string(), valibot.brand('Name'), valibot.readonly()),
    ]) {
      expect(compileConfig({ value: schema })).toHaveLength(1);
      expect(compileConfig({ value: s.default(schema, 'valid') })).toHaveLength(1);
    }
    expect(() =>
      compileConfig({
        value: s.default(
          z3.string().refine((value) => value.length > 2),
          'x',
        ),
      }),
    ).toThrow(/Invalid static config default/);
  });

  it('never calls opaque factories or getters, and rejects unsupported defaults clearly', () => {
    const callback = vi.fn(() => 'unsafe');
    const schemas = [
      z.string().default(callback),
      z3.string().default(callback),
      valibot.optional(valibot.string(), callback),
      type({ value: type('string').default(callback) }),
    ];
    // ArkType itself probes factories while constructing its native schema.
    callback.mockClear();
    for (const schema of schemas) {
      expect(() => compileConfig({ value: schema as any })).toThrow(
        /opaque native config default|s.default/,
      );
    }
    expect(callback).not.toHaveBeenCalled();
    expect(() =>
      s.default(z.string(), {
        get value() {
          callback();
          return 'unsafe';
        },
      }),
    ).toThrow(/accessors/);
    expect(callback).not.toHaveBeenCalled();
    expect(() => compileConfig({ value: s.default(z.string().min(3), 'x') })).toThrow(
      /Invalid static config default/,
    );
    expect(() => compileConfig({ value: s.default(s.u32(), -1) })).toThrow();
    expect(() => compileConfig({ value: valibot.fallback(valibot.string(), 'fallback') })).toThrow(
      /fallback/,
    );
    expect(() =>
      compileConfig({ value: valibot.pipe(valibot.string(), valibot.transform(callback)) }),
    ).toThrow(/transformation/);
    expect(callback).not.toHaveBeenCalled();
    expect(() => compileConfig({ value: s.default(s.secret(z.string()), 'secret') })).toThrow(
      /Secret config/,
    );
    expect(() => compileConfig({ value: z.array(s.secret(z.string())) })).toThrow(/capabilities/);
    expect(() => compileConfig({ value: z.object({ $reserved: z.string() }) })).toThrow(
      /leading '\$'/,
    );
    expect(() => compileConfig({ max_chars: z.string(), maxChars: z.string() })).toThrow(
      /Duplicate canonical/,
    );
    expect(() =>
      compileConfig({ group: z.object({ max_chars: z.string(), maxChars: s.secret(z.string()) }) }),
    ).toThrow(/Duplicate canonical/);
    expect(() => compileConfig({ values: type({ count: 'number = 31' }).array() })).toThrow(
      /Nested config defaults/,
    );
    expect(() =>
      compileConfig({ values: type({ 'limits?': { max_chars: 'number = 13' } }) }),
    ).toThrow(/Nested config defaults/);
    expect(() =>
      compileConfig({
        value: valibot.object({
          count: valibot.optional(valibot.number(), 31),
          label: valibot.string(),
        }),
      }),
    ).toThrow(/partial nested config default/);
  });

  it('validates container constraints on static defaults', () => {
    const bounded = [
      z.array(z.number()).min(1).max(2),
      z
        .array(s.u32() as any)
        .min(1)
        .max(2),
      z3
        .array(s.u32() as any)
        .min(1)
        .max(2),
      valibot.pipe(valibot.array(s.u32() as any), valibot.minLength(1), valibot.maxLength(2)),
      type('number[] >= 1').atMostLength(2),
      EffectSchema.standardSchemaV1(
        EffectSchema.Array(EffectSchema.Number).pipe(
          EffectSchema.minItems(1),
          EffectSchema.maxItems(2),
        ),
      ),
    ];
    for (const schema of bounded) {
      for (const invalid of [[], [2, 7, 9]]) {
        expect(() => compileConfig({ values: s.default(schema, invalid) })).toThrow(
          /Invalid static config default/,
        );
      }
      const [valid] = compileConfig({ values: s.default(schema, [2, 7]) });
      expect(new SchemaRef(valid.graph).unpackJson(valid.defaultValue!)).toEqual([2, 7]);
    }
    const ordered = z
      .object({ lower: s.u32(), upper: s.u32() })
      .refine(({ lower, upper }) => lower < upper);
    expect(() => compileConfig({ range: s.default(ordered, { lower: 9, upper: 2 }) })).toThrow(
      /Invalid static config default/,
    );
    const [valid] = compileConfig({ range: s.default(ordered, { lower: 2, upper: 9 }) });
    expect(new SchemaRef(valid.graph).unpackJson(valid.defaultValue!)).toEqual({
      lower: 2,
      upper: 9,
    });
    const readonlyOrdered = z
      .object({ lower: s.u32(), upper: s.u32() })
      .readonly()
      .refine(({ lower, upper }) => lower < upper);
    expect(() =>
      compileConfig({ range: s.default(readonlyOrdered, { lower: 9, upper: 2 }) }),
    ).toThrow(/Invalid static config default/);
    const [readonlyValid] = compileConfig({
      range: s.default(readonlyOrdered, { lower: 2, upper: 9 }),
    });
    expect(new SchemaRef(readonlyValid.graph).unpackJson(readonlyValid.defaultValue!)).toEqual({
      lower: 2,
      upper: 9,
    });
    const piped = valibot.pipe(
      valibot.pipe(
        valibot.object({ lower: s.u32(), upper: s.u32() }),
        valibot.check(({ lower, upper }) => lower < upper),
      ),
      valibot.check(({ upper }) => upper < 10),
    );
    for (const invalid of [
      { lower: 9, upper: 2 },
      { lower: 2, upper: 10 },
    ]) {
      expect(() => compileConfig({ range: s.default(piped, invalid) })).toThrow(
        /Invalid static config default/,
      );
    }
    const [pipedValid] = compileConfig({ range: s.default(piped, { lower: 2, upper: 9 }) });
    expect(new SchemaRef(pipedValid.graph).unpackJson(pipedValid.defaultValue!)).toEqual({
      lower: 2,
      upper: 9,
    });
    const EffectNode: any = EffectSchema.Struct({
      count: EffectSchema.Number.pipe(EffectSchema.greaterThan(10)),
      children: EffectSchema.Array(EffectSchema.suspend(() => EffectNode)),
    });
    const effect = EffectSchema.standardSchemaV1(EffectNode);
    for (const invalid of [
      { count: 1, children: [] },
      { count: 12, children: [{ count: 1, children: [] }] },
    ]) {
      expect(() => compileConfig({ node: s.default(effect, invalid) })).toThrow(
        /Invalid static config default/,
      );
    }
    expect(() =>
      compileConfig({ node: s.default(effect, { count: 12, children: [] }) }),
    ).not.toThrow();
    expect(() =>
      compileConfig({
        values: s.default(
          z.array(z.number()).overwrite(() => []),
          [2, 7],
        ),
      }),
    ).toThrow(/overwrites/);
    expect(() =>
      compileConfig({
        values: s.default(
          z.array(z.number()).refine(async () => true),
          [2, 7],
        ),
      }),
    ).toThrow(/asynchronous validation/);
  });

  it('exports independent static child defaults beside managed fields', () => {
    const [timeout, apiKey] = compileConfig({
      service: z.object({
        timeout: s.default(z.number(), 30),
        apiKey: s.secret(z.string()),
      }),
    });
    expect(timeout.path).toEqual(['service', 'timeout']);
    expect(new SchemaRef(timeout.graph).unpackJson(timeout.defaultValue!)).toBe(30);
    expect(apiKey.path).toEqual(['service', 'apiKey']);
    expect(apiKey.source).toBe('secret');
    expect(apiKey.defaultValue).toBeUndefined();
    expect(() =>
      compileConfig({
        service: s.default(z.object({ apiKey: s.secret(z.string()) }), { apiKey: 'secret' }),
      }),
    ).toThrow(/managed fields/);
  });

  it('validates defaults below optional managed groups', () => {
    for (const value of ['x', 'valid']) {
      const compile = () =>
        compileConfig({
          service: z
            .object({
              label: s.default(z.string().min(3), value),
              apiKey: s.secret(z.string()),
            })
            .optional(),
        });
      if (value === 'x') {
        expect(compile).toThrow(/Invalid static config default/);
      } else {
        const [label] = compile();
        expect(new SchemaRef(label.graph).unpackJson(label.defaultValue!)).toBe('valid');
      }
    }
  });

  it.each([
    [
      'Zod record',
      () =>
        z
          .record(z.string(), z.object({ count: s.u32() }))
          .refine((value) => Object.keys(value).length === 1),
    ],
    [
      'Zod 3 record',
      () =>
        z3
          .record(z3.string(), z3.object({ count: s.u32() as any }))
          .refine((value) => Object.keys(value).length === 1),
    ],
    [
      'Zod map',
      () => z.map(z.string(), z.object({ count: s.u32() })).refine((value) => value.size === 1),
    ],
    [
      'Zod 3 map',
      () =>
        z3
          .map(z3.string(), z3.object({ count: s.u32() as any }))
          .refine((value) => value.size === 1),
    ],
    [
      'Valibot record',
      () =>
        valibot.pipe(
          valibot.record(valibot.string(), valibot.object({ count: s.u32() })),
          valibot.minEntries(1),
          valibot.maxEntries(1),
        ),
    ],
    [
      'Valibot map',
      () =>
        valibot.pipe(
          valibot.map(valibot.string(), valibot.object({ count: s.u32() })),
          valibot.minSize(1),
          valibot.maxSize(1),
        ),
    ],
  ] as const)('validates %s collection constraints on static defaults', (_, schema) => {
    for (const invalid of [
      [],
      [
        ['first', { count: 2 }],
        ['second', { count: 7 }],
      ],
    ]) {
      expect(() => compileConfig({ value: s.default(schema(), invalid) })).toThrow(
        /Invalid static config default/,
      );
    }
    const value = [['first', { count: 2 }]];
    const [declaration] = compileConfig({ value: s.default(schema(), value) });
    expect(new SchemaRef(declaration.graph).unpackJson(declaration.defaultValue!)).toEqual(value);
  });

  it('validates scalar Effect defaults once', () => {
    let calls = 0;
    const schema = EffectSchema.standardSchemaV1(
      EffectSchema.String.pipe(EffectSchema.filter(() => ++calls === 1)),
    );
    const [declaration] = compileConfig({ value: s.default(schema, 'ready') });
    expect(declaration.codec.fromValue(declaration.defaultValue!)).toBe('ready');
    expect(calls).toBe(1);
    expect(() => compileConfig({ value: s.default(schema, 'ready') })).toThrow(
      /Invalid static config default/,
    );
    expect(calls).toBe(2);
  });

  it.each([
    [
      'Zod',
      (tag: () => boolean, payload: () => boolean) =>
        z.discriminatedUnion('kind', [
          z.object({ kind: z.literal('deliver').refine(tag), address: z.string().refine(payload) }),
          z.object({ kind: z.literal('idle') }),
        ]),
    ],
    [
      'Valibot',
      (tag: () => boolean, payload: () => boolean) =>
        valibot.variant('kind', [
          valibot.object({
            kind: valibot.pipe(valibot.literal('deliver'), valibot.check(tag)),
            address: valibot.pipe(valibot.string(), valibot.check(payload)),
          }),
          valibot.object({ kind: valibot.literal('idle') }),
        ]),
    ],
    [
      'ArkType',
      (tag: () => boolean, payload: () => boolean) =>
        type({ kind: "'deliver'", address: 'string' })
          .narrow(() => payload() && tag())
          .or({ kind: "'idle'" }),
    ],
    [
      'Effect',
      (tag: () => boolean, payload: () => boolean) =>
        EffectSchema.standardSchemaV1(
          EffectSchema.Union(
            EffectSchema.Struct({
              _tag: EffectSchema.Literal('deliver').pipe(EffectSchema.filter(tag)),
              address: EffectSchema.String.pipe(EffectSchema.filter(payload)),
            }),
            EffectSchema.Struct({ _tag: EffectSchema.Literal('idle') }),
          ),
        ),
    ],
  ] as const)('%s validates selected Variant tag and payload constraints once', (_, build) => {
    let allowed = false;
    const tag = vi.fn(() => allowed);
    const payload = vi.fn(() => true);
    const schema = build(tag, payload);
    const value = { deliver: { address: 'kept' } };
    expect(() => compileConfig({ value: s.default(schema, value) })).toThrow(
      /Invalid static config default/,
    );
    tag.mockClear();
    payload.mockClear();
    allowed = true;
    const [declaration] = compileConfig({ value: s.default(schema, value) });
    expect(new SchemaRef(declaration.graph).unpackJson(declaration.defaultValue!)).toEqual(value);
    expect(tag).toHaveBeenCalledTimes(1);
    expect(payload).toHaveBeenCalledTimes(1);
    tag.mockClear();
    payload.mockClear();
    allowed = false;
    expect(() => compileConfig({ value: s.default(schema, 'idle') })).not.toThrow();
    expect(tag).not.toHaveBeenCalled();
    expect(payload).not.toHaveBeenCalled();
  });

  it('rejects discriminator transforms without executing them', () => {
    const transform = vi.fn((value: string) => value);
    const schemas = [
      z.discriminatedUnion('kind', [
        z.object({ kind: z.literal('deliver').transform(transform), address: z.string() }),
        z.object({ kind: z.literal('idle') }),
      ]),
      valibot.variant('kind', [
        valibot.object({
          kind: valibot.pipe(valibot.literal('deliver'), valibot.transform(transform)),
          address: valibot.string(),
        }),
        valibot.object({ kind: valibot.literal('idle') }),
      ]),
    ];
    for (const schema of schemas) expect(() => compileConfig({ value: schema })).toThrow();
    expect(transform).not.toHaveBeenCalled();
  });

  it('validates refined discriminators of payloadless inferred sums', () => {
    const schema = z.discriminatedUnion('kind', [
      z.object({ kind: z.literal('a').refine(() => false) }),
      z.object({ kind: z.literal('b') }),
    ]);
    expect(() => compileConfig({ value: s.default(schema, 'a') })).toThrow(
      /Invalid static config default/,
    );
    const [declaration] = compileConfig({ value: s.default(schema, 'b') });
    expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual({ kind: 'b' });
  });

  it('validates refined Result arms and map keys and values in static defaults', () => {
    const result = s.result(z.string().min(3), z.number().positive());
    for (const invalid of [{ ok: 'x' }, { err: -1 }]) {
      expect(() => compileConfig({ value: s.default(result, invalid) })).toThrow(
        /Invalid static config default/,
      );
    }
    for (const valid of [{ ok: 'ready' }, { err: 2 }]) {
      expect(() => compileConfig({ value: s.default(result, valid) })).not.toThrow();
    }
    const record = z.record(
      z.string().min(3),
      z.object({ count: s.u32(), label: z.string().min(3) }),
    );
    for (const invalid of [
      [['x', { count: 2, label: 'ready' }]],
      [['valid', { count: 2, label: 'x' }]],
    ]) {
      expect(() => compileConfig({ value: s.default(record, invalid) })).toThrow(
        /Invalid static config default/,
      );
    }
    expect(() =>
      compileConfig({ value: s.default(record, [['valid', { count: 2, label: 'ready' }]]) }),
    ).not.toThrow();
  });

  it('preserves recursive definitions through collapsed Zod option wrappers', () => {
    const Node: z.ZodType = z.object({ child: z.lazy(() => Node) }).optional();
    for (const schema of [Node.optional(), Node.nullable().optional()]) {
      const [declaration] = compileConfig({ value: schema });
      expect(declaration.graph.root.body.tag).toBe('option');
      const value = { child: { child: undefined } };
      expect(declaration.codec.fromValue(declaration.codec.toValue(value))).toEqual(value);
      expect(declaration.codec.fromValue(declaration.codec.toValue(undefined))).toBeUndefined();
    }
  });

  it('retains checks on every collapsed Zod option wrapper', () => {
    const refined = z
      .string()
      .nullable()
      .refine((value) => value === null || value.length > 3);
    for (const schema of [refined.optional(), refined.optional().nullable().optional()]) {
      expect(() => compileConfig({ value: s.default(schema, 'x') })).toThrow(
        /Invalid static config default/,
      );
      const [declaration] = compileConfig({ value: s.default(schema, 'ready') });
      expect(declaration.graph.root.body.tag).toBe('option');
      expect(declaration.graph).toEqual(compileSchema(schema).graph);
      expect(declaration.codec.fromValue(declaration.defaultValue!)).toBe('ready');
      expect(() => compileConfig({ value: s.default(schema, null) })).not.toThrow();
    }
  });

  it('rejects transformations on every collapsed Zod option wrapper without running them', () => {
    const callback = vi.fn((value: string | null) => value?.trim() ?? null);
    const transformed = z.string().nullable().overwrite(callback);
    for (const schema of [transformed.optional(), transformed.optional().nullable().optional()]) {
      expect(() => compileConfig({ value: schema })).toThrow(/transformations|overwrites/);
      expect(() => compileSchema(schema)).not.toThrow();
    }
    expect(callback).not.toHaveBeenCalled();
  });

  it('retains checks and rejects opaque defaults on collapsed Valibot option wrappers', () => {
    const callback = vi.fn(() => 'default');
    const refined = valibot.optional(
      valibot.pipe(
        valibot.nullable(valibot.string()),
        valibot.check((value) => value === null || value.length > 3),
      ),
    );
    expect(() => compileConfig({ value: s.default(refined, 'x') })).toThrow(
      /Invalid static config default/,
    );
    expect(() => compileConfig({ value: s.default(refined, 'ready') })).not.toThrow();
    for (const inner of [
      valibot.nullable(valibot.string(), callback),
      valibot.fallback(valibot.nullable(valibot.string()), callback),
      valibot.pipe(valibot.nullable(valibot.string()), valibot.transform(callback)),
    ]) {
      expect(() => compileConfig({ value: valibot.optional(inner) })).toThrow(
        /opaque native config default|Nested config defaults|fallback|transformation/,
      );
    }
    expect(callback).not.toHaveBeenCalled();
  });

  it('preserves ArkType tuple wire slots while omitting absent native optional suffixes', () => {
    const schema = type(['string', 'number?', 'boolean?']);
    expect(schema.allows(['kept'])).toBe(true);
    expect(schema.allows(['kept', undefined])).toBe(false);
    for (const [wire, native] of [
      [['kept', null, null], ['kept']],
      [
        ['kept', 0, null],
        ['kept', 0],
      ],
      [
        ['kept', 23, false],
        ['kept', 23, false],
      ],
    ]) {
      const [declaration] = compileConfig({ value: s.default(schema, wire) });
      const ref = new SchemaRef(declaration.graph);
      expect(ref.unpackJson(declaration.defaultValue!)).toEqual(wire);
      expect(declaration.codec.fromValue(declaration.defaultValue!)).toEqual(native);
      expect(ref.unpackJson(declaration.codec.toValue(native))).toEqual(wire);
      vi.mocked(getConfigValue).mockReturnValue(schemaValueToWit(declaration.defaultValue!));
      expect(buildConfigAccessor(compileConfigTree({ value: schema })).value).toEqual(native);
    }
  });

  it('retains required and non-trailing ArkType tuple positions', () => {
    for (const [inner, value] of [
      ['number | undefined', undefined],
      ['number | null', null],
    ] as const) {
      const required = compileSchema(type(['string', inner]));
      expect(required.fromValue(required.toValue(['kept', value]))).toEqual(['kept', value]);
    }
    const [declaration] = compileConfig({ value: type(['string', 'number?', 'boolean?']) });
    expect(
      declaration.codec.fromValue(new SchemaRef(declaration.graph).packJson(['kept', null, false])),
    ).toEqual(['kept', undefined, false]);
  });

  it('reads the host value at the canonical path with no SDK-local default fallback', () => {
    const tree = compileConfigTree({ max_chars: s.default(z.number().optional(), 31) });
    const [declaration] = compileConfig({ max_chars: s.default(z.number().optional(), 31) });
    vi.mocked(getConfigValue).mockReturnValue(schemaValueToWit(declaration.codec.toValue(59)));
    const config = buildConfigAccessor(tree);
    expect(config.max_chars).toBe(59);
    expect(vi.mocked(getConfigValue).mock.lastCall?.[0]).toEqual(['maxChars']);
    vi.mocked(getConfigValue).mockReturnValue(
      schemaValueToWit(declaration.codec.toValue(undefined)),
    );
    expect(config.max_chars).toBeUndefined();
  });
});
