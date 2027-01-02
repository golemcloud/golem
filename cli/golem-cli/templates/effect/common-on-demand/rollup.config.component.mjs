import commonjs from "@rollup/plugin-commonjs";
import json from "@rollup/plugin-json";
import nodeResolve from "@rollup/plugin-node-resolve";
import typescript from "@rollup/plugin-typescript";
import ts from "typescript";
import { createRequire } from "node:module";
import path from "node:path";
import process from "node:process";
import { rollup } from "rollup";
import { componentConfiguration } from "@golemcloud/effect-golem/build";

const componentName = process.env.GOLEM_COMPONENT_NAME;
const golemTemp = process.env.GOLEM_TEMP;
const appRootDir = process.env.GOLEM_APP_ROOT;

if (!componentName) {
  throw new Error("GOLEM_COMPONENT_NAME is not set");
}
if (!golemTemp) {
  throw new Error("GOLEM_TEMP is not set");
}
if (!appRootDir) {
  throw new Error("GOLEM_APP_ROOT is not set");
}

const embeddedPackages = new Set([
  "effect",
  "effect/http",
  "agent-guest",
]);

const externalPackages = (id) =>
  embeddedPackages.has(id) ||
  id === "node:sqlite" ||
  id.startsWith("golem:") ||
  id.startsWith("wasi:") ||
  id.startsWith("wasm-rquickjs:");

const tsconfigPath = path.resolve("tsconfig.json");
const { config, error } = ts.readConfigFile(tsconfigPath, ts.sys.readFile);
if (error) {
  throw new Error(ts.flattenDiagnosticMessageText(error.messageText, "\n"));
}
const parsedTsConfig = ts.parseJsonConfigFileContent(
  config,
  ts.sys,
  process.cwd(),
);
if (parsedTsConfig.errors.length > 0) {
  throw new Error(
    parsedTsConfig.errors
      .map((error) => ts.flattenDiagnosticMessageText(error.messageText, "\n"))
      .join("\n"),
  );
}

const require = createRequire(import.meta.url);
const effectPackageDir = path.dirname(
  require.resolve("effect/package.json", { paths: [appRootDir] }),
);
const expectedEffectVersion = "GOLEM_EFFECT_VERSION";
const actualEffectVersion = require(
  path.join(effectPackageDir, "package.json"),
).version;
if (actualEffectVersion !== expectedEffectVersion) {
  throw new Error(
    `effect@${actualEffectVersion} installed in this application does not match ` +
      `effect@${expectedEffectVersion} embedded in the Golem base WASM. ` +
      `Pin "effect" to "${expectedEffectVersion}" in package.json.`,
  );
}
// Annotation and circular dependency warnings that only involve dependency
// modules are not actionable in the application, so they are dropped. The same
// warnings about application sources are still reported.
const dependencyOnlyLogCodes = new Set(["INVALID_ANNOTATION", "CIRCULAR_DEPENDENCY"]);

const isDependencyModule = (id) =>
  id.replaceAll("\\", "/").includes("/node_modules/");

const onLog = (level, log, handler) => {
  if (level === "warn" && dependencyOnlyLogCodes.has(log.code)) {
    const ids = log.ids ?? (log.id ? [log.id] : []);
    if (ids.length > 0 && ids.every(isDependencyModule)) {
      return;
    }
  }
  handler(level, log);
};

const configuration = () => ({
  input: "./src/main.ts",
  output: {
    file: `${golemTemp}/ts-dist/${componentName}/main.js`,
    format: "esm",
    inlineDynamicImports: true,
    // `golem build` names source files in a failed pre-initialization with main.js.map. The bundle
    // does not refer to the map, so the component contains neither.
    sourcemap: "hidden",
  },
  external: externalPackages,
  onLog,
  plugins: [
    nodeResolve({
      extensions: [".mjs", ".js", ".node", ".ts"],
      modulePaths: [path.join(appRootDir, "node_modules")],
    }),
    commonjs({
      include: [`${appRootDir}/node_modules/**`],
    }),
    json(),
    typescript({
      noEmitOnError: true,
      sourceMap: true,
      include: parsedTsConfig.fileNames,
    }),
    {
      name: "size-module-map",
      generateBundle(_options, bundle) {
        const modules = Object.values(bundle)
          .filter((output) => output.type === "chunk")
          .flatMap((chunk) => Object.entries(chunk.modules))
          .sort(([a], [b]) => a.localeCompare(b));
        this.emitFile({
          type: "asset",
          fileName: "main.modules.json",
          source: JSON.stringify(Object.fromEntries(
            modules.map(([id, module]) => {
              const virtual = id.startsWith("\0") ? "\0" : "";
              const filename = virtual ? id.slice(1) : id;
              const relative = path.isAbsolute(filename)
                ? path.relative(appRootDir, filename).split(path.sep).join("/")
                : filename;
              return [virtual + relative, module.renderedLength];
            }),
          )),
        });
      },
    },
  ],
});

export default await componentConfiguration(rollup, configuration);
