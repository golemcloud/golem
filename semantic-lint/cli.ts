import { checkSetup } from "./setup.ts"

export const help =
  "semantic-lint validate|fixtures|prepare|explain [--config PATH] [--mode worktree|staged|range|pr] [--base REV] [--head REV] [--pr NUMBER_OR_URL] [--preset NAME] [--execution JSON] [--max-calls N] [--file PATH] [--rules DIR] [--fixtures DIR]\nDefault: HEAD versus tracked, staged, unstaged and untracked worktree files. Staged uses an immutable index tree; range requires --head; pr resolves exact head and merge base. No checkout, inference or automatic dependency installation. All matching declarations in changed files are candidates, not whole-PR coverage. explain requires --file; fixtures checks selection and completeness, not semantic labels."

export async function run(args: string[], cwd = process.cwd(), signal?: AbortSignal): Promise<unknown> {
  const [command, ...pairs] = args
  if (!command || command === "--help" || command === "help") return help
  if (!["validate", "fixtures", "prepare", "explain"].includes(command)) throw new Error("Unknown command; use --help")
  await checkSetup()
  const { optionsSchema } = await import("./config.ts")
  const raw: Record<string, unknown> = {}
  if (pairs.length % 2) throw new Error("Options need values; use --help")
  const names: Record<string, string> = {
    "--max-calls": "maxCalls",
    "--execution": "execution",
    "--base": "base",
    "--head": "head",
    "--config": "config",
    "--rules": "rules",
    "--fixtures": "fixtures",
    "--preset": "preset",
    "--mode": "mode",
    "--pr": "pr",
    "--file": "file"
  }
  for (let i = 0; i < pairs.length; i += 2) {
    const flag = pairs[i]!, value = pairs[i + 1]!
    if (!Object.hasOwn(names, flag)) throw new Error(`Unknown option ${flag}`)
    const key = names[flag]!
    if (Object.hasOwn(raw, key)) throw new Error(`Duplicate option ${flag}`)
    raw[key] = key === "execution" ? JSON.parse(value) as unknown : key === "maxCalls" ? Number(value) : value
  }
  const options = optionsSchema.parse(raw)
  const { prepare, inspect } = await import("./prepare.ts")
  return command === "prepare" ?
    await prepare(options, cwd, signal) :
    await inspect(command as "validate" | "fixtures" | "explain", options, cwd, signal)
}

if (import.meta.main) {
  try {
    const result = await run(process.argv.slice(2))
    console.log(typeof result === "string" ? result : JSON.stringify(result, null, 2))
  } catch (error) {
    console.error(`semantic-lint: ${String(error)}`)
    process.exitCode = 1
  }
}
