import { AgentStream, defineAgent, method, s } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';

const item = z.object({ count: s.u32(), labels: z.array(z.string().optional()) });
const suffix = z.string();
function configuration() {
  return { group: z.object({ title: z.string() }).optional(), key: s.secret(z.string()) };
}
const counter = defineAgent({
  name: ['Count', 'er'].join(''),
  id: {},
  config: configuration(),
  methods: {
    scalar: method({ input: { value: s.u32() }, returns: s.u32() }),
    remote: method({ input: { value: s.u32() }, returns: s.u32() }),
    principalRef: method({ input: { who: s.principalRef() }, returns: s.principalRef() }),
    unitResult: method({
      input: { result: s.result(z.void(), z.string()) },
      returns: s.result(z.void(), z.string()),
    }),
    stream: method({
      input: { values: s.stream(item), suffix },
      returns: s.stream(item),
    }),
    configured: method({ input: {}, returns: z.string() }),
  },
});

counter.implement({
  init: () => ({}),
  methods: {
    scalar: ({ value }) => value + 1,
    remote: async ({ value }) => (await counter.client.upsert({})).scalar({ value }),
    principalRef: ({ who }) => who,
    unitResult: ({ result }) => result,
    async configured() {
      return `${this.config.group?.title ?? 'absent'}:${await this.config.key.get()}`;
    },
    stream({ values, suffix }) {
      return AgentStream.from(
        (async function* () {
          for await (const value of values) {
            yield { count: value.count + 3, labels: [...value.labels, suffix] };
          }
        })(),
      );
    },
  },
});
