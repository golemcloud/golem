import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';

const value = [7, 5, 3].reduce((sum, item) => sum * 2 + item, 0);
let saves = 0;

defineAgent({
  name: 'JsGuestSmoke',
  description: `TS initialized value: ${value}, clock: ${Date.now()}`,
  id: {},
  snapshotting: { everyNInvocations: 1 },
  methods: { get: method({ input: {}, returns: z.number() }) },
}).implement({
  init: () => ({}),
  methods: { get: () => value },
  snapshot: {
    async save() {
      saves++;
      if (saves === 1) throw 'save string rejection';
      if (saves === 2) throw new Error('save Error rejection');
      return new Uint8Array([17, 43]);
    },
    load: () => ({}),
  },
});
