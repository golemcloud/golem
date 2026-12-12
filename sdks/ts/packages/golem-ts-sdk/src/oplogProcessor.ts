import type { oplogProcessor } from 'oplog-processor-guest';
import {
  buildConfigAccessor,
  collectConfigLeaves,
  compileConfigTree,
  type ConfigSpec,
} from './config';
import type { ConfigView } from './defineAgent';
import { mergeGraphDefs } from './internal/schema-model/builder';
import { GraphEncoder, schemaValueToWit } from './internal/schema-model/wit';

/** A batch delivered from one source agent's oplog. */
export interface OplogBatch {
  readonly accountInfo: oplogProcessor.AccountInfo;
  readonly agentId: oplogProcessor.AgentId;
  readonly metadata: oplogProcessor.AgentMetadata;
  readonly firstEntryIndex: oplogProcessor.OplogIndex;
  readonly entries: readonly oplogProcessor.OplogEntry[];
}

/** Define the `oplogProcessor` export of an oplog processor guest. Config getters read installation values from the host. */
export function defineOplogProcessor<const C extends ConfigSpec>(definition: {
  readonly config: C;
  readonly process: (batch: OplogBatch, config: ConfigView<C>) => void | Promise<void>;
}): typeof oplogProcessor {
  const tree = compileConfigTree(definition.config);
  const leaves = collectConfigLeaves(tree);
  for (const leaf of leaves) {
    if (leaf.source !== 'local') {
      throw new TypeError(`Processor installation config '${leaf.path.join('.')}' must be static`);
    }
  }
  const config = buildConfigAccessor(tree) as ConfigView<C>;
  return {
    describeInstallationConfig() {
      const encoder = new GraphEncoder(mergeGraphDefs(leaves.map((leaf) => leaf.graph)));
      const fields = leaves.map(({ path, graph, defaultValue }) => ({
        path: [...path],
        valueType: encoder.encodeType(graph.root),
        defaultValue: defaultValue === undefined ? undefined : schemaValueToWit(defaultValue),
      }));
      return { schema: encoder.finish(), fields };
    },
    async process(accountInfo, agentId, metadata, firstEntryIndex, entries) {
      try {
        await definition.process(
          { accountInfo, agentId, metadata, firstEntryIndex, entries },
          config,
        );
      } catch (error) {
        // wasm-rquickjs lowers a rejected string to the WIT result's error arm.
        throw error instanceof Error ? error.message : String(error);
      }
    },
  };
}
