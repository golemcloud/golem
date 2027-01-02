import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';
import { evaluated } from './lazy-imports/shared';

// Awaited through a function, and the imported module shares a dependency with this one.
const load = async () => await import('./lazy-imports/b');
const b = await load();
const again = await import('./lazy-imports/b');
const c = await b.nested();
const optional = await import('./lazy-imports/throws').then(
  () => 'loaded',
  (error: Error) => error.message,
);
const state = JSON.stringify({
  names: [b?.name, c?.name],
  same: b === again,
  optional,
  evaluated,
});

defineAgent({
  name: 'LazyImports',
  description: state,
  id: {},
  methods: { late: method({ input: {}, returns: z.string() }) },
}).implement({
  init: () => ({}),
  methods: {
    late: async () => (await import('./lazy-imports/late')).name,
  },
});
