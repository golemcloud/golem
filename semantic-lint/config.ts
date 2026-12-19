import { createHash } from "node:crypto"
import { extname } from "node:path"
import picomatch from "picomatch"
import { parse } from "yaml"
import { z } from "zod"

export function ensure(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message)
}

export function compare(a: string, b: string): number {
  return Buffer.compare(Buffer.from(a), Buffer.from(b))
}

export function canonical(value: unknown): string {
  return JSON.stringify(value, (_key, item: unknown) => {
    if (item && typeof item === "object" && !Array.isArray(item)) {
      return Object.fromEntries(Object.entries(item).sort(([a], [b]) => compare(a, b)))
    }
    return item
  })
}

export function sha256(value: string | Uint8Array): string {
  return createHash("sha256").update(value).digest("hex")
}

export function yaml(text: string): unknown {
  return parse(text, { uniqueKeys: true, maxAliasCount: 100 }) as unknown
}

const object = z.record(z.string(), z.unknown())
const nonempty = z.string().refine((value) => value.trim().length > 0, "Must not be empty")
const outcome = z.enum(["compliant", "violation", "insufficient_context"])
const decision = z.strictObject({
  model: z.enum(["typesafe/jev", "openai/gpt-6-luna", "google-vertex/gemini-decision-1"]),
  question: nonempty.refine((value) => [...value].length <= 9000, "Question exceeds 9000 characters"),
  choices: z.record(z.string().regex(/^[a-zA-Z0-9_]{1,100}$/), nonempty.refine((s) => [...s].length <= 10000)),
  outcomes: z.record(z.string(), outcome)
})
const reasoningProviders = [
  "alibaba",
  "amazon",
  "amp",
  "anthropic",
  "baseten",
  "boundless",
  "deepseek",
  "fireworks-ai",
  "google-vertex",
  "meta",
  "minimax",
  "moonshotai",
  "nvidia",
  "ollama-cloud",
  "openai",
  "thinkingmachines",
  "xai",
  "zhipuai"
] as const
const reasoning = z.strictObject({
  model: z.templateLiteral([z.enum(reasoningProviders), "/", z.string()]).refine(
    (value) => value.slice(value.indexOf("/") + 1).trim().length > 0,
    "Missing model name"
  ),
  effort: z.enum(["none", "minimal", "low", "medium", "high", "xhigh", "max"]),
  maxTokens: z.int().min(1).max(32768)
})
const routing = z.strictObject({
  skipCompliant: z.boolean(),
  threshold: z.number().min(0).max(1),
  evaluatedModelVersion: z.string().nullable(),
  evaluatedRuleHash: z.string().nullable()
})
const executionSchema = z.strictObject({ decision, reasoning, routing })
const executionPatch = z.strictObject({
  decision: decision.partial().optional(),
  reasoning: reasoning.partial().optional(),
  routing: routing.partial().optional()
})
export type Execution = z.infer<typeof executionSchema>
export const defaults: Execution = {
  decision: {
    model: "typesafe/jev",
    question: "Does the candidate follow the supplied policy and exceptions?",
    choices: {
      compliant: "The evidence establishes compliance or a stated exception.",
      violation: "The evidence establishes an unjustified departure.",
      insufficient_context: "Missing or conflicting evidence prevents a judgment."
    },
    outcomes: { compliant: "compliant", violation: "violation", insufficient_context: "insufficient_context" }
  },
  reasoning: { model: "openai/gpt-6.1-sol", effort: "high", maxTokens: 4096 },
  routing: { skipCompliant: false, threshold: 0.7, evaluatedModelVersion: null, evaluatedRuleHash: null }
}
const preparation = z.strictObject({
  maxChecks: z.int().min(1).max(10000).default(64),
  maxPacketBytes: z.int().min(1).max(48000).default(48000),
  maxSourceBytes: z.int().min(1).max(10000000).default(1000000),
  maxContextFiles: z.int().min(1).max(1024).default(32)
})
const contextShape = z.strictObject({
  role: nonempty,
  paths: z.array(z.string()).min(1),
  selector: object.nullable().default(null),
  selection: z.enum(["nodes", "enclosing", "nearby", "text"]).default("nodes"),
  source: z.enum(["candidate", "base"]).default("candidate"),
  lines: z.tuple([z.int().positive(), z.int().positive()]).nullable().default(null),
  maxDistance: z.int().positive().nullable().default(null)
})
const contextSchema = contextShape.superRefine((value, ctx) => {
  const problem = (message: string) => ctx.addIssue({ code: "custom", message })
  if (value.selection === "text" ? value.selector !== null : value.selector === null) {
    problem("Text context cannot have a selector; syntax context needs a selector")
  }
  if (value.lines && (value.selection !== "text" || value.lines[1] < value.lines[0])) {
    problem("lines requires a valid text line range")
  }
  if (
    (value.maxDistance !== null && value.selection !== "nearby") || (value.selection === "nearby" && !value.maxDistance)
  ) {
    problem("maxDistance is required and only supported for nearby context")
  }
  if (
    ["enclosing", "nearby"].includes(value.selection) &&
    (value.source !== "candidate" || value.paths.length !== 1 || value.paths[0] !== "$FILE")
  ) {
    problem("Enclosing/nearby context requires candidate $FILE")
  }
  globs(value.paths.filter((path) => path !== "$FILE"))
})
export type ContextRule = z.infer<typeof contextSchema>
const configSchema = z.strictObject({
  ruleDirs: z.array(z.string()).default([]),
  defaultPreset: z.string().nullable().default(null),
  defaults: executionPatch.nullable().default(null),
  presets: z.record(z.string(), executionPatch).default({}),
  contextPresets: z.record(z.string(), object).default({}),
  run: z.strictObject({ maxCalls: z.int().min(1).max(100).default(20) }).prefault({}),
  preparation: preparation.prefault({})
})
export type Config = z.infer<typeof configSchema>
export type Preparation = Config["preparation"]
const languages = {
  Rust: ["rs"],
  TypeScript: ["ts", "mts", "cts"],
  Tsx: ["tsx"],
  JavaScript: ["js", "mjs", "cjs"],
  Jsx: ["jsx"],
  Python: ["py", "pyi"],
  Go: ["go"],
  Scala: ["scala", "sc"],
  Java: ["java"],
  C: ["c", "h"],
  Cpp: ["cpp", "cc", "hpp"],
  CSharp: ["cs"]
} as const
const ruleSchema = z.strictObject({
  id: z.string().regex(/^[a-z0-9-]+$/),
  language: z.enum(Object.keys(languages) as [keyof typeof languages, ...(keyof typeof languages)[]]),
  scope: z.strictObject({ paths: z.array(z.string()).min(1), exclude: z.array(z.string()).default([]) }),
  selector: object,
  policy: nonempty,
  exceptions: z.array(z.string()),
  context: z.array(contextSchema),
  execution: executionPatch.extend({ preset: z.string().optional() }).default({})
})
export type Rule = z.infer<typeof ruleSchema>

export function globs(patterns: string[]): (path: string) => boolean {
  for (const pattern of patterns) {
    ensure(
      pattern.length && !pattern.startsWith("/") && !pattern.split("/").includes(".."),
      "Use nonempty repository-relative globs without parent paths"
    )
  }
  const matches = patterns.map((pattern) =>
    picomatch(pattern, {
      dot: true,
      nonegate: true,
      noextglob: true,
      strictBrackets: true
    })
  )
  return (path) => matches.some((match) => match(path))
}

export function applies(rule: Rule, path: string): boolean {
  const extensions: readonly string[] = languages[rule.language]
  return extensions.includes(extname(path).slice(1)) && globs(rule.scope.paths)(path) &&
    !globs(rule.scope.exclude)(path)
}

// A new answer map must not retain choices from the previous question.
export function merge(base: unknown, patch: unknown): unknown {
  if (
    base && typeof base === "object" && !Array.isArray(base) && patch && typeof patch === "object" &&
    !Array.isArray(patch)
  ) {
    const result = { ...base } as Record<string, unknown>
    for (const [key, value] of Object.entries(patch)) {
      Object.defineProperty(result, key, {
        value: ["choices", "outcomes"].includes(key) ?
          value :
          merge(Object.hasOwn(result, key) ? result[key] : undefined, value),
        enumerable: true,
        writable: true,
        configurable: true
      })
    }
    return result
  }
  return structuredClone(patch)
}

export function resolveExecution(
  config: Config,
  preset: string | null,
  rule: unknown = {},
  overrides: unknown = {}
): Execution {
  const rulePatch = executionPatch.parse(rule)
  const runPatch = executionPatch.parse(overrides)
  let result: unknown = merge(defaults, config.defaults ?? {})
  const name = preset ?? config.defaultPreset
  if (name !== null) {
    ensure(Object.hasOwn(config.presets, name), `Unknown execution preset ${name}`)
    result = merge(result, config.presets[name])
  }
  const value = executionSchema.parse(merge(merge(result, rulePatch), runPatch))
  const keys = Object.keys(value.decision.choices).sort(compare)
  ensure(keys.length >= 2 && keys.length <= 20, "A choice question needs 2–20 answers")
  ensure(
    canonical(keys) === canonical(Object.keys(value.decision.outcomes).sort(compare)),
    "Every choice needs exactly one outcome mapping"
  )
  ensure(
    Object.values(value.decision.outcomes).includes("insufficient_context"),
    "A question needs an insufficient_context answer"
  )
  if (value.routing.skipCompliant) {
    ensure(
      value.routing.evaluatedModelVersion && /^[a-fA-F0-9]{64}$/.test(value.routing.evaluatedRuleHash ?? ""),
      "Skipping requires an evaluated model version and rule hash"
    )
  }
  return value
}

export function parseConfig(raw: unknown): Config {
  const config = configSchema.parse(raw)
  resolveExecution(config, null)
  for (const name of Object.keys(config.presets)) resolveExecution(config, name)
  for (const value of Object.values(config.contextPresets)) contextSchema.parse({ ...value, role: "validation" })
  return config
}

export function parseRule(raw: unknown, config: Config): Rule {
  const expanded = object.parse(raw)
  if (Array.isArray(expanded.context)) {
    expanded.context = expanded.context.map((rawContext: unknown) => {
      const { preset, ...patch } = object.parse(rawContext)
      if (preset === undefined) return patch
      ensure(typeof preset === "string" && Object.hasOwn(config.contextPresets, preset), "Unknown context preset")
      return merge(config.contextPresets[preset], patch)
    })
  }
  const rule = ruleSchema.parse(expanded)
  globs(rule.scope.paths)
  globs(rule.scope.exclude)
  ensure(new Set(rule.context.map((ctx) => ctx.role)).size === rule.context.length, "Duplicate context role")
  return rule
}

export function resolveRule(config: Config, rule: Rule, options: Options): Execution {
  const { preset, ...patch } = rule.execution
  return resolveExecution(config, options.preset ?? preset ?? null, patch, options.execution ?? {})
}

export function calibrationHash(rule: Rule, execution: Execution): string {
  const { execution: _execution, ...policy } = rule
  return sha256(
    canonical({
      rule: policy,
      decision: execution.decision,
      reasoning: execution.reasoning,
      threshold: execution.routing.threshold
    })
  )
}

export const optionsSchema = z.strictObject({
  config: z.string().optional(),
  rules: z.string().optional(),
  fixtures: z.string().optional(),
  file: z.string().optional(),
  base: z.string().optional(),
  head: z.string().optional(),
  mode: z.enum(["worktree", "staged", "range", "pr"]).optional(),
  pr: z.string().optional(),
  preset: z.string().optional(),
  execution: object.optional(),
  maxCalls: z.int().min(1).max(100).optional()
})
export type Options = z.infer<typeof optionsSchema>
