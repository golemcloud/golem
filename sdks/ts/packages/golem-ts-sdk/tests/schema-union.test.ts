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
import { compileSchema } from '../src/schema/adapter';
import { s } from '../src/schema/markers';
import { SchemaRef } from '../src/schema/public';
import '../src/schema/valibot';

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
  it('validates the Union discriminator before accepting an unwrapped body', () => {
    const schema = s.union([
      { tag: 'mail', schema: z.string(), discriminator: { tag: 'prefix', val: 'mail:' } },
      { tag: 'queue', schema: z.string(), discriminator: { tag: 'suffix', val: '.queue' } },
    ]);
    const codec = compileSchema(schema);
    for (const input of ['unknown', 'mail:jobs.queue']) {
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
});
