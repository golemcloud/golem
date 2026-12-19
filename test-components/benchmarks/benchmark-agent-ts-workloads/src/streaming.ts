import { z } from 'zod';
import { AgentStream, Uuid, defineAgent, method, s, createPromise, awaitPromise, client, toolDefinition } from '@golemcloud/golem-ts-sdk';
import { hrtime } from 'node:process';

const U32 = s.u32() as unknown as z.ZodType<number>;
const U64 = s.u64() as unknown as z.ZodType<bigint>;
const NativeUuid = s.uuid() as unknown as z.ZodType<Uuid>;
const PromiseId = z.object({ agentId: z.object({ uuid: NativeUuid }), fingerprint: NativeUuid, oplogIdx: U64 });
const U32Stream = s.stream(U32) as unknown as z.ZodType<AgentStream<number>>;
const Nested = z.object({ label: z.string(), values: U32Stream });
const NestedStream = s.stream(Nested) as unknown as z.ZodType<AgentStream<z.infer<typeof Nested>>>;
const Report = z.object({ first_chunk_nanos: U64, total_nanos: U64, chunks_read: U32 });

const Tool = client(toolDefinition('streaming').command('produce', produce => produce.body(body => body
    .positional('chunk-count', U32).positional('chunk-size', U32).stdout({ required: true })
    .returns(z.object({ chunks_read: U32, bytes_read: U64, output_closed: z.boolean() })))));

defineAgent({
    name: 'ToolStreamingCaller', id: { name: z.string() },
    methods: { benchmark_producer: method({ input: { chunk_count: U32, chunk_size: U32 }, returns: Report }) },
}).implement({
    init: () => ({}),
    methods: {
        async benchmark_producer({ chunk_count, chunk_size }) {
            if (!chunk_count || !chunk_size) throw new Error('chunk dimensions must be positive');
            const started = hrtime.bigint();
            const invocation = Tool.produce({ chunkCount: chunk_count, chunkSize: chunk_size });
            const reader = invocation.stdout!.getReader();
            let bytes = 0;
            let first = 0n;
            try {
                for (;;) {
                    const item = await reader.read();
                    if (item.done) break;
                    if (!bytes && item.value.length) first = hrtime.bigint() - started;
                    for (const byte of item.value) {
                        if (byte !== Math.floor(bytes / chunk_size) % 251) throw new Error('incorrect tool byte');
                        bytes++;
                    }
                }
                const summary = await invocation.result;
                if (bytes !== chunk_count * chunk_size || summary.chunks_read !== chunk_count ||
                    summary.bytes_read !== BigInt(bytes) || summary.output_closed) throw new Error('incorrect tool summary');
                return { first_chunk_nanos: first, total_nanos: hrtime.bigint() - started, chunks_read: chunk_count };
            } finally { reader.releaseLock(); }
        },
    },
});

function output(length: number, domain: number, gate?: Parameters<typeof awaitPromise>[0]) {
    return AgentStream.from((async function* () {
        const prefix = Math.min(length, Math.min(8, Math.max(1, Math.floor(length / 4))));
        for (let i = 0; i < length; i++) {
            if (gate && i === prefix) await awaitPromise(gate);
            yield domain + i * 3;
        }
    })());
}

const Target = defineAgent({
    name: 'StreamingRpcTarget',
    id: { name: z.string() },
    methods: {
        benchmark_output: method({ input: { length: U32, domain: U32 }, returns: s.stream(U32) }),
        benchmark_gated_output: method({ input: { length: U32, domain: U32, gate: PromiseId }, returns: s.stream(U32) }),
        benchmark_gated_siblings: method({ input: { length: U32, left_gate: PromiseId, right_gate: PromiseId }, returns: z.tuple([U32Stream, U32Stream]) }),
        benchmark_gated_nested_siblings: method({ input: { length: U32, left_gate: PromiseId, right_gate: PromiseId }, returns: z.tuple([NestedStream, NestedStream]) }),
        produce_binary_chunks: method({ input: { chunk_count: U32, chunk_size: U32 }, returns: s.stream(s.uint8Array()) }),
        create_output_gate: method({ input: {}, returns: PromiseId }),
        ping: method({ input: {}, returns: U64 }),
        increment: method({ input: {}, returns: U64 }),
    },
});

Target.implement({
    init: () => ({ scalar: 0n }),
    methods: {
        benchmark_output: ({ length, domain }) => output(length, domain),
        benchmark_gated_output: ({ length, domain, gate }) => output(length, domain, gate),
        benchmark_gated_siblings: ({ length, left_gate, right_gate }) => [output(length, 1000, left_gate), output(length + 3, 100000, right_gate)],
        benchmark_gated_nested_siblings: ({ length, left_gate, right_gate }) => [
            AgentStream.from([{ label: 'left', values: output(length, 1000, left_gate) }]),
            AgentStream.from([{ label: 'right', values: output(length + 3, 100000, right_gate) }]),
        ],
        produce_binary_chunks: ({ chunk_count, chunk_size }) => AgentStream.from((async function* () {
            for (let i = 0; i < chunk_count; i++) yield new Uint8Array(chunk_size).fill(i % 251);
        })()),
        async create_output_gate() {
            const gate = await createPromise();
            return {
                agentId: { uuid: Uuid.from(gate.agentId.uuid) },
                fingerprint: Uuid.from(gate.fingerprint),
                oplogIdx: gate.oplogIdx,
            };
        },
        ping: () => 42n,
        increment() { return ++this.scalar; },
    },
});

defineAgent({
    name: 'StreamingRpcCaller',
    id: { name: z.string() },
    methods: {
        benchmark_producer: method({ input: { chunk_count: U32, chunk_size: U32 }, returns: Report }),
        call_stream_free: method({ input: {}, returns: U64 }),
    },
}).implement({
    init: ({ id }) => id,
    methods: {
        async call_stream_free() { return (await Target.client.upsert({ name: this.name })).increment(); },
        async benchmark_producer({ chunk_count, chunk_size }) {
            if (chunk_count === 0) throw new Error('chunk count must be positive');
            const started = hrtime.bigint();
            const stream = await (await Target.client.upsert({ name: this.name })).produce_binary_chunks({ chunk_count, chunk_size });
            let count = 0;
            let first = 0n;
            for await (const bytes of stream) {
                if (count === 0) first = hrtime.bigint() - started;
                if (bytes.length !== chunk_size || !bytes.every(b => b === count % 251)) throw new Error(`incorrect chunk ${count}`);
                count++;
            }
            if (count !== chunk_count) throw new Error('incorrect chunk count');
            return { first_chunk_nanos: first, total_nanos: hrtime.bigint() - started, chunks_read: count };
        },
    },
});
