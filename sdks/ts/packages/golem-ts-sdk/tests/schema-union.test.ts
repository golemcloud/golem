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

import { describe, expect, it } from 'vitest';
import { z } from 'zod';
import { z as z3 } from 'zod3';
import * as vb from 'valibot';
import { type } from 'arktype';
import { compileSchema } from '../src/schema/adapter';
import { s } from '../src/schema/markers';
import { directSchemaValueFromWit, directSchemaValueToWit, SchemaRef } from '../src/schema/public';
import '../src/schema/valibot';
import '../src/schema/arktype';

describe('explicit sum identity', () => {
  it.each([
    ['Zod', z.union([z.literal('enabled'), z.literal('disabled')])],
    ['Zod 3', z3.union([z3.literal('enabled'), z3.literal('disabled')])],
    ['Valibot', vb.union([vb.literal('enabled'), vb.literal('disabled')])],
  ] as const)('infers Enum for %s string-literal unions', (_vendor, schema) => {
    const codec = compileSchema(schema);
    expect(codec.graph.root.body).toEqual({ tag: 'enum', cases: ['enabled', 'disabled'] });
    const ref = new SchemaRef(codec.graph);
    for (const [literal, caseIndex] of [
      ['enabled', 0],
      ['disabled', 1],
    ] as const) {
      const wire = { tag: 'enum' as const, caseIndex };
      expect(codec.toValue(literal)).toEqual(wire);
      expect(codec.fromValue(wire)).toBe(literal);
      expect(ref.unpackJson(wire)).toBe(literal);
      expect(ref.packJson(literal)).toEqual(wire);
    }
  });

  it('rejects unnamed sums rather than guessing a case', () => {
    expect(() => compileSchema(z.union([z.string(), z.number()]))).toThrow(/explicit|names/);
  });
  it('keeps enum wire indices stable when the caller mutates its case names', () => {
    const names = ['disabled', 'enabled'];
    const schema = s.enum(names);
    names.reverse();
    const codec = compileSchema(schema);
    names.push('other');
    expect(codec.graph.root.body).toEqual({ tag: 'enum', cases: ['disabled', 'enabled'] });
    expect(codec.toValue('enabled')).toEqual({ tag: 'enum', caseIndex: 1 });
    expect(codec.fromValue({ tag: 'enum', caseIndex: 0 })).toBe('disabled');
    expect(schema['~standard'].validate('other')).toHaveProperty('issues');
    expect(() => codec.toValue('other')).toThrow();
    expect(() => codec.fromValue({ tag: 'enum', caseIndex: 2 })).toThrow();
  });

  it('reads declared Variant getters but ignores ambient selectors and payloads', () => {
    const schema = s.variant({ off: undefined, count: s.s32(), maybe: s.option(s.s32()) });
    const codec = compileSchema(schema);
    class Count {
      get tag() {
        return 'count' as const;
      }
      get val() {
        return 7;
      }
    }
    expect(schema['~standard'].validate(new Count())).toEqual({ value: { tag: 'count', val: 7 } });
    expect(codec.toValue(new Count())).toEqual({
      tag: 'variant',
      caseIndex: 1,
      payload: { tag: 's32', value: 7 },
    });
    for (const [name, value] of [
      ['tag', 'off'],
      ['val', 42],
    ] as const) {
      const original = Object.getOwnPropertyDescriptor(Object.prototype, name);
      try {
        Object.defineProperty(Object.prototype, name, { configurable: true, value });
        if (name === 'tag') {
          expect(schema['~standard'].validate({})).toHaveProperty('issues');
          expect(() => codec.toValue({})).toThrow();
        } else {
          expect(schema['~standard'].validate({ tag: 'off' })).toEqual({ value: { tag: 'off' } });
          expect(codec.toValue({ tag: 'off' })).toEqual({ tag: 'variant', caseIndex: 0 });
          expect(schema['~standard'].validate({ tag: 'count' })).toHaveProperty('issues');
          expect(codec.toValue({ tag: 'maybe' })).toEqual({
            tag: 'variant',
            caseIndex: 2,
            payload: { tag: 'option' },
          });
        }
      } finally {
        if (original) Object.defineProperty(Object.prototype, name, original);
        else Reflect.deleteProperty(Object.prototype, name);
      }
    }
  });

  it('retains different case identities with the same payload type', () => {
    const codec = compileSchema(s.variant({ first: s.s32(), second: s.s32() }));
    expect(codec.toValue({ tag: 'second', val: 7 })).toEqual({
      tag: 'variant',
      caseIndex: 1,
      payload: { tag: 's32', value: 7 },
    });
    expect(codec.fromValue(codec.toValue({ tag: 'first', val: 7 }))).toEqual({
      tag: 'first',
      val: 7,
    });
  });
  it('keeps explicit Enum and Variant distinct and rejects malformed payloads', () => {
    const variant = compileSchema(s.variant({ disabled: undefined, enabled: s.s32() }));
    const enumeration = compileSchema(s.enum(['disabled', 'enabled']));
    expect(() => variant.fromValue({ tag: 'enum', caseIndex: 0 })).toThrow();
    expect(() => enumeration.fromValue({ tag: 'variant', caseIndex: 0 })).toThrow();
    expect(() => variant.fromValue({ tag: 'variant', caseIndex: 1 })).toThrow();
    expect(() =>
      variant.fromValue({
        tag: 'variant',
        caseIndex: 0,
        payload: { tag: 's32', value: 1 },
      }),
    ).toThrow();
    for (const caseIndex of [-1, 0.5, 2, NaN]) {
      expect(() => variant.fromValue({ tag: 'variant', caseIndex })).toThrow();
      expect(() => enumeration.fromValue({ tag: 'enum', caseIndex })).toThrow();
    }
    expect(enumeration.fromValue(enumeration.toValue('enabled'))).toBe('enabled');
  });
  it.each(
    (['before', 'after'] as const).flatMap((timing) =>
      (['array', 'tag', 'schema', 'rule', 'rule-value', 'payload'] as const).map(
        (mutation) => [timing, mutation] as const,
      ),
    ),
  )('owns Union descriptors mutated %s compilation (%s)', (timing, mutation) => {
    const rule = { tag: 'field-equals' as const, val: { fieldName: 'kind', literal: 'ready' } };
    const branch = {
      tag: 'ready',
      schema: z.object({ kind: z.literal('ready') }),
      discriminator: rule,
    };
    const branches = [branch];
    const schema = s.union(branches);
    const compiled = timing === 'after' ? compileSchema(schema) : undefined;
    switch (mutation) {
      case 'array':
        branches.splice(0);
        break;
      case 'tag':
        branch.tag = 'other';
        break;
      case 'schema':
        branch.schema = z.object({ kind: z.literal('ready').refine(() => false) });
        break;
      case 'rule':
        branch.discriminator = { ...rule, val: { fieldName: 'other', literal: 'other' } };
        break;
      case 'rule-value':
        rule.val = { fieldName: 'other', literal: 'other' };
        break;
      case 'payload':
        rule.val.fieldName = 'other';
        rule.val.literal = 'other';
        break;
    }
    const codec = compiled ?? compileSchema(schema);
    const input = { kind: 'ready' };
    const wire = {
      tag: 'union' as const,
      unionTag: 'ready',
      body: { tag: 'record' as const, fields: [{ tag: 'string' as const, value: 'ready' }] },
    };
    expect(schema['~standard'].validate(input)).toEqual({ value: input });
    expect(codec.graph.root.body).toMatchObject({
      tag: 'union',
      branches: [
        {
          tag: 'ready',
          discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'ready' } },
        },
      ],
    });
    expect(codec.toValue(input)).toEqual(wire);
    expect(codec.fromValue(wire)).toEqual(input);
    expect(() => codec.fromValue({ ...wire, unionTag: 'other' })).toThrow();
    expect(new SchemaRef(codec.graph).packJson(input)).toEqual(wire);
  });
  it.each(['before', 'after'] as const)(
    'owns scalar Union rules mutated %s compilation',
    (timing) => {
      const rule = { tag: 'prefix' as const, val: 'https:' };
      const branch = { tag: 'link', schema: z.url(), discriminator: rule };
      const schema = s.union([branch]);
      const compiled = timing === 'after' ? compileSchema(schema) : undefined;
      branch.tag = 'other';
      rule.val = 'http:';
      const codec = compiled ?? compileSchema(schema);
      const input = 'https://example.org';
      const wire = {
        tag: 'union' as const,
        unionTag: 'link',
        body: { tag: 'string' as const, value: input },
      };
      expect(codec.toValue(input)).toEqual(wire);
      expect(codec.fromValue(wire)).toBe(input);
      expect(schema['~standard'].validate(input)).toEqual({ value: input });
      expect(new SchemaRef(codec.graph).packJson(input)).toEqual(wire);
    },
  );
  it('validates the Union discriminator before accepting an unwrapped body', () => {
    expect(() =>
      compileSchema(
        s.union([
          { tag: 'mail', schema: z.string(), discriminator: { tag: 'prefix', val: 'mail:' } },
          { tag: 'queue', schema: z.string(), discriminator: { tag: 'suffix', val: '.queue' } },
        ]),
      ),
    ).toThrow(/union-ambiguous-discriminators/);
    const schema = s.union([
      { tag: 'mail', schema: z.string(), discriminator: { tag: 'prefix', val: 'mail:' } },
      { tag: 'queue', schema: z.string(), discriminator: { tag: 'prefix', val: 'queue:' } },
    ]);
    const codec = compileSchema(schema);
    for (const input of ['unknown', 'jobs.queue']) {
      expect(schema['~standard'].validate(input)).toHaveProperty('issues');
      expect(() => codec.toValue(input)).toThrow(/exactly one/);
    }
    expect(schema['~standard'].validate('mail:ops')).toEqual({ value: 'mail:ops' });
    expect(() =>
      codec.fromValue({
        tag: 'union',
        unionTag: 'queue',
        body: { tag: 'string', value: 'mail:ops' },
      }),
    ).toThrow();
  });

  it('preserves vendor validation output for an explicit Union', () => {
    const schema = s.union([
      { tag: 'mail', schema: z.string().trim(), discriminator: { tag: 'prefix', val: 'mail:' } },
    ]);
    expect(schema['~standard'].validate('  mail:ops  ')).toEqual({ value: 'mail:ops' });
  });

  it('infers ArkType sums in native order and permits explicit ordered cases', () => {
    const inferredEnum = compileSchema(type("'zeta' | 'alpha'"));
    expect(inferredEnum.graph.root.body).toEqual({ tag: 'enum', cases: ['alpha', 'zeta'] });
    const inferredVariant = compileSchema(
      type({ kind: "'zeta'", n: 'number' }).or({ kind: "'alpha'", s: 'string' }),
    );
    expect(inferredVariant.graph.root.body.tag).toBe('variant');
    const ref = new SchemaRef(inferredVariant.graph);
    for (const input of [
      { kind: 'zeta', n: 7 },
      { kind: 'alpha', s: 'hi' },
    ]) {
      const value = inferredVariant.toValue(input);
      expect(inferredVariant.fromValue(value)).toEqual(input);
      expect(ref.unpackJson(value)).toEqual(
        input.kind === 'zeta' ? { zeta: { n: 7 } } : { alpha: { s: 'hi' } },
      );
    }
    const variant = compileSchema(s.variant({ zeta: type('number'), alpha: type('string') }));
    expect(variant.toValue({ tag: 'zeta', val: 7 })).toEqual({
      tag: 'variant',
      caseIndex: 0,
      payload: { tag: 'f64', value: 7 },
    });
    const enumeration = compileSchema(s.enum(['zeta', 'alpha']));
    expect(enumeration.toValue('alpha')).toEqual({ tag: 'enum', caseIndex: 1 });
  });

  it.each(['constructor', 'toString', 'hasOwnProperty'])(
    'matches only own properties for the Union discriminator %s',
    (name) => {
      const codec = compileSchema(
        s.union([
          {
            tag: 'present',
            schema: s.record({ [name]: z.string() }),
            discriminator: { tag: 'field-equals', val: { fieldName: name } },
          },
          {
            tag: 'absent',
            schema: s.record({ id: z.string() }),
            discriminator: { tag: 'field-absent', val: name },
          },
        ]),
      );
      for (const [input, tag] of [
        [{ id: 'plain' }, 'absent'],
        [{ [name]: 'own' }, 'present'],
      ] as const) {
        const wire = codec.toValue(input);
        expect(wire).toMatchObject({ tag: 'union', unionTag: tag });
        expect(codec.fromValue(wire)).toEqual(input);
      }
    },
  );

  it('validates omitted optional record fields without accepting missing or extra fields', () => {
    const schema = s.record({ name: z.string(), note: z.string().optional() });
    expect(schema['~standard'].validate({ name: 'x' })).toEqual({
      value: { name: 'x', note: undefined },
    });
    for (const input of [{ note: 'missing name' }, { name: 'x', extra: true }, { name: 7 }]) {
      expect(schema['~standard'].validate(input)).toHaveProperty('issues');
    }
    const input = Object.assign(Object.create({ note: 'inherited' }), { name: 'x' });
    expect(schema['~standard'].validate(input)).toEqual({
      value: { name: 'x', note: 'inherited' },
    });
    expect(compileSchema(schema).toValue(input)).toEqual({
      tag: 'record',
      fields: [
        { tag: 'string', value: 'x' },
        { tag: 'option', value: { tag: 'string', value: 'inherited' } },
      ],
    });
    const codec = compileSchema(schema);
    expect(directSchemaValueFromWit(codec, directSchemaValueToWit(codec, input))).toEqual({
      name: 'x',
      note: 'inherited',
    });
  });

  it.each(['constructor', 'toString'])(
    'accepts an omitted optional record field named %s',
    (name) => {
      const schema = s.record({ [name]: z.string().optional() });
      expect(schema['~standard'].validate({})).toEqual({ value: { [name]: undefined } });
      expect(compileSchema(schema).toValue({})).toEqual({
        tag: 'record',
        fields: [{ tag: 'option' }],
      });
      const codec = compileSchema(schema);
      expect(directSchemaValueFromWit(codec, directSchemaValueToWit(codec, {}))).toEqual({
        [name]: undefined,
      });
    },
  );

  it('preserves an optional discriminator field omitted by ArkType decoding', () => {
    const body = type({ 'timeout?': 'number' });
    const schema = s.union([
      {
        tag: 'configured',
        schema: body,
        discriminator: { tag: 'field-equals', val: { fieldName: 'timeout' } },
      },
    ]);
    const codec = compileSchema(schema);
    const ref = new SchemaRef(codec.graph);
    const wire = {
      tag: 'union' as const,
      unionTag: 'configured',
      body: { tag: 'record' as const, fields: [{ tag: 'option' as const }] },
    };
    expect(codec.toValue({ timeout: undefined })).toEqual(wire);
    expect(ref.packJson({ timeout: null })).toEqual(wire);
    for (const timeout of [undefined, 0]) {
      const input = { timeout };
      const decoded = codec.fromValue(codec.toValue(input));
      expect(decoded).toEqual(input);
      expect(Object.hasOwn(decoded as object, 'timeout')).toBe(true);
      expect(codec.toValue(decoded)).toEqual(codec.toValue(input));
      if (timeout === undefined)
        expect(schema['~standard'].validate(input)).toHaveProperty('issues');
      else expect(schema['~standard'].validate(input)).toEqual({ value: input });
    }
    expect(codec.fromValue(ref.packJson({ timeout: null }))).toEqual({ timeout: undefined });
    expect(() => codec.toValue({})).toThrow(/exactly one discriminator/);
    expect(schema['~standard'].validate({})).toHaveProperty('issues');
    const bodyCodec = compileSchema(body);
    expect(bodyCodec.fromValue(bodyCodec.toValue({ timeout: undefined }))).toEqual({});
  });

  it('rejects invalid Union graphs instead of accepting optional record bodies', () => {
    for (const body of [
      type({ 'timeout?': 'number | undefined' }),
      s.option(type({ 'timeout?': 'number' })),
    ]) {
      expect(() =>
        compileSchema(
          s.union([
            {
              tag: 'configured',
              schema: body,
              discriminator: { tag: 'field-equals', val: { fieldName: 'timeout' } },
            },
          ]),
        ),
      ).toThrow(/nullable-nesting|union-field-rule-on-non-record-body/);
    }
  });

  it.each([
    ['Zod', () => z.object({ kind: z.literal('ready'), name: z.string() })],
    ['Valibot', () => vb.object({ kind: vb.literal('ready'), name: vb.string() })],
    ['markers', () => s.record({ kind: z.literal('ready'), name: z.string() })],
  ] as const)('accepts declared prototype getters in %s Union bodies', (_vendor, body) => {
    class Input {
      get kind() {
        return 'ready' as const;
      }
      get name() {
        return 'Alice';
      }
    }
    const schema = s.union([
      {
        tag: 'ready',
        schema: body(),
        discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'ready' } },
      },
    ]);
    const codec = compileSchema(schema);
    expect(schema['~standard'].validate(new Input())).toEqual({
      value: { kind: 'ready', name: 'Alice' },
    });
    expect(codec.fromValue(codec.toValue(new Input()))).toEqual({ kind: 'ready', name: 'Alice' });
    expect(schema['~standard'].validate({ name: 'Alice' })).toHaveProperty('issues');
    for (const invalid of [
      { kind: 'wrong', name: 'Alice' },
      { kind: 'ready', name: 7 },
      { kind: 'ready' },
    ])
      expect(() => codec.toValue(invalid)).toThrow();
  });

  it.each(['Zod', 'Zod3', 'Valibot'] as const)(
    'parses %s Union inputs once and never reparses outputs',
    (vendor) => {
      let calls = 0;
      const transform = (value: string) => {
        calls++;
        return `mail:${value}`;
      };
      const body =
        vendor === 'Zod'
          ? z.string().transform(transform)
          : vendor === 'Zod3'
            ? z3.string().transform(transform)
            : vb.pipe(vb.string(), vb.transform(transform));
      const schema = s.union([
        { tag: 'mail', schema: body, discriminator: { tag: 'prefix', val: 'mail:' } },
      ]);
      expect(schema['~standard'].validate('Alice')).toEqual({ value: 'mail:Alice' });
      expect(calls).toBe(1);
      const codec = compileSchema(schema);
      const encoded = codec.toValue('mail:Alice');
      expect(encoded).toEqual({
        tag: 'union',
        unionTag: 'mail',
        body: { tag: 'string', value: 'mail:Alice' },
      });
      expect(codec.fromValue(encoded)).toBe('mail:Alice');
      expect(calls).toBe(1);
      expect(() => codec.toValue(7)).toThrow();
    },
  );

  it.each(['Zod', 'Zod3', 'Valibot'] as const)(
    'uses the declared %s transformation output shape',
    (vendor) => {
      let calls = 0;
      const transform = (value: { kind: 'ready'; name: string }) => {
        calls++;
        return { kind: value.kind, name: value.name.length };
      };
      const body =
        vendor === 'Zod'
          ? z
              .object({ kind: z.literal('ready'), name: z.string() })
              .transform(transform)
              .pipe(z.object({ kind: z.literal('ready'), name: z.number() }))
          : vendor === 'Zod3'
            ? z3
                .object({ kind: z3.literal('ready'), name: z3.string() })
                .transform(transform)
                .pipe(z3.object({ kind: z3.literal('ready'), name: z3.number() }))
            : vb.pipe(
                vb.object({ kind: vb.literal('ready'), name: vb.string() }),
                vb.transform(transform),
                vb.object({ kind: vb.literal('ready'), name: vb.number() }),
              );
      const schema = s.union([
        {
          tag: 'ready',
          schema: body,
          discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'ready' } },
        },
      ]);
      const codec = compileSchema(schema);
      const input = { kind: 'ready', name: 'Alice' };
      const output = { kind: 'ready', name: 5 };
      const parsed = schema['~standard'].validate(input);
      expect(parsed).toEqual({ value: output });
      expect(codec.fromValue(codec.toValue(output))).toEqual(output);
      expect(calls).toBe(1);
      expect(() => codec.toValue(input)).toThrow();
    },
  );

  it.each(['Zod', 'Zod3', 'Valibot'] as const)(
    'rejects an undeclared shape-changing %s Union transformation',
    (vendor) => {
      const transform = (value: string) => value.length;
      const body =
        vendor === 'Zod'
          ? z.string().transform(transform)
          : vendor === 'Zod3'
            ? z3.string().transform(transform)
            : vb.pipe(vb.string(), vb.transform(transform));
      const schema = s.union([
        { tag: 'mail', schema: body, discriminator: { tag: 'prefix', val: 'mail:' } },
      ]);
      const codec = compileSchema(schema);
      expect(schema['~standard'].validate('mail:Alice')).toHaveProperty('issues');
      expect(() => codec.toValue(10)).toThrow();
    },
  );

  it('preserves declared __proto__ fields without changing record prototypes', () => {
    for (const [child, input] of [
      [z.string().optional(), { ['__proto__']: undefined }],
      [s.record({ key: z.string() }), { ['__proto__']: { key: 'own' } }],
    ] as const) {
      const schema = s.record({ ['__proto__']: child });
      const parsed = schema['~standard'].validate(input);
      expect(parsed).toEqual({ value: input });
      if (parsed.issues) throw new Error('expected a valid record');
      expect(Object.hasOwn(parsed.value, '__proto__')).toBe(true);
      expect(Object.getPrototypeOf(parsed.value)).toBe(Object.prototype);
      const codec = compileSchema(schema);
      for (const decoded of [
        codec.fromValue(codec.toValue(input)),
        directSchemaValueFromWit(codec, directSchemaValueToWit(codec, input)),
      ]) {
        expect(decoded).toEqual(input);
        expect(Object.hasOwn(decoded as object, '__proto__')).toBe(true);
        expect(Object.getPrototypeOf(decoded)).toBe(Object.prototype);
      }
    }
  });

  it('preserves input field presence during Union validation', () => {
    const schema = s.union([
      {
        tag: 'configured',
        schema: s.record({ timeout: z.number().optional() }),
        discriminator: { tag: 'field-equals', val: { fieldName: 'timeout' } },
      },
      {
        tag: 'inherited',
        schema: s.record({}),
        discriminator: { tag: 'field-absent', val: 'timeout' },
      },
    ]);
    for (const input of [{}, { timeout: undefined }, { timeout: 0 }]) {
      expect(schema['~standard'].validate(input)).toEqual({ value: input });
    }
  });
});
