import { z } from 'zod';
import { defineAgent, method, http, s, oplogCommit } from '@golemcloud/golem-ts-sdk';
import { randomBytes } from 'node:crypto';
import './streaming.js';

import * as common from 'common/lib';

async function oplogHeavyWithCommit(length: number, commit: boolean): Promise<number> {
    let result = 0;
    for (let i = 0; i < length; i++) {
        result ^= randomBytes(4).readUInt32LE();
        if (commit) await oplogCommit(1);
    }
    return result >>> 0;
}

const oplogMethod = method({
    input: { length: s.u32(), commit: z.boolean() },
    returns: s.u32(),
});

export const BenchmarkAgent = defineAgent({
    name: 'BenchmarkAgent',
    id: { name: z.string() },
    http: http.mount('/{name}'),
    methods: {
        echo: method({
            input: { message: z.string() },
            returns: z.string(),
            http: http.post('/echo/{message}'),
        }),
        largeInput: method({
            input: { input: s.uint8Array() },
            returns: z.number(),
            http: http.post('/large-input'),
        }),
        cpuIntensive: method({
            input: { length: z.number() },
            returns: z.number(),
            http: http.post('/cpu-intensive'),
        }),
        oplogHeavy: method({
            input: { length: z.number() },
            returns: z.number(),
        }),
        oplogHeavyWithCommit: oplogMethod,
        sleep: method({ input: { millis: s.u64() }, returns: z.boolean() }),
    },
});

export const BenchmarkAgentImpl = BenchmarkAgent.implement({
    init: ({ id }) => ({ name: id.name }),
    methods: {
        echo({ message }) {
            return common.echo(message);
        },
        largeInput({ input }) {
            return common.largeInput(input);
        },
        cpuIntensive({ length }) {
            return common.cpuIntensive(length);
        },
        oplogHeavy({ length }) {
            return common.oplogHeavy(length);
        },
        async oplogHeavyWithCommit({ length, commit }) {
            return oplogHeavyWithCommit(length, commit);
        },
        async sleep({ millis }) {
            await new Promise(resolve => setTimeout(resolve, Number(millis)));
            return true;
        },
    },
});

export const EphemeralBenchmarkAgent = defineAgent({
    name: 'EphemeralBenchmarkAgent',
    id: { name: z.string() },
    mode: 'ephemeral',
    methods: { oplogHeavyWithCommit: oplogMethod },
}).implement({
    init: () => ({}),
    methods: {
        async oplogHeavyWithCommit({ length, commit }) {
            return oplogHeavyWithCommit(length, commit);
        },
    },
});

export const RpcBenchmarkAgent = defineAgent({
    name: 'RpcBenchmarkAgent',
    id: { name: z.string() },
    methods: {
        echo: method({ input: { message: z.string() }, returns: z.string() }),
        largeInput: method({ input: { input: s.uint8Array() }, returns: z.number() }),
        cpuIntensive: method({ input: { length: z.number() }, returns: z.number() }),
        oplogHeavy: method({ input: { length: z.number() }, returns: z.number() }),
    },
});

export const RpcBenchmarkAgentImpl = RpcBenchmarkAgent.implement({
    init: ({ id }) => ({ name: id.name }),
    methods: {
        async echo({ message }) {
            return await (await BenchmarkAgent.client.upsert({ name: this.name })).echo({ message });
        },
        async largeInput({ input }) {
            return await (await BenchmarkAgent.client.upsert({ name: this.name })).largeInput({ input });
        },
        async cpuIntensive({ length }) {
            return await (await BenchmarkAgent.client.upsert({ name: this.name })).cpuIntensive({ length });
        },
        async oplogHeavy({ length }) {
            return await (await BenchmarkAgent.client.upsert({ name: this.name })).oplogHeavy({ length });
        },
    },
});
