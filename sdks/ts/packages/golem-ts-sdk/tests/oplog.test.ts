import { describe, expect, it, vi } from 'vitest';
import {
  enrichOplogEntries as rawEnrichOplogEntries,
  type OwnerKind,
  type PublicEntityInvocation as RawPublicEntityInvocation,
  type PublicOplogEntry as RawPublicOplogEntry,
} from 'golem:api/oplog@1.5.0';
import { AgentId, enrichOplogEntries } from '../src/host/oplog';

describe('oplog checkpoint enrichment', () => {
  it('preserves the source component revision while wrapping the target agent ID', () => {
    const environmentId = { uuid: { highBits: 0n, lowBits: 1n } };
    const agentId = AgentId.parse('00000007-0000-8000-8000-000000000002');
    const checkpoint: RawPublicOplogEntry = {
      tag: 'oplog-processor-checkpoint',
      val: {
        timestamp: { seconds: 1700000000n, nanoseconds: 0 },
        plugin: {
          installationId: { uuid: { highBits: 0n, lowBits: 3n } },
          installationName: 'audit',
          pluginPriority: 0,
          pluginName: 'processor',
          pluginVersion: '1.0',
          parameters: [],
        },
        sourceComponentRevision: 9007199254740993n,
        targetAgentId: AgentId.toWit(agentId),
        confirmedUpTo: 11n,
        sendingUpTo: 15n,
        lastBatchStart: 12n,
      },
    };
    vi.mocked(rawEnrichOplogEntries).mockReturnValue([
      { attribution: { tag: 'agent' }, entry: checkpoint },
    ]);

    const [attributed] = enrichOplogEntries(environmentId, agentId, [], 99n);
    expect(attributed?.attribution).toEqual({ tag: 'agent' });
    const entry = attributed?.entry;
    expect(entry?.tag).toBe('oplog-processor-checkpoint');
    if (entry?.tag !== 'oplog-processor-checkpoint') throw new Error('Expected checkpoint');
    expect(entry.val.sourceComponentRevision).toBe(9007199254740993n);
    expect(entry.val.targetAgentId).toBe('00000007-0000-8000-8000-000000000002');
    expect(entry.val.confirmedUpTo).toBe(11n);
    expect(entry.val.sendingUpTo).toBe(15n);
    expect(entry.val.lastBatchStart).toBe(12n);
  });

  it.each(['component-agent', 'oplog-processor', 'standalone-tool'] satisfies OwnerKind[])(
    'keeps the owner kind %s and the never-live mark of a create entry',
    (ownerKind) => {
      const environmentId = { uuid: { highBits: 0n, lowBits: 1n } };
      const agentId = AgentId.parse('00000007-0000-8000-8000-000000000002');
      const create = (neverLive: boolean): RawPublicOplogEntry => ({
        tag: 'create',
        val: {
          timestamp: { seconds: 1700000000n, nanoseconds: 0 },
          agentId: AgentId.toWit(agentId),
          ownerKind,
          agentMode: 'durable',
          componentRevision: 3n,
          env: [],
          createdBy: { uuid: { highBits: 0n, lowBits: 4n } },
          environmentId,
          componentSize: 1024n,
          initialTotalLinearMemorySize: 65536n,
          initialActivePlugins: [],
          localAgentConfig: [],
          instanceId: { highBits: 0n, lowBits: 5n },
          neverLive,
        },
      });
      vi.mocked(rawEnrichOplogEntries).mockReturnValue([
        { attribution: { tag: 'agent' }, entry: create(true) },
        { attribution: { tag: 'agent' }, entry: create(false) },
      ]);

      const [marked, unmarked] = enrichOplogEntries(environmentId, agentId, [], 99n).map(
        (attributed) => attributed.entry,
      );
      if (marked?.tag !== 'create' || unmarked?.tag !== 'create') {
        throw new Error('Expected create entries');
      }
      expect(marked.val.neverLive).toBe(true);
      expect(unmarked.val.neverLive).toBe(false);
      expect(marked.val.ownerKind).toBe(ownerKind);
      expect(unmarked.val.ownerKind).toBe(ownerKind);
      expect(marked.val.agentId.toString()).toBe('00000007-0000-8000-8000-000000000002');
    },
  );
  it('keeps the nested entity attribution of an entry', () => {
    const environmentId = { uuid: { highBits: 0n, lowBits: 1n } };
    const agentId = AgentId.parse('00000007-0000-8000-8000-000000000002');
    const invocation = (
      kind: 'tool' | 'tool-middleware',
      name: string,
      startIndex: bigint,
    ): RawPublicEntityInvocation => ({
      entity: { kind, name },
      startIndex,
      callMode: 'synchronous',
      operation: undefined,
    });
    vi.mocked(rawEnrichOplogEntries).mockReturnValue([
      {
        attribution: {
          tag: 'entity',
          val: {
            invocation: invocation('tool', 'lookup', 7n),
            ancestors: [invocation('tool-middleware', 'audit', 3n)],
          },
        },
        entry: { tag: 'suspend', val: { timestamp: { seconds: 1700000000n, nanoseconds: 0 } } },
      },
    ]);

    const [attributed] = enrichOplogEntries(environmentId, agentId, [], 99n);
    if (attributed?.attribution.tag !== 'entity') throw new Error('Expected an entity');
    expect(attributed.attribution.val.invocation.startIndex).toBe(7n);
    expect(attributed.attribution.val.ancestors.map((ancestor) => ancestor.entity.name)).toEqual([
      'audit',
    ]);
    expect(attributed.entry.tag).toBe('suspend');
  });

  it('keeps both roles of the requester on the entries of control effects', () => {
    const environmentId = { uuid: { highBits: 0n, lowBits: 1n } };
    const agentId = AgentId.parse('00000007-0000-8000-8000-000000000002');
    const timestamp = { seconds: 1700000000n, nanoseconds: 0 };
    const requester = {
      original: {
        tag: 'user' as const,
        val: {
          pair: { issuer: 'http://test-idp.com', subject: 'bob' },
          authenticatedAt: timestamp,
        },
      },
      immediate: {
        tag: 'account' as const,
        val: {
          pair: { issuer: 'https://golem.example', subject: 'account:7' },
          accountId: { uuid: { highBits: 0n, lowBits: 7n } },
          authentication: 'api-token' as const,
        },
      },
      tokens: [{ id: { highBits: 0n, lowBits: 8n }, maker: undefined }],
    };
    const invocationId = { highBits: 1n, lowBits: 2n };
    const raw: RawPublicOplogEntry[] = [
      { tag: 'interrupted', val: { timestamp, requester } },
      { tag: 'interrupted', val: { timestamp, requester: undefined } },
      { tag: 'resumed', val: { timestamp, requester } },
      { tag: 'cancel-pending-invocation', val: { timestamp, invocationId, requester } },
      { tag: 'simulated-crash', val: { timestamp, requester } },
      { tag: 'resume-requested', val: { timestamp, requester } },
      {
        tag: 'revert',
        val: { timestamp, droppedRegion: { start: 3n, end: 9n }, restoredRevision: 4n, requester },
      },
    ];
    vi.mocked(rawEnrichOplogEntries).mockReturnValue(
      raw.map((entry) => ({ attribution: { tag: 'agent' as const }, entry })),
    );

    const [interrupted, internal, resumed, cancel, crash, resumeRequested, revert] = enrichOplogEntries(
      environmentId,
      agentId,
      [],
      99n,
    ).map((attributed) => attributed.entry);
    if (
      interrupted?.tag !== 'interrupted' ||
      internal?.tag !== 'interrupted' ||
      resumed?.tag !== 'resumed' ||
      cancel?.tag !== 'cancel-pending-invocation' ||
      crash?.tag !== 'simulated-crash' ||
      resumeRequested?.tag !== 'resume-requested' ||
      revert?.tag !== 'revert'
    ) {
      throw new Error('Expected the entries of the control effects in order');
    }
    expect(internal.val.requester).toBeUndefined();
    expect(cancel.val.invocationId).toEqual(invocationId);
    for (const found of [
      interrupted.val.requester,
      resumed.val.requester,
      cancel.val.requester,
      crash.val.requester,
      resumeRequested.val.requester,
      revert.val.requester,
    ]) {
      expect(found?.original.tag).toBe('user');
      expect(found?.immediate.tag).toBe('account');
      expect(found).toEqual(requester);
    }
    expect(revert.val.droppedRegion).toEqual({ start: 3n, end: 9n });
    expect(revert.val.restoredRevision).toBe(4n);
  });
});
