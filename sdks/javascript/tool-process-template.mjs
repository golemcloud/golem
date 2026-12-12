// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const directory = dirname(fileURLToPath(import.meta.url));
const bridge = resolve(directory, "tool-process-bridge");

export const toolProcessModules = [
  ["golem-tool-process-backend", resolve(directory, "tool-process-backend.js")],
  ["golem-tool-process-host", resolve(directory, "tool-process-host.js")],
  [
    "wasm-rquickjs-runtime-init",
    resolve(directory, "tool-process-runtime-init.js"),
  ],
];

// Golem's wit-bindgen fork adds an "outline-lift" optimization that shrinks the generated
// Preview 3 lift/lower wrappers. It replaces the skeleton's `wit-bindgen-p3` entry as a whole.
const witBindgenP3 =
  '{ package = "wit-bindgen", git = "https://github.com/golemcloud/wit-bindgen", ' +
  'rev = "d3b26c17256b958ef02094ef2a2e90f9fcec46e2", version = "=0.63.0", ' +
  'default-features = false, features = ["async", "async-spawn", "macros", "inter-task-wakeup"], ' +
  "optional = true }";

// `wasm-rquickjs generate-wrapper-crate` arguments shared by the SDK agent templates: the
// native `golem-tool-process-bridge` module from the Golem-owned bridge crate, the forked
// wit-bindgen, and the tool exports that drain before they return. The templates build with
// `post-return-drain`, so an agent method returns its result at `task.return` and the executor
// drives its remaining work until it settles. The executor stops driving a tool or tool
// middleware call at its return, so those exports drain their JavaScript work first. The
// JavaScript modules are passed separately with `--js-modules`.
export const templateGeneratorArgs = [
  "--native-module",
  "golem-tool-process-bridge=golem_js_tool_process_bridge::ToolProcessBridge",
  "--dependency",
  `golem-js-tool-process-bridge={ path = ${JSON.stringify(bridge)} }`,
  "--dependency",
  `wit-bindgen-p3=${witBindgenP3}`,
  "--dependency",
  'golem-websocket={ git = "https://github.com/golemcloud/wasm-rquickjs", rev = "53f6d3cdcdc9f622204d359670c9ec5643894388", default-features = false, optional = true }',
  "--drain-before-return",
  "golem:tool/guest",
  "--drain-before-return",
  "golem:tool/tool-middleware-guest",
];
