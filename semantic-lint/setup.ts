import { readFile } from "node:fs/promises"
import { join } from "node:path"
import { fileURLToPath } from "node:url"
import { processOutput } from "./process.ts"

export const packageRoot = fileURLToPath(new URL(".", import.meta.url))
export const setupInstruction =
  "Run npm --prefix semantic-lint ci from the repository root (or cargo make semantic-lint-setup), then reload Amp configuration."
export const astGrepVersion = "ast-grep 0.51.4"

export async function checkSetup(root = packageRoot): Promise<void> {
  const manifest = JSON.parse(await readFile(join(root, "package.json"), "utf8")) as {
    dependencies: Record<string, string>
  }
  for (const [name, expected] of Object.entries(manifest.dependencies)) {
    let version: string
    try {
      version = (JSON.parse(await readFile(join(root, "node_modules", name, "package.json"), "utf8")) as {
        version: string
      }).version
    } catch (error) {
      if (!(error instanceof Error && "code" in error && error.code === "ENOENT")) throw error
      throw new Error(`Missing local dependency ${name}. ${setupInstruction}`, { cause: error })
    }
    if (version !== expected) {
      throw new Error(`Expected local ${name}@${expected}, found ${version}. ${setupInstruction}`)
    }
  }
}

export function scannerPath(root = packageRoot): string {
  return join(root, "node_modules", "@ast-grep", "cli", process.platform === "win32" ? "ast-grep.exe" : "ast-grep")
}

export async function verifySetup(signal?: AbortSignal): Promise<string> {
  await checkSetup()
  let version: string
  try {
    version = (await processOutput(scannerPath(), ["--version"], signal ? { signal } : {})).toString("utf8").trim()
  } catch (error) {
    signal?.throwIfAborted()
    throw new Error(
      `Cannot execute the local ast-grep binary on ${process.platform}/${process.arch}. Ensure npm optional dependencies and install scripts are enabled and the platform is supported. ${setupInstruction}`,
      { cause: error }
    )
  }
  if (version !== astGrepVersion) throw new Error(`Requires ${astGrepVersion}; found ${version}. ${setupInstruction}`)
  return version
}

if (import.meta.main) {
  try {
    console.log(await verifySetup())
  } catch (error) {
    console.error(String(error))
    process.exitCode = 1
  }
}
