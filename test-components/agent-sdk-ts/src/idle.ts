import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';
import { invocationId } from 'golem:agent/invocation-context@2.0.0';

export const TsIdleProbe = defineAgent({
  name: 'TsIdleProbe',
  id: { name: z.string() },
  serial: true,
  methods: {
    park: method({ input: {}, returns: z.string() }),
    release: method({ input: {}, returns: z.string() }),
    completed: method({ input: {}, returns: z.boolean() }),
    observations: method({ input: {}, returns: z.array(z.string()) }),
  },
});

TsIdleProbe.implement({
  init: () => ({
    release: () => {}, completed: 0, observations: [] as string[],
  }),
  methods: {
    park() {
      const owner = invocationId()!.id;
      const identity = `${owner.highBits}:${owner.lowBits}`;
      this.observations.push(identity);
      const queue = new Promise<void>((resolve) => { this.release = resolve; });
      void queue.then(() => {
        const after = invocationId()!.id;
        this.observations.push(`${after.highBits}:${after.lowBits}`);
        this.completed += 1;
      });
      return identity;
    },
    release() {
      const owner = invocationId()!.id;
      this.release();
      return `${owner.highBits}:${owner.lowBits}`;
    },
    completed() { return this.completed === 1; },
    observations() { return this.observations; },
  },
});
