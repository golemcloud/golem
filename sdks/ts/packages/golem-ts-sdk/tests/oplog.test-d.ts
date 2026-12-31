import { expectTypeOf } from 'vitest';
import type { AwaitedRpcParameters as RawAwaitedRpcParameters } from 'golem:api/oplog@1.5.0';
import { GetOplog, type PublicOplogEntry } from '../src/host/oplog';

declare const oplog: GetOplog;

expectTypeOf<
  Extract<PublicOplogEntry, { tag: 'awaited-rpc' }>['val']
>().toEqualTypeOf<RawAwaitedRpcParameters>();

export async function checkSettlementFields(): Promise<void> {
  for (const { entry } of (await oplog.getNext()) ?? []) {
    if (entry.tag === 'agent-invocation-finished' || entry.tag === 'agent-invocation-failed') {
      expectTypeOf(entry.val.awaitsSettlement).toEqualTypeOf<boolean>();
    }
    if (entry.tag === 'agent-invocation-failed') {
      expectTypeOf(entry.val.startIndex).toEqualTypeOf<bigint>();
    }
  }
}
