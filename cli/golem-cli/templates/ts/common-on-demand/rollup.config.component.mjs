import commonjs from "@rollup/plugin-commonjs";
import json from "@rollup/plugin-json";
import nodeResolve from "@rollup/plugin-node-resolve";
import typescript from "@rollup/plugin-typescript";
import ts from "typescript";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { componentPlugin } from "@golemcloud/golem-ts-sdk/component";

// Rollup config for a TypeScript agent component.
//
// The component's tsconfig.json is the single source of truth: it decides which
// files are compiled (`include`/`files`) and how module path aliases resolve
// (`compilerOptions.paths`). This config reads it once and defers to
// @rollup/plugin-typescript rather than restating any of it here, so the build
// and the type checker always agree on the same file set and resolution rules.
//
// The SDK derives agent metadata at runtime from the schemas, so the
// virtual entry runs the user's registrations and supplies capability-specific
// SDK exports. The SDK is bundled so unreachable runtimes can be eliminated;
// host packages remain external and are supplied by the single full-world wrapper.

// Read tsconfig.json through the TypeScript compiler API — the same path
// @rollup/plugin-typescript takes — so comments and `extends` are honored, and a
// missing or invalid tsconfig fails the build with a clear error instead of being
// ignored and producing a confusing failure further down the pipeline.
function loadComponentTsConfig(componentDir) {
    const tsconfigPath = path.join(componentDir, "tsconfig.json");
    if (!fs.existsSync(tsconfigPath)) {
        throw new Error(`tsconfig.json not found at ${tsconfigPath}`);
    }

    const { config, error } = ts.readConfigFile(tsconfigPath, ts.sys.readFile);
    if (error) {
        throw new Error(
            `Failed to read ${tsconfigPath}: ${ts.flattenDiagnosticMessageText(error.messageText, "\n")}`,
        );
    }

    const parsed = ts.parseJsonConfigFileContent(config, ts.sys, componentDir);
    const errors = parsed.errors.filter((d) => d.category === ts.DiagnosticCategory.Error);
    if (errors.length > 0) {
        const message = errors
            .map((d) => ts.flattenDiagnosticMessageText(d.messageText, "\n"))
            .join("\n");
        throw new Error(`Invalid ${tsconfigPath}:\n${message}`);
    }

    return parsed;
}

const sdkPackage = "@golemcloud/golem-ts-sdk";

function visit(node, callback) {
    callback(node);
    ts.forEachChild(node, (child) => visit(child, callback));
}

function importedModule(node) {
    if (
        (ts.isImportDeclaration(node) || ts.isExportDeclaration(node)) &&
        node.moduleSpecifier &&
        ts.isStringLiteralLike(node.moduleSpecifier)
    ) {
        return node.moduleSpecifier.text;
    }
    if (
        ts.isImportEqualsDeclaration(node) &&
        ts.isExternalModuleReference(node.moduleReference) &&
        node.moduleReference.expression &&
        ts.isStringLiteralLike(node.moduleReference.expression)
    ) {
        return node.moduleReference.expression.text;
    }
    if (
        ts.isCallExpression(node) &&
        node.expression.kind === ts.SyntaxKind.ImportKeyword &&
        node.arguments.length === 1 &&
        ts.isStringLiteralLike(node.arguments[0])
    ) {
        return node.arguments[0].text;
    }
    if (
        ts.isImportTypeNode(node) &&
        ts.isLiteralTypeNode(node.argument) &&
        ts.isStringLiteralLike(node.argument.literal)
    ) {
        return node.argument.literal.text;
    }
}

function sourceLocation(sourceFile, node) {
    const { line, character } = sourceFile.getLineAndCharacterOfPosition(node.getStart(sourceFile));
    return `${path.relative(process.cwd(), sourceFile.fileName)}:${line + 1}:${character + 1}`;
}

function normalizedFileName(fileName) {
    const realPath = ts.sys.realpath ? ts.sys.realpath(fileName) : fileName;
    const normalized = path.normalize(realPath);
    return ts.sys.useCaseSensitiveFileNames ? normalized : normalized.toLowerCase();
}

function isSdkModule(moduleName) {
    return moduleName === sdkPackage || moduleName.startsWith(`${sdkPackage}/`);
}

function resolveModule(moduleName, sourceFile, compilerOptions) {
    return ts.resolveModuleName(
        moduleName,
        sourceFile.fileName,
        compilerOptions,
        ts.sys,
    ).resolvedModule;
}

function validateSdkImports(parsedTsConfig) {
    const program = ts.createProgram({
        rootNames: parsedTsConfig.fileNames,
        options: parsedTsConfig.options,
    });
    const rootFileNames = new Set(parsedTsConfig.fileNames.map(normalizedFileName));
    const userSources = program
        .getSourceFiles()
        .filter((sourceFile) => !sourceFile.isDeclarationFile)
        .filter((sourceFile) => rootFileNames.has(normalizedFileName(sourceFile.fileName)));
    const violations = [];
    const sdkEntriesBySource = new Map();

    for (const sourceFile of userSources) {
        const sdkEntries = new Map();
        for (const sdkEntry of [sdkPackage, `${sdkPackage}/middleware`]) {
            const resolved = resolveModule(sdkEntry, sourceFile, parsedTsConfig.options);
            if (!resolved) continue;
            const resolvedFileName = normalizedFileName(resolved.resolvedFileName);
            sdkEntries.set(resolvedFileName, sdkEntry);
        }
        sdkEntriesBySource.set(sourceFile, sdkEntries);
    }

    for (const sourceFile of userSources) {
        visit(sourceFile, (node) => {
            const moduleName = importedModule(node);
            if (!moduleName) return;

            const directSdkModule = isSdkModule(moduleName);
            const resolved = resolveModule(moduleName, sourceFile, parsedTsConfig.options);
            if (!resolved) {
                if (directSdkModule) {
                    violations.push(
                        `${sourceLocation(sourceFile, node)} cannot resolve ${JSON.stringify(moduleName)}.`,
                    );
                }
                return;
            }

            const sdkModule = directSdkModule
                ? moduleName
                : sdkEntriesBySource
                      .get(sourceFile)
                      ?.get(normalizedFileName(resolved.resolvedFileName));
            if (!sdkModule && resolved.packageId?.name === sdkPackage) {
                violations.push(
                    `${sourceLocation(sourceFile, node)} imports ${JSON.stringify(moduleName)}, which resolves to an unsupported ${JSON.stringify(sdkPackage)} entry point.`,
                );
                return;
            }
            if (!sdkModule) return;
        });
    }

    if (violations.length > 0) {
        throw new Error(`Invalid TypeScript SDK import:\n${violations.join("\n")}`);
    }
}

// Annotation and circular dependency warnings that only involve dependency
// modules (for example the ones zod >= 4.5 produces) are not actionable in the
// application, so they are dropped. The same warnings about application
// sources are still reported.
const dependencyOnlyLogCodes = new Set(["INVALID_ANNOTATION", "CIRCULAR_DEPENDENCY"]);

function isDependencyModule(id) {
    return id.replaceAll("\\", "/").includes("/node_modules/");
}

function onLog(level, log, handler) {
    if (level === "warn" && dependencyOnlyLogCodes.has(log.code)) {
        const ids = log.ids ?? (log.id ? [log.id] : []);
        if (ids.length > 0 && ids.every(isDependencyModule)) {
            return;
        }
    }
    handler(level, log);
}

function componentRollupConfig() {
    const componentName = process.env.GOLEM_COMPONENT_NAME;
    if (!componentName) {
        throw new Error("GOLEM_COMPONENT_NAME is not set");
    }
    const golemTemp = process.env.GOLEM_TEMP;
    if (!golemTemp) {
        throw new Error("GOLEM_TEMP is not set");
    }
    const appRootDir = process.env.GOLEM_APP_ROOT;
    if (!appRootDir) {
        throw new Error("GOLEM_APP_ROOT is not set");
    }
    const componentDir = process.cwd();
    const parsedTsConfig = loadComponentTsConfig(componentDir);

    // Compile exactly the files the tsconfig resolves. `parsed.fileNames` is
    // TypeScript's own expansion of `include`/`files`/`exclude`, which excludes
    // node_modules by default. Scoping the plugin to this set keeps dependencies
    // out of TypeScript compilation: a package that ships `.ts` sources next to
    // its compiled `.js` would otherwise be dragged in through TypeScript's
    // `.js`->`.ts` source redirect, and rollup would fail parsing that `.ts` as
    // plain JavaScript. Path aliases (`compilerOptions.paths`) are resolved by the
    // plugin itself (`ts.resolveModuleName`), so no separate alias plugin is
    // needed. Fall back to the conventional `src/` glob only when the tsconfig
    // resolves no files.
    const include = parsedTsConfig.fileNames.length > 0
        ? parsedTsConfig.fileNames
        : ["./src/**/*.ts"];

    const externalPackages = (id) =>
        id.startsWith("node:") ||
        id.startsWith("wasi:") ||
        id.startsWith("golem:") ||
        id.startsWith("wasm-rquickjs:");

    const virtualAgentMainId = "virtual:agent-main";

    const plugins = [
        {
            name: "sdk-imports",
            buildStart() {
                validateSdkImports(parsedTsConfig);
            },
        },
        componentPlugin(parsedTsConfig, path.join(componentDir, "src/main.ts"), {
            nodeHttpRouters: JSON.parse(process.env.GOLEM_NODE_HTTP_ROUTERS ?? "{}"),
        }),
        nodeResolve({ extensions: [".mjs", ".js", ".node", ".ts"] }),
        commonjs(),
        json(),
        typescript({
            noEmitOnError: true,
            sourceMap: true,
            include,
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
    ];

    return {
        input: virtualAgentMainId,
        output: {
            file: path.join(golemTemp, "ts-dist", componentName, "main.js"),
            format: "esm",
            inlineDynamicImports: true,
            // `golem build` names source files in a failed pre-initialization with main.js.map. The bundle
            // does not refer to the map, so the component contains neither.
            sourcemap: "hidden",
        },
        external: externalPackages,
        plugins,
        onLog,
    };
}

export default componentRollupConfig();
