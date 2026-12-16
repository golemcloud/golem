import { z } from 'zod';
import { defineAgent, method, Multimodal, Result, s } from '@golemcloud/golem-ts-sdk';

defineAgent({
  name: 'TsA2aHandler',
  id: { name: z.string() },
  methods: {
    onMessage: method({
      input: { message: s.multimodal() },
      returns: s.result(s.multimodal(), z.string()),
    }),
    handled: method({ input: {}, returns: s.u32() }),
  },
  a2a: {
    handler: 'onMessage',
    accepts: ['text/plain'],
    produces: ['text/plain', 'application/json'],
    skills: [{ id: 'echo', name: 'Echo', tags: ['test'], examples: ['hello'] }],
  },
}).implement({
  init: () => ({ handled: 0 }),
  methods: {
    // Echoes the message with a count of the messages handled so far. A first
    // text part `reject` returns the declared error; `fail` throws.
    onMessage({ message }) {
      const first = message[0];
      if (first?.tag === 'text' && first.text === 'fail') throw new Error('handler gave up');
      if (first?.tag === 'text' && first.text === 'reject')
        return Result.err('rejected by the handler');
      this.handled += 1;
      return Result.ok([...message, Multimodal.data({ handled: this.handled })]);
    },
    handled() {
      return this.handled;
    },
  },
});
