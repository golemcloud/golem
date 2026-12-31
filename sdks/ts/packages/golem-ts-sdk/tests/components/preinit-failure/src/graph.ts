import type { SchemaGraph } from 'golem:core/types@2.0.0';

const metadata = { aliases: [], examples: [] };

export const boolean: SchemaGraph = {
  typeNodes: [{ body: { tag: 'bool-type' }, metadata }],
  defs: [],
  root: 0,
};
