import { expect, it, vi } from 'vitest';
import { z } from 'zod';
import { getConfigValue } from 'golem:agent/host@2.0.0';
import type { oplogProcessor } from 'oplog-processor-guest';
import { defineOplogProcessor } from '../src/oplogProcessor';
import { schemaGraphFromWit, schemaValueToWit, v } from '../src/internal/schema-model';
import { s } from '../src/schema/markers';
import '../src/schema/zod';

it('describes code defaults without reading the host and reads fresh values for each batch', async () => {
  const read = vi.mocked(getConfigValue);
  read.mockReset();
  const process = vi.fn();
  const guest = defineOplogProcessor({
    config: { batchLimit: s.default(s.u32(), 17), callbackUrl: z.string().optional() },
    process: (batch, config) => process(batch.firstEntryIndex, config.batchLimit),
  });
  const { schema, fields } = guest.describeInstallationConfig();
  expect(read).not.toHaveBeenCalled();
  expect(fields.map((field) => field.path)).toEqual([['batchLimit'], ['callbackUrl']]);
  expect(fields[0].defaultValue).toEqual(schemaValueToWit(v.u32(17)));
  expect(schemaGraphFromWit({ ...schema, root: fields[0].valueType }).root.body.tag).toBe('u32');

  const uuid = { highBits: 0n, lowBits: 1n };
  const metadata = {} as oplogProcessor.AgentMetadata;
  read.mockReturnValueOnce(schemaValueToWit(v.u32(31)));
  read.mockReturnValueOnce(schemaValueToWit(v.u32(42)));
  await guest.process({ accountId: { uuid } }, { uuid }, metadata, 2n, []);
  await guest.process({ accountId: { uuid } }, { uuid }, metadata, 3n, []);
  expect(read.mock.calls.map(([path]) => path)).toEqual([['batchLimit'], ['batchLimit']]);
  expect(process.mock.calls).toEqual([
    [2n, 31],
    [3n, 42],
  ]);
});

it('rejects secret fields in the installation schema', () => {
  expect(() =>
    defineOplogProcessor({ config: { token: s.secret(z.string()) }, process() {} }),
  ).toThrow("Processor installation config 'token' must be static");
});
