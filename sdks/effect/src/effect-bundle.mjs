/**
 * Bundle entry that re-exports the entire `effect` package's main
 * module. Rollup compiles this into `dist/effect.mjs`, which is then
 * embedded as a standalone JS module inside the base WASM (next to
 * `effect-golem` and the `user` slot) so that all components share one
 * Effect runtime instance.
 */
export * from "effect"
// HTTP facades and applications must use the same scope/hook registries.
export * as GolemHttp from "effect/http"
export * as GolemHttpApi from "./effect-httpapi-shared.mjs"
// Workflow engines and user workflows must share Context keys and result classes.
export * as GolemWorkflow from "effect/workflow"
