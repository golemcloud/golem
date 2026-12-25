import { readFileSync, readdirSync } from 'node:fs';

// Rust enforces the witness types. Keep expansions of the authority surface,
// including constructors in descendant modules, visible in code review.
const owners = new Map(Object.entries({
  'durable_host/concurrent/call/terminal/effect.rs': 1,
  'durable_host/durable_session/input.rs': 1,
  'durable_host/durable_stream/fork/mod.rs': 3,
  'durable_host/durable_stream/items.rs': 2,
  'durable_host/durable_stream/metadata/indexed.rs': 1,
  'durable_host/durable_stream/mod.rs': 1,
  'durable_host/durable_stream/registration.rs': 2,
  'durable_host/error_history/mod.rs': 1,
  'durable_host/replay_state/cursor/metadata.rs': 1,
  'model/public_oplog/attribution.rs': 1,
  'model/public_oplog/conversion.rs': 3,
  'model/public_oplog/reading.rs': 3,
  'services/oplog/invocation_result.rs': 1,
  'services/oplog/mod.rs': 1,
  'services/oplog/multilayer/service.rs': 1,
  'services/oplog/multilayer/transfer.rs': 1,
  'services/oplog/plugin/state/mod.rs': 1,
  'services/oplog/retention/mod.rs': 1,
  'services/oplog/stream_tail.rs': 1,
  'services/rpc/awaited_rpc.rs': 1,
  'services/scheduler/mod.rs': 1,
  'services/stream_session_index/mod.rs': 3,
  'services/worker/identity.rs': 1,
  'services/worker/worker_service.rs': 2,
  'services/worker_fork.rs': 2,
  'services/worker_fork/export.rs': 3,
  'services/worker_fork/lineage/mod.rs': 2,
  'services/worker_fork/publication/mod.rs': 4,
  'worker/cut_point/mod.rs': 3,
  'worker/lifecycle/deletion.rs': 1,
  'worker/lifecycle/mod.rs': 2,
  'worker/outcome/mod.rs': 4,
  'worker/status/reconstruction/batches.rs': 1,
}));

const root = 'golem-worker-executor/src';
const read = file => readFileSync(`${root}/${file}`, 'utf8');
const api = read('services/oplog/mod.rs');
const witnesses = api.match(/read_owners!\(([^)]*)\)/)[1].match(/\w+Read\b/g);
const constructor = new RegExp(`\\b(?:ReadPermit|${witnesses.join('|')})\\s*\\(\\s*\\(\\s*\\)\\s*\\)`, 'g');
for (const path of readdirSync(root, { recursive: true })) {
  const file = path.replaceAll('\\', '/');
  if (!file.endsWith('.rs')) continue;
  const source = read(file);
  const uses = source.replace(/struct\s+\w+\s*\(\(\)\)/g, '').match(constructor)?.length ?? 0;
  if (uses !== (owners.get(file) ?? 0)) {
    console.error(`${file}: expected ${owners.get(file) ?? 0} oplog read grants, found ${uses}. Use replay or folded status evidence.`);
    process.exitCode = 1;
  }
  owners.delete(file);
  if (!/(?:^|\/)(?:tests?\b|test_|\w+_tests\b)/.test(file)) {
    // Production builds can also enable test-utils through Cargo feature unification.
    const production = source.replace(/^#\[cfg\(test\)\]\n(?:[^\n]*\n)*?^\}/gm, '');
    if (file !== 'services/oplog/mod.rs' && /\bTEST_READ\b/.test(production)) {
      console.error(`${file}: TEST_READ outside test code`);
      process.exitCode = 1;
    }
  }
}
if (owners.size) throw new Error(`Stale oplog read grants: ${[...owners.keys()]}`);
