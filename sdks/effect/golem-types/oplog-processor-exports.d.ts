declare module 'oplog-processor-guest' {
  import * as golemApi150Host from 'golem:api/host@1.5.0';
  import * as golemApi150Oplog from 'golem:api/oplog@1.5.0';
  import * as golemCore200Types from 'golem:core/types@2.0.0';
  import * as wasiClocks030SystemClock from 'wasi:clocks/system-clock@0.3.0';
  export namespace oplogProcessor {
    /**
     * Declares the configuration of one installation of this processor.
     */
    export function describeInstallationConfig(): InstallationConfigSchema;
    /**
     * Called when one of the agents the plugin is activated on has written new entries to its oplog.
     * There are no guarantees for the number of processors running at the same time, and different entries from the same agent
     * may be sent to different processor instances.
     * The `account-info` parameters contains details of the account the installation belongs to.
     * Read the installation's configuration through `golem:agent/host.get-config-value`.
     * The `agent-id` parameter identifies the agent.
     * The `metadata` parameter contains the agent metadata captured when the batch was prepared.
     * Retries of that batch retain the same metadata.
     * The `first-entry-index` parameter contains the index of the first entry in the list of `entries`.
     * The `entries` parameter always contains at least one element.
     * For now, the entries hold no user's verified claims, no processor's delivery state and no processor's installation parameters; the agent's stored oplog keeps all three.
     * This is an interim rule. Once delivery needs the installation's permission to read the agent's oplog, and access values in installation parameters are typed fields, a processor gets the complete entries.
     * @throws string
     */
    export function process(accountInfo: AccountInfo, agentId: AgentId, metadata: AgentMetadata, firstEntryIndex: OplogIndex, entries: OplogEntry[]): Promise<void>;
    export type Datetime = wasiClocks030SystemClock.Instant;
    export type AccountId = golemCore200Types.AccountId;
    export type AgentId = golemCore200Types.AgentId;
    export type SchemaGraph = golemCore200Types.SchemaGraph;
    export type SchemaValueTree = golemCore200Types.SchemaValueTree;
    export type TypeNodeIndex = golemCore200Types.TypeNodeIndex;
    export type OplogIndex = golemApi150Host.OplogIndex;
    export type AgentMetadata = golemApi150Host.AgentMetadata;
    export type OplogEntry = golemApi150Oplog.OplogEntry;
    export type AccountInfo = {
      accountId: AccountId;
    };
    export type InstallationConfigField = {
      path: string[];
      valueType: TypeNodeIndex;
      defaultValue?: SchemaValueTree;
    };
    export type InstallationConfigSchema = {
      schema: SchemaGraph;
      fields: InstallationConfigField[];
    };
    export type Result<T, E> = { tag: 'ok', val: T } | { tag: 'err', val: E };
  }
}
