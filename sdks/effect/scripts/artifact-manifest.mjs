import { createHash } from "node:crypto"
import { existsSync, readFileSync, readdirSync, renameSync, statSync, writeFileSync } from "node:fs"
import { delimiter, dirname, join, relative, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { spawnSync } from "node:child_process"
import { templateMatrix } from "./template-matrix.mjs"

export const packageDir = resolve(dirname(fileURLToPath(import.meta.url)), "..")
export const manifestPath = join(packageDir, "wasm", "artifact-provenance.json")
const bundleFiles = [
  "dist/index.mjs",
  "dist/middleware.mjs",
  "dist/effect.mjs",
  "dist/effect-http.mjs",
  "dist/effect-httpapi.mjs",
  "dist/effect-workflow.mjs",
  "dist/sqlite.mjs",
  "dist/postgres.mjs",
  "dist/mysql.mjs",
  "dist/ignite.mjs",
]

const inputRoots = [
  "build",
  "src",
  "wit",
  "golem-types",
  "package.json",
  "package-lock.json",
  "rollup.config.mjs",
  "tsconfig.json",
  "../http-contract/index.ts",
  "../http-contract/package.json",
  "scripts/build-types-entry.mjs",
  "scripts/generate-agent-template.mjs",
  "scripts/compile-agent-templates.mjs",
  "scripts/copy-agent-template.mjs",
  "scripts/template-matrix.mjs",
  "scripts/artifact-manifest.mjs",
  "../../golem-component-host/src/javascript.rs",
  "../../golem-component-host/src/bin/golem-js-name-table.rs",
]
const outputPaths = [
  ...templateMatrix.flatMap(({ wasmFile, nameTableFile }) => [
    join(packageDir, "wasm", wasmFile),
    join(packageDir, "wasm", nameTableFile),
  ]),
  ...bundleFiles.map((path) => join(packageDir, path)),
]

export function currentProvenance() {
  return {
    version: 1,
    inputs: hashes(inputRoots.flatMap(filesBelow)),
    toolchain: {
      node: process.version,
      wasmRquickjs: versionOf("wasm-rquickjs", ["--version"]),
      // Builds from different git revisions report the same version.
      wasmRquickjsBinary: binaryHash("wasm-rquickjs"),
      rustc: versionOf("rustc", ["--version", "--verbose"]),
      cargo: versionOf("cargo", ["--version"]),
      nameTableOptimizer: nameTableOptimizer(),
    },
    outputs: hashes(outputPaths),
  }
}

export function writeProvenance() {
  const invalid = outputPaths.filter((path) => !existsSync(path) || statSync(path).size === 0)
  if (invalid.length > 0) {
    throw new Error(
      `Cannot record provenance for missing or empty artifacts:\n${invalid.join("\n")}`,
    )
  }
  const provenance = currentProvenance()
  const temporary = `${manifestPath}.tmp`
  writeFileSync(temporary, `${JSON.stringify(provenance, null, 2)}\n`)
  renameSync(temporary, manifestPath)
}

function filesBelow(path) {
  const absolute = join(packageDir, path)
  if (!existsSync(absolute)) return [absolute]
  if (!statSync(absolute).isDirectory()) return [absolute]
  return readdirSync(absolute)
    .sort()
    .flatMap((entry) => filesBelow(join(path, entry)))
}

function hashes(paths) {
  return Object.fromEntries(
    [...new Set(paths)].sort().map((path) => {
      const name = relative(packageDir, path)
      return [
        name,
        existsSync(path) ? createHash("sha256").update(readFileSync(path)).digest("hex") : null,
      ]
    }),
  )
}

// The name tables come from the root workspace's `wasm-rquickjs`, not from the standalone CLI.
function nameTableOptimizer() {
  const root = resolve(packageDir, "../..")
  const read = (file) => readFileSync(join(root, file), "utf8").replace(/\r\n/g, "\n")
  const dependency = read("Cargo.toml")
    .split("\n")
    .find((line) => line.startsWith("wasm-rquickjs = "))
  const locked = read("Cargo.lock")
    .split("\n\n")
    .find((entry) => entry.includes('\nname = "wasm-rquickjs"\n'))
  return { dependency: dependency ?? null, locked: locked?.trim() ?? null }
}

function versionOf(command, args) {
  const result = spawnSync(command, args, { encoding: "utf8" })
  if (result.error) return null
  if (result.status !== 0) return null
  return result.stdout.trim()
}

/** The SHA-256 of the executable `command` that PATH resolves, or null when there is none. */
function binaryHash(command) {
  const names = process.platform === "win32" ? [`${command}.exe`, command] : [command]
  for (const directory of (process.env.PATH ?? "").split(delimiter)) {
    for (const name of names) {
      const path = join(directory, name)
      if (existsSync(path) && statSync(path).isFile()) {
        return createHash("sha256").update(readFileSync(path)).digest("hex")
      }
    }
  }
  return null
}
