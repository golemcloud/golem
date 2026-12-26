export const templateMatrix = [
  {
    role: 'default',
    world: 'agent-guest',
    wrapperDirectory: 'agent-template',
    sdkModuleName: '@golemcloud/golem-ts-sdk',
    sdkEntry: 'dist/wrapper.mjs',
    cargoArtifact: 'agent_guest.wasm',
    wasmFile: 'agent_guest.wasm',
    nameTableFile: 'agent_guest.names.json',
    declarationFile: 'exports.d.ts',
  },
  {
    role: 'oplog-processor',
    world: 'oplog-processor-guest',
    wrapperDirectory: 'oplog-processor-template',
    sdkModuleName: 'component-exports',
    sdkEntry: 'scripts/oplog-processor-exports.mjs',
    cargoArtifact: 'oplog_processor_guest.wasm',
    wasmFile: 'oplog_processor_guest.wasm',
    nameTableFile: 'oplog_processor_guest.names.json',
    declarationFile: 'oplog-processor-exports.d.ts',
  },
];
