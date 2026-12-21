import { execFileSync } from "node:child_process"
import { copyFileSync, existsSync, mkdirSync } from "node:fs"
import { join, resolve } from "node:path"
import { templateMatrix } from "./template-matrix.mjs"
import { writeProvenance } from "./artifact-manifest.mjs"

const packageDir = process.cwd()
const targetDir = resolve(process.env.CARGO_TARGET_DIR ?? join(packageDir, ".template-target"))
for (const template of templateMatrix) {
  const source = join(targetDir, "wasm32-wasip2", "release", template.cargoArtifact)
  const destination = join(packageDir, "wasm", template.wasmFile)
  if (!existsSync(source)) throw new Error(`Built wrapper artifact not found: ${source}`)
  mkdirSync(join(packageDir, "wasm"), { recursive: true })
  copyFileSync(source, destination)

  // The `preinitializeJs` build step removes core Wasm names; this table resolves the function
  // indexes of trap backtraces with `wasm-rquickjs decode-names`.
  execFileSync(
    "cargo",
    [
      "run",
      "--manifest-path",
      resolve(packageDir, "../../Cargo.toml"),
      "-p",
      "golem-common",
      "--no-default-features",
      "--features",
      "javascript",
      "--bin",
      "golem-js-name-table",
      "--",
      destination,
      join(packageDir, "wasm", template.nameTableFile),
    ],
    { stdio: "inherit" },
  )
}
writeProvenance()
