import { execFileSync, spawnSync } from "node:child_process"
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs"
import { tmpdir } from "node:os"
import { dirname, join, relative, resolve, sep } from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"
import { nodeResolve } from "@rollup/plugin-node-resolve"
import { rollup } from "rollup"
import { templateMatrix } from "./template-matrix.mjs"

const packageDirectory = resolve(dirname(fileURLToPath(import.meta.url)), "..")
const npmCli = process.env.npm_execpath

if (!npmCli) throw new Error("npm_execpath is required; run this script through npm")

const temporaryDirectory = mkdtempSync(join(tmpdir(), "effect-golem-package-"))

const run = (command, args, options = {}) =>
  execFileSync(command, args, { encoding: "utf8", stdio: "pipe", ...options })

const runNpm = (args, options = {}) => run(process.execPath, [npmCli, ...args], options)

const walk = (directory) =>
  readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const path = join(directory, entry.name)
    return entry.isDirectory() ? walk(path) : [path]
  })

const matchesSubpathPattern = (subpath, pattern) => {
  const [prefix, suffix = ""] = pattern.split("*")
  return pattern.includes("*")
    ? subpath.startsWith(prefix) && subpath.endsWith(suffix)
    : subpath === pattern
}

const declarationExports = (source) => {
  const modules = new Map()
  for (const declaration of source.matchAll(/declare\s+module\s+['"]([^'"]+)['"]\s*\{/g)) {
    const names = modules.get(declaration[1]) ?? new Set()
    let depth = 1
    let end = declaration.index + declaration[0].length
    for (; end < source.length && depth > 0; end += 1) {
      if (source[end] === "{") depth += 1
      if (source[end] === "}") depth -= 1
    }
    const body = source.slice(declaration.index + declaration[0].length, end - 1)
    let bodyDepth = 0
    for (const line of body.split("\n")) {
      if (bodyDepth === 0) {
        const exported = line.match(
          /^\s*export\s+(?:declare\s+)?(?:class|function|const|let|var|namespace|enum)\s+([A-Za-z_$][\w$]*)/,
        )
        if (exported) names.add(exported[1])
        const list = line.match(/^\s*export\s*\{([^}]+)\}/)
        if (list) {
          for (const item of list[1].split(",")) {
            const name = item
              .trim()
              .split(/\s+as\s+/)
              .at(-1)
            if (name && !name.startsWith("type ")) names.add(name)
          }
        }
      }
      bodyDepth += (line.match(/\{/g) ?? []).length - (line.match(/\}/g) ?? []).length
    }
    modules.set(declaration[1], names)
  }
  return modules
}

try {
  const dryRun = JSON.parse(runNpm(["pack", "--dry-run", "--json"], { cwd: packageDirectory }))
  const files = dryRun[0].files.map(({ path }) => path.replaceAll("\\", "/"))
  const forbidden = files.filter(
    (path) => path.endsWith(".map") || path === "wasm/artifact-provenance.json",
  )
  if (forbidden.length > 0) throw new Error(`Private package files:\n${forbidden.join("\n")}`)

  const packed = JSON.parse(
    runNpm(["pack", "--json", "--pack-destination", temporaryDirectory], {
      cwd: packageDirectory,
    }),
  )
  const tarball = join(temporaryDirectory, packed[0].filename)
  runNpm(["init", "--yes"], { cwd: temporaryDirectory })
  runNpm(["install", "--ignore-scripts", tarball], { cwd: temporaryDirectory })

  const installed = join(temporaryDirectory, "node_modules", "@golemcloud", "effect-golem")
  const manifest = JSON.parse(readFileSync(join(installed, "package.json"), "utf8"))
  run(
    process.execPath,
    [
      "--input-type=module",
      "--eval",
      'import { componentConfiguration } from "@golemcloud/effect-golem/build"; if (typeof componentConfiguration !== "function") throw new Error("missing component builder")',
    ],
    { cwd: temporaryDirectory },
  )
  const componentInput = join(temporaryDirectory, "component.mjs")
  writeFileSync(
    componentInput,
    `import { Effect, Schema } from "effect"
import { WitCodec } from "@golemcloud/effect-golem"
import { defineAgent } from "@golemcloud/effect-golem/Agent"
import { defineActor } from "@golemcloud/effect-golem/Actor"
import * as FunctionApi from "@golemcloud/effect-golem/Function"
import * as Tool from "@golemcloud/effect-golem/Tool"
import { method } from "@golemcloud/effect-golem/Method"
import { UnsupportedSchemaError } from "@golemcloud/effect-golem/WitCodec"

if (WitCodec.UnsupportedSchemaError !== UnsupportedSchemaError)
  throw new Error("WitCodec root and subpath imports have different identities")
if (defineActor !== defineAgent || FunctionApi.FunctionClient !== Tool.ToolClient ||
    FunctionApi.FunctionTransport !== Tool.ToolTransport)
  throw new Error("Actor/function component facades changed runtime identities")

defineAgent({
  name: "PackedCounter",
  id: { initial: Schema.Number },
  methods: { get: method({ input: {}, success: Schema.Number }) },
}).implement({
  init: ({ initial }) => Effect.succeed({ value: initial }),
  methods: (state) => ({ get: () => Effect.succeed(state.value) }),
})
`,
  )
  const { componentConfiguration: installedComponentConfiguration } = await import(
    pathToFileURL(join(installed, "build", "component.mjs"))
  )
  const componentOptionsFor = (input) => ({
    input,
    external: (id) =>
      id === "effect" ||
      id === "effect/http" ||
      id === "node:sqlite" ||
      id.startsWith("golem:") ||
      id.startsWith("wasi:") ||
      id.startsWith("wasm-rquickjs:"),
    plugins: [nodeResolve({ extensions: [".mjs", ".js"] })],
    onwarn: (warning) => {
      if (warning.code !== "CIRCULAR_DEPENDENCY") throw new Error(warning.message)
    },
  })
  const componentOptions = await installedComponentConfiguration(rollup, () =>
    componentOptionsFor(componentInput),
  )
  const componentBundle = await rollup(componentOptions)
  try {
    const { output } = await componentBundle.generate({ format: "esm", inlineDynamicImports: true })
    const capabilitiesAsset = output.find(
      (item) => item.type === "asset" && item.fileName === "capabilities.json",
    )
    if (!capabilitiesAsset) throw new Error("Packed component build omitted capabilities.json")
    const capabilities = JSON.parse(String(capabilitiesAsset.source))
    if (
      capabilities.agents !== true ||
      capabilities.tools !== false ||
      capabilities.middleware !== false
    )
      throw new Error(
        `Packed component selected incorrect capabilities: ${JSON.stringify(capabilities)}`,
      )
    const chunk = output.find((item) => item.type === "chunk")
    if (!chunk) throw new Error("Packed component build omitted its JavaScript chunk")
    const retained = Object.entries(chunk.modules)
      .filter(([, info]) => info.renderedLength > 0)
      .map(([id]) => id.replaceAll("\\", "/"))
    if (!retained.some((id) => id.endsWith("/dist/component/internal/agent.js")))
      throw new Error("Packed component build did not retain the modular agent runtime")
    if (!retained.some((id) => id.endsWith("/dist/component/internal/WitCodec.js")))
      throw new Error("Packed component build did not retain the canonical WitCodec runtime")
    if (retained.some((id) => id.endsWith("/dist/component/WitCodec.js")))
      throw new Error("Packed component build retained a second WitCodec implementation")
    if (retained.some((id) => id.endsWith("/dist/index.mjs")))
      throw new Error("Packed component build followed the public SDK bundle")
  } finally {
    await componentBundle.close()
  }
  if (
    manifest.dependencies["@golemcloud/http-contract"] ||
    manifest.dependencies["@golemcloud/golem-ts-sdk"]
  ) {
    throw new Error("The published SDK must not depend on the private contract or TypeScript SDK")
  }
  for (const path of walk(join(installed, "dist")).filter((path) =>
    /\.(?:m?js|d\.m?ts)$/.test(path),
  )) {
    if (readFileSync(path, "utf8").includes("@golemcloud/http-contract")) {
      throw new Error(`Unbundled private HTTP contract in ${path}`)
    }
  }
  runNpm(
    [
      "install",
      "--ignore-scripts",
      "--no-save",
      `@types/node@${manifest.devDependencies["@types/node"]}`,
      `typescript@${manifest.dependencies.typescript}`,
    ],
    {
      cwd: temporaryDirectory,
    },
  )
  const explicitPublicModules = [
    ...Object.entries(manifest.exports)
      .filter(
        ([, target]) =>
          target !== null &&
          typeof target !== "string" &&
          target.import &&
          !target.import.includes("*"),
      )
      .map(([name]) => (name === "." ? manifest.name : `${manifest.name}/${name.slice(2)}`)),
  ]
  const nullExports = Object.entries(manifest.exports)
    .filter(([, target]) => target === null)
    .map(([subpath]) => subpath)
  const wildcardSubpaths = walk(join(installed, "dist", "src"))
    .filter((path) => path.endsWith(".js"))
    .map(
      (path) =>
        `./${relative(join(installed, "dist", "src"), path)
          .split(sep)
          .join("/")
          .slice(0, -3)}`,
    )
  const wildcardPublicModules = wildcardSubpaths
    .filter((subpath) => !nullExports.some((pattern) => matchesSubpathPattern(subpath, pattern)))
    .map((subpath) => `${manifest.name}/${subpath.slice(2)}`)
  const publicModules = [...explicitPublicModules, ...wildcardPublicModules]
  const uniquePublicModules = [...new Set(publicModules)].sort()
  for (const [subpath, target] of Object.entries(manifest.exports)) {
    if (
      target &&
      typeof target === "object" &&
      typeof target.import === "string" &&
      typeof target["golem-component"] !== "string"
    )
      throw new Error(`Public runtime export has no component target: ${subpath}`)
  }

  const publicComponentInput = join(temporaryDirectory, "component-public-exports.mjs")
  writeFileSync(
    publicComponentInput,
    `${uniquePublicModules
      .map((name, index) => `import * as public${index} from ${JSON.stringify(name)}`)
      .join(
        "\n",
      )}\nexport default [${uniquePublicModules.map((_, index) => `public${index}`).join(",")}];\n`,
  )
  const publicComponentOptions = await installedComponentConfiguration(rollup, () =>
    componentOptionsFor(publicComponentInput),
  )
  const publicComponentBundle = await rollup(publicComponentOptions)
  try {
    const { output } = await publicComponentBundle.generate({
      format: "esm",
      inlineDynamicImports: true,
    })
    const chunk = output.find((item) => item.type === "chunk")
    if (!chunk) throw new Error("Public component export check omitted its JavaScript chunk")
    if (
      Object.keys(chunk.modules).some((id) => id.replaceAll("\\", "/").endsWith("/dist/index.mjs"))
    )
      throw new Error("A public component export followed the bundled SDK entry")
  } finally {
    await publicComponentBundle.close()
  }

  for (const { wasmFile, nameTableFile } of templateMatrix) {
    const artifact = join(installed, "wasm", wasmFile)
    if (!statSync(artifact).isFile() || statSync(artifact).size < 8)
      throw new Error(`Invalid ${wasmFile}`)
    const magic = readFileSync(artifact).subarray(0, 4).toString("hex")
    if (magic !== "0061736d") throw new Error(`${wasmFile} is not a WebAssembly binary`)
    if (!JSON.parse(readFileSync(join(installed, "wasm", nameTableFile), "utf8")).modules)
      throw new Error(`Invalid ${nameTableFile}`)
  }

  const privateModules = nullExports.map((pattern) => {
    const subpath =
      wildcardSubpaths.find((candidate) => matchesSubpathPattern(candidate, pattern)) ??
      pattern.replace("*", "__resolver_probe__")
    const componentProbe = join(installed, "dist", "component", `${subpath.slice(2)}.js`)
    if (!wildcardSubpaths.includes(subpath)) {
      mkdirSync(dirname(componentProbe), { recursive: true })
      writeFileSync(componentProbe, "export {}\n")
    }
    return `${manifest.name}/${subpath.slice(2)}`
  })
  for (const moduleName of privateModules) {
    const result = spawnSync(
      process.execPath,
      ["--input-type=module", "--eval", `import(${JSON.stringify(moduleName)})`],
      {
        cwd: temporaryDirectory,
        encoding: "utf8",
      },
    )
    if (result.status === 0) throw new Error(`Private export is importable: ${moduleName}`)
    if (!result.stderr.includes("ERR_PACKAGE_PATH_NOT_EXPORTED")) {
      throw new Error(`Private export failed for the wrong reason: ${moduleName}\n${result.stderr}`)
    }
    const privateComponentInput = join(temporaryDirectory, "component-private-export.mjs")
    writeFileSync(privateComponentInput, `import ${JSON.stringify(moduleName)}\n`)
    try {
      await installedComponentConfiguration(rollup, () =>
        componentOptionsFor(privateComponentInput),
      )
    } catch {
      continue
    }
    throw new Error(`Private export is available to component builds: ${moduleName}`)
  }

  const hostExports = new Map()
  for (const path of walk(join(installed, "golem-types")).filter((path) =>
    path.endsWith(".d.ts"),
  )) {
    for (const [moduleName, names] of declarationExports(readFileSync(path, "utf8"))) {
      const exports = hostExports.get(moduleName) ?? new Set()
      for (const name of names) exports.add(name)
      hostExports.set(moduleName, exports)
    }
  }
  const nodeSqliteExports = hostExports.get("node:sqlite") ?? new Set()
  nodeSqliteExports.add("DatabaseSync")
  hostExports.set("node:sqlite", nodeSqliteExports)
  const loader = join(temporaryDirectory, "host-loader.mjs")
  writeFileSync(
    loader,
    `const modules = new Map(${JSON.stringify([...hostExports].map(([key, value]) => [key, [...value]]))});
export async function resolve(specifier, context, nextResolve) {
  if (specifier.startsWith("golem:") || specifier.startsWith("wasi:") || specifier.startsWith("wasm-rquickjs:") || specifier === "node:sqlite") return { url: "golem-host:" + encodeURIComponent(specifier), shortCircuit: true };
  return nextResolve(specifier, context);
}
export async function load(url, context, nextLoad) {
  if (!url.startsWith("golem-host:")) return nextLoad(url, context);
  const name = decodeURIComponent(url.slice(11));
  const exports = modules.get(name) ?? [];
  return { format: "module", shortCircuit: true, source: "const stub = new Proxy(function () {}, { get: (_, key) => key === Symbol.iterator ? function* () { while (true) yield stub } : key === 'then' ? undefined : stub, apply: () => stub, construct: () => stub });\\n" + exports.map((item) => "export const " + item + " = stub;").join("\\n") };
}`,
  )
  const runtime = spawnSync(
    process.execPath,
    [
      "--experimental-loader",
      pathToFileURL(loader).href,
      "--input-type=module",
      "--eval",
      `import assert from "node:assert/strict";
const root = await import(${JSON.stringify(manifest.name)});
assert.equal(root.Actor.defineActor, root.Agent.defineAgent);
assert.equal(root.Function.FunctionClient, root.Tool.ToolClient);
assert.equal(root.Function.FunctionTransport, root.Tool.ToolTransport);
assert.equal(root.Ids.ActorId, root.Ids.AgentId);
assert.equal(root.Schema.ActorStream, root.Schema.AgentStream);
for (const name of ${JSON.stringify(uniquePublicModules)}) {
  const module = await import(name);
  const namespace = name.slice(${manifest.name.length + 1});
  const shared = root[namespace];
  if (shared && typeof shared === "object") {
    assert.deepEqual(Object.keys(module), Object.keys(shared).sort(), name + " exports");
    for (const key of Object.keys(module)) assert.equal(module[key], shared[key], name + "." + key);
  }
}
const { HttpRouter, Http } = root;
const subpath = await import(${JSON.stringify(`${manifest.name}/HttpRouter`)});
subpath.define("PackageSubpathRouter", { mount: Http.mount("/package") }).register();
assert.ok(root.golemAgent200Guest.discoverAgentTypes().some((agent) => agent.typeName === "PackageSubpathRouter"));
assert.equal(subpath.define, HttpRouter.define);`,
    ],
    { cwd: temporaryDirectory, encoding: "utf8", maxBuffer: 16 * 1024 * 1024 },
  )
  if (runtime.status !== 0)
    throw new Error(
      `Public runtime import failed (status ${runtime.status}, signal ${runtime.signal}):\n${runtime.stderr}`,
    )

  const ambientModules = Object.keys(manifest.typesVersions["*"])
  const ambientEntries = ambientModules.filter((name) => name.endsWith("guest"))
  const source = [
    ...uniquePublicModules.map((name) => `import type {} from ${JSON.stringify(name)}`),
    ...ambientEntries.map((name) => `import ${JSON.stringify(`${manifest.name}/${name}`)}`),
    ...ambientModules
      .filter((name) => !name.endsWith("guest"))
      .map((name) => `import type {} from ${JSON.stringify(name)}`),
  ].join("\n")
  writeFileSync(join(temporaryDirectory, "package-smoke.ts"), source)
  writeFileSync(
    join(temporaryDirectory, "tsconfig.json"),
    JSON.stringify({
      compilerOptions: {
        strict: true,
        skipLibCheck: false,
        module: "NodeNext",
        moduleResolution: "NodeNext",
        noEmit: true,
      },
      files: ["package-smoke.ts"],
    }),
  )
  run(
    process.execPath,
    [
      join(temporaryDirectory, "node_modules", "typescript", "bin", "tsc"),
      "-p",
      join(temporaryDirectory, "tsconfig.json"),
    ],
    { cwd: temporaryDirectory },
  )
  console.log(
    `Package smoke-tested ${uniquePublicModules.length} public exports from ${relative(packageDirectory, tarball).split(sep).join("/")}`,
  )
} finally {
  rmSync(temporaryDirectory, { recursive: true, force: true })
}
