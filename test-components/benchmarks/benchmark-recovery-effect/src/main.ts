import { defineAgent, method, Snapshot, WitTypes } from '@golemcloud/effect-golem';
import { Effect, Schema } from 'effect';
import { readFileSync, writeFileSync } from 'node:fs';
import process from 'node:process';

const stateFile = '/recovery-state.bin';

function seedBytes(size: number): Uint8Array {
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

type State = { turn: number; bytes: Uint8Array };

const id = { name: Schema.String };
const methods = {
  seed: method({ input: { size: WitTypes.Uint32 }, success: Schema.Void, error: Schema.String }),
  advance: method({ input: {}, success: WitTypes.Uint32 }),
  probe: method({ input: {}, success: WitTypes.Uint32 }),
  checksum: method({ input: {}, success: WitTypes.Uint32, error: Schema.String }),
  deploymentMarker: method({ input: {}, success: Schema.String }),
};

const implementation = (fileBacked: boolean) => ({
  init: () => Effect.sync((): State => ({ turn: 0, bytes: new Uint8Array() })),
  methods: (state: State) => ({
    seed: ({ size }: { size: number }) =>
      Effect.try({
        try: () => {
          const bytes = seedBytes(size);
          if (fileBacked) writeFileSync(stateFile, bytes);
          else state.bytes = bytes;
          state.turn = 0;
        },
        catch: String,
      }),
    advance: () =>
      Effect.sync(() => {
        state.turn = (state.turn + 1) >>> 0;
        return state.turn;
      }),
    probe: () => Effect.sync(() => state.turn),
    checksum: () =>
      Effect.try({
        try: () => checksum(fileBacked ? readFileSync(stateFile) : state.bytes, state.turn),
        catch: String,
      }),
    deploymentMarker: () => Effect.sync(() => process.env.BENCHMARK_DEPLOYMENT_MARKER ?? ''),
  }),
});

defineAgent({ name: 'EffectReplayAgent', id, methods }).implement(implementation(false));

function snapshotAgent(
  name: string,
  fileBacked: boolean,
  kind: 'application' | 'runtime-image',
) {
  defineAgent({
    name,
    id,
    methods,
    snapshotting: Snapshot.custom({ policy: Snapshot.policy.everyN(10), kind }),
  }).implement<State>({
    ...implementation(fileBacked),
    snapshot: {
      save: (state) =>
        Effect.sync(() => {
          // Filesystem snapshots own the file bytes; only the turn is kept in memory.
          const snapshot = new Uint8Array(4 + state.bytes.length);
          new DataView(snapshot.buffer).setUint32(0, state.turn, true);
          snapshot.set(state.bytes, 4);
          return snapshot;
        }),
      restore: (snapshot) =>
        Effect.try({
          try: (): State => {
            if (snapshot.length < 4) throw new Error('Missing recovery turn in snapshot');
            const turn = new DataView(
              snapshot.buffer,
              snapshot.byteOffset,
              snapshot.byteLength,
            ).getUint32(0, true);
            return { turn, bytes: snapshot.slice(4) };
          },
          catch: String,
        }),
    },
  });
}

// GOL-2350 benchmark branch: the snapshot kind is declared, because custom hooks select
// `application` when it is not.
snapshotAgent('EffectSnapshotAgent', false, 'application');
snapshotAgent('EffectImageSnapshotAgent', false, 'runtime-image');
snapshotAgent('EffectFilesystemSnapshotAgent', true, 'application');
