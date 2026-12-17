export const templateMatrix = [
  {
    role: "default",
    world: "agent-guest",
    wrapperDirectory: "agent-template",
    sdkModuleName: "component-exports",
    sdkEntry: "build/exports.mjs",
    cargoArtifact: "agent_guest.wasm",
    wasmFile: "agent_guest.wasm",
    declarationFile: "exports.d.ts",
  },
  {
    role: "oplog-processor",
    world: "oplog-processor-guest",
    wrapperDirectory: "oplog-processor-template",
    sdkModuleName: "component-exports",
    sdkEntry: "build/oplog-processor-exports.mjs",
    cargoArtifact: "oplog_processor_guest.wasm",
    wasmFile: "oplog_processor_guest.wasm",
    declarationFile: "oplog-processor-exports.d.ts",
  },
]
