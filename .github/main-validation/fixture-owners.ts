/** Read-only producer discovery. Never run a manifest command or load the build cache. */
import { readFileSync } from "node:fs"
import { basename, join } from "node:path"

export interface FixtureOwner {
  output: string
  app: string
  group: string
  preset: string
  inputs: string[]
}

export interface FixtureIssue {
  output: string
  kind: "unknown" | "ambiguous" | "unsupported" | "builtin" | "tracked" | "conflict"
  detail: string
}

interface Layer {
  templates?: string | string[]
  guestLanguage?: string
  customCommands?: { copy?: { command: string }[] }
  presets?: Record<string, Layer>
}

interface Manifest {
  includes?: string[]
  componentTemplates?: Record<string, Layer>
  components: Record<string, Layer>
}

const sdkInputs: Record<string, string[]> = {
  rust: ["Cargo.toml", "sdks/rust", "golem-schema", "golem-schema-derive", "golem-rust-macro", "golem-tool-metadata"],
  ts: ["sdks/ts", "sdks/javascript"],
  effect: ["sdks/effect", "sdks/javascript"],
  go: ["sdks/go", "dev-tools/go-bindgen", "dev-tools/go-bindgen-fixup"],
  moonbit: ["sdks/moonbit"],
  scala: ["sdks/scala"]
}

// Only the test manifests' inheritance and copy overrides matter here.
function* layers(
  layer: Layer,
  templates: Record<string, Layer>,
  inputs: Set<string>,
  stack: string[] = []
): Generator<Layer> {
  const parents = typeof layer.templates === "string" ? layer.templates.split(/\s*,\s*/) : layer.templates ?? []
  for (const name of parents) {
    if (stack.includes(name)) throw new Error(`Cyclic fixture template: ${name}`)
    if (Object.hasOwn(templates, name)) yield* layers(templates[name]!, templates, inputs, [...stack, name])
    else if (["rust", "ts", "go", "effect"].includes(name)) {
      inputs.add(`cli/golem-cli/templates/${name}`)
      yield { guestLanguage: name }
    } else throw new Error(`Unsupported fixture template: ${name}`)
  }
  yield layer
}

function destination(command: string, component: string) {
  const literal = command.replaceAll("{{ component_name | to_snake_case }}", component.replace(/[:-]/g, "_"))
    .replace("{{ appRootDir }}/../", "../")
  return /^cp "[^"$`]+\.wasm" ("?)\.\.\/([\w-]+)\.wasm\1$/.exec(literal)?.[2]
}

/** Outputs are basenames without .wasm. Inputs are repository-relative files or directory roots. */
export function resolveFixtureOwners(root: string, exports: string[]) {
  const dir = join(root, "test-components")
  const listing = Bun.spawnSync(["bash", "build-components.sh", "list-apps"], { cwd: dir })
  if (!listing.success) throw new Error("Cannot list test component applications")
  const read = (path: string) => Bun.YAML.parse(readFileSync(join(dir, path), "utf8")) as Manifest
  const common = "golem-test-components-common.yaml"
  const shared = read(common).componentTemplates
  const candidates = new Map<string, FixtureOwner[]>()
  const unsupported = new Map<string, string>()
  const requested = new Set(exports)
  for (const line of listing.stdout.toString().trimEnd().split("\n")) {
    const [, group, app] = /^([a-z]+)\t([a-z0-9][a-z0-9-]*)$/.exec(line) ?? []
    if (!app || !group || !Object.hasOwn(sdkInputs, group)) throw new Error("Invalid fixture application listing")
    const manifest = read(`${app}/golem.yaml`)
    const inputs = new Set([`test-components/${app}`, "test-components/build-components.sh", "wit"])
    if (manifest.includes?.some((path) => path !== `../${common}`)) throw new Error(`Unsupported include in ${app}`)
    const inherited = manifest.includes?.length ? shared : undefined
    if (inherited) inputs.add(`test-components/${common}`)
    const templates = { ...inherited, ...manifest.componentTemplates }
    const node = group === "ts" || group === "effect"
    const preset = node ? process.env.GOLEM_TS_PRESET || "optimized" : "release"
    const presets = app === "agent-sdk-moonbit" ? [preset, "release-gc"] : [preset]
    const appInputs: string[] = []
    for (const [component, spec] of Object.entries(manifest.components)) {
      const chain = [...layers(spec, templates, inputs)]
      for (const { guestLanguage } of chain) {
        if (!guestLanguage) continue
        if (!Object.hasOwn(sdkInputs, guestLanguage)) throw new Error(`Unsupported language in ${app}`)
        for (const path of sdkInputs[guestLanguage]!) inputs.add(path)
      }
      for (const variant of presets) {
        let copy: { command: string }[] | undefined
        for (const layer of chain) {
          copy = layer.presets?.[variant]?.customCommands?.copy ?? layer.customCommands?.copy ?? copy
        }
        if (!copy) throw new Error(`Unsupported copy preset ${variant} in ${app}`)
        for (const { command } of copy) {
          const output = destination(command, component)
          if (!output) {
            // Shell-generated variants are not literal exports. Don't expand shell variables.
            const dynamic = /\.\.\/([\w-]*)\$\{\w+\}([\w-]*)\.wasm/.exec(command)
            for (const name of requested) {
              if (
                command.includes(`/${name}.wasm`) ||
                (dynamic && name.startsWith(dynamic[1]!) && name.slice(dynamic[1]!.length).endsWith(dynamic[2]!))
              ) unsupported.set(name, app)
            }
            continue
          }
          const owners = candidates.get(output) ?? []
          owners.push({ output, app, group, preset: variant, inputs: appInputs })
          candidates.set(output, owners)
        }
      }
    }
    // --app builds every component, including siblings in other languages.
    appInputs.push(...[...inputs].sort())
  }

  const builtin = JSON.parse(readFileSync(join(root, "builtin-artifacts.json"), "utf8")) as Record<
    string,
    { path: string }
  >
  const builtins = new Set(
    Object.values(builtin).flatMap(({ path }) => [basename(path, ".wasm"), `../${path.slice(0, -5)}`])
  )
  const owners: FixtureOwner[] = []
  const issues: FixtureIssue[] = []
  for (const output of requested) {
    const matches = candidates.get(output) ?? []
    if (builtins.has(output)) {
      issues.push({ output, kind: "builtin", detail: "See builtin-artifacts.json" })
    } else if (["concurrent_delivery_order", "concurrent_runtime_events"].includes(output)) {
      issues.push({ output, kind: "tracked", detail: `test-components/${output.replaceAll("_", "-")}/${output}.wasm` })
    } else if (matches.length > 1) {
      const kind = new Set(matches.map((m) => m.app)).size === 1 ? "conflict" : "ambiguous"
      issues.push({ output, kind, detail: matches.map((m) => `${m.app}:${m.preset}`).join(", ") })
    } else if (matches[0] && !unsupported.has(output)) {
      owners.push(matches[0])
    } else if (unsupported.has(output) || /^(retention_|benchmark_)|_debug$|[^\w-]/.test(output)) {
      issues.push({ output, kind: "unsupported", detail: unsupported.get(output) ?? "Not a normal application export" })
    } else {
      issues.push({ output, kind: "unknown", detail: "No matching copy destination" })
    }
  }
  return { owners, issues }
}
