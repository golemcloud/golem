import { Effect, Schema, Stream } from 'effect';
import { Agents, defineAgent, Ids, method, WitTypes, Tool } from '@golemcloud/effect-golem';
import { hrtime } from 'node:process';

const U32 = WitTypes.Uint32;
const U64 = WitTypes.Uint64;
const Values = WitTypes.AgentStream(U32);
const Nested = Schema.Struct({ label: Schema.String, values: Values });
const NestedStream = WitTypes.AgentStream(Nested);
const decodeGate = Schema.decodeUnknownSync(Ids.PromiseId);
const encodeGate = Schema.encodeSync(Ids.PromiseId);
const Summary = Schema.Struct({ chunks_read: U32, bytes_read: U64, output_closed: Schema.Boolean });

const ToolClient = Tool.client(Tool.toolDefinition('streaming').command('produce', produce => produce.body(body => body
    .positional('chunk-count', U32).positional('chunk-size', U32).output({ required: true })
    .returns(Summary))));

defineAgent({
    name: 'ToolStreamingCaller', id: { name: Schema.String },
    methods: { benchmark_producer: method({ input: { chunk_count: U32, chunk_size: U32 }, success: Schema.Struct({ first_chunk_nanos: U64, total_nanos: U64, chunks_read: U32 }) }) },
}).implement({
    init: () => Effect.void,
    methods: () => ({
        benchmark_producer: ({ chunk_count, chunk_size }) => Effect.gen(function* () {
            if (!chunk_count || !chunk_size) throw new Error('chunk dimensions must be positive');
            const started = hrtime.bigint();
            let bytes = 0;
            let first = 0n;
            const result = yield* ToolClient.produce({ chunkCount: chunk_count, chunkSize: chunk_size }, {
              stdout: stream => Stream.runForEach(stream, chunk => Effect.sync(() => {
                if (!bytes && chunk.length) first = hrtime.bigint() - started;
                for (const byte of chunk) {
                    if (byte !== Math.floor(bytes / chunk_size) % 251) throw new Error('incorrect tool byte');
                    bytes++;
                }
              })),
            });
            const summary = Schema.decodeUnknownSync(Summary)(result);
            if (bytes !== chunk_count * chunk_size || summary.chunks_read !== chunk_count ||
                summary.bytes_read !== BigInt(bytes) || summary.output_closed) throw new Error('incorrect tool summary');
            return { first_chunk_nanos: first, total_nanos: hrtime.bigint() - started, chunks_read: chunk_count };
        }).pipe(Effect.scoped, Effect.orDie),
    }),
});

function output(length: number, domain: number, gate?: typeof Ids.PromiseId.Type) {
    const prefix = Math.min(length, Math.min(8, Math.max(1, Math.floor(length / 4))));
    const stream = Stream.fromIterable(Array.from({ length }, (_, index) => index)).pipe(
        Stream.mapEffect(index => gate && index === prefix
            ? Agents.Promises.await(encodeGate(gate)).pipe(Effect.as(domain + index * 3), Effect.orDie)
            : Effect.succeed(domain + index * 3)),
    );
    return Effect.gen(function* () {
        const context = yield* Effect.context<Stream.Services<typeof stream>>();
        return stream.pipe(Stream.provideContext(context));
    });
}

const Target = defineAgent({
    name: 'StreamingRpcTarget',
    id: { name: Schema.String },
    methods: {
        benchmark_output: method({ input: { length: U32, domain: U32 }, success: Values }),
        benchmark_gated_output: method({ input: { length: U32, domain: U32, gate: Ids.PromiseId }, success: Values }),
        benchmark_gated_siblings: method({ input: { length: U32, left_gate: Ids.PromiseId, right_gate: Ids.PromiseId }, success: Schema.Tuple([Values, Values]) }),
        benchmark_gated_nested_siblings: method({ input: { length: U32, left_gate: Ids.PromiseId, right_gate: Ids.PromiseId }, success: Schema.Tuple([NestedStream, NestedStream]) }),
        produce_binary_chunks: method({ input: { chunk_count: U32, chunk_size: U32 }, success: WitTypes.AgentStream(Schema.Array(WitTypes.Uint8)) }),
        create_output_gate: method({ input: {}, success: Ids.PromiseId }),
        ping: method({ input: {}, success: U64 }),
        increment: method({ input: {}, success: U64 }),
    },
});

Target.implement({
    init: () => Effect.succeed({ scalar: 0n }),
    methods: state => ({
        benchmark_output: ({ length, domain }) => output(length, domain),
        benchmark_gated_output: ({ length, domain, gate }) => output(length, domain, gate),
        benchmark_gated_siblings: ({ length, left_gate, right_gate }) => Effect.gen(function* () {
            return [yield* output(length, 1000, left_gate), yield* output(length + 3, 100000, right_gate)] as const;
        }),
        benchmark_gated_nested_siblings: ({ length, left_gate, right_gate }) => Effect.gen(function* () {
            return [Stream.make({ label: 'left', values: yield* output(length, 1000, left_gate) }),
                    Stream.make({ label: 'right', values: yield* output(length + 3, 100000, right_gate) })] as const;
        }),
        produce_binary_chunks: ({ chunk_count, chunk_size }) => Effect.succeed(Stream.fromIterable(
            Array.from({ length: chunk_count }, (_, index) => index)
        ).pipe(Stream.map(index => Array<number>(chunk_size).fill(index % 251)))),
        create_output_gate: () => Agents.Promises.create.pipe(Effect.map(decodeGate), Effect.orDie),
        ping: () => Effect.succeed(42n),
        increment: () => Effect.sync(() => ++state.scalar),
    }),
});

defineAgent({
    name: 'StreamingRpcCaller',
    id: { name: Schema.String },
    methods: {
        benchmark_producer: method({ input: { chunk_count: U32, chunk_size: U32 }, success: Schema.Struct({ first_chunk_nanos: U64, total_nanos: U64, chunks_read: U32 }) }),
        call_stream_free: method({ input: {}, success: U64 }),
    },
}).implement({
    init: id => Effect.succeed(id),
    methods: state => ({
        call_stream_free: () => Effect.gen(function* () {
            const client = yield* Target.client.upsert(state);
            return yield* client.increment({});
        }).pipe(Effect.scoped, Effect.orDie),
        benchmark_producer: ({ chunk_count, chunk_size }) => Effect.gen(function* () {
            if (chunk_count === 0) throw new Error('chunk count must be positive');
            const started = hrtime.bigint();
            const client = yield* Target.client.upsert(state);
            const stream = yield* client.produce_binary_chunks({ chunk_count, chunk_size });
            let first = 0n;
            let count = 0;
            yield* Stream.runForEach(stream, bytes => Effect.sync(() => {
                if (count === 0) first = hrtime.bigint() - started;
                if (bytes.length !== chunk_size || !bytes.every(b => b === count % 251)) throw new Error(`incorrect chunk ${count}`);
                count++;
            }));
            if (count !== chunk_count) throw new Error('incorrect chunk count');
            return { first_chunk_nanos: first, total_nanos: hrtime.bigint() - started, chunks_read: count };
        }).pipe(Effect.scoped, Effect.orDie),
    }),
});
