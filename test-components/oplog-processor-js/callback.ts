import type { oplogProcessor } from 'oplog-processor-guest';

function uuid({ highBits, lowBits }: oplogProcessor.AgentId['uuid']): string {
  const hex = highBits.toString(16).padStart(16, '0') + lowBits.toString(16).padStart(16, '0');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function callbackBody(
  batch: {
    readonly accountInfo: oplogProcessor.AccountInfo;
    readonly agentId: oplogProcessor.AgentId;
    readonly firstEntryIndex: bigint;
    readonly entries: readonly oplogProcessor.OplogEntry[];
  },
  settings: { readonly batchLimit: number; readonly labels: readonly string[] },
): string {
  return JSON.stringify({
    source_worker_id: uuid(batch.agentId.uuid),
    account_id: uuid(batch.accountInfo.accountId.uuid),
    first_entry_index: batch.firstEntryIndex.toString(),
    entry_count: batch.entries.length,
    invocations: batch.entries.flatMap((entry) => {
      if (entry.tag !== 'agent-invocation-started') return [];
      const operation = entry.val.operation;
      return operation.tag === 'agent-method' ? [{ fn_name: operation.val }] : [];
    }),
    settings: { batch_limit: settings.batchLimit, labels: settings.labels },
  });
}
