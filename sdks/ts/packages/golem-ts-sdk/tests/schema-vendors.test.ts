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

// Round-trip tests for the Valibot / ArkType / Effect Schema schema walkers. Each
// vendor library is a devDependency imported here (in test code only — the walker
// modules themselves never import the libraries). Importing a walker module has
// the side effect of registering its `SchemaWalker` with the adapter.

import { describe, it, expect } from 'vitest';
import { z } from 'zod';
import * as vb from 'valibot';
import { type as arkType } from 'arktype';
import { Schema } from 'effect';

import { compileSchema } from '../src/schema/adapter';
import { directSchemaValueFromWit, directSchemaValueToWit } from '../src/schema/public';
import { schemaValueFromWit, schemaValueToWit } from '../src/internal/schema-model';
import '../src/schema/valibot';
import '../src/schema/arktype';
import '../src/schema/effect';

const ark = (def: unknown) => arkType(def as never);

// ============================================================
// Valibot (vendor '~standard'.vendor === 'valibot')
// ============================================================

describe('Valibot walker', () => {
  it('reports the expected ~standard vendor', () => {
    expect(vb.string()['~standard'].vendor).toBe('valibot');
  });

  it('maps primitive schemas and round-trips values', () => {
    const str = compileSchema(vb.string());
    expect(str.graph.root.body.tag).toBe('string');
    expect(str.fromValue(str.toValue('hi'))).toBe('hi');

    const num = compileSchema(vb.number());
    expect(num.graph.root.body.tag).toBe('f64');
    expect(num.fromValue(num.toValue(5))).toBe(5);

    expect(compileSchema(vb.boolean()).graph.root.body.tag).toBe('bool');
    expect(compileSchema(vb.bigint()).graph.root.body.tag).toBe('s64');

    const big = compileSchema(vb.bigint());
    expect(big.fromValue(big.toValue(42n))).toBe(42n);
  });

  it('maps optional/nullable to option', () => {
    const opt = compileSchema(vb.optional(vb.number()));
    expect(opt.graph.root.body.tag).toBe('option');
    expect(opt.fromValue(opt.toValue(3))).toBe(3);
    expect(opt.fromValue(opt.toValue(undefined))).toBeUndefined();

    const nul = compileSchema(vb.nullable(vb.string()));
    expect(nul.graph.root.body.tag).toBe('option');
    expect(nul.fromValue(nul.toValue('x'))).toBe('x');
    expect(nul.fromValue(nul.toValue(null))).toBeNull();

    const nullish = compileSchema(vb.nullish(vb.string()));
    expect(nullish.fromValue(nullish.toValue(null))).toBeUndefined();

    const mixed = compileSchema(vb.optional(vb.nullable(vb.string())));
    expect(mixed.fromValue(mixed.toValue(null))).toBeUndefined();
  });

  it('maps arrays element-wise', () => {
    const arr = compileSchema(vb.array(vb.string()));
    expect(arr.graph.root.body.tag).toBe('list');
    expect(arr.fromValue(arr.toValue(['a', 'b']))).toEqual(['a', 'b']);
  });

  it('maps objects to records preserving field order', () => {
    const obj = compileSchema(vb.object({ x: vb.string(), y: vb.number() }));
    expect(obj.graph.root.body.tag).toBe('record');
    const fields = (obj.graph.root.body as { tag: 'record'; fields: { name: string }[] }).fields;
    expect(fields.map((f) => f.name)).toEqual(['x', 'y']);
    const value = { x: 'hi', y: 2 };
    expect(obj.fromValue(obj.toValue(value))).toEqual(value);
  });

  it('maps tuples element-wise', () => {
    const tup = compileSchema(vb.tuple([vb.string(), vb.number(), vb.boolean()]));
    expect(tup.graph.root.body.tag).toBe('tuple');
    const value = ['a', 1, true];
    expect(tup.fromValue(tup.toValue(value))).toEqual(value);
  });

  it('maps picklist to enum by case index', () => {
    const en = compileSchema(vb.picklist(['red', 'green', 'blue']));
    expect(en.graph.root.body).toMatchObject({ tag: 'enum', cases: ['red', 'green', 'blue'] });
    expect(en.toValue('green')).toEqual({ tag: 'enum', caseIndex: 1 });
    expect(en.fromValue({ tag: 'enum', caseIndex: 2 })).toBe('blue');
  });

  it('maps a literal to its base primitive', () => {
    const lit = compileSchema(vb.literal('ok'));
    expect(lit.graph.root.body.tag).toBe('string');
    expect(lit.fromValue(lit.toValue('ok'))).toBe('ok');
  });

  it('maps record to a map node', () => {
    const rec = compileSchema(vb.record(vb.string(), vb.number()));
    expect(rec.graph.root.body.tag).toBe('map');
    const value = { a: 1, b: 2 };
    expect(rec.fromValue(rec.toValue(value))).toEqual(value);
  });

  it('maps map to a map node (arbitrary keys)', () => {
    const m = compileSchema(vb.map(vb.string(), vb.number()));
    expect(m.graph.root.body.tag).toBe('map');
    const value = new Map([
      ['a', 1],
      ['b', 2],
    ]);
    expect(m.fromValue(m.toValue(value))).toEqual(value);
  });

  it('maps a discriminated variant to a WIT variant', () => {
    const variant = compileSchema(
      vb.variant('kind', [
        vb.object({ kind: vb.literal('a'), x: vb.string() }),
        vb.object({ kind: vb.literal('b'), y: vb.number() }),
      ]),
    );
    expect(variant.graph.root.body.tag).toBe('variant');
    const a = { kind: 'a', x: 'hi' };
    const b = { kind: 'b', y: 7 };
    expect(variant.toValue(a)).toMatchObject({ tag: 'variant', caseIndex: 0 });
    expect(variant.fromValue(variant.toValue(a))).toEqual(a);
    expect(variant.fromValue(variant.toValue(b))).toEqual(b);
  });

  it('rejects unnamed primitive sums', () => {
    expect(() => compileSchema(vb.union([vb.string(), vb.number(), vb.boolean()]))).toThrow(
      /explicit|names/,
    );
  });
});

// ============================================================
// ArkType (vendor '~standard'.vendor === 'arktype')
// ============================================================

describe('ArkType walker', () => {
  it('reports the expected ~standard vendor', () => {
    expect(arkType('string')['~standard'].vendor).toBe('arktype');
  });

  it('maps primitive schemas and round-trips values', () => {
    const str = compileSchema(ark('string'));
    expect(str.graph.root.body.tag).toBe('string');
    expect(str.fromValue(str.toValue('hi'))).toBe('hi');

    const num = compileSchema(ark('number'));
    expect(num.graph.root.body.tag).toBe('f64');
    expect(num.fromValue(num.toValue(5))).toBe(5);

    const bool = compileSchema(ark('boolean'));
    expect(bool.graph.root.body.tag).toBe('bool');
    expect(bool.fromValue(bool.toValue(true))).toBe(true);

    const big = compileSchema(ark('bigint'));
    expect(big.graph.root.body.tag).toBe('s64');
    expect(big.fromValue(big.toValue(42n))).toBe(42n);
  });

  it('maps optional/nullable to option', () => {
    const opt = compileSchema(ark('string | undefined'));
    expect(opt.graph.root.body.tag).toBe('option');
    expect(opt.fromValue(opt.toValue('x'))).toBe('x');
    expect(opt.fromValue(opt.toValue(undefined))).toBeUndefined();

    const nul = compileSchema(ark('number | null'));
    expect(nul.graph.root.body.tag).toBe('option');
    expect(nul.fromValue(nul.toValue(3))).toBe(3);
    expect(nul.fromValue(nul.toValue(null))).toBeNull();

    const nullish = compileSchema(ark('number | null | undefined'));
    expect(nullish.fromValue(nullish.toValue(null))).toBeUndefined();
  });

  it('maps arrays element-wise', () => {
    const arr = compileSchema(ark('string[]'));
    expect(arr.graph.root.body.tag).toBe('list');
    expect(arr.fromValue(arr.toValue(['a', 'b']))).toEqual(['a', 'b']);
  });

  it('maps objects to records and round-trips', () => {
    const obj = compileSchema(ark({ x: 'string', y: 'number' }));
    expect(obj.graph.root.body.tag).toBe('record');
    const fields = (obj.graph.root.body as { tag: 'record'; fields: { name: string }[] }).fields;
    // ArkType sorts required keys; x precedes y here regardless.
    expect(fields.map((f) => f.name).sort()).toEqual(['x', 'y']);
    const value = { x: 'hi', y: 2 };
    expect(obj.fromValue(obj.toValue(value))).toEqual(value);
  });

  it('maps an object with an optional property to a record with an option field', () => {
    const obj = compileSchema(ark({ a: 'string', 'b?': 'number' }));
    expect(obj.graph.root.body.tag).toBe('record');
    const full = { a: 'hi', b: 2 };
    expect(obj.fromValue(obj.toValue(full))).toEqual(full);
    const partial = { a: 'hi' };
    expect(obj.fromValue(obj.toValue(partial))).toEqual(partial);
  });

  it('maps tuples element-wise', () => {
    const tup = compileSchema(ark(['string', 'number', 'boolean']));
    expect(tup.graph.root.body.tag).toBe('tuple');
    const value = ['a', 1, true];
    expect(tup.fromValue(tup.toValue(value))).toEqual(value);
  });

  it('preserves omitted optional tuple suffixes through both codecs', () => {
    const tuple = ['string', 'number?', 'boolean?'];
    for (const schema of [ark(tuple), ark({ value: tuple })]) {
      const codec = compileSchema(schema);
      for (const native of [
        ['kept'],
        ['kept', 0],
        ['kept', 23, false],
        ['kept', undefined, false],
      ]) {
        const value = codec.fields ? { value: native } : native;
        const model = codec.toValue(value);
        expect(codec.fromValue(model)).toEqual(value);
        expect(directSchemaValueFromWit(codec, schemaValueToWit(model))).toEqual(value);
        expect(schemaValueFromWit(directSchemaValueToWit(codec, value))).toEqual(model);
      }
    }
    const required = compileSchema(ark(['string', 'number | undefined']));
    const value = ['kept', undefined];
    expect(directSchemaValueFromWit(required, directSchemaValueToWit(required, value))).toEqual(
      value,
    );
  });

  it('maps a string-literal union in ArkType native order', () => {
    const codec = compileSchema(ark("'red' | 'green' | 'blue'"));
    expect(codec.graph.root.body).toEqual({ tag: 'enum', cases: ['blue', 'green', 'red'] });
    expect(codec.fromValue(codec.toValue('green'))).toBe('green');
  });

  it('maps a single literal to its base primitive', () => {
    const lit = compileSchema(ark("'ok'"));
    expect(lit.graph.root.body.tag).toBe('string');
    expect(lit.fromValue(lit.toValue('ok'))).toBe('ok');
  });

  it('maps an index-signature object to a map node', () => {
    const rec = compileSchema(ark({ '[string]': 'number' }));
    expect(rec.graph.root.body.tag).toBe('map');
    const value = { a: 1, b: 2 };
    expect(rec.fromValue(rec.toValue(value))).toEqual(value);
  });

  it('rejects unnamed primitive sums', () => {
    expect(() => compileSchema(ark('string | number'))).toThrow(/explicit|names/);
  });
});

// ============================================================
// Effect Schema (vendor '~standard'.vendor === 'effect')
// ============================================================

// Effect's own `Schema.standardSchemaV1(...)` returns a *function* (it carries
// `~standard` + `.ast`), but the adapter dispatches only on object Standard
// Schema values. The effect entry point therefore exposes an object-form
// Standard Schema: a plain object carrying the same `~standard` props plus the
// schema `.ast` the walker reads. We reproduce that thin facade here.
const std = <A, I>(schema: Schema.Schema<A, I>) => {
  const fnForm = Schema.standardSchemaV1(schema);
  return { '~standard': fnForm['~standard'], ast: schema.ast };
};

describe('nullish option mapping', () => {
  it.each([
    ['Zod nullish', z.string().nullish()],
    ['Zod nullable then optional', z.string().nullable().optional()],
    ['Zod optional then nullable', z.string().optional().nullable()],
    ['Valibot nullish', vb.nullish(vb.string())],
    ['Valibot nullable then optional', vb.optional(vb.nullable(vb.string()))],
    ['Valibot optional then nullable', vb.nullable(vb.optional(vb.string()))],
    ['Valibot nullable then undefinedable', vb.undefinedable(vb.nullable(vb.string()))],
    ['Valibot optional then nullish', vb.nullish(vb.optional(vb.string()))],
    ['ArkType nullish', ark('string | null | undefined')],
    ['Effect nullish', std(Schema.Union(Schema.String, Schema.Null, Schema.Undefined))],
  ] as const)('maps %s to one option', (_name, schema) => {
    const codec = compileSchema(schema);
    expect(codec.graph.root.body).toEqual({
      tag: 'option',
      element: expect.objectContaining({ body: expect.objectContaining({ tag: 'string' }) }),
    });
    for (const input of [null, undefined, 'present']) {
      expect(codec.fromValue(codec.toValue(input))).toBe(input ?? undefined);
      // Direct encoding requires the canonical native output, not fresh input.
      const output = input ?? undefined;
      expect(directSchemaValueFromWit(codec, directSchemaValueToWit(codec, output))).toBe(output);
    }
  });

  it.each([
    ['Zod optional', z.string().optional().optional(), undefined],
    ['Zod nullable', z.string().nullable().nullable(), null],
    ['Valibot optional', vb.optional(vb.optional(vb.string())), undefined],
    ['Valibot nullable', vb.nullable(vb.nullable(vb.string())), null],
    ['Valibot undefinedable', vb.optional(vb.undefinedable(vb.string())), undefined],
  ] as const)('collapses repeated %s wrappers without changing absence', (_name, schema, none) => {
    const codec = compileSchema(schema);
    expect(codec.graph.root.body).toEqual({
      tag: 'option',
      element: expect.objectContaining({ body: expect.objectContaining({ tag: 'string' }) }),
    });
    for (const input of [none, 'present']) {
      expect(codec.fromValue(codec.toValue(input))).toBe(input);
      expect(directSchemaValueFromWit(codec, directSchemaValueToWit(codec, input))).toBe(input);
    }
  });
});

describe('declared record fields', () => {
  it.each([
    ['Zod', z.object({ note: z.string().optional() }), true],
    ['Valibot', vb.object({ note: vb.optional(vb.string()) }), true],
    ['ArkType', ark({ 'note?': 'string' }), false],
    ['Effect', std(Schema.Struct({ note: Schema.optional(Schema.String) })), false],
  ] as const)('preserves %s optional-field presence in both codecs', (_vendor, schema, present) => {
    const codec = compileSchema(schema);
    for (const input of [{}, { note: undefined }, { note: 'own' }]) {
      for (const output of [
        codec.fromValue(codec.toValue(input)),
        directSchemaValueFromWit(codec, directSchemaValueToWit(codec, input)),
      ]) {
        expect(Object.hasOwn(output as object, 'note')).toBe(present || input.note !== undefined);
        expect(output).toEqual(input);
      }
    }
  });

  it('preserves prototype-declared Effect tagged-variant payloads', () => {
    const codec = compileSchema(
      std(
        Schema.Union(
          Schema.Struct({ _tag: Schema.Literal('Ready'), name: Schema.String }),
          Schema.Struct({ _tag: Schema.Literal('Empty') }),
        ),
      ),
    );
    class Input {
      get _tag() {
        return 'Ready' as const;
      }
      get name() {
        return 'Alice';
      }
      get unrelated() {
        throw new Error('undeclared getter');
      }
    }
    expect(codec.fromValue(codec.toValue(new Input()))).toStrictEqual({
      _tag: 'Ready',
      name: 'Alice',
    });
  });

  it.each([
    ['Zod', z.object({ name: z.string() })],
    ['Valibot', vb.object({ name: vb.string() })],
    ['ArkType', ark({ name: 'string' })],
    ['Effect', std(Schema.Struct({ name: Schema.String }))],
  ] as const)('reads declared getters without copying the prototype in %s', (_vendor, schema) => {
    class Input {
      get name() {
        return 'Alice';
      }
      get unrelated() {
        throw new Error('undeclared getter');
      }
    }
    const codec = compileSchema(schema);
    const input = new Input();
    expect(codec.fromValue(codec.toValue(input))).toEqual({ name: 'Alice' });
    const decoded = directSchemaValueFromWit(codec, directSchemaValueToWit(codec, input));
    expect(decoded).toEqual({ name: 'Alice' });
    expect(Object.getPrototypeOf(decoded)).toBe(Object.prototype);
  });

  it.each([
    ['Zod', z.object({ constructor: z.string().optional(), ['__proto__']: z.string() })],
    ['Valibot', vb.object({ constructor: vb.optional(vb.string()), ['__proto__']: vb.string() })],
    [
      'Effect',
      std(
        Schema.Struct({
          constructor: Schema.optional(Schema.String),
          ['__proto__']: Schema.String,
        }),
      ),
    ],
  ] as const)(
    'ignores ambient fields and preserves an explicit __proto__ in %s',
    (_vendor, schema) => {
      const codec = compileSchema(schema);
      const input = { ['__proto__']: 'own' };
      for (const output of [
        codec.fromValue(codec.toValue(input)),
        directSchemaValueFromWit(codec, directSchemaValueToWit(codec, input)),
      ]) {
        expect(output).toEqual({ constructor: undefined, ['__proto__']: 'own' });
        expect(Object.hasOwn(output as object, '__proto__')).toBe(true);
        expect(Object.getPrototypeOf(output)).toBe(Object.prototype);
      }
    },
  );
});

describe('Effect Schema walker', () => {
  it('rejects transformations rather than encoding native outputs as their input type', () => {
    expect(() => compileSchema(std(Schema.NumberFromString))).toThrow(
      /transformations are not supported/,
    );
  });

  it('reports the expected ~standard vendor', () => {
    expect(std(Schema.String)['~standard'].vendor).toBe('effect');
  });

  it('maps primitive schemas and round-trips values', () => {
    const str = compileSchema(std(Schema.String));
    expect(str.graph.root.body.tag).toBe('string');
    expect(str.fromValue(str.toValue('hi'))).toBe('hi');

    const num = compileSchema(std(Schema.Number));
    expect(num.graph.root.body.tag).toBe('f64');
    expect(num.fromValue(num.toValue(5))).toBe(5);

    expect(compileSchema(std(Schema.Boolean)).graph.root.body.tag).toBe('bool');

    const big = compileSchema(std(Schema.BigIntFromSelf));
    expect(big.graph.root.body.tag).toBe('s64');
    expect(big.fromValue(big.toValue(42n))).toBe(42n);
  });

  it('maps NullOr/UndefinedOr to option', () => {
    const opt = compileSchema(std(Schema.UndefinedOr(Schema.Number)));
    expect(opt.graph.root.body.tag).toBe('option');
    expect(opt.fromValue(opt.toValue(3))).toBe(3);
    expect(opt.fromValue(opt.toValue(undefined))).toBeUndefined();

    const nul = compileSchema(std(Schema.NullOr(Schema.String)));
    expect(nul.graph.root.body.tag).toBe('option');
    expect(nul.fromValue(nul.toValue('x'))).toBe('x');
    expect(nul.fromValue(nul.toValue(null))).toBeNull();

    const nullish = compileSchema(std(Schema.Union(Schema.String, Schema.Null, Schema.Undefined)));
    expect(nullish.fromValue(nullish.toValue(null))).toBeUndefined();
  });

  it('maps arrays element-wise', () => {
    const arr = compileSchema(std(Schema.Array(Schema.String)));
    expect(arr.graph.root.body.tag).toBe('list');
    expect(arr.fromValue(arr.toValue(['a', 'b']))).toEqual(['a', 'b']);
  });

  it('maps structs to records preserving field order', () => {
    const obj = compileSchema(std(Schema.Struct({ x: Schema.String, y: Schema.Number })));
    expect(obj.graph.root.body.tag).toBe('record');
    const fields = (obj.graph.root.body as { tag: 'record'; fields: { name: string }[] }).fields;
    expect(fields.map((f) => f.name)).toEqual(['x', 'y']);
    const value = { x: 'hi', y: 2 };
    expect(obj.fromValue(obj.toValue(value))).toEqual(value);
  });

  it('maps an optional struct property to an option field', () => {
    const obj = compileSchema(
      std(Schema.Struct({ a: Schema.String, b: Schema.optional(Schema.Number) })),
    );
    expect(obj.graph.root.body.tag).toBe('record');
    expect(obj.fromValue(obj.toValue({ a: 'hi', b: 2 }))).toEqual({ a: 'hi', b: 2 });
    expect(obj.fromValue(obj.toValue({ a: 'hi' }))).toEqual({ a: 'hi' });
  });

  it('maps tuples element-wise', () => {
    const tup = compileSchema(std(Schema.Tuple(Schema.String, Schema.Number, Schema.Boolean)));
    expect(tup.graph.root.body.tag).toBe('tuple');
    const value = ['a', 1, true];
    expect(tup.fromValue(tup.toValue(value))).toEqual(value);
  });

  it('maps a string-literal union to an enum', () => {
    const en = compileSchema(std(Schema.Literal('red', 'green', 'blue')));
    expect(en.graph.root.body).toMatchObject({ tag: 'enum', cases: ['red', 'green', 'blue'] });
    expect(en.toValue('green')).toEqual({ tag: 'enum', caseIndex: 1 });
    expect(en.fromValue({ tag: 'enum', caseIndex: 2 })).toBe('blue');
  });

  it('maps a single literal to its base primitive', () => {
    const lit = compileSchema(std(Schema.Literal('ok')));
    expect(lit.graph.root.body.tag).toBe('string');
    expect(lit.fromValue(lit.toValue('ok'))).toBe('ok');
  });

  it('maps native Enums to an enum node', () => {
    enum Color {
      Red = 'red',
      Green = 'green',
    }
    const en = compileSchema(std(Schema.Enums(Color)));
    expect(en.graph.root.body.tag).toBe('enum');
    expect(en.fromValue(en.toValue(Color.Green))).toBe(Color.Green);
  });

  it('maps a Record to a map node', () => {
    const rec = compileSchema(std(Schema.Record({ key: Schema.String, value: Schema.Number })));
    expect(rec.graph.root.body.tag).toBe('map');
    const value = { a: 1, b: 2 };
    expect(rec.fromValue(rec.toValue(value))).toEqual(value);
  });

  it('maps a tagged union to a WIT variant', () => {
    const A = Schema.Struct({ _tag: Schema.Literal('a'), x: Schema.String });
    const B = Schema.Struct({ _tag: Schema.Literal('b'), y: Schema.Number });
    const variant = compileSchema(std(Schema.Union(A, B)));
    expect(variant.graph.root.body.tag).toBe('variant');
    const a = { _tag: 'a', x: 'hi' };
    const b = { _tag: 'b', y: 7 };
    expect(variant.toValue(a)).toMatchObject({ tag: 'variant', caseIndex: 0 });
    expect(variant.fromValue(variant.toValue(a))).toEqual(a);
    expect(variant.fromValue(variant.toValue(b))).toEqual(b);
  });

  it('rejects unnamed primitive sums', () => {
    expect(() =>
      compileSchema(std(Schema.Union(Schema.String, Schema.Number, Schema.Boolean))),
    ).toThrow(/explicit|names/);
  });
});
