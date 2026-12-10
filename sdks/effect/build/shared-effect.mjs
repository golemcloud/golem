import { existsSync } from "node:fs"
import { createRequire } from "node:module"
import path from "node:path"
import { pathToFileURL } from "node:url"

const workflowBarrel = "\0golem-effect-workflow-facade"

const loadWorkflowBarrel = async (effectDistDir) => {
  const module = await import(pathToFileURL(path.join(effectDistDir, "workflow/index.js")))
  return [
    `import { GolemWorkflow } from "effect";`,
    ...Object.keys(module).map((key) => `export const ${key} = GolemWorkflow.${key};`),
  ].join("\n")
}

export function sharedEffectRuntime(input) {
  const effectDistDir = path.join(
    path.dirname(createRequire(input).resolve("effect/package.json")),
    "dist",
  )
  const prefix = "\0golem-effect-root-facade:"
  const redacted = "\0golem-effect-redacted-facade"
  const stableModule = (source, importer) => {
    const subpath = /^effect\/((?:(?:http|http-api|workflow)\/)?[A-Za-z_$][A-Za-z0-9_$]*)$/.exec(
      source,
    )
    if (subpath) {
      const name = subpath[1]
      return !name.endsWith("index") && existsSync(path.join(effectDistDir, `${name}.js`))
        ? name
        : undefined
    }
    if (!importer || !source.startsWith(".") || importer.startsWith("\0")) return undefined
    const relative = path
      .relative(effectDistDir, path.resolve(path.dirname(importer), source))
      .split(path.sep)
      .join("/")
    return /^(?:(?:http|http-api|workflow)\/)?[A-Za-z_$][A-Za-z0-9_$]*\.js$/.test(relative)
      ? relative.slice(0, -3)
      : undefined
  }
  return {
    name: "golem-shared-effect-runtime",
    resolveId(source, importer) {
      if (source === "effect/workflow") return { id: workflowBarrel, moduleSideEffects: false }
      const name = stableModule(source, importer)
      if (name === "http-api/HttpApiScalar" || name === "http-api/HttpApiSwagger") return null
      if (name) return { id: prefix + name, moduleSideEffects: false }
      if (
        importer &&
        source.startsWith(".") &&
        !importer.startsWith("\0") &&
        path.resolve(path.dirname(importer), source) ===
          path.join(effectDistDir, "internal/redacted.js")
      )
        return { id: redacted, moduleSideEffects: false }
      return null
    },
    async load(id) {
      if (id === workflowBarrel) return loadWorkflowBarrel(effectDistDir)
      if (id === redacted)
        return `
        import { Redacted } from "effect";
        export const value = Redacted.value;
        export const stringOrRedacted = (input) =>
          typeof input === "string" ? input : Redacted.value(input);
      `
      if (!id.startsWith(prefix)) return null
      const name = id.slice(prefix.length)
      const module = await import(pathToFileURL(path.join(effectDistDir, `${name}.js`)))
      const separator = name.lastIndexOf("/")
      const namespace = name.slice(separator + 1)
      const barrel = separator === -1 ? "effect" : `effect/${name.slice(0, separator)}`
      return [
        barrel === "effect/http-api"
          ? `import { GolemHttpApi } from "effect"; const sharedModule = GolemHttpApi.${namespace};`
          : barrel === "effect/workflow"
            ? `import { GolemWorkflow } from "effect"; const sharedModule = GolemWorkflow.${namespace};`
            : `import { ${namespace} as sharedModule } from ${JSON.stringify(barrel)};`,
        ...Object.keys(module)
          .filter((key) => key !== "default" && /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key))
          .map(
            (key, index) =>
              `const e${index} = /* @__PURE__ */ (() => sharedModule.${key})(); export { e${index} as ${key} };`,
          ),
      ].join("\n")
    },
  }
}
