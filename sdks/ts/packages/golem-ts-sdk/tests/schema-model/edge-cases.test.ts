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

import { fakeRawCard } from '../permissionCardTestSupport';
import { describe, it, expect } from 'vitest';

import type {
  DiscriminatorRule,
  SchemaGraph as WitSchemaGraph,
  SchemaValueTree as WitSchemaValueTree,
  SchemaValueNode as WitSchemaValueNode,
} from 'golem:core/types@2.0.0';

import {
  createGuestSecretHandle,
  createGuestQuotaTokenHandle,
  createGuestPermissionCardHandle,
  peekGuestSecretHandle,
  peekGuestQuotaTokenHandle,
  peekGuestPermissionCardHandle,
  takeGuestSecretHandle,
  takeGuestQuotaTokenHandle,
  takeGuestPermissionCardHandle,
  SchemaBuilder,
  SchemaEncodeError,
  classifyDiscriminatorPair,
  type SchemaGraph,
  type SchemaType,
  type SchemaValue,
  type TypeId,
  emptyMetadata,
  field,
  schemaGraphFromWit,
  schemaGraphToWit,
  schemaType,
  schemaValueFromWit,
  schemaValueToWit,
  t,
  validateSchemaGraph,
  v,
  variantCase,
} from '../../src/internal/schema-model';
// `QUOTA_INTERNAL` is deliberately not re-exported from the public/barrel API
// (only SDK-internal code may move or re-wrap an owned quota-token handle). These
// are whitebox tests of the schema-model internals, so they import the
// capability key directly to stand in for that SDK-internal caller.
import { SECRET_INTERNAL } from '../../src/internal/schema-model/secretInternal';
import { QUOTA_INTERNAL } from '../../src/internal/schema-model/quotaInternal';
import { PERMISSION_CARD_INTERNAL } from '../../src/internal/schema-model/permissionCardInternal';
import {
  standardMultimodalType,
  taskUpdateType,
} from '../../src/internal/schema-model/multimodalShape';

function roundtripValue(value: SchemaValue): void {
  expect(schemaValueFromWit(schemaValueToWit(value))).toEqual(value);
}

function roundtripGraph(graph: SchemaGraph): void {
  expect(schemaGraphFromWit(schemaGraphToWit(graph))).toEqual(graph);
}

describe('A2A shape roles', () => {
  const codes = (root: SchemaType, defs = new Map()) =>
    validateSchemaGraph({ defs, root }).map((error) => error.code);

  it('accepts the standard multimodal value and the task update', () => {
    expect(codes(standardMultimodalType())).toEqual([]);
    expect(codes(taskUpdateType())).toEqual([]);
    expect(codes(t.stream(taskUpdateType()))).toEqual([]);
    const id = 'golem.TaskUpdate' as TypeId;
    expect(codes(t.ref(id), new Map([[id, { name: undefined, body: taskUpdateType() }]]))).toEqual(
      [],
    );
  });

  it('rejects a type whose shape differs from its role', () => {
    for (const role of [{ tag: 'standard-multimodal' }, { tag: 'task-update' }] as const) {
      const metadata = { ...emptyMetadata(), role };
      expect(codes({ ...t.json(), metadata })).toEqual(['role-shape-mismatch']);
      const graph = {
        root: t.string(),
        defs: new Map([['unused', { name: undefined, body: { ...t.json(), metadata } }]]),
      };
      expect(validateSchemaGraph(graph).map((error) => error.code)).toEqual([
        'role-shape-mismatch',
      ]);
    }
    const renamedCase = standardMultimodalType();
    const part = (renamedCase.body as Extract<SchemaType['body'], { tag: 'list' }>).element;
    (part.body as Extract<SchemaType['body'], { tag: 'variant' }>).cases[2].name = 'json';
    expect(validateSchemaGraph({ defs: new Map(), root: renamedCase })).toEqual([
      expect.objectContaining({
        code: 'role-shape-mismatch',
        message: expect.stringContaining('[text, binary, data], found [text, binary, json]'),
      }),
    ]);
    const unflaggedArtifact = taskUpdateType();
    const artifact = (unflaggedArtifact.body as Extract<SchemaType['body'], { tag: 'variant' }>)
      .cases[1].payload!;
    (artifact.body as Extract<SchemaType['body'], { tag: 'record' }>).fields[3].name = 'final';
    expect(codes(unflaggedArtifact)).toEqual(['role-shape-mismatch']);
  });

  it('rejects a shape role on a field, a case or a union branch', () => {
    for (const role of [{ tag: 'standard-multimodal' }, { tag: 'task-update' }] as const) {
      const metadata = { ...emptyMetadata(), role };
      const roots = [
        t.record([{ ...field('payload', standardMultimodalType()), metadata }]),
        t.variant([{ ...variantCase('payload', standardMultimodalType()), metadata }]),
        schemaType({
          tag: 'union',
          branches: [
            {
              tag: 'payload',
              body: t.string(),
              discriminator: { tag: 'prefix', val: '' },
              metadata,
            },
          ],
        }),
      ];
      for (const root of roots) {
        roundtripGraph({ defs: new Map(), root });
        expect(codes(root)).toEqual(['misplaced-role']);
      }
    }
    const root = {
      ...t.json(),
      metadata: { ...emptyMetadata(), role: { tag: 'other' as const, val: 'TaskUpdate' } },
    };
    expect(validateSchemaGraph({ defs: new Map(), root })).toEqual([]);
  });
});

describe('recursive and mutually-recursive types', () => {
  it('self-recursive Tree closes via reserve/commit and emits one def', () => {
    const b = new SchemaBuilder();
    const tree = b.register('user.Tree', () =>
      t.variant([
        variantCase('Leaf', t.s32()),
        variantCase('Node', t.tuple([b.ref('user.Tree'), b.ref('user.Tree')])),
      ]),
    );
    const graph = b.buildGraph(tree);

    const wit = schemaGraphToWit(graph);
    expect(wit.defs.length).toBe(1);
    expect(wit.defs[0].id).toBe('user.Tree');
    roundtripGraph(graph);
  });

  it('mutually-recursive A <-> B both land in one graph', () => {
    const b = new SchemaBuilder();
    const a = b.register('m.A', () =>
      t.record([
        field(
          'b',
          b.register('m.B', () => t.record([field('a', b.ref('m.A'))])),
        ),
      ]),
    );
    const graph = b.buildGraph(a);

    const wit = schemaGraphToWit(graph);
    expect(wit.defs.map((d) => d.id).sort()).toEqual(['m.A', 'm.B']);
    roundtripGraph(graph);
  });

  it('recursive value (a Node tree) round-trips', () => {
    // Node(Leaf(1), Node(Leaf(2), Leaf(3)))
    const leaf = (n: number): SchemaValue => v.variant(0, v.s32(n));
    const node = (l: SchemaValue, r: SchemaValue): SchemaValue => v.variant(1, v.tuple([l, r]));
    roundtripValue(node(leaf(1), node(leaf(2), leaf(3))));
  });
});

describe('definition deduplication and sharing', () => {
  it('a type referenced from multiple positions is deduplicated to one def', () => {
    const b = new SchemaBuilder();
    const point = b.register('g.Point', () => t.record([field('x', t.f64()), field('y', t.f64())]));
    const line = t.record([field('start', point), field('end', point)]);
    const graph = b.buildGraph(line);

    const wit = schemaGraphToWit(graph);
    expect(wit.defs.length).toBe(1);
    const refNodes = wit.typeNodes.filter((node) => node.body.tag === 'ref-type');
    expect(refNodes.length).toBe(2);
    roundtripGraph(graph);
  });

  it('register is idempotent for the same id', () => {
    const b = new SchemaBuilder();
    const r1 = b.register('x.Foo', () => t.record([field('a', t.bool())]));
    const r2 = b.register('x.Foo', () => t.record([field('b', t.string())]));
    // second registration is ignored; both return a ref to the same id
    expect(r1).toEqual(r2);
    const graph = b.buildGraph(r1);
    const wit = schemaGraphToWit(graph);
    expect(wit.defs.length).toBe(1);
    // the committed body is the first one
    const def = graph.defs.get('x.Foo')!;
    expect(def.body.body).toEqual({ tag: 'record', fields: [field('a', t.bool())] });
  });
});

describe('anonymous vs named placement', () => {
  it('anonymous composites get no def slot', () => {
    const graph: SchemaGraph = {
      defs: new Map(),
      root: t.list(t.option(t.tuple([t.s32(), t.string()]))),
    };
    const wit = schemaGraphToWit(graph);
    expect(wit.defs.length).toBe(0);
    roundtripGraph(graph);
  });
});

describe('empty and degenerate composites', () => {
  it('permission-card schema types preserve polymorphism through the WIT carrier', () => {
    roundtripGraph({ defs: new Map(), root: t.permissionCard({ polymorphic: true }) });
    roundtripGraph({ defs: new Map(), root: t.permissionCard({ polymorphic: false }) });
  });

  it('empty record / variant / enum / flags types round-trip', () => {
    roundtripGraph({ defs: new Map(), root: t.record([]) });
    roundtripGraph({ defs: new Map(), root: t.variant([]) });
    roundtripGraph({ defs: new Map(), root: t.enum([]) });
    roundtripGraph({ defs: new Map(), root: t.flags([]) });
  });

  it('zero-length fixed-list round-trips (type and value)', () => {
    roundtripGraph({ defs: new Map(), root: t.fixedList(t.bool(), 0) });
    roundtripValue(v.fixedList([]));
  });

  it('result with unit ok/err round-trips (type and value)', () => {
    roundtripGraph({ defs: new Map(), root: t.result(undefined, undefined) });
    roundtripValue(v.ok());
    roundtripValue(v.err());
  });

  it('empty record / list / tuple / flags / map values round-trip', () => {
    roundtripValue(v.record([]));
    roundtripValue(v.list([]));
    roundtripValue(v.tuple([]));
    roundtripValue(v.flags([]));
    roundtripValue(v.map([]));
  });
});

describe('option nesting distinguishes some(none) from none', () => {
  it('none vs some(none) vs some(some(x)) round-trip distinctly', () => {
    const none = v.option();
    const someNone = v.option(v.option());
    const someSome = v.option(v.option(v.s32(7)));

    roundtripValue(none);
    roundtripValue(someNone);
    roundtripValue(someSome);

    // they must encode differently
    const noneWit = schemaValueToWit(none);
    const someNoneWit = schemaValueToWit(someNone);
    expect(noneWit).not.toEqual(someNoneWit);
    expect(schemaValueFromWit(someNoneWit)).not.toEqual(none);
  });

  it('deeply nested lists round-trip', () => {
    roundtripGraph({ defs: new Map(), root: t.list(t.list(t.list(t.s32()))) });
    roundtripValue(v.list([v.list([v.list([v.s32(1), v.s32(2)])])]));
  });
});

describe('map keys', () => {
  it('string-keyed map round-trips', () => {
    roundtripValue(
      v.map([
        { key: v.string('a'), value: v.s32(1) },
        { key: v.string('b'), value: v.s32(2) },
      ]),
    );
  });

  it('non-string-keyed map round-trips', () => {
    roundtripValue(
      v.map([
        { key: v.s32(1), value: v.string('a') },
        { key: v.tuple([v.bool(true), v.u8(9)]), value: v.string('b') },
      ]),
    );
  });
});

describe('numeric boundaries', () => {
  it('signed/unsigned integer extremes round-trip', () => {
    roundtripValue(v.s8(-128));
    roundtripValue(v.s8(127));
    roundtripValue(v.s16(-32768));
    roundtripValue(v.s16(32767));
    roundtripValue(v.s32(-2147483648));
    roundtripValue(v.s32(2147483647));
    roundtripValue(v.u8(255));
    roundtripValue(v.u16(65535));
    roundtripValue(v.u32(4294967295));
    roundtripValue(v.s64(-(2n ** 63n)));
    roundtripValue(v.s64(2n ** 63n - 1n));
    roundtripValue(v.u64(0n));
    roundtripValue(v.u64(2n ** 64n - 1n));
  });

  it('float specials (NaN, +/-Inf, -0) round-trip', () => {
    expect(schemaValueFromWit(schemaValueToWit(v.f64(NaN)))).toEqual(v.f64(NaN));
    roundtripValue(v.f64(Infinity));
    roundtripValue(v.f64(-Infinity));
    roundtripValue(v.f32(Infinity));

    const negZero = schemaValueFromWit(schemaValueToWit(v.f64(-0)));
    expect(negZero.tag).toBe('f64');
    if (negZero.tag === 'f64') {
      expect(Object.is(negZero.value, -0)).toBe(true);
    }
  });

  it('non-BMP char round-trips', () => {
    roundtripValue(v.char('😀'));
  });
});

describe('rich semantic and capability values', () => {
  it('text/binary/path/url/datetime/duration round-trip', () => {
    roundtripValue({ tag: 'text', text: 'hello', language: 'en' });
    roundtripValue({ tag: 'text', text: 'no language' });
    roundtripValue({
      tag: 'binary',
      bytes: new Uint8Array([0, 1, 255]),
      mimeType: 'application/octet-stream',
    });
    roundtripValue({ tag: 'binary', bytes: new Uint8Array([]) });
    roundtripValue({ tag: 'path', value: '/tmp/x' });
    roundtripValue({ tag: 'url', value: 'https://example.com' });
    roundtripValue({ tag: 'datetime', value: { seconds: 1_700_000_000n, nanoseconds: 123 } });
    roundtripValue({ tag: 'duration', nanoseconds: -42n });
  });

  it('quantity fixed-point (including negative scale) round-trips', () => {
    roundtripValue({ tag: 'quantity', value: { mantissa: 12345n, scale: 3, unit: 'kg' } });
    roundtripValue({ tag: 'quantity', value: { mantissa: -98765n, scale: -3, unit: 'm' } });
  });

  it('union values round-trip', () => {
    roundtripValue({ tag: 'union', unionTag: 'ssh', body: v.string('ssh://host') });
  });

  it('secret handle is lowered once and lifted back as an opaque handle', () => {
    const raw = { id: 'opaque-secret' } as never;
    const handle = createGuestSecretHandle(SECRET_INTERNAL, raw);
    expect(peekGuestSecretHandle(SECRET_INTERNAL, handle)).toBe(raw);

    const wit = schemaValueToWit(v.secret(handle));
    expect(wit.valueNodes[wit.root]).toEqual({ tag: 'secret-value', val: raw });
    expect(peekGuestSecretHandle(SECRET_INTERNAL, handle)).toBeUndefined();

    const decoded = schemaValueFromWit(wit);
    expect(decoded.tag).toBe('secret');
    if (decoded.tag === 'secret') {
      expect(peekGuestSecretHandle(SECRET_INTERNAL, decoded.handle)).toBe(raw);
      expect(takeGuestSecretHandle(SECRET_INTERNAL, decoded.handle)).toBe(raw);
    }
  });

  it('quota-token handle is lowered once and lifted back as an opaque handle', () => {
    // `own<quota-token>` is opaque; a plain sentinel object stands in for the
    // generated resource handle.
    const raw = { id: 'opaque-quota-token' } as never;
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, raw);
    expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)).toBe(raw);

    const wit = schemaValueToWit(v.quotaToken(handle));
    // Lowering moves the owned handle into a `quota-token-handle` wire node...
    expect(wit.valueNodes[wit.root]).toEqual({ tag: 'quota-token-handle', val: raw });
    // ...and consumes the source handle (affine: send-once).
    expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)).toBeUndefined();

    const decoded = schemaValueFromWit(wit);
    expect(decoded.tag).toBe('quota-token');
    if (decoded.tag === 'quota-token') {
      expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, decoded.handle)).toBe(raw);
      expect(takeGuestQuotaTokenHandle(QUOTA_INTERNAL, decoded.handle)).toBe(raw);
    }
  });

  it('permission-card handles transfer once through nested schema values', () => {
    const raw = fakeRawCard({ id: 'opaque-permission-card' }) as never;
    const handle = createGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, raw);

    const wit = schemaValueToWit(v.tuple([v.string('card'), v.permissionCard(handle)]));
    expect(wit.valueNodes).toContainEqual({ tag: 'permission-card-handle', val: raw });
    expect(peekGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, handle)).toBeUndefined();

    const decoded = schemaValueFromWit(wit);
    expect(decoded.tag).toBe('tuple');
    if (decoded.tag === 'tuple') {
      const card = decoded.elements[1];
      expect(card.tag).toBe('permission-card');
      if (card.tag === 'permission-card') {
        expect(takeGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, card.handle)).toBe(raw);
      }
    }
  });

  it('a frozen secret wire node fails before claiming its raw handle', () => {
    const raw = { id: 'frozen-secret' } as never;
    const frozen: WitSchemaValueTree = {
      valueNodes: [Object.freeze({ tag: 'secret-value', val: raw })],
      root: 0,
    };

    expect(() => schemaValueFromWit(frozen)).toThrow(TypeError);

    const mutable: WitSchemaValueTree = {
      valueNodes: [{ tag: 'secret-value', val: raw }],
      root: 0,
    };
    const decoded = schemaValueFromWit(mutable);
    expect(decoded.tag).toBe('secret');
    if (decoded.tag === 'secret') {
      expect(takeGuestSecretHandle(SECRET_INTERNAL, decoded.handle)).toBe(raw);
    }
  });

  it('a frozen quota-token wire node is dropped without creating a hidden owner', () => {
    const raw = { id: 'frozen-quota-token' } as never;
    const frozen: WitSchemaValueTree = {
      valueNodes: [Object.freeze({ tag: 'quota-token-handle', val: raw })],
      root: 0,
    };

    expect(() => schemaValueFromWit(frozen)).toThrow(TypeError);

    const mutable: WitSchemaValueTree = {
      valueNodes: [{ tag: 'quota-token-handle', val: raw }],
      root: 0,
    };
    expect(() => schemaValueFromWit(mutable)).toThrow(/already owned/);
  });

  it('a frozen permission-card wire node is dropped without creating a hidden owner', () => {
    const raw = fakeRawCard({ id: 'frozen-permission-card' }) as never;
    const frozen: WitSchemaValueTree = {
      valueNodes: [Object.freeze({ tag: 'permission-card-handle', val: raw })],
      root: 0,
    };

    expect(() => schemaValueFromWit(frozen)).toThrow(TypeError);

    const mutable: WitSchemaValueTree = {
      valueNodes: [{ tag: 'permission-card-handle', val: raw }],
      root: 0,
    };
    expect(() => schemaValueFromWit(mutable)).toThrow(/already owned/);
  });

  it('permission-card encoding rejects aliases atomically and consumed handles', () => {
    const handle = createGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, {} as never);
    const aliased = v.tuple([v.permissionCard(handle), v.permissionCard(handle)]);

    expect(() => schemaValueToWit(aliased)).toThrow(/more than once/);
    expect(peekGuestPermissionCardHandle(PERMISSION_CARD_INTERNAL, handle)).toBeDefined();

    schemaValueToWit(v.permissionCard(handle));
    expect(() => schemaValueToWit(v.permissionCard(handle))).toThrow(/already transferred/);
  });

  it('rejected WIT trees drain owned permission-card handles', () => {
    const raw = fakeRawCard({ id: 'opaque-permission-card' }) as never;
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 'tuple-value', val: [1, 2] },
        { tag: 'permission-card-handle', val: raw },
        { tag: 'list-value', val: [99] },
      ],
      root: 0,
    };

    expect(() => schemaValueFromWit(wit)).toThrow(/out of range/);
    expect((wit.valueNodes[1] as { val: unknown }).val).toBeUndefined();
  });

  it('rejects duplicate raw permission-card resources and drains both nodes', () => {
    const raw = fakeRawCard({ id: 'opaque-permission-card' }) as never;
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 'tuple-value', val: [1, 2] },
        { tag: 'permission-card-handle', val: raw },
        { tag: 'permission-card-handle', val: raw },
      ],
      root: 0,
    };

    expect(() => schemaValueFromWit(wit)).toThrow(/more than once/);
    expect((wit.valueNodes[1] as { val: unknown }).val).toBeUndefined();
    expect((wit.valueNodes[2] as { val: unknown }).val).toBeUndefined();
  });

  it('encoding an already-transferred quota-token handle is rejected', () => {
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, {} as never);
    schemaValueToWit(v.quotaToken(handle));
    expect(() => schemaValueToWit(v.quotaToken(handle))).toThrow(/already transferred/);
  });

  it('aliasing one quota-token handle twice in a tree is rejected without transferring it', () => {
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, {} as never);
    const aliased: SchemaValue = {
      tag: 'record',
      fields: [v.quotaToken(handle), v.quotaToken(handle)],
    };
    expect(() => schemaValueToWit(aliased)).toThrow(/more than once/);
    // The preflight rejects before any handle is moved out (atomic lowering).
    expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)).toBeDefined();
  });

  it('encoding a tree where a sibling fails leaves the quota-token handle untransferred', () => {
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, {} as never);
    // Tuple([quota-token, datetime-with-invalid-nanoseconds]): the datetime would
    // be rejected by the boundary, so the encode preflight must fail before the
    // affine handle is moved out of its cell.
    const tree: SchemaValue = {
      tag: 'tuple',
      elements: [
        v.quotaToken(handle),
        { tag: 'datetime', value: { seconds: 0n, nanoseconds: -1 } },
      ],
    };
    expect(() => schemaValueToWit(tree)).toThrow(/datetime/);
    expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)).toBeDefined();
  });

  it('rejects a sparse model list before transferring a quota-token sibling', () => {
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, {} as never);
    const fields = new Array<SchemaValue>(2);
    fields[1] = v.quotaToken(handle);
    const tree: SchemaValue = { tag: 'record', fields };

    expect(() => schemaValueToWit(tree)).toThrow(SchemaEncodeError);
    expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)).toBeDefined();
  });

  it('decoding a tree where a later node is invalid neither lifts nor leaks the quota-token handle', () => {
    const raw = { id: 'opaque-quota-token' } as never;
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 'tuple-value', val: [1, 2] },
        { tag: 'quota-token-handle', val: raw },
        // A child index out of range is rejected by the decode preflight, which
        // runs before any handle is lifted.
        { tag: 'list-value', val: [99] },
      ],
      root: 0,
    };
    expect(() => schemaValueFromWit(wit)).toThrow(/out of range/);
    // The owned handle was released (drained), not lifted into a discarded value.
    expect((wit.valueNodes[1] as { val: unknown }).val).toBeUndefined();
  });

  it('decoding a tree with an unreferenced quota-token handle node is rejected', () => {
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 'string-value', val: 'root' },
        // A handle node not reachable from the root must not be silently dropped.
        { tag: 'quota-token-handle', val: {} as never },
      ],
      root: 0,
    };
    expect(() => schemaValueFromWit(wit)).toThrow(/not referenced from the root/);
  });

  it('encoding a tree with an unknown sibling tag leaves the quota-token handle untransferred', () => {
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, {} as never);
    // Tuple([quota-token, {tag:'bogus'}]): the unknown tag is rejected by the
    // encode preflight before the affine handle is moved out of its cell, rather
    // than later in `emitNode` after the take.
    const tree = {
      tag: 'tuple',
      elements: [v.quotaToken(handle), { tag: 'bogus' }],
    } as unknown as SchemaValue;
    expect(() => schemaValueToWit(tree)).toThrow(/unknown schema value tag/);
    expect(peekGuestQuotaTokenHandle(QUOTA_INTERNAL, handle)).toBeDefined();
  });

  it('decoding a tree with two nodes carrying the same raw quota resource is rejected', () => {
    const raw = { id: 'opaque-quota-token' } as never;
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 'tuple-value', val: [1, 2] },
        { tag: 'quota-token-handle', val: raw },
        // A second, distinct node that aliases the same underlying owned resource
        // must be rejected: an owned `own<quota-token>` is affine and can never
        // appear twice.
        { tag: 'quota-token-handle', val: raw },
      ],
      root: 0,
    };
    expect(() => schemaValueFromWit(wit)).toThrow(/more than once/);
    // Rejected during preflight: the owned resource was released (drained), not
    // lifted into a discarded value.
    expect((wit.valueNodes[1] as { val: unknown }).val).toBeUndefined();
    expect((wit.valueNodes[2] as { val: unknown }).val).toBeUndefined();
  });

  it('decoding a tree whose quota-token node was already drained is rejected', () => {
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 'tuple-value', val: [1] },
        // `val: undefined` models a handle node whose owned resource was already
        // taken out; the preflight rejects it instead of throwing mid-lift.
        { tag: 'quota-token-handle', val: undefined } as unknown as WitSchemaValueNode,
      ],
      root: 0,
    };
    expect(() => schemaValueFromWit(wit)).toThrow(/already transferred/);
  });

  it('quota-token handles cannot be serialized to JSON', () => {
    const handle = createGuestQuotaTokenHandle(QUOTA_INTERNAL, {} as never);
    expect(() => JSON.stringify(handle)).toThrow(/cannot be serialized/);
  });

  it('discriminated union types with every rule round-trip', () => {
    roundtripGraph({
      defs: new Map(),
      root: {
        body: {
          tag: 'union',
          branches: [
            {
              tag: 'ssh',
              body: t.string(),
              discriminator: { tag: 'prefix', val: 'ssh://' },
              metadata: { aliases: [], examples: [] },
            },
            {
              tag: 'tar',
              body: t.string(),
              discriminator: { tag: 'suffix', val: '.tar.gz' },
              metadata: { aliases: [], examples: [] },
            },
            {
              tag: 'has-colon',
              body: t.string(),
              discriminator: { tag: 'contains', val: ':' },
              metadata: { aliases: [], examples: [] },
            },
            {
              tag: 'rx',
              body: t.string(),
              discriminator: { tag: 'regex', val: '^a.*z$' },
              metadata: { aliases: [], examples: [] },
            },
            {
              tag: 'circle',
              body: t.record([field('kind', t.string())]),
              discriminator: { tag: 'field-equals', val: { fieldName: 'kind', literal: 'circle' } },
              metadata: { aliases: [], examples: [] },
            },
            {
              tag: 'legacy',
              body: t.record([field('name', t.string())]),
              discriminator: { tag: 'field-absent', val: 'kind' },
              metadata: { aliases: [], examples: [] },
            },
          ],
        },
        metadata: { aliases: [], examples: [] },
      },
    });
  });
});

describe('discriminator pair validation', () => {
  type ExpectedClassification = 'reject' | 'disjoint' | 'indeterminate';
  interface ClassificationCase {
    readonly name: string;
    readonly left: DiscriminatorRule;
    readonly right: DiscriminatorRule;
    readonly expected: ExpectedClassification;
  }

  const prefix = (val: string): DiscriminatorRule => ({ tag: 'prefix', val });
  const suffix = (val: string): DiscriminatorRule => ({ tag: 'suffix', val });
  const contains = (val: string): DiscriminatorRule => ({ tag: 'contains', val });
  const regex = (val: string): DiscriminatorRule => ({ tag: 'regex', val });
  const fieldEquals = (fieldName: string, literal?: string): DiscriminatorRule => ({
    tag: 'field-equals',
    val: { fieldName, literal },
  });
  const fieldAbsent = (val: string): DiscriminatorRule => ({ tag: 'field-absent', val });

  const cases: readonly ClassificationCase[] = [
    {
      name: 'prefix_prefix_nested_reject',
      left: prefix('a'),
      right: prefix('ab'),
      expected: 'reject',
    },
    { name: 'prefix_prefix_disjoint', left: prefix('a'), right: prefix('b'), expected: 'disjoint' },
    {
      name: 'empty_prefix_prefix_reject',
      left: prefix(''),
      right: prefix('a'),
      expected: 'reject',
    },
    {
      name: 'suffix_suffix_nested_reject',
      left: suffix('ing'),
      right: suffix('ng'),
      expected: 'reject',
    },
    { name: 'suffix_suffix_disjoint', left: suffix('a'), right: suffix('b'), expected: 'disjoint' },
    {
      name: 'empty_suffix_suffix_reject',
      left: suffix(''),
      right: suffix('a'),
      expected: 'reject',
    },
    { name: 'prefix_suffix_reject', left: prefix('a'), right: suffix('b'), expected: 'reject' },
    { name: 'prefix_contains_reject', left: prefix('a'), right: contains('b'), expected: 'reject' },
    { name: 'suffix_contains_reject', left: suffix('a'), right: contains('b'), expected: 'reject' },
    {
      name: 'contains_contains_reject',
      left: contains('a'),
      right: contains('b'),
      expected: 'reject',
    },
    {
      name: 'regex_regex_identical_reject',
      left: regex('a.*'),
      right: regex('a.*'),
      expected: 'reject',
    },
    {
      name: 'regex_regex_distinct_indeterminate',
      left: regex('a.*'),
      right: regex('.*a'),
      expected: 'indeterminate',
    },
    {
      name: 'regex_prefix_indeterminate',
      left: regex('^a'),
      right: prefix('a'),
      expected: 'indeterminate',
    },
    {
      name: 'regex_empty_prefix_indeterminate',
      left: regex('^a'),
      right: prefix(''),
      expected: 'indeterminate',
    },
    {
      name: 'regex_suffix_indeterminate',
      left: regex('a$'),
      right: suffix('a'),
      expected: 'indeterminate',
    },
    {
      name: 'regex_empty_suffix_indeterminate',
      left: regex('a$'),
      right: suffix(''),
      expected: 'indeterminate',
    },
    {
      name: 'regex_contains_indeterminate',
      left: regex('a'),
      right: contains('a'),
      expected: 'indeterminate',
    },
    {
      name: 'regex_empty_contains_indeterminate',
      left: regex('a'),
      right: contains(''),
      expected: 'indeterminate',
    },
    {
      name: 'prefix_field_equals_disjoint',
      left: prefix('a'),
      right: fieldEquals('kind', 'a'),
      expected: 'disjoint',
    },
    {
      name: 'prefix_field_absent_disjoint',
      left: prefix('a'),
      right: fieldAbsent('kind'),
      expected: 'disjoint',
    },
    {
      name: 'suffix_field_equals_disjoint',
      left: suffix('a'),
      right: fieldEquals('kind', 'a'),
      expected: 'disjoint',
    },
    {
      name: 'suffix_field_absent_disjoint',
      left: suffix('a'),
      right: fieldAbsent('kind'),
      expected: 'disjoint',
    },
    {
      name: 'contains_field_equals_disjoint',
      left: contains('a'),
      right: fieldEquals('kind', 'a'),
      expected: 'disjoint',
    },
    {
      name: 'contains_field_absent_disjoint',
      left: contains('a'),
      right: fieldAbsent('kind'),
      expected: 'disjoint',
    },
    {
      name: 'regex_field_equals_disjoint',
      left: regex('a'),
      right: fieldEquals('kind', 'a'),
      expected: 'disjoint',
    },
    {
      name: 'regex_field_absent_disjoint',
      left: regex('a'),
      right: fieldAbsent('kind'),
      expected: 'disjoint',
    },
    {
      name: 'field_equals_same_field_different_literals_disjoint',
      left: fieldEquals('kind', 'a'),
      right: fieldEquals('kind', 'b'),
      expected: 'disjoint',
    },
    {
      name: 'field_equals_same_field_same_literal_reject',
      left: fieldEquals('kind', 'a'),
      right: fieldEquals('kind', 'a'),
      expected: 'reject',
    },
    {
      name: 'field_equals_same_field_one_literal_absent_reject',
      left: fieldEquals('kind'),
      right: fieldEquals('kind', 'a'),
      expected: 'reject',
    },
    {
      name: 'field_equals_same_field_both_literals_absent_reject',
      left: fieldEquals('kind'),
      right: fieldEquals('kind'),
      expected: 'reject',
    },
    {
      name: 'field_equals_different_fields_reject',
      left: fieldEquals('left', 'a'),
      right: fieldEquals('right', 'b'),
      expected: 'reject',
    },
    {
      name: 'field_absent_same_field_reject',
      left: fieldAbsent('kind'),
      right: fieldAbsent('kind'),
      expected: 'reject',
    },
    {
      name: 'field_absent_different_fields_reject',
      left: fieldAbsent('left'),
      right: fieldAbsent('right'),
      expected: 'reject',
    },
    {
      name: 'field_equals_field_absent_same_field_disjoint',
      left: fieldEquals('kind', 'a'),
      right: fieldAbsent('kind'),
      expected: 'disjoint',
    },
    {
      name: 'field_equals_field_absent_different_fields_reject',
      left: fieldEquals('left', 'a'),
      right: fieldAbsent('right'),
      expected: 'reject',
    },
  ];

  it.each(cases)('$name', ({ left, right, expected }) => {
    expect(classifyDiscriminatorPair(left, right).tag).toBe(expected);
    expect(classifyDiscriminatorPair(right, left).tag).toBe(expected);
  });

  it('only Reject classifications produce ambiguous-discriminator validation errors', () => {
    const errorsFor = (left: DiscriminatorRule, right: DiscriminatorRule) =>
      validateSchemaGraph({
        defs: new Map(),
        root: schemaType({
          tag: 'union',
          branches: [
            { tag: 'left', body: t.string(), discriminator: left, metadata: emptyMetadata() },
            { tag: 'right', body: t.string(), discriminator: right, metadata: emptyMetadata() },
          ],
        }),
      }).filter((error) => error.code === 'union-ambiguous-discriminators');

    expect(errorsFor(prefix('a'), contains('b'))).toHaveLength(1);
    expect(errorsFor(prefix('a'), prefix('b'))).toEqual([]);
    expect(errorsFor(regex('^a'), prefix('a'))).toEqual([]);
  });

  it('rejects Text union bodies for string rules', () => {
    const errors = validateSchemaGraph({
      defs: new Map(),
      root: schemaType({
        tag: 'union',
        branches: [
          {
            tag: 'text',
            body: schemaType({ tag: 'text', restrictions: {} }),
            discriminator: prefix('a'),
            metadata: emptyMetadata(),
          },
        ],
      }),
    });
    expect(errors.map((error) => error.code)).toContain('union-string-rule-on-non-string-body');
  });

  it('rejects field-equals literals on Text fields', () => {
    const errors = validateSchemaGraph({
      defs: new Map(),
      root: schemaType({
        tag: 'union',
        branches: [
          {
            tag: 'text-field',
            body: t.record([field('kind', schemaType({ tag: 'text', restrictions: {} }))]),
            discriminator: fieldEquals('kind', 'a'),
            metadata: emptyMetadata(),
          },
        ],
      }),
    });
    expect(errors.map((error) => error.code)).toContain(
      'union-field-equals-literal-on-non-string-field',
    );
  });
});

describe('flat-carrier DAG sharing (decode expands shared nodes)', () => {
  it('a value tree whose siblings share one child node index decodes correctly', () => {
    // node 0 is referenced by two record fields (a DAG, not a cycle).
    const wit: WitSchemaValueTree = {
      valueNodes: [
        { tag: 's32-value', val: 7 },
        { tag: 'record-value', val: [0, 0] },
      ],
      root: 1,
    };
    const decoded = schemaValueFromWit(wit);
    expect(decoded).toEqual(v.record([v.s32(7), v.s32(7)]));
    // Re-encoding canonicalises (sharing is expanded), so the node count grows.
    const reencoded = schemaValueToWit(decoded);
    expect(reencoded.valueNodes.length).toBe(3);
  });

  it('a type graph whose siblings share one type node index decodes correctly', () => {
    const m = emptyMetadata();
    const wit: WitSchemaGraph = {
      typeNodes: [
        { body: { tag: 's32-type', val: undefined }, metadata: m },
        {
          body: {
            tag: 'record-type',
            val: [
              { name: 'a', body: 0, metadata: m },
              { name: 'b', body: 0, metadata: m },
            ],
          },
          metadata: m,
        },
      ],
      defs: [],
      root: 1,
    };
    const decoded = schemaGraphFromWit(wit);
    expect(decoded.root).toEqual(t.record([field('a', t.s32()), field('b', t.s32())]));
  });
});

describe('metadata and roles', () => {
  it('metadata envelope (doc/aliases/examples/deprecated/role) round-trips', () => {
    const graph: SchemaGraph = {
      defs: new Map(),
      root: {
        body: { tag: 'record', fields: [field('x', t.s32())] },
        metadata: {
          doc: 'a record',
          aliases: ['rec', 'r'],
          examples: ['{"x":1}'],
          deprecated: 'use Y',
          role: { tag: 'multimodal' },
        },
      },
    };
    roundtripGraph(graph);

    const graph2: SchemaGraph = {
      defs: new Map(),
      root: {
        body: { tag: 'list', element: t.s32() },
        metadata: { aliases: [], examples: [], role: { tag: 'other', val: 'custom-role' } },
      },
    };
    roundtripGraph(graph2);
  });
});
