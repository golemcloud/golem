// Copyright 2024-2026 Golem Cloud
// Licensed under the Golem Source License v1.1 (http://license.golem.cloud/LICENSE).

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, isAbsolute, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import {
  templateGeneratorArgs,
  toolProcessModules,
} from "./tool-process-template.mjs";

test("template modules include the runtime initializer and portable source paths", () => {
  assert.deepEqual(
    toolProcessModules.map(([name]) => name),
    [
      "golem-tool-process-backend",
      "golem-tool-process-host",
      "wasm-rquickjs-runtime-init",
    ],
  );
  for (const [, source] of toolProcessModules) {
    assert.ok(isAbsolute(source));
    assert.ok(readFileSync(source).length > 0);
  }
});

test("generator arguments register the native bridge, the forked wit-bindgen and the tool drains", () => {
  const pairs = [];
  for (let index = 0; index < templateGeneratorArgs.length; index += 2) {
    pairs.push([templateGeneratorArgs[index], templateGeneratorArgs[index + 1]]);
  }
  assert.deepEqual(
    pairs.map(([flag, value]) => [flag, value.split("=")[0]]),
    [
      ["--native-module", "golem-tool-process-bridge"],
      ["--dependency", "golem-js-tool-process-bridge"],
      ["--dependency", "wit-bindgen-p3"],
      ["--dependency", "golem-websocket"],
      ["--drain-before-return", "golem:tool/guest"],
      ["--drain-before-return", "golem:tool/tool-middleware-guest"],
    ],
  );
  assert.equal(
    pairs[0][1],
    "golem-tool-process-bridge=golem_js_tool_process_bridge::ToolProcessBridge",
  );
  const path = JSON.parse(pairs[1][1].match(/path = ("[^"]*")/)[1]);
  assert.ok(existsSync(join(path, "Cargo.toml")));
  assert.match(pairs[2][1], /git = "https:\/\/github.com\/golemcloud\/wit-bindgen"/);
  assert.equal(
    pairs[3][1],
    'golem-websocket={ git = "https://github.com/golemcloud/wasm-rquickjs", rev = "53f6d3cdcdc9f622204d359670c9ec5643894388", default-features = false, optional = true }',
  );
});

test("every JavaScript SDK template generator embeds the modules and passes the arguments", () => {
  const sdks = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  for (const generator of [
    "ts/packages/golem-ts-sdk/scripts/generate-agent-template.mjs",
    "effect/scripts/generate-agent-template.mjs",
    "scala/scripts/generate-agent-guest-wasm.sh",
  ]) {
    const source = readFileSync(join(sdks, generator), "utf8");
    assert.match(source, /javascript\/tool-process-template\.mjs/, generator);
    assert.match(source, /\btoolProcessModules\b/, generator);
    assert.match(source, /\btemplateGeneratorArgs\b/, generator);
    assert.doesNotMatch(source, /wit-bindgen-p3 = /, generator);
    // wasm-rquickjs omits the skeleton lock when dependencies are overridden.
    assert.doesNotMatch(source, /Cargo\.lock/, generator);
  }
});

test("the Scala guest keeps the user bundle as the first JavaScript module", () => {
  // wasm-rquickjs takes the guest exports from the first --js-modules entry. The TypeScript and
  // Effect templates export through their SDK module; the Scala user bundle exports directly.
  const sdks = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  const source = readFileSync(
    join(sdks, "scala/scripts/generate-agent-guest-wasm.sh"),
    "utf8",
  );
  const user = source.indexOf("user=@slot");
  const toolModules = source.indexOf("of toolProcessModules) console.log");
  assert.ok(user >= 0 && toolModules >= 0);
  assert.ok(user < toolModules, "user=@slot must precede the tool-process modules");
});
