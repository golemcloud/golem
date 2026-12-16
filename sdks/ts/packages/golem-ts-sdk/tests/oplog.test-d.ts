import { expectTypeOf } from 'vitest';
import { GetOplog } from '../src/host/oplog';

declare const oplog: GetOplog;

for (const { entry } of oplog.getNext() ?? []) {
  if (entry.tag === 'agent-invocation-finished' || entry.tag === 'agent-invocation-failed') {
    expectTypeOf(entry.val.awaitsSettlement).toEqualTypeOf<boolean>();
  }
  if (entry.tag === 'agent-invocation-failed') {
    expectTypeOf(entry.val.startIndex).toEqualTypeOf<bigint>();
  }
}
