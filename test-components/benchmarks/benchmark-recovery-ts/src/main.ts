import { defineAgent, method, Result, s } from '@golemcloud/golem-ts-sdk';
import { readFileSync, writeFileSync } from 'node:fs';
import process from 'node:process';
import { z } from 'zod';

const stateFile = '/recovery-state.bin';

function seedBytes(size: number): Uint8Array<ArrayBuffer> {
  const bytes = new Uint8Array(size);
  let word = 0x6d2b79f5;
  for (let i = 0; i < bytes.length; i++) {
    word ^= word << 13;
    word ^= word >>> 17;
    word ^= word << 5;
    bytes[i] = word & 0xff;
  }
  return bytes;
}

function checksum(bytes: Uint8Array, turn: number): number {
  let hash = 0x811c9dc5;
  for (const byte of bytes) hash = Math.imul(hash ^ byte, 0x01000193);
  for (let shift = 0; shift < 32; shift += 8) {
    hash = Math.imul(hash ^ ((turn >>> shift) & 0xff), 0x01000193);
  }
  return hash >>> 0;
}

const methods = {
  seed: method({ input: { size: s.u32() }, returns: s.result(z.void(), z.string()) }),
  advance: method({ input: {}, returns: s.u32() }),
  probe: method({ input: {}, returns: s.u32() }),
  checksum: method({ input: {}, returns: s.result(s.u32(), z.string()) }),
  deploymentMarker: method({ input: {}, returns: z.string() }),
};

function recoveryAgent(
  name: string,
  snapshotting:
    | 'disabled'
    | { policy: { everyNInvocations: number }; kind: 'application' | 'runtime-image' },
  fileBacked: boolean,
) {
  defineAgent({ name, id: { name: z.string() }, methods, snapshotting }).implement({
    init: () => ({ turn: 0, bytes: new Uint8Array() }),
    methods: {
      seed({ size }) {
        try {
          const bytes = seedBytes(size);
          if (fileBacked) writeFileSync(stateFile, bytes);
          else this.bytes = bytes;
          this.turn = 0;
          return Result.ok(undefined);
        } catch (error) {
          return Result.err(String(error));
        }
      },
      advance() {
        this.turn = (this.turn + 1) >>> 0;
        return this.turn;
      },
      probe() {
        return this.turn;
      },
      checksum() {
        try {
          const bytes = fileBacked ? readFileSync(stateFile) : this.bytes;
          return Result.ok(checksum(bytes, this.turn));
        } catch (error) {
          return Result.err(String(error));
        }
      },
      deploymentMarker() {
        return process.env.BENCHMARK_DEPLOYMENT_MARKER ?? '';
      },
    },
    snapshot: {
      save() {
        // Filesystem snapshots own the file bytes; only the turn is kept in memory.
        const snapshot = new Uint8Array(4 + this.bytes.length);
        new DataView(snapshot.buffer).setUint32(0, this.turn, true);
        snapshot.set(this.bytes, 4);
        return snapshot;
      },
      load(snapshot) {
        if (snapshot.length < 4) throw new Error('Missing recovery turn in snapshot');
        const turn = new DataView(
          snapshot.buffer,
          snapshot.byteOffset,
          snapshot.byteLength,
        ).getUint32(0, true);
        return { turn, bytes: snapshot.slice(4) };
      },
    },
  });
}

recoveryAgent('TsReplayAgent', 'disabled', false);
// GOL-2350 benchmark branch: the snapshot kind is declared, because custom hooks select
// `application` when it is not.
const every10 = { everyNInvocations: 10 };
recoveryAgent('TsSnapshotAgent', { policy: every10, kind: 'application' }, false);
recoveryAgent('TsImageSnapshotAgent', { policy: every10, kind: 'runtime-image' }, false);
recoveryAgent('TsFilesystemSnapshotAgent', { policy: every10, kind: 'application' }, true);
