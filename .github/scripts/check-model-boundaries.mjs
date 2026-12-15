import { execFileSync } from 'node:child_process';

// Select each consumer independently. Workspace feature unification enables the
// host on behalf of the executor and would hide which service pulled it in.
for (const consumer of [
  'golem-common',
  'golem-package',
  'golem-native-tool',
  'golem-service-base',
  'golem-worker-service',
  'golem-shard-manager',
]) {
  const tree = execFileSync('cargo', [
    'tree', '--locked', '-p', consumer, '-e', 'normal,build',
    '--prefix', 'none', '--format', '{p}|{f}',
  ], { encoding: 'utf8' });
  const violations = new Set();
  for (const line of tree.split(/\r?\n/)) {
    const [pkg, features] = line.split('|');
    const name = pkg.split(' ')[0];
    if (/^(wasmtime|cranelift)(-|$)/.test(name)) violations.add(name);
    if (name === 'golem-schema' && features.split(' ')[0].split(',').includes('host')) {
      violations.add('golem-schema/host');
    }
  }
  if (violations.size) {
    console.error(`${consumer} selects runtime dependencies: ${[...violations].join(', ')}`);
    process.exitCode = 1;
  }
}
