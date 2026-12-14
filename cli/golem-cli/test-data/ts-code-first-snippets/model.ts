import { z } from 'zod';
import { s } from '@golemcloud/golem-ts-sdk';
import type { StandardSchemaV1 } from '@golemcloud/golem-ts-sdk/schema';

// Shared schemas use Zod for ordinary values and Golem markers for explicit sums.
// The accompanying type aliases describe their native guest values.

export const SimpleInterfaceType = z.object({
  n: z.number(),
});
export type SimpleInterfaceType = z.infer<typeof SimpleInterfaceType>;

export const ObjectType = z.object({
  a: z.string(),
  b: z.number(),
  c: z.boolean(),
});
export type ObjectType = z.infer<typeof ObjectType>;

// Explicit cases retain their identity even when payload shapes overlap.
export const UnionType = s.variant({
  number: z.number(),
  text: z.string(),
  boolean: z.boolean(),
  object: ObjectType,
});
export type UnionType = StandardSchemaV1.InferOutput<typeof UnionType>;

export const ListType = z.array(z.string());
export type ListType = z.infer<typeof ListType>;

export const ListComplexType = z.array(ObjectType);
export type ListComplexType = z.infer<typeof ListComplexType>;

export const TupleType = z.tuple([z.string(), z.number(), z.boolean()]);
export type TupleType = z.infer<typeof TupleType>;

export const TupleComplexType = z.tuple([z.string(), z.number(), ObjectType]);
export type TupleComplexType = z.infer<typeof TupleComplexType>;

export const MapType = z.map(z.string(), z.number());
export type MapType = z.infer<typeof MapType>;

export const BooleanType = z.boolean();
export type BooleanType = z.infer<typeof BooleanType>;

export const StringType = z.string();
export type StringType = z.infer<typeof StringType>;

export const NumberType = z.number();
export type NumberType = z.infer<typeof NumberType>;

// The resolved value of the original `Promise<string>` return type.
export const PromiseType = z.string();
export type PromiseType = z.infer<typeof PromiseType>;

export const ObjectComplexType = s.record({
  a: z.string(),
  b: z.number(),
  c: z.boolean(),
  d: ObjectType,
  e: UnionType,
  f: ListType,
  g: ListComplexType,
  h: TupleType,
  i: TupleComplexType,
  j: MapType,
  k: SimpleInterfaceType,
});
export type ObjectComplexType = StandardSchemaV1.InferOutput<typeof ObjectComplexType>;

export const UnionComplexType = s.variant({
  number: z.number(),
  text: z.string(),
  boolean: z.boolean(),
  complex: ObjectComplexType,
  union: UnionType,
  tuple: TupleType,
  complexTuple: TupleComplexType,
  simple: SimpleInterfaceType,
  map: MapType,
  list: ListType,
  objects: ListComplexType,
});
export type UnionComplexType = StandardSchemaV1.InferOutput<typeof UnionComplexType>;

// A tagged (discriminated) union keyed on `tag`. Cases `i`/`j` carry no payload.
export const TaggedUnion = s.variant({
  a: z.string(),
  b: z.number(),
  c: z.boolean(),
  d: UnionType,
  e: ObjectType,
  f: ListType,
  g: TupleType,
  h: SimpleInterfaceType,
  i: undefined,
  j: undefined,
});
export type TaggedUnion = StandardSchemaV1.InferOutput<typeof TaggedUnion>;

// Literal-valued payloads remain distinct from payloadless Enum cases.
export const UnionWithLiterals = s.variant({
  lit1: z.literal('lit1'),
  lit2: z.literal('lit2'),
  lit3: z.literal('lit3'),
  boolean: z.boolean(),
});
export type UnionWithLiterals = StandardSchemaV1.InferOutput<typeof UnionWithLiterals>;

// "foo" | "bar" | "baz" — a pure string-literal union → zod enum.
export const UnionWithOnlyLiterals = z.enum(['foo', 'bar', 'baz']);
export type UnionWithOnlyLiterals = z.infer<typeof UnionWithOnlyLiterals>;

// { a: string | undefined }
export const ObjectWithUnionWithUndefined1 = z.object({
  a: z.string().optional(),
});
export type ObjectWithUnionWithUndefined1 = z.infer<typeof ObjectWithUnionWithUndefined1>;

// An optional named string/number case.
export const ObjectWithUnionWithUndefined2 = s.record({
  a: s.option(s.variant({ text: z.string(), number: z.number() })),
});
export type ObjectWithUnionWithUndefined2 = StandardSchemaV1.InferOutput<
  typeof ObjectWithUnionWithUndefined2
>;

// A second optional named string/number case for the optional-parameter fixture.
export const ObjectWithUnionWithUndefined3 = s.record({
  a: s.option(s.variant({ text: z.string(), number: z.number() })),
});
export type ObjectWithUnionWithUndefined3 = StandardSchemaV1.InferOutput<
  typeof ObjectWithUnionWithUndefined3
>;

// { a?: string | undefined }
export const ObjectWithUnionWithUndefined4 = z.object({
  a: z.string().optional(),
});
export type ObjectWithUnionWithUndefined4 = z.infer<typeof ObjectWithUnionWithUndefined4>;

// { ok?: string; err?: string }
export const ResultLikeWithNoTag = z.object({
  ok: z.string().optional(),
  err: z.string().optional(),
});
export type ResultLikeWithNoTag = z.infer<typeof ResultLikeWithNoTag>;

// { tag: 'okay'; value: string } | { tag: 'error'; value?: string }
export const ResultLike = z.discriminatedUnion('tag', [
  z.object({ tag: z.literal('okay'), value: z.string() }),
  z.object({ tag: z.literal('error'), value: z.string().optional() }),
]);
export type ResultLike = z.infer<typeof ResultLike>;

// { tag: 'ok', okVal: void } | { tag: 'err', errVal: void }
export const ResultLikeWithVoid = z.discriminatedUnion('tag', [
  z.object({ tag: z.literal('ok'), okVal: z.void() }),
  z.object({ tag: z.literal('err'), errVal: z.void() }),
]);
export type ResultLikeWithVoid = z.infer<typeof ResultLikeWithVoid>;

// { tag: 'ok'; value: string } | { tag: 'err'; value: string }
export const ResultExact = z.discriminatedUnion('tag', [
  z.object({ tag: z.literal('ok'), value: z.string() }),
  z.object({ tag: z.literal('err'), value: z.string() }),
]);
export type ResultExact = z.infer<typeof ResultExact>;

// Recursive tree: `Tree` references itself through `children`.
export type Tree = { label: string; children: Tree[] };
export const Tree: z.ZodType<Tree> = z.lazy(() =>
  z.object({ label: z.string(), children: z.array(Tree) }),
);

export const InterfaceType = s.record({
  numberProp: z.number(),
  stringProp: z.string(),
  booleanProp: z.boolean(),
  bigintProp: s.s64(),
  trueProp: z.literal(true),
  falseProp: z.literal(false),
  optionalProp: z.number().optional(),
  nestedProp: SimpleInterfaceType,
  unionProp: UnionType,
  unionComplexProp: UnionComplexType,
  objectProp: ObjectType,
  objectComplexProp: ObjectComplexType,
  listProp: ListType,
  listObjectProp: ListComplexType,
  tupleProp: TupleType,
  tupleObjectProp: TupleComplexType,
  mapProp: MapType,
  uint8ArrayProp: s.uint8Array(),
  uint16ArrayProp: s.uint16Array(),
  uint32ArrayProp: s.uint32Array(),
  uint64ArrayProp: s.bigUint64Array(),
  int8ArrayProp: s.int8Array(),
  int16ArrayProp: s.int16Array(),
  int32ArrayProp: s.int32Array(),
  int64ArrayProp: s.bigInt64Array(),
  float32ArrayProp: s.float32Array(),
  float64ArrayProp: s.float64Array(),
  objectPropInlined: z.object({
    a: z.string(),
    b: z.number(),
    c: z.boolean(),
  }),
  unionPropInlined: s.variant({ text: z.string(), number: z.number() }),
});
export type InterfaceType = StandardSchemaV1.InferOutput<typeof InterfaceType>;
