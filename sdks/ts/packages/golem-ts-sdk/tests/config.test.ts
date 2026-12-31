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

// Agent CONFIG on the Standard-Schema path: a single record of fields, with
// secrets marked by `s.secret(inner)` (no more `{ local, secret }` buckets).
//
// Host fakes exercise accessor lifetimes; declaration tests assert:
//   - `defineAgent({ config })` emits `agent-config-declaration`s whose
//     `valueType` resolves (in the agent-type `schema`) to the right node, and
//   - `compileConfig` produces the expected per-field declaration graphs, with
//     secret vs local detected by the `s.secret(...)` marker.

import { describe, it, expect, vi } from 'vitest';
import { getConfigValue } from 'golem:agent/host@2.0.0';
import { reveal } from 'golem:secrets/reveal@0.1.0';
import { verifyMac as hostVerifyMac } from 'golem:secrets/verify-mac@0.1.0';
import type { Secret as RawSecret, SchemaValueTree } from 'golem:core/types@2.0.0';
import { z } from 'zod';
import { defineAgent } from '../src/defineAgent';
import { method } from '../src/method';
import {
  buildConfigAccessor,
  compileConfig,
  compileConfigTree,
  ConfigGroupNode,
} from '../src/config';
import { s } from '../src/schema/markers';
import { Secret, verifyMac, type VerifyMacOptions } from '../src/secret';
import { AgentClassName } from '../src/agentClassName';
import { AgentTypeRegistry } from '../src/internal/registry/agentTypeRegistry';

const get = (name: string) => AgentTypeRegistry.get(new AgentClassName(name));

describe('agent config (single-record + s.secret marker)', () => {
  it.each(['success', 'rejection', 'decode failure'] as const)(
    'keeps a reveal capability alive until %s settles',
    async (outcome) => {
      const dispose = vi.fn();
      const raw = { [Symbol.dispose]: dispose } as unknown as RawSecret;
      vi.mocked(getConfigValue).mockReturnValueOnce({
        root: 0,
        valueNodes: [{ tag: 'secret-value', val: raw }],
      });
      let resolve!: (value: SchemaValueTree) => void;
      let reject!: (error: Error) => void;
      vi.mocked(reveal).mockReturnValueOnce(
        new Promise((yes, no) => {
          resolve = yes;
          reject = no;
        }),
      );
      const secret = buildConfigAccessor(compileConfigTree({ key: s.secret(z.string()) }))
        .key as Secret<string>;
      const pending = secret.get();
      expect(dispose).not.toHaveBeenCalled();
      if (outcome === 'rejection') {
        const checked = expect(pending).rejects.toThrow('unavailable');
        reject(new Error('unavailable'));
        await checked;
      } else if (outcome === 'decode failure') {
        const checked = expect(pending).rejects.toThrow();
        resolve({ root: 1, valueNodes: [] });
        await checked;
      } else {
        resolve({ root: 0, valueNodes: [{ tag: 'string-value', val: 'revealed' }] });
        await expect(pending).resolves.toBe('revealed');
      }
      expect(dispose).toHaveBeenCalledTimes(1);
    },
  );

  it('verifies a MAC with the config handle and never reveals the key', async () => {
    vi.mocked(reveal).mockClear();
    const secretOf = (raw: RawSecret) => {
      vi.mocked(getConfigValue).mockReturnValueOnce({
        root: 0,
        valueNodes: [{ tag: 'secret-value', val: raw }],
      });
      return buildConfigAccessor(compileConfigTree({ key: s.secret(z.string()) }))
        .key as Secret<string>;
    };
    const bytes = (text: string) => new TextEncoder().encode(text);

    for (const verdict of [true, false]) {
      const dispose = vi.fn();
      const raw = { [Symbol.dispose]: dispose } as unknown as RawSecret;
      let resolve!: (valid: boolean) => void;
      vi.mocked(hostVerifyMac).mockReturnValueOnce(new Promise((yes) => (resolve = yes)));
      const pending = secretOf(raw).verifyMac({
        algorithm: 'hmac-sha1',
        message: 'Zoë',
        signature: 'q83v',
        encoding: 'base64',
      });
      expect(dispose).not.toHaveBeenCalled();
      resolve(verdict);
      await expect(pending).resolves.toBe(verdict);
      expect(dispose).toHaveBeenCalledTimes(1);
      expect(hostVerifyMac).toHaveBeenLastCalledWith(
        raw,
        'hmac-sha1',
        bytes('Zoë'),
        bytes('q83v'),
        'base64',
      );
    }

    const dispose = vi.fn();
    vi.mocked(hostVerifyMac).mockRejectedValueOnce(new Error('hold-denied'));
    const refused = secretOf({ [Symbol.dispose]: dispose } as unknown as RawSecret).verifyMac({
      algorithm: 'hmac-sha256',
      message: 'Zoë',
      signature: 'abcd',
      encoding: 'hex',
    });
    await expect(refused).rejects.toThrow('hold-denied');
    expect(dispose).toHaveBeenCalledTimes(1);
    expect(reveal).not.toHaveBeenCalled();
  });

  it('passes raw signatures of a received handle and requires an encoding for text', async () => {
    const raw = {} as RawSecret;
    vi.mocked(hostVerifyMac).mockClear();
    vi.mocked(hostVerifyMac).mockResolvedValueOnce(true);
    const message = Uint8Array.of(0xff, 0);
    const signature = Uint8Array.of(1, 0x80);
    await expect(verifyMac(raw, { algorithm: 'hmac-sha256', message, signature })).resolves.toBe(
      true,
    );
    expect(hostVerifyMac).toHaveBeenLastCalledWith(
      raw,
      'hmac-sha256',
      message,
      signature,
      undefined,
    );

    const untyped = { algorithm: 'hmac-sha256', message, signature: 'abcd' };
    await expect(verifyMac(raw, untyped as unknown as VerifyMacOptions)).rejects.toThrow(
      'A text signature needs an encoding',
    );
    expect(hostVerifyMac).toHaveBeenCalledTimes(1);
  });

  it('emits agent-config-declarations whose value-types resolve to the right schema nodes', () => {
    defineAgent({
      name: 'configured',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
      config: {
        greeting: z.string(),
        apiKey: s.secret(z.string()),
      },
    });

    const at = get('configured')!;
    expect(at).toBeDefined();
    expect(at.config).toHaveLength(2);
    expect(at.config.every((declaration) => declaration.defaultValue === undefined)).toBe(true);

    const byPath = Object.fromEntries(at.config.map((c) => [c.path.join('.'), c]));

    const local = byPath['greeting'];
    expect(local).toBeDefined();
    expect(local.source).toBe('local');
    // Local field's value-type resolves to a plain string node.
    expect(at.schema.typeNodes[local.valueType].body.tag).toBe('string-type');

    const secret = byPath['apiKey'];
    expect(secret).toBeDefined();
    expect(secret.source).toBe('secret');
    // Secret field's value-type resolves to a `secret-type` capability node...
    const secretNode = at.schema.typeNodes[secret.valueType].body;
    expect(secretNode.tag).toBe('secret-type');
    // ...whose inner (revealed) payload is the plain string node.
    const innerIndex = (secretNode as { tag: 'secret-type'; val: { inner: number } }).val.inner;
    expect(at.schema.typeNodes[innerIndex].body.tag).toBe('string-type');
  });

  it('compileConfig detects secret vs local by the s.secret marker', () => {
    const declarations = compileConfig({
      greeting: z.string(),
      apiKey: s.secret(z.string()),
    });

    expect(declarations).toHaveLength(2);

    const byName = Object.fromEntries(declarations.map((d) => [d.name, d]));

    const local = byName['greeting'];
    expect(local.source).toBe('local');
    expect(local.path).toEqual(['greeting']);
    // The declaration graph root is the inner (string) type directly.
    expect(local.graph.root.body.tag).toBe('string');

    const secret = byName['apiKey'];
    expect(secret.source).toBe('secret');
    expect(secret.path).toEqual(['apiKey']);
    // The declaration graph root is wrapped in a `secret` node...
    expect(secret.graph.root.body.tag).toBe('secret');
    // ...whose inner payload (and the codec) drive the plaintext string value.
    const inner = (secret.graph.root.body as { tag: 'secret'; inner: { body: { tag: string } } })
      .inner;
    expect(inner.body.tag).toBe('string');
    expect(secret.codec.graph.root.body.tag).toBe('string');
  });

  it('a plain field (no marker) compiles as local', () => {
    const [decl] = compileConfig({ greeting: z.string() });
    expect(decl.source).toBe('local');
  });

  it('flattens nested objects to leaf declarations with full multi-segment paths', () => {
    const declarations = compileConfig({
      top: z.string(),
      nested: z.object({
        a: z.string(),
        b: z.number(),
        c: s.secret(z.object({ d: z.string(), e: z.number() })),
      }),
    });

    const byPath = Object.fromEntries(declarations.map((d) => [d.path.join('.'), d]));

    // Top-level local leaf.
    expect(byPath['top'].source).toBe('local');
    expect(byPath['top'].path).toEqual(['top']);

    // Nested local leaves carry their full path.
    expect(byPath['nested.a'].source).toBe('local');
    expect(byPath['nested.a'].path).toEqual(['nested', 'a']);
    expect(byPath['nested.a'].graph.root.body.tag).toBe('string');
    expect(byPath['nested.b'].source).toBe('local');
    expect(byPath['nested.b'].path).toEqual(['nested', 'b']);

    // Nested secret leaf: full path, `secret<inner>` declaration graph, inner codec.
    const secret = byPath['nested.c'];
    expect(secret.source).toBe('secret');
    expect(secret.path).toEqual(['nested', 'c']);
    expect(secret.graph.root.body.tag).toBe('secret');
    // The inner codec decodes the revealed plaintext (the { d, e } record).
    expect(secret.codec.graph.root.body.tag).toBe('record');

    // No declaration for the intermediate `nested` object itself — only leaves.
    expect(byPath['nested']).toBeUndefined();
  });

  it('reads a whole array/union field as a single local leaf (no recursion)', () => {
    const declarations = compileConfig({ tags: z.array(z.string()) });
    expect(declarations).toHaveLength(1);
    expect(declarations[0].source).toBe('local');
    expect(declarations[0].path).toEqual(['tags']);
    expect(declarations[0].graph.root.body.tag).toBe('list');
  });

  it('preserves null when decoding a nullable config leaf', () => {
    const [declaration] = compileConfig({ label: z.string().nullable() });
    expect(declaration.codec.fromValue(declaration.codec.toValue(null))).toBeNull();
  });

  it('preserves null when decoding a nullable object-valued config field', () => {
    const declarations = compileConfig({ group: z.object({ label: z.string() }).nullable() });
    expect(declarations).toHaveLength(1);
    expect(declarations[0].path).toEqual(['group']);
    expect(declarations[0].codec.fromValue(declarations[0].codec.toValue(null))).toBeNull();
  });

  it('Secret.toJSON throws so secrets never leak through serialization', () => {
    const handle = new Secret(() => {
      throw new Error('serialization must not read the secret');
    });
    expect(() => JSON.stringify(handle)).toThrow(/not serializable/);
    expect(() => handle.toJSON()).toThrow(/not serializable/);
  });

  it('keeps static records whole, including optional records with only optional children', () => {
    const declarations = compileConfig({
      nested: z.object({ a: z.boolean(), b: z.array(z.number()) }),
      optional: z.object({ label: z.string().nullable() }).optional(),
      empty: z.object({ x: z.number().optional() }).optional(),
    });
    expect(declarations.map((declaration) => declaration.path)).toEqual([
      ['nested'],
      ['optional'],
      ['empty'],
    ]);
    expect(declarations[0].graph.root.body.tag).toBe('record');
    const codec = declarations[1].codec;
    expect(codec.fromValue(codec.toValue(undefined))).toBeUndefined();
    expect(codec.fromValue(codec.toValue({ label: null }))).toEqual({ label: null });
    const empty = declarations[2].codec;
    expect(empty.fromValue(empty.toValue(undefined))).toBeUndefined();
    expect(empty.fromValue(empty.toValue({}))).toEqual({ x: undefined });
  });

  it('an agent with no config keeps an empty config declaration list', () => {
    defineAgent({
      name: 'noConfig',
      id: { name: z.string() },
      methods: { ping: method({ input: {}, returns: z.string() }) },
    });
    expect(get('noConfig')!.config).toEqual([]);
    expect(compileConfig(undefined)).toEqual([]);
  });
});
