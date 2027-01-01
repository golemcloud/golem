import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { register } from "node:module";
import { pathToFileURL } from "node:url";

// Guest dispatch reads the invocation caller and waits for a cancel request, which
// no fixture receives. Other streams and ambient host APIs must still fail if a
// fixture unexpectedly calls one. Agent bundles link the environment to restore a
// snapshot, but no fixture gets that far.
const hostModules = [
  "golem:core/types@2.0.0",
  "golem:agent/host@2.0.0",
  "golem:api/host@1.5.0",
  "wasi:cli/environment@0.2.6",
].map((specifier) => [
  specifier,
  `
        const unavailable = () => { throw new Error("Unexpected host call: ${specifier}"); };
        export const SchemaValueStream = { wrap: unavailable, unwrap: unavailable };
        export const getSelfMetadata = unavailable;
        export const getEnvironment = unavailable;
      `,
]);
hostModules.push([
  "golem:agent/invocation-context@2.0.0",
  `
        const anonymous = { tag: "anonymous" };
        export const caller = () => ({ original: anonymous, immediate: anonymous, tokens: [] });
        export const cancelRequested = () => ({ weak: () => new Promise(() => {}) });
        export const invocationId = () => {
          throw new Error("Unexpected host call: golem:agent/invocation-context@2.0.0");
        };
      `,
]);
// Every Future callback runs through GolemExecutionContext, which captures and
// installs the runtime's current scope. Fixtures run only at the root, as in
// a world without durability exchange; opening a scope is unexpected.
hostModules.push([
  "wasm-rquickjs:custom-invocation-context",
  `
        const root = Object.freeze({});
        const unavailable = () => {
          throw new Error("Unexpected host call: wasm-rquickjs:custom-invocation-context");
        };
        export const capture = () => root;
        export const swap = () => root;
        export const run = (_token, fn) => fn();
        export const enterLive = unavailable;
        export const close = unavailable;
      `,
]);
// GolemExecutionContext also resumes each Future callback on the task that
// captured it. Fixtures run on one task, so a callback never needs a handoff.
hostModules.push([
  "wasm-rquickjs:task-context",
  `
        const task = Object.freeze({});
        const unavailable = () => {
          throw new Error("Unexpected host call: wasm-rquickjs:task-context");
        };
        export const capture = () => task;
        export const isCurrent = (token) => token === task;
        export const enqueue = unavailable;
        export const close = unavailable;
      `,
]);
register("./host-module-hooks.mjs", import.meta.url, {
  data: { modules: hostModules },
});

export async function loadFixture(path) {
  const source = readFileSync(path, "utf8");
  const linked = await import(
    `data:text/javascript;base64,${Buffer.from(source).toString("base64")}`
  );
  return { source, linked };
}

const metadata = { aliases: [], examples: [] };
const stringSchema = {
  typeNodes: [{ body: { tag: "string-type" }, metadata }],
  defs: [],
  root: 0,
};
const record = (tag, value) => ({
  valueNodes: [
    { tag, val: value },
    { tag: "record-value", val: [0] },
  ],
  root: 1,
});
export const toolInput = (value) => ({
  graph: {
    typeNodes: [
      {
        body: {
          tag: "record-type",
          val: [{ name: "value", body: 1, metadata }],
        },
        metadata,
      },
      { body: { tag: "string-type" }, metadata },
    ],
    defs: [],
    root: 0,
  },
  value: record("string-value", value),
});
const errorTag = (tag) => (error) => error?.tag === tag;

export async function checkFixture(path, capabilities) {
  const { source, linked } = await loadFixture(path);
  const agents = capabilities === "agent" || capabilities === "mixed";
  const tools = capabilities === "tool" || capabilities === "mixed";
  const middleware = capabilities === "middleware" || capabilities === "mixed";
  const agent = linked.golemAgent200Guest;
  const tool = linked.golemTool010Guest;
  const mw = linked.golemTool010ToolMiddlewareGuest;
  for (const [object, names] of [
    [agent, ["initialize", "invoke", "getDefinition", "discoverAgentTypes"]],
    [tool, ["discoverTools", "getTool", "invoke"]],
    [
      mw,
      ["discoverToolMiddlewares", "getToolMiddleware", "invokeToolMiddleware"],
    ],
    [linked.saveSnapshot, ["save"]],
    [linked.loadSnapshot, ["load"]],
  ]) {
    for (const name of names)
      assert.equal(typeof object?.[name], "function", name);
  }
  assert.equal(linked.guest, agent);
  assert.equal(linked.toolMiddlewareGuest, mw);
  // Discovery must be synchronous, including empty capabilities.
  assert.deepEqual(
    agent.discoverAgentTypes().map((a) => a.typeName),
    agents ? ["counter"] : [],
  );
  assert.deepEqual(
    tool.discoverTools().map((t) => t.commands.nodes[0].name),
    tools ? ["echo"] : [],
  );
  assert.deepEqual(
    mw.discoverToolMiddlewares().map((m) => m.name),
    middleware ? ["pass-through"] : [],
  );
  assert.throws(() => tool.getTool("missing"), errorTag("invalid-tool-name"));
  assert.throws(
    () => mw.getToolMiddleware("missing"),
    errorTag("invalid-tool-name"),
  );
  await assert.rejects(
    mw.invokeToolMiddleware("missing"),
    errorTag("invalid-tool-name"),
  );

  const snapshot = await linked.saveSnapshot.save();
  assert.equal(snapshot.mimeType, "application/octet-stream");
  assert.deepEqual([...snapshot.payload], []);
  if (!agents) {
    assert(!source.includes('from "golem:agent/host@'));
    assert(!source.includes('from "golem:api/host@'));
    assert(!source.includes('from "wasi:cli/environment@'));
    await assert.rejects(
      agent.initialize("counter", record("string-value", "three")),
      errorTag("invalid-type"),
    );
    await assert.rejects(
      agent.invoke("add", record("s32-value", 7)),
      errorTag("invalid-agent-id"),
    );
    assert.throws(() => agent.getDefinition(), errorTag("invalid-agent-id"));
    await assert.rejects(
      linked.loadSnapshot.load(snapshot, record("string-value", "three")),
      (e) => e === "No agents registered",
    );
  } else {
    await agent.initialize(
      "counter",
      record("string-value", "three"),
    );
    assert.equal(agent.getDefinition().typeName, "counter");
    const first = await agent.invoke("add", record("s32-value", 7));
    assert.equal(first.valueNodes[first.root].val, 12);
    const second = await agent.invoke(
      "add",
      record("s32-value", -2),
    );
    assert.equal(second.valueNodes[second.root].val, 10);
    await assert.rejects(
      agent.initialize("counter", record("string-value", "again")),
      errorTag("custom-error"),
    );
    await assert.rejects(
      linked.loadSnapshot.load(snapshot, record("string-value", "three")),
      errorTag("custom-error"),
    );
  }
  if (tools) {
    assert.equal(tool.getTool("echo").commands.nodes[0].name, "echo");
    const result = await tool.invoke(
      "echo",
      [],
      toolInput("héllo"),
      undefined,
      undefined,
      undefined,
    );
    assert.equal(
      result.result.value.valueNodes[result.result.value.root].val,
      "echo:héllo",
    );
    await assert.rejects(
      tool.invoke(
        "echo",
        ["missing"],
        toolInput("x"),
        undefined,
        undefined,
        undefined,
      ),
      errorTag("invalid-command-path"),
    );
  } else {
    await assert.rejects(
      tool.invoke("echo", [], toolInput("x"), undefined, undefined, undefined),
      errorTag("invalid-tool-name"),
    );
  }
  if (middleware) {
    assert.equal(mw.getToolMiddleware("pass-through").scope.tag, "universal");
    assert.equal(mw.getToolMiddleware("pass-through").skipOnCacheHit, true);
    let invoked = 0;
    const underlying = {
      async invoke(path, input, stdin) {
        invoked++;
        assert.deepEqual(path, ["nested"]);
        assert.equal(input.value.valueNodes[input.value.root].val, "request");
        assert.equal(stdin, undefined);
        return [
          {
            get: async () => ({
              graph: stringSchema,
              value: {
                valueNodes: [{ tag: "string-value", val: "response" }],
                root: 0,
              },
            }),
            cancel() {},
            [Symbol.dispose]() {},
          },
          undefined,
        ];
      },
    };
    const descriptor = mw.getToolMiddleware("pass-through");
    const result = await mw.invokeToolMiddleware(
      "pass-through",
      "underlying",
      { version: "1.0.0", commands: { nodes: [] }, schema: stringSchema },
      {
        graph: descriptor.parameterSchema,
        value: { valueNodes: [{ tag: "record-value", val: [] }], root: 0 },
      },
      ["nested"],
      {
        graph: stringSchema,
        value: {
          valueNodes: [{ tag: "string-value", val: "request" }],
          root: 0,
        },
      },
      undefined,
      undefined,
      undefined,
      underlying,
    );
    assert.equal(invoked, 1);
    assert.equal(
      result.result.value.valueNodes[result.result.value.root].val,
      "response",
    );
  }
  if (capabilities === "empty") assert(!source.includes('from "golem:'));
  assert(
    !source.includes('from "golem:tool/host@'),
    "guest dispatch must not import ambient tool RPC",
  );
  console.log(
    `${capabilities}: exports, discovery, invocation, snapshots, import pruning verified (${Buffer.byteLength(source)} bytes)`,
  );
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  const [capabilities, path] = process.argv.slice(2);
  assert(
    ["empty", "tool", "agent", "middleware", "mixed"].includes(capabilities),
    "usage: node check.mjs <empty|tool|agent|middleware|mixed> <linked-main.js>",
  );
  await checkFixture(path, capabilities);
}
