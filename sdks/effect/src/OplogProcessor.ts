import { Effect } from "effect"
import type { oplogProcessor } from "oplog-processor-guest"
import type { ConfigClass, ConfigFields, ConfigShape } from "./Config.js"
import { HostLive, type HostServices } from "./host/HostLive.js"
import { withCustomScopes } from "./internal/customScope.js"
import { composeSchemaGraphs } from "./internal/schema-model/builder.js"
import { GraphEncoder } from "./internal/schema-model/wit.js"

/** A batch delivered from one source agent's oplog. @since 1.6.0 @category models */
export interface Batch {
  readonly accountInfo: oplogProcessor.AccountInfo
  readonly agentId: oplogProcessor.AgentId
  readonly metadata: oplogProcessor.AgentMetadata
  readonly firstEntryIndex: oplogProcessor.OplogIndex
  readonly entries: readonly oplogProcessor.OplogEntry[]
}

/**
 * Define the `oplogProcessor` export of an oplog processor guest. The processor provides the
 * installation's typed config service to each batch effect.
 * @since 1.6.0
 * @category constructors
 */
export const define = <const F extends ConfigFields, E>(definition: {
  readonly config: ConfigClass<F>
  readonly process: (batch: Batch) => Effect.Effect<void, E, HostServices | ConfigShape<F>>
}): typeof oplogProcessor => {
  const compiled = Effect.runSync(definition.config.__compile())
  for (const leaf of compiled.leaves) {
    if (leaf.source !== "local") {
      throw new TypeError(`Processor installation config '${leaf.path.join(".")}' must be static`)
    }
  }
  return {
    describeInstallationConfig() {
      const composed = composeSchemaGraphs(compiled.graphs)
      const encoder = new GraphEncoder(composed.defs)
      const fields = compiled.declarations(composed.roots.map((root) => encoder.encodeType(root)))
      return {
        schema: encoder.finish(),
        fields: fields.map(({ path, valueType, defaultValue }) => ({
          path,
          valueType,
          defaultValue,
        })),
      }
    },
    async process(accountInfo, agentId, metadata, firstEntryIndex, entries) {
      const program = Effect.suspend(() =>
        definition.process({ accountInfo, agentId, metadata, firstEntryIndex, entries }),
      ).pipe(Effect.provide(definition.config.layer))
      try {
        await Effect.runPromise(Effect.provide(withCustomScopes(program), HostLive))
      } catch (error) {
        // wasm-rquickjs lowers a rejected string to the WIT result's error arm.
        throw error instanceof Error ? error.message : String(error)
      }
    },
  }
}
