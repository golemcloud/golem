import { existsSync, readFileSync } from "node:fs"
import { dirname, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { rollup, type OutputChunk, type OutputOptions } from "rollup"
import ts from "typescript"
import { nodeResolve } from "@rollup/plugin-node-resolve"
import { describe, expect, it, vi } from "vitest"
import * as EffectRuntime from "effect"
import { compile } from "../src/WitCodec.js"
import { schemaValueFromWit, schemaValueToWit } from "../src/internal/schema-model/wit.js"
import { v } from "../src/internal/schema-model/model.js"
import {
  __setGetConfigValueImpl,
  __resetGetConfigValueImpl,
  __setRpcResponder,
  __getRecordedRpcCalls,
  __resetRpc,
} from "./mocks/golem-agent-host.js"
import { __setEnvironment } from "./mocks/wasi-cli-environment.js"
import { componentConfiguration } from "../build/component.mjs"
import config from "../vitest.config.js"
import { withCaller } from "./mocks/golem-agent-invocation-context.js"
import { bundleSourcePath, writeBundleFixture } from "../../javascript/js-bundle-fixtures.mjs"

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..")
const sdk = resolve(root, "dist/component")
const httpContract = resolve(root, "../http-contract")
const exports = [
  "golemAgent200Guest",
  "golemTool010Guest",
  "loadSnapshot",
  "saveSnapshot",
  "toolMiddlewareGuest",
]

// Load the compiler output in memory so unit tests need no prebuilt dist files.
const sourcePlugin = () => ({
  name: "sdk-test-sources",
  resolveId(id: string, importer?: string) {
    if (importer?.startsWith(sdk) && id.startsWith(".")) return resolve(dirname(importer), id)
    if (importer?.startsWith(resolve(root, "test/fixtures/") + "/") && id.startsWith(".")) {
      const source = resolve(dirname(importer), id).replace(/\.js$/, ".ts")
      if (existsSync(source)) return source
    }
    return null
  },
  load(id: string) {
    if (
      (id.startsWith(resolve(root, "test/fixtures/") + "/") || id.startsWith(httpContract + "/")) &&
      id.endsWith(".ts")
    )
      return ts.transpileModule(readFileSync(id, "utf8"), {
        compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext },
      }).outputText
    if (!id.startsWith(sdk + "/")) return null
    if (id === resolve(sdk, "index.js")) {
      const name = "index"
      let output = ts.transpileModule(readFileSync(resolve(root, `src/${name}.ts`), "utf8"), {
        compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext },
      }).outputText
      output = output.replace(
        /^export \{ (?:guest as golemAgent200Guest|toolGuest as golemTool010Guest|toolMiddlewareGuest)[^\n]*\n/gm,
        "",
      )
      return output
    }
    const source = id.replace(sdk, resolve(root, "src")).replace(/\.js$/, ".ts")
    if (!existsSync(source)) return null
    return ts.transpileModule(readFileSync(source, "utf8"), {
      compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.ESNext },
    }).outputText
  },
})

const build = async (fixture: string, execute = true, outputOptions: OutputOptions = {}) => {
  const source = resolve(root, `test/fixtures/capabilities/${fixture}`)
  const options = await componentConfiguration(rollup, () => ({
    input: existsSync(`${source}.ts`) ? `${source}.ts` : `${source}.mjs`,
    external: (id) =>
      id === "effect" ||
      id === "node:sqlite" ||
      id.startsWith("golem:") ||
      id.startsWith("wasi:") ||
      id.startsWith("wasm-rquickjs:"),
    plugins: [sourcePlugin(), nodeResolve()],
    onwarn: (warning) => {
      if (warning.code !== "CIRCULAR_DEPENDENCY" && warning.code !== "EMPTY_BUNDLE")
        throw new Error(warning.message)
    },
  }))
  const bundle = await rollup(options)
  try {
    const { output } = await bundle.generate({
      format: "cjs",
      inlineDynamicImports: true,
      dynamicImportInCjs: false,
      ...outputOptions,
    })
    const chunk = output.find((item): item is OutputChunk => item.type === "chunk")!
    const capabilities = output.find(
      (item) => item.type === "asset" && item.fileName === "capabilities.json",
    )!
    const modules = Object.entries(chunk.modules)
      .filter(([, info]) => info.renderedLength > 0)
      .map(([id]) => id.replace(sdk + "/", ""))
    const hosts = new Map<string, unknown>([
      ["effect", EffectRuntime],
      ["node:fs", { existsSync }],
      ["node:process", process],
    ])
    for (const id of new Set([...chunk.imports, ...chunk.dynamicImports])) {
      // Chunks of a split bundle are not host modules.
      if (hosts.has(id) || id.endsWith(".js")) continue
      const alias = (config.resolve!.alias as Array<{ find: string; replacement: string }>).find(
        (a) => a.find === id,
      )
      if (!alias) throw new Error(`No host fake for ${id}`)
      hosts.set(id, await import(alias.replacement))
    }
    const instantiate = () => {
      const runtime: any = {}
      new Function("require", "exports", chunk.code)((id: string) => hosts.get(id), runtime)
      return runtime
    }
    return {
      runtime: execute ? instantiate() : undefined,
      instantiate,
      chunk,
      output,
      modules,
      capabilities: JSON.parse(String("source" in capabilities && capabilities.source)),
    }
  } finally {
    await bundle.close()
  }
}

it("builds JS guest bundle fixtures", async () => {
  const { chunk } = await build("js-guest-smoke", false, {
    format: "es",
    file: resolve(process.env.GOLEM_JS_GUEST_BUNDLE_DIR ?? root, "effect/smoke/smoke.mjs"),
    sourcemap: true,
    sourcemapPathTransform: bundleSourcePath,
  })
  expect(chunk.code).toContain("JsGuestSmoke")
  expect(chunk.map).not.toBeNull()
  writeBundleFixture("effect", "smoke", {
    "smoke.mjs": chunk.code,
    "smoke.mjs.map": chunk.map!.toString() + "\n",
  })
}, 30000)

/** What the component templates write: the entry module and its lazy modules by name. */
const buildSplit = async (fixture: string) => {
  const { output } = await build(fixture, false, {
    format: "es",
    file: resolve(root, "main.js"),
    inlineDynamicImports: undefined,
  })
  expect(output.map((item) => item.fileName).sort()).toEqual([
    "capabilities.json",
    "main.chunks.json",
    "main.js",
  ])
  const entry = output.find((item): item is OutputChunk => item.type === "chunk")!
  const asset = output.find((item) => item.fileName === "main.chunks.json")!
  const chunksJson = String("source" in asset && asset.source)
  return {
    code: entry.code,
    chunksJson,
    chunks: JSON.parse(chunksJson) as Record<string, string>,
  }
}

it("builds JS guest bundle fixtures with lazy modules", async () => {
  const { code, chunksJson, chunks } = await buildSplit("lazy-imports")
  expect(Object.keys(chunks).sort()).toEqual([
    "chunk:b.js",
    "chunk:c.js",
    "chunk:late.js",
    "chunk:shared.js",
    "chunk:throws.js",
  ])
  expect(chunks["chunk:b.js"]).toContain('import("chunk:c.js")')
  for (const source of [code, ...Object.values(chunks)])
    expect(source).not.toMatch(/(from|import\()\s*["']\.\//)
  expect(await buildSplit("lazy-imports")).toEqual({ code, chunksJson, chunks })
  writeBundleFixture("effect", "lazy", { "main.js": code, "main.chunks.json": chunksJson })
}, 60000)

it("keeps an application without dynamic imports in one module", async () => {
  const { code, chunks } = await buildSplit("js-guest-smoke")
  expect(chunks).toEqual({})
  expect(code).toBe((await build("js-guest-smoke", false, { format: "es" })).chunk.code)
}, 60000)

describe("capability-sensitive component exports", () => {
  it("keeps supported public subpath imports inside the modular component graph", async () => {
    const { modules, capabilities } = await build("agent-subpath", false)
    expect(capabilities.agents).toBe(true)
    expect(modules).not.toContain(resolve(root, "dist/index.mjs"))
  }, 30000)

  it("rejects private subpath imports", async () => {
    await expect(build("private-subpath", false)).rejects.toThrow()
  }, 30000)

  it.each(["private-traversal", "private-empty-root", "private-empty-adapter"])(
    "rejects noncanonical %s imports",
    async (fixture) => {
      await expect(build(fixture, false)).rejects.toThrow("Invalid @golemcloud/effect-golem")
    },
    30000,
  )

  it.each(["router-root-first", "router-subpath-first"])(
    "%s shares one HTTP router module between root and subpath imports",
    async (fixture) => {
      const { modules } = await build(fixture, false)
      expect(modules).toContain("HttpRouter.js")
    },
    30000,
  )

  it("evaluates computed metadata only at runtime, with imported config and pattern snapshots", async () => {
    const evaluated = vi.fn()
    vi.stubGlobal("__metadataEvaluated", evaluated)
    try {
      const { instantiate, capabilities } = await build("runtime-metadata", false)
      expect(evaluated).not.toHaveBeenCalled()
      expect(capabilities.agents).toBe(true)
      const runtime = instantiate()
      expect(evaluated).toHaveBeenCalledTimes(1)
      const descriptor = runtime.golemAgent200Guest.discoverAgentTypes()[0]
      expect(descriptor.typeName).toBe("RuntimeMetadata")
      const principal = { tag: "anonymous" }
      const path = "revisions/release-17/file.txt"
      const input = schemaValueToWit(v.record([v.string(path)]))
      await withCaller(principal, () =>
        runtime.golemAgent200Guest.initialize("RuntimeMetadata", input),
      )
      __setGetConfigValueImpl((configPath, graph) => {
        if (configPath.join("/") === "apiUrl")
          return schemaValueToWit(v.string("https://example.test/api"))
        expect(configPath).toEqual(["apiKey"])
        expect(graph.typeNodes[graph.root].body.tag).toBe("secret-type")
        return { root: 0, valueNodes: [{ tag: "secret-value", val: {} }] }
      })
      expect(
        schemaValueFromWit(
          await withCaller(principal, () =>
            runtime.golemAgent200Guest.invoke("configured", schemaValueToWit(v.record([]))),
          ),
        ),
      ).toEqual(v.record([v.string("https://example.test/api"), v.bool(true)]))
      const snapshot = await runtime.saveSnapshot.save()
      __setEnvironment([["GOLEM_AGENT_TYPE", "RuntimeMetadata"]])
      const restored = instantiate()
      await restored.loadSnapshot.load(snapshot, input)
      expect(
        schemaValueFromWit(
          await withCaller(principal, () =>
            restored.golemAgent200Guest.invoke("path", schemaValueToWit(v.record([]))),
          ),
        ),
      ).toEqual(v.string(path))
      for (const invalid of ["workspace/", "other/file.txt"]) {
        const rejected = instantiate()
        await withCaller(principal, () =>
          rejected.golemAgent200Guest.initialize(
            "RuntimeMetadata",
            schemaValueToWit(v.record([v.string(invalid)])),
          ),
        )
        await expect(rejected.saveSnapshot.save()).rejects.toBeDefined()
      }
    } finally {
      __resetGetConfigValueImpl()
      vi.unstubAllGlobals()
    }
  }, 30000)

  it("compiles nested schemas and transformed stream items at runtime", async () => {
    const { runtime } = await build("concrete")
    const principal = { tag: "anonymous" }
    const payload = v.record([
      v.variant(1, v.record([v.list([v.f64(3), v.f64(11)])])),
      v.option(v.string("29")),
    ])
    const input = schemaValueToWit(v.record([payload]))
    await withCaller(principal, () =>
      runtime.golemAgent200Guest.initialize("ConcreteAgent", schemaValueToWit(v.record([]))),
    )
    const result = await withCaller(principal, () =>
      runtime.golemAgent200Guest.invoke("echo", input),
    )
    expect(schemaValueFromWit(result)).toEqual(v.ok(payload))
    for (const optional of [
      v.record([v.option(undefined), v.option(undefined), v.option(undefined)]),
      v.record([
        v.option(v.option(v.string("present"))),
        v.option(v.string("43")),
        v.option(v.option(v.f64(17))),
      ]),
      v.record([v.option(undefined), v.option(undefined), v.option(v.option(undefined))]),
    ]) {
      expect(
        schemaValueFromWit(
          await withCaller(principal, () =>
            runtime.golemAgent200Guest.invoke(
              "optionalFields",
              schemaValueToWit(v.record([optional])),
            ),
          ),
        ),
      ).toEqual(optional)
    }
    const stringCodec = EffectRuntime.Effect.runSync(compile(EffectRuntime.Schema.String))
    let response: EffectRuntime.Effect.Effect<any, unknown> = EffectRuntime.Effect.succeed(
      schemaValueToWit(v.string("71")),
    )
    const cancel = vi.fn()
    vi.stubGlobal("__concreteToolStart", (name: string, path: string[], input: any) => {
      expect(name).toBe("remote-tool")
      expect(path).toEqual(["do-work"])
      expect(schemaValueFromWit(input.value)).toEqual(v.record([v.string("23")]))
      return EffectRuntime.Effect.succeed({
        result: response,
        cancel: EffectRuntime.Effect.sync(cancel),
        detach: EffectRuntime.Effect.void,
      })
    })
    const invokeTool = async () =>
      schemaValueFromWit(
        await withCaller(principal, () =>
          runtime.golemAgent200Guest.invoke("tool", schemaValueToWit(v.record([]))),
        ),
      )
    try {
      expect(await invokeTool()).toEqual(v.ok(v.f64(71)))
      response = EffectRuntime.Effect.succeed(schemaValueToWit(v.f64(71)))
      expect(await invokeTool()).toEqual(v.err(v.string("result")))
      response = EffectRuntime.Effect.fail({
        tag: "custom-error",
        val: {
          name: "denied",
          payload: {
            graph: stringCodec.schemaGraph,
            value: schemaValueToWit(v.string("blocked")),
          },
        },
      })
      expect(await invokeTool()).toEqual(v.err(v.string("denied:blocked")))
      expect(cancel).toHaveBeenCalledTimes(2)
    } finally {
      vi.unstubAllGlobals()
    }
    const text = v.variant(0, { tag: "text", text: "hello", language: "en" })
    expect(
      schemaValueFromWit(
        await withCaller(principal, () =>
          runtime.golemAgent200Guest.invoke("text", schemaValueToWit(v.record([text]))),
        ),
      ),
    ).toEqual(text)
    await expect(
      withCaller(principal, () =>
        runtime.golemAgent200Guest.invoke(
          "text",
          schemaValueToWit(
            v.record([v.variant(0, { tag: "text", text: "bonjour", language: "fr" })]),
          ),
        ),
      ),
    ).rejects.toBeDefined()
    const content = v.list([
      v.variant(2, v.string("37")),
      v.variant(0, text),
      v.variant(
        1,
        v.variant(0, { tag: "binary", bytes: new Uint8Array([9, 17]), mimeType: "image/png" }),
      ),
    ])
    expect(
      schemaValueFromWit(
        await withCaller(principal, () =>
          runtime.golemAgent200Guest.invoke("content", schemaValueToWit(v.record([content]))),
        ),
      ),
    ).toEqual(v.list([v.string("count:38"), v.string("text:5"), v.string("binary:2")]))
    await expect(
      withCaller(principal, () =>
        runtime.golemAgent200Guest.invoke(
          "content",
          schemaValueToWit(
            v.record([
              v.list([
                v.variant(
                  1,
                  v.variant(0, {
                    tag: "binary",
                    bytes: new Uint8Array([3]),
                    mimeType: "text/plain",
                  }),
                ),
              ]),
            ]),
          ),
        ),
      ),
    ).rejects.toBeDefined()
    __setRpcResponder((call) => {
      expect(call.agentTypeName).toBe("Remote")
      expect(call.methodName).toBe("echo")
      expect(schemaValueFromWit(call.input)).toEqual(v.record([v.string("17")]))
      return { tag: "ok", val: schemaValueToWit(v.ok(v.string("41"))) }
    })
    try {
      expect(
        schemaValueFromWit(
          await withCaller(principal, () =>
            runtime.golemAgent200Guest.invoke("remote", schemaValueToWit(v.record([v.f64(17)]))),
          ),
        ),
      ).toEqual(v.ok(v.f64(41)))
      const target = __getRecordedRpcCalls()[0]!.target
      expect(target.kind).toBe("upsert")
      expect(
        schemaValueFromWit(target.kind === "upsert" ? target.constructorValue : undefined!),
      ).toEqual(v.record([v.string("3")]))
    } finally {
      __resetRpc()
    }
    const rich = v.record([
      v.fixedList([v.string("first"), v.string("last")]),
      v.list([v.u16(513), v.u16(29)]),
      v.map([{ key: v.string("answer"), value: v.string("43") }]),
      v.list([v.tuple([v.string("count"), v.f64(7)])]),
      v.text("rich text"),
      v.binary(new Uint8Array([9, 255])),
      v.flags([true, false, true]),
      v.duration(1500000001n),
      v.record([v.string("https://example.test"), v.string("alice")]),
    ])
    expect(
      schemaValueFromWit(
        await withCaller(principal, () =>
          runtime.golemAgent200Guest.invoke("rich", schemaValueToWit(v.record([rich]))),
        ),
      ),
    ).toEqual(rich)
    const wrongListTag = schemaValueToWit(v.record([rich]))
    const fixed = wrongListTag.valueNodes.findIndex((n) => n.tag === "fixed-list-value")
    wrongListTag.valueNodes[fixed] = { tag: "list-value", val: [0, 1] }
    await expect(
      withCaller(principal, () => runtime.golemAgent200Guest.invoke("rich", wrongListTag)),
    ).rejects.toBeDefined()
    const failure = await withCaller(principal, () =>
      runtime.golemAgent200Guest.invoke(
        "echo",
        schemaValueToWit(
          v.record([v.record([v.variant(0, v.record([v.string("denied")])), v.option(undefined)])]),
        ),
      ),
    )
    expect(schemaValueFromWit(failure)).toEqual(v.err(v.string("denied")))

    const closed = vi.fn(async () => ({ done: true, value: undefined }))
    const values = ["17", "41"]
    const stream = {
      outcome: Promise.resolve({ tag: "ok", val: undefined }),
      source: {
        [Symbol.asyncIterator]: () => ({
          next: async () =>
            values.length
              ? { done: false, value: schemaValueToWit(v.string(values.shift()!)) }
              : { done: true, value: undefined },
          return: closed,
        }),
      },
    }
    const collected = await withCaller(principal, () =>
      runtime.golemAgent200Guest.invoke("collect", {
        root: 1,
        valueNodes: [
          { tag: "stream-value", val: stream },
          { tag: "record-value", val: [0] },
        ],
      }),
    )
    expect(schemaValueFromWit(collected)).toEqual(v.list([v.f64(17), v.f64(41)]))
    expect(closed).not.toHaveBeenCalled()
    await expect(
      withCaller(principal, () =>
        runtime.golemAgent200Guest.invoke(
          "echo",
          schemaValueToWit(v.record([v.record([v.variant(0), v.option(undefined)])])),
        ),
      ),
    ).rejects.toBeDefined()
    const reads: string[] = []
    __setGetConfigValueImpl((path, graph) => {
      reads.push(path.join("/"))
      if (path[0] === "nested") return schemaValueToWit(v.string("23"))
      expect(graph.typeNodes[graph.root].body.tag).toBe("secret-type")
      return { root: 0, valueNodes: [{ tag: "secret-value", val: {} }] }
    })
    try {
      const configured = await withCaller(principal, () =>
        runtime.golemAgent200Guest.invoke("configured", schemaValueToWit(v.record([]))),
      )
      expect(schemaValueFromWit(configured)).toEqual(v.record([v.f64(46), v.bool(true)]))
      expect(reads).toEqual(["nested/number", "token", "token"])
    } finally {
      __resetGetConfigValueImpl()
    }
  }, 30000)

  it.each([
    ["empty", false, false, false],
    ["tool-only", false, true, false],
    ["agent-only", true, false, false],
    ["middleware-only", false, false, true],
    ["mixed", true, true, true],
  ] as const)(
    "%s keeps the ABI and only the selected runtime",
    async (fixture, agents, tools, middleware) => {
      const { runtime, instantiate, chunk, modules, capabilities } = await build(fixture)
      expect(chunk.exports).toEqual(exports)
      expect(capabilities).toEqual({ agents, tools, middleware })
      expect(modules.includes("internal/agent.js")).toBe(agents)
      expect(modules.includes("internal/snapshotEnvelope.js")).toBe(agents)
      expect(modules.includes("Snapshot.js")).toBe(agents)
      expect(modules.includes("internal/tool/runtime.js")).toBe(tools)
      expect(modules.includes("internal/tool/registry.js")).toBe(tools)
      expect(modules.includes("internal/tool/middleware.js")).toBe(middleware)
      if (!agents)
        expect(modules.some((id) => /^(Sqlite|Postgres|Mysql|Ignite)\//.test(id))).toBe(false)
      expect(runtime.golemAgent200Guest.discoverAgentTypes().map((a: any) => a.typeName)).toEqual(
        agents ? ["CapabilityCounter"] : [],
      )
      expect(
        runtime.golemTool010Guest.discoverTools().map((t: any) => t.commands.nodes[0].name),
      ).toEqual(tools ? ["double"] : [])
      if (fixture === "tool-only") {
        expect(runtime.golemTool010Guest.discoverTools()[0].version).toBe("1.0.0")
        expect(runtime.golemTool010Guest.discoverTools()[0].requiresFilesystem).toBe(true)
      }
      expect(runtime.toolMiddlewareGuest.discoverToolMiddlewares().map((m: any) => m.name)).toEqual(
        middleware ? ["passthrough"] : [],
      )
      if (!agents) {
        await expect(runtime.golemAgent200Guest.initialize("Absent")).rejects.toThrow(
          "unknown agent",
        )
        await expect(runtime.saveSnapshot.save()).rejects.toThrow("not initialized")
        await expect(runtime.loadSnapshot.load()).rejects.toThrow("no agent")
      } else {
        const input = schemaValueToWit(v.record([v.f64(17)]))
        await withCaller(
          {
            tag: "anonymous",
          },
          () => runtime.golemAgent200Guest.initialize("CapabilityCounter", input),
        )
        expect(
          schemaValueFromWit(
            await withCaller(
              {
                tag: "anonymous",
              },
              () => runtime.golemAgent200Guest.invoke("get", schemaValueToWit(v.record([]))),
            ),
          ),
        ).toEqual(v.f64(17))
        const snapshot = await runtime.saveSnapshot.save()
        __setEnvironment([["GOLEM_AGENT_TYPE", "CapabilityCounter"]])
        const restored = instantiate()
        await restored.loadSnapshot.load(snapshot, input)
        expect(
          schemaValueFromWit(
            await withCaller(
              {
                tag: "anonymous",
              },
              () => restored.golemAgent200Guest.invoke("get", schemaValueToWit(v.record([]))),
            ),
          ),
        ).toEqual(v.f64(17))
      }
      if (tools) {
        const codec = EffectRuntime.Effect.runSync(
          compile(EffectRuntime.Schema.Struct({ value: EffectRuntime.Schema.Number })),
        )
        const value = EffectRuntime.Effect.runSync(codec.encode({ value: 19 }))
        const result = await withCaller({ tag: "anonymous" }, () =>
          runtime.golemTool010Guest.invoke(
            "double",
            [],
            { graph: codec.schemaGraph, value },
            undefined,
            undefined,
            undefined,
          ),
        )
        expect(schemaValueFromWit(result.result.value)).toEqual(v.f64(38))
        const asymmetric = EffectRuntime.Effect.runSync(
          compile(EffectRuntime.Schema.Struct({ value: EffectRuntime.Schema.String })),
        )
        await expect(
          withCaller({ tag: "anonymous" }, () =>
            runtime.golemTool010Guest.invoke(
              "double",
              [],
              { graph: asymmetric.schemaGraph, value },
              undefined,
              undefined,
              undefined,
            ),
          ),
        ).rejects.toMatchObject({ tag: "invalid-input" })
        await expect(
          withCaller({ tag: "anonymous" }, () =>
            runtime.golemTool010Guest.invoke(
              "double",
              [],
              { graph: { typeNodes: [], defs: [], root: 99 }, value },
              undefined,
              undefined,
              undefined,
            ),
          ),
        ).rejects.toMatchObject({ tag: "invalid-input" })
        await expect(
          withCaller({ tag: "anonymous" }, () =>
            runtime.golemTool010Guest.invoke(
              "double",
              [],
              {
                graph: { typeNodes: [], defs: [], root: 99 },
                value: { valueNodes: [{ tag: "record-value", val: [] }], root: 0 },
              },
              undefined,
              undefined,
              undefined,
            ),
          ),
        ).rejects.toMatchObject({ tag: "invalid-input" })
      }
      if (!tools)
        await expect(runtime.golemTool010Guest.invoke("missing")).rejects.toEqual({
          tag: "invalid-tool-name",
          val: "missing",
        })
      if (middleware) {
        const codec = EffectRuntime.Effect.runSync(compile(EffectRuntime.Schema.Struct({})))
        const input = {
          graph: codec.schemaGraph,
          value: EffectRuntime.Effect.runSync(codec.encode({})),
        }
        const invoke = vi.fn(() => [
          { get: async () => input, cancel() {}, [Symbol.dispose]() {} },
          undefined,
        ])
        const result = await withCaller({ tag: "anonymous" }, () =>
          runtime.toolMiddlewareGuest.invokeToolMiddleware(
            "passthrough",
            "target",
            {},
            input,
            ["nested"],
            input,
            undefined,
            undefined,
            undefined,
            { invoke },
          ),
        )
        expect(invoke).toHaveBeenCalledOnce()
        expect(invoke.mock.calls[0]).toEqual([["nested"], input, undefined])
        expect(result).toEqual({ result: input })
      } else
        await expect(runtime.toolMiddlewareGuest.invokeToolMiddleware("missing")).rejects.toEqual({
          tag: "invalid-tool-name",
          val: "missing",
        })
      if (fixture === "empty") expect(chunk.imports).toEqual([])
    },
    30000,
  )

  it("requires fresh options and plugins and makes the final configuration one-shot", async () => {
    const input = resolve(root, "test/fixtures/capabilities/empty.mjs")
    const factory = () => ({
      input,
      external: (id: string) =>
        id === "effect" || id.startsWith("golem:") || id.startsWith("wasi:"),
      plugins: [sourcePlugin(), nodeResolve()],
    })
    await expect(componentConfiguration(rollup, { input } as any)).rejects.toThrow(
      "options factory",
    )
    await expect(
      componentConfiguration(rollup, () => ({ ...factory(), watch: {} })),
    ).rejects.toThrow("watch mode")
    await expect(
      componentConfiguration(rollup, () => ({ ...factory(), cache: {} as any })),
    ).rejects.toThrow("Rollup cache")
    const reused = { name: "reused" }
    await expect(
      componentConfiguration(rollup, () => {
        const options = factory()
        return { ...options, plugins: [...options.plugins, reused] }
      }),
    ).rejects.toThrow("fresh plugin instances")
    let nestedCalls = 0
    await expect(
      componentConfiguration(rollup, () => ({
        ...factory(),
        plugins: [
          false,
          Promise.resolve([
            null,
            nestedCalls++ === 0 ? [sourcePlugin(), reused] : [undefined, reused],
          ]),
        ],
      })),
    ).rejects.toThrow("fresh plugin instances")

    const withFalsyPlugins = await componentConfiguration(rollup, () => ({
      ...factory(),
      plugins: Promise.resolve([false, null, [undefined, sourcePlugin(), nodeResolve()]]),
    }))
    const withFalsyBundle = await rollup(withFalsyPlugins)
    await withFalsyBundle.close()

    const options = await componentConfiguration(rollup, factory)
    const bundle = await rollup(options)
    await bundle.generate({ format: "esm", inlineDynamicImports: true })
    await bundle.generate({ format: "cjs", inlineDynamicImports: true })
    await bundle.close()
    await expect(rollup(options)).rejects.toThrow("one-shot")

    const fresh = await rollup(await componentConfiguration(rollup, factory))
    await fresh.close()
  }, 30000)
})
