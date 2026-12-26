import { lstat, readdir, readFile } from "node:fs/promises"
import { dirname, join, resolve, sep } from "node:path"
import { z } from "zod"
import {
  applies,
  calibrationHash,
  canonical,
  compare,
  type Config,
  type ContextRule,
  ensure,
  type Execution,
  globs,
  type Options,
  optionsSchema,
  parseConfig,
  parseRule,
  resolveRule,
  type Rule,
  sha256,
  yaml
} from "./config.ts"
import { processOutput } from "./process.ts"
import { astGrepVersion, scannerPath, verifySetup } from "./setup.ts"

export interface Evidence {
  id: string
  role: string
  path: string
  sourceSha256: string
  startLine: number
  endLine: number
  text: string
  snapshot: string
  selectionReason: string
  startByte: number
  endByte: number
}
// Whether the candidate's own text exists in the base version of its file, not whether a finding is new.
export type Change = "changed" | "unknown" | "unchanged"
export interface Check {
  id: string
  change: Change
  incomplete: string[]
  execution: Execution
  calibrationHash: string
  state: { rule: Rule; candidate: Evidence; context: Evidence[] }
}
export interface LedgerEntry {
  path: string
  rules: string[]
  checks: string[]
  unavailable: string[]
  coverage: string
}
export interface Bundle {
  base: string
  head: string | null
  sourceMode: NonNullable<Options["mode"]>
  pr: { baseRefOid: string; headRefOid: string; url: string } | null
  config: Config
  configSHA256: string
  rulesSHA256: string
  astGrep: string
  sources: Record<string, string>
  baseSources: Record<string, string>
  checks: Check[]
  ledger: LedgerEntry[]
}

const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true })
function utf8(bytes: Uint8Array): string {
  return decoder.decode(bytes)
}
function safePath(path: string): void {
  ensure(
    path.length && !/^[a-zA-Z]:/.test(path) && !path.includes("\\") &&
      path.split("/").every((part) => part.length && part !== "." && part !== ".."),
    `Unsafe repository path ${path}`
  )
}
function paths(bytes: Buffer): string[] {
  return utf8(bytes).split("\0").filter(Boolean).map((path) => {
    safePath(path)
    return path
  })
}
function git(root: string, args: string[], signal?: AbortSignal): Promise<Buffer> {
  return processOutput("git", ["--literal-pathspecs", ...args], { cwd: root, ...(signal ? { signal } : {}) })
}
async function revision(root: string, value: string, signal?: AbortSignal): Promise<string> {
  return utf8(await git(root, ["rev-parse", "--verify", "--end-of-options", `${value}^{commit}`], signal)).trim()
}

class Source {
  readonly cache: Map<string, string>
  readonly root: string
  readonly head: string | null
  readonly maxBytes: number
  readonly signal: AbortSignal | undefined
  constructor(
    root: string,
    head: string | null,
    maxBytes: number,
    signal?: AbortSignal,
    cache = new Map<string, string>()
  ) {
    this.root = root
    this.head = head
    this.maxBytes = maxBytes
    this.signal = signal
    this.cache = cache
  }
  async read(path: string): Promise<string> {
    this.signal?.throwIfAborted()
    safePath(path)
    const cached = this.cache.get(path)
    if (cached !== undefined) return cached
    let bytes: Buffer
    if (this.head) {
      const entry = utf8(await git(this.root, ["ls-tree", "-z", this.head, "--", path], this.signal))
      ensure(/^100(644|755) blob /.test(entry), `Non-regular or unavailable source: ${path}`)
      const size = Number(utf8(await git(this.root, ["cat-file", "-s", `${this.head}:${path}`], this.signal)).trim())
      ensure(size <= this.maxBytes, `Source exceeds byte limit: ${path}`)
      bytes = await git(this.root, ["show", `${this.head}:${path}`], this.signal)
    } else {
      const target = join(this.root, path)
      for (let ancestor = target; ancestor !== this.root; ancestor = dirname(ancestor)) {
        ensure(ancestor.startsWith(this.root + sep), "Path escapes repository")
        ensure(!(await lstat(ancestor)).isSymbolicLink(), `Symlink evidence is unsupported: ${path}`)
      }
      const stat = await lstat(target)
      ensure(stat.isFile(), `Non-regular source: ${path}`)
      ensure(stat.size <= this.maxBytes, `Source exceeds byte limit: ${path}`)
      bytes = await readFile(target)
    }
    ensure(bytes.length <= this.maxBytes, `Source exceeds byte limit: ${path}`)
    const text = utf8(bytes)
    this.cache.set(path, text)
    return text
  }
}

const syntaxNode = z.object({
  text: z.string(),
  range: z.object({ byteOffset: z.object({ start: z.int().nonnegative(), end: z.int().nonnegative() }) })
})
type SyntaxNode = z.infer<typeof syntaxNode>
class Scanner {
  readonly cache = new Map<string, SyntaxNode[]>()
  readonly signal: AbortSignal | undefined
  constructor(signal?: AbortSignal) {
    this.signal = signal
  }
  async scan(language: string, selector: Record<string, unknown>, text: string): Promise<SyntaxNode[]> {
    const config = canonical({ id: "candidate", language, message: "lint source", severity: "hint", rule: selector })
    const key = sha256(`${config}\0${text}`)
    const cached = this.cache.get(key)
    if (cached) return cached
    const output = await processOutput(scannerPath(), ["scan", "--inline-rules", config, "--stdin", "--json=compact"], {
      input: text,
      scanner: true,
      ...(this.signal ? { signal: this.signal } : {})
    })
    const nodes = z.array(syntaxNode).parse(JSON.parse(utf8(output))).sort((a, b) =>
      a.range.byteOffset.start - b.range.byteOffset.start
    )
    this.cache.set(key, nodes)
    return nodes
  }
  async evidence(
    source: Source,
    language: string,
    selector: Record<string, unknown>,
    path: string,
    role: string
  ): Promise<Evidence[]> {
    const text = await source.read(path)
    ensure((await this.scan(language, { kind: "ERROR" }, text)).length === 0, `Parse errors in ${path}`)
    const bytes = Buffer.from(text)
    return (await this.scan(language, selector, text)).map((node) => {
      const { start, end } = node.range.byteOffset
      ensure(start <= end && end <= bytes.length, "Invalid scanner range")
      const excerpt = utf8(bytes.subarray(start, end))
      ensure(node.text === excerpt, "Scanner/source mismatch")
      return {
        id: sha256(`${source.head ?? "worktree"}\0${role}\0${path}\0${start}\0${end}\0${text}`),
        role,
        path,
        sourceSha256: sha256(bytes),
        startLine: utf8(bytes.subarray(0, start)).split("\n").length,
        endLine: utf8(bytes.subarray(0, end)).split("\n").length,
        text: excerpt,
        snapshot: source.head ?? "worktree",
        selectionReason: `Syntax selector for ${role}`,
        startByte: start,
        endByte: end
      }
    })
  }
}

async function textEvidence(source: Source, path: string, definition: ContextRule): Promise<Evidence[]> {
  const text = await source.read(path)
  const lines = text.match(/[^\n]*\n|[^\n]+$/g) ?? []
  const [start, end] = definition.lines ?? [1, lines.length]
  ensure(start > 0 && end >= start && end <= lines.length, `Text context line range unavailable: ${path}`)
  const startByte = Buffer.byteLength(lines.slice(0, start - 1).join(""))
  const endByte = Buffer.byteLength(lines.slice(0, end).join(""))
  return [{
    id: sha256(`${source.head ?? "worktree"}\0${definition.role}\0${path}\0${start}\0${end}\0${text}`),
    role: definition.role,
    path,
    sourceSha256: sha256(text),
    startLine: start,
    endLine: end,
    text: lines.slice(start - 1, end).join(""),
    snapshot: source.head ?? "worktree",
    selectionReason: "Text guidance",
    startByte,
    endByte
  }]
}

async function contextFor(
  rule: Rule,
  candidate: Evidence,
  all: string[],
  source: Source,
  scanner: Scanner,
  limit: number,
  kind: "candidate" | "base"
) {
  const context: Evidence[] = [], missing: string[] = []
  for (const definition of rule.context.filter((d) => d.source === kind)) {
    const matches = globs(definition.paths.filter((p) => p !== "$FILE"))
    const selected = all.filter((path) =>
      matches(path) || (path === candidate.path && definition.paths.includes("$FILE"))
    )
    if (selected.length > limit) {
      missing.push(`Context role ${definition.role} exceeds ${limit} files`)
      continue
    }
    for (const path of selected) {
      try {
        const nodes = definition.selection === "text" ?
          await textEvidence(source, path, definition) :
          await scanner.evidence(source, rule.language, definition.selector!, path, definition.role)
        context.push(
          ...nodes.filter((node) => {
            if (definition.selection === "enclosing") {
              return node.startByte <= candidate.startByte && node.endByte >= candidate.endByte
            }
            if (definition.selection === "nearby") {
              return (node.endByte <= candidate.startByte || node.startByte >= candidate.endByte) &&
                Math.abs(node.startLine - candidate.startLine) <= definition.maxDistance!
            }
            return true
          }).map((node) => ({
            ...node,
            selectionReason: `${definition.role}: ${definition.selection} context from ${definition.source}`
          }))
        )
      } catch (error) {
        source.signal?.throwIfAborted()
        missing.push(`Context ${definition.role}: ${String(error)}`)
      }
    }
  }
  return { context, missing }
}

function packet(
  rule: Rule,
  candidate: Evidence,
  context: Evidence[],
  missing: string[],
  execution: Execution,
  config: Config
): Omit<Check, "change"> {
  for (const definition of rule.context) {
    if (!context.some((e) => e.role === definition.role)) missing.push(`Missing context role: ${definition.role}`)
  }
  const state = { rule, candidate, context }
  const text = canonical(state)
  if (Buffer.byteLength(text) > config.preparation.maxPacketBytes) {
    missing.push(`Packet exceeds ${config.preparation.maxPacketBytes} UTF-8 bytes; no truncation or inference`)
  }
  return {
    id: sha256(text),
    state,
    incomplete: [...new Set(missing)].sort(compare),
    execution,
    calibrationHash: calibrationHash(rule, execution)
  }
}

async function changes(
  rule: Rule,
  candidates: Evidence[],
  path: string,
  inBase: boolean,
  base: Source,
  scanner: Scanner
): Promise<Change[]> {
  if (!inBase) return candidates.map(() => "changed")
  let previous: string[]
  try {
    previous = (await scanner.evidence(base, rule.language, rule.selector, path, "candidate")).map((e) => e.text)
  } catch {
    base.signal?.throwIfAborted()
    return candidates.map(() => "unknown")
  }
  // Each base occurrence accounts for one candidate, so an added duplicate still counts as changed.
  return candidates.map(({ text }) => {
    const index = previous.indexOf(text)
    if (index < 0) return "changed"
    previous.splice(index, 1)
    return "unchanged"
  })
}

async function yamlFiles(root: string, directories: string[]): Promise<string[]> {
  const files: string[] = []
  for (const directory of directories) {
    for (const file of await readdir(resolve(root, directory))) {
      if (file.endsWith(".yaml")) files.push(resolve(root, directory, file))
    }
  }
  return files.sort(compare)
}

async function load(root: string, input: Options, signal?: AbortSignal) {
  const options = optionsSchema.parse(input)
  const raw = yaml(await readFile(resolve(root, options.config ?? "semantic-lint/config.yaml"), "utf8"))
  const config = parseConfig(raw)
  if (options.maxCalls !== undefined) config.run.maxCalls = options.maxCalls
  const directories = options.rules ? [options.rules] : config.ruleDirs
  ensure(directories.length, "Configure ruleDirs")
  await verifySetup(signal)
  const scanner = new Scanner(signal)
  const rules: Rule[] = []
  const ids = new Set<string>()
  for (const file of await yamlFiles(root, directories)) {
    const rule = parseRule(yaml(await readFile(file, "utf8")), config)
    ensure(!ids.has(rule.id), `Duplicate rule ID ${rule.id}`)
    ids.add(rule.id)
    await scanner.scan(rule.language, rule.selector, "")
    for (const ctx of rule.context) if (ctx.selector) await scanner.scan(rule.language, ctx.selector, "")
    resolveRule(config, rule, options)
    rules.push(rule)
  }
  return { options, config, scanner, rules }
}

export async function inspect(
  command: "validate" | "explain" | "fixtures",
  input: Options = {},
  cwd = process.cwd(),
  signal?: AbortSignal
): Promise<unknown> {
  const root = resolve(utf8(await git(cwd, ["rev-parse", "--show-toplevel"], signal)).trim())
  const { options, config, scanner, rules } = await load(root, input, signal)
  if (command === "validate") return { rules: rules.map((r) => r.id), astGrep: astGrepVersion }
  if (command === "explain") {
    ensure(options.file, "explain requires --file PATH")
    return {
      path: options.file,
      config,
      rules: rules.map((rule) => {
        const execution = resolveRule(config, rule, options)
        return {
          rule,
          applies: applies(rule, options.file!),
          execution,
          calibrationHash: calibrationHash(rule, execution)
        }
      }),
      precedence: ["tool defaults", "project defaults", "selected preset", "rule overrides", "run overrides"]
    }
  }
  return await fixtures(root, options.fixtures ?? "semantic-lint/fixtures", rules, scanner, config)
}

const fixtureSchema = z.strictObject({
  name: z.string(),
  rule: z.string(),
  path: z.string(),
  sources: z.record(z.string(), z.string()),
  baseSources: z.record(z.string(), z.string()).default({}),
  candidates: z.int().nonnegative(),
  incomplete: z.boolean(),
  policyLabel: z.enum(["compliant", "violation", "insufficient_context"])
})
async function fixtures(
  root: string,
  directory: string,
  rules: Rule[],
  scanner: Scanner,
  config: Config
): Promise<unknown> {
  const results: unknown[] = []
  for (const file of await yamlFiles(root, [directory])) {
    for (const fixture of z.array(fixtureSchema).parse(yaml(await readFile(file, "utf8")))) {
      const rule = rules.find((rule) => rule.id === fixture.rule)
      ensure(rule, `Unknown fixture rule ${fixture.rule}`)
      ensure(applies(rule, fixture.path), `Fixture path must match its rule: ${fixture.name}`)
      ensure(Object.hasOwn(fixture.sources, fixture.path), "Fixture candidate source missing")
      ensure(
        [...Object.values(fixture.sources), ...Object.values(fixture.baseSources)].every((text) =>
          Buffer.byteLength(text) <= config.preparation.maxSourceBytes
        ),
        "Fixture source too large"
      )
      const source = new Source(
        root,
        null,
        config.preparation.maxSourceBytes,
        undefined,
        new Map(Object.entries(fixture.sources))
      )
      const base = new Source(
        root,
        "fixture-base",
        config.preparation.maxSourceBytes,
        undefined,
        new Map(Object.entries(fixture.baseSources))
      )
      const candidates = await scanner.evidence(source, rule.language, rule.selector, fixture.path, "candidate")
      const checks = []
      for (const candidate of candidates) {
        const context = await contextFor(
          rule,
          candidate,
          Object.keys(fixture.sources).sort(compare),
          source,
          scanner,
          config.preparation.maxContextFiles,
          "candidate"
        )
        const prior = await contextFor(
          rule,
          candidate,
          Object.keys(fixture.baseSources).sort(compare),
          base,
          scanner,
          config.preparation.maxContextFiles,
          "base"
        )
        checks.push(
          packet(
            rule,
            candidate,
            [...context.context, ...prior.context],
            [...context.missing, ...prior.missing],
            resolveRule(config, rule, {}),
            config
          )
        )
      }
      ensure(
        checks.length === fixture.candidates,
        `Fixture ${fixture.name}: expected ${fixture.candidates} candidates, got ${checks.length}`
      )
      ensure(
        checks.some((c) => c.incomplete.length > 0) === fixture.incomplete,
        `Fixture ${fixture.name}: unexpected evidence completeness`
      )
      results.push({
        name: fixture.name,
        rule: fixture.rule,
        candidates: checks.length,
        incomplete: fixture.incomplete,
        provisionalPolicyLabel: fixture.policyLabel,
        semanticAssessment: "Not run; label is for human/model evaluation only"
      })
    }
  }
  ensure(results.length || !rules.length, "No fixtures found")
  return results
}

async function snapshot(
  root: string,
  options: Options,
  signal?: AbortSignal
): Promise<Pick<Bundle, "base" | "head" | "pr" | "sourceMode">> {
  const mode = options.mode ?? (options.head ? "range" : "worktree")
  ensure(mode === "pr" || options.pr === undefined, "--pr needs --mode pr")
  ensure(mode === "range" || options.head === undefined, "--head needs range mode")
  if (mode !== "pr") {
    const base = await revision(root, options.base ?? "HEAD", signal)
    ensure(mode !== "range" || options.head, "Range mode requires --head")
    const head = mode === "range" ? await revision(root, options.head!, signal) : mode === "staged" ?
      utf8(await git(root, ["write-tree"], signal)).trim() :
      null
    return { base, head, pr: null, sourceMode: mode }
  }
  ensure(options.base === undefined, "PR mode resolves its own base")
  const number = options.pr?.replace(/^https:\/\/github.com\/golemcloud\/golem\/pull\//, "")
  ensure(number && /^[0-9]+$/.test(number), "Expected a Golem PR number or URL")
  const timeout = AbortSignal.timeout(30000)
  const response = await fetch(`https://api.github.com/repos/golemcloud/golem/pulls/${number}`, {
    headers: { Accept: "application/vnd.github+json", "User-Agent": "golem-semantic-lint" },
    signal: signal ? AbortSignal.any([signal, timeout]) : timeout,
    redirect: "error"
  })
  ensure(
    response.ok,
    `Cannot resolve public Golem PR metadata (HTTP ${response.status}); check GitHub availability/rate limits or use exact range mode`
  )
  const sha = z.string().regex(/^[a-fA-F0-9]{40}$/)
  const metadata = z.object({ base: z.object({ sha }), head: z.object({ sha }), html_url: z.url() }).parse(
    await response.json()
  )
  const pr = { baseRefOid: metadata.base.sha, headRefOid: metadata.head.sha, url: metadata.html_url }
  for (const ref of [pr.baseRefOid, pr.headRefOid]) {
    try {
      await revision(root, ref, signal)
    } catch {
      signal?.throwIfAborted()
      await git(root, ["fetch", "--no-tags", "https://github.com/golemcloud/golem.git", ref], signal)
    }
  }
  const base = utf8(await git(root, ["merge-base", pr.baseRefOid, pr.headRefOid], signal)).trim()
  ensure(base, "PR history unavailable; fetch sufficient history")
  return { base, head: pr.headRefOid, pr, sourceMode: mode }
}

export async function prepare(input: Options = {}, cwd = process.cwd(), signal?: AbortSignal): Promise<Bundle> {
  const root = resolve(utf8(await git(cwd, ["rev-parse", "--show-toplevel"], signal)).trim())
  const { options, config, scanner, rules } = await load(root, input, signal)
  const selected = await snapshot(root, options, signal)
  const { base, head } = selected
  const diff = ["diff", "--no-ext-diff", "--no-textconv", "--no-renames", "--name-only", "-z", base]
  if (head) diff.push(head)
  const changed = new Set(paths(await git(root, [...diff, "--"], signal)))
  const all = new Set(paths(await git(root, ["ls-tree", "-rz", "--name-only", "--full-tree", head ?? "HEAD"], signal)))
  if (!head) {
    for (const path of paths(await git(root, ["ls-files", "--others", "--exclude-standard", "-z"], signal))) {
      changed.add(path)
      all.add(path)
    }
    for (const path of paths(await git(root, ["ls-files", "--cached", "-z"], signal))) all.add(path)
  }
  const baseAll = paths(await git(root, ["ls-tree", "-rz", "--name-only", "--full-tree", base], signal)).sort(compare)
  const inBase = new Set(baseAll)
  const candidateAll = [...all].sort(compare)
  const source = new Source(root, head, config.preparation.maxSourceBytes, signal)
  const prior = new Source(root, base, config.preparation.maxSourceBytes, signal)
  const checks: Check[] = [], ledger: LedgerEntry[] = []
  const pending: { rule: Rule; candidate: Evidence; change: Change; entry: LedgerEntry }[] = []
  for (const path of [...changed].sort(compare)) {
    const matched = rules.filter((rule) => applies(rule, path))
    const entry: LedgerEntry = {
      path,
      rules: matched.map((r) => r.id),
      checks: [],
      unavailable: [],
      coverage: matched.length ?
        "Scoped candidates only; unmatched code and deleted source are not reviewed" :
        "No applicable rule; not reviewed"
    }
    for (const rule of matched) {
      let candidates: Evidence[]
      try {
        candidates = await scanner.evidence(source, rule.language, rule.selector, path, "candidate")
      } catch (error) {
        signal?.throwIfAborted()
        entry.unavailable.push(`${rule.id}: ${String(error)}`)
        continue
      }
      const labels = await changes(rule, candidates, path, inBase.has(path), prior, scanner)
      candidates.forEach((candidate, i) => pending.push({ rule, candidate, change: labels[i]!, entry }))
    }
    ledger.push(entry)
  }
  // Order before applying the limits, so untouched code cannot use up the checks or model calls.
  const order: Change[] = ["changed", "unknown", "unchanged"]
  pending.sort((a, b) => order.indexOf(a.change) - order.indexOf(b.change))
  for (const { rule, candidate, change, entry } of pending) {
    if (checks.length === config.preparation.maxChecks) {
      const message = `${rule.id}: check limit ${config.preparation.maxChecks} reached`
      if (!entry.unavailable.includes(message)) entry.unavailable.push(message)
      continue
    }
    const context = await contextFor(
      rule,
      candidate,
      candidateAll,
      source,
      scanner,
      config.preparation.maxContextFiles,
      "candidate"
    )
    const previous = await contextFor(
      rule,
      candidate,
      baseAll,
      prior,
      scanner,
      config.preparation.maxContextFiles,
      "base"
    )
    const check = packet(
      rule,
      candidate,
      [...context.context, ...previous.context],
      [...context.missing, ...previous.missing],
      resolveRule(config, rule, options),
      config
    )
    checks.push({ ...check, change })
    entry.checks.push(check.id)
  }
  if (!head) {
    for (const [path, text] of source.cache) {
      ensure(
        (await readFile(join(root, path))).equals(Buffer.from(text)),
        `Source changed during preparation: ${path}; rerun`
      )
    }
  }
  return {
    ...selected,
    config,
    configSHA256: sha256(canonical({ config, rules, overrides: options })),
    rulesSHA256: sha256(canonical(rules)),
    astGrep: astGrepVersion,
    sources: Object.fromEntries(
      [...source.cache].map(([path, text]) => [path, sha256(text)]).sort(([a], [b]) => compare(a!, b!))
    ),
    baseSources: Object.fromEntries(
      [...prior.cache].map(([path, text]) => [path, sha256(text)]).sort(([a], [b]) => compare(a!, b!))
    ),
    checks,
    ledger
  }
}
