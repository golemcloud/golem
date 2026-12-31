import { defineAgent, method } from '@golemcloud/golem-ts-sdk';
import { z } from 'zod';
import { evaluations } from './lazy-import/evaluations.js';

/** Imports a module on first use. Each evaluation of that module records a new random ID. */
export const LazyImport = defineAgent({
  name: 'LazyImport',
  id: { name: z.string() },
  methods: {
    evaluations: method({ input: {}, returns: z.array(z.string()) }),
    load: method({ input: {}, returns: z.string() }),
  },
});

LazyImport.implement({
  init: () => ({}),
  methods: {
    evaluations: () => evaluations,
    load: async () => (await import('./lazy-import/on-use.js')).evaluation,
  },
});
