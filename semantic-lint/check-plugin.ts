import { mkdir, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { processOutput } from "./process.ts"
import { checkSetup, packageRoot, verifySetup } from "./setup.ts"

try {
  await checkSetup()
  const docs = (await processOutput("amp", ["plugins", "show-docs"])).toString("utf8")
  const start = docs.search(/declare module ['"]@ampcode\/plugin['"]\s*\{/)
  if (start < 0) {
    throw new Error(
      "Installed Amp did not export its plugin declarations; update the API extraction before checking the adapter"
    )
  }
  const directory = join(packageRoot, "..", "tmp", "semantic-lint", "typecheck")
  await mkdir(directory, { recursive: true })
  const declarations = join(directory, "amp-plugin.d.ts")
  await writeFile(declarations, docs.slice(start))
  const config = join(directory, "tsconfig.json")
  await writeFile(
    config,
    JSON.stringify(
      {
        extends: join(packageRoot, "tsconfig.json"),
        compilerOptions: {
          module: "ESNext",
          moduleResolution: "Bundler",
          typeRoots: [join(packageRoot, "node_modules", "@types")]
        },
        include: [
          join(packageRoot, "*.ts"),
          join(packageRoot, "..", ".amp", "plugins", "semantic-lint.ts"),
          declarations
        ],
        exclude: []
      },
      null,
      2
    )
  )
  const output = await processOutput(process.execPath, [
    join(packageRoot, "node_modules", "typescript", "bin", "tsc"),
    "--project",
    config
  ])
  process.stdout.write(output)
  if (process.argv.includes("--load")) {
    await verifySetup()
    process.stdout.write(await processOutput("amp", ["plugins", "list"], { cwd: join(packageRoot, "..") }))
    console.log(
      "This checked a fresh CLI process, not your running session. Use Reload Configuration (thread: reload configuration) in Amp."
    )
  }
} catch (error) {
  console.error(String(error))
  process.exitCode = 1
}
