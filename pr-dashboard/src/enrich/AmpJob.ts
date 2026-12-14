import { Config, Context, Effect, Layer, Option, Redacted, Schema, Stream } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { mkdtemp, writeFile } from "node:fs/promises"
import { createRequire } from "node:module"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"

// One inference job: a single `amp -x` turn on a cheap model with every tool disabled, so the
// prompt must carry all of the job's inputs.

export class AmpJobError
  extends Schema.TaggedError<AmpJobError, { readonly brand: unique symbol }>()("AmpJobError", {
    reason: Schema.String
  })
{}

const InitLine = Schema.Struct({
  type: Schema.Literal("system"),
  subtype: Schema.Literal("init"),
  tools: Schema.Array(Schema.Unknown)
})

const ResultLine = Schema.Struct({
  type: Schema.Literal("result"),
  is_error: Schema.Boolean,
  result: Schema.String,
  session_id: Schema.String
})

const decodeLine = Schema.decodeUnknownOption(Schema.fromJsonString(Schema.Unknown))
const decodeInit = Schema.decodeUnknownOption(InitLine)
const decodeResult = Schema.decodeUnknownOption(ResultLine)

export interface AmpJobResult {
  readonly threadId: string
  readonly output: string
}

// The native binary of the CLI package. pnpm skips the package's postinstall, which would copy it
// over bin/amp.exe, so the binary is read from the platform package.
const ampBinary = () => {
  const cli = createRequire(import.meta.url).resolve("@ampcode/cli/package.json")
  const native = `@ampcode/cli-${process.platform}-${process.arch}/package.json`
  return join(dirname(createRequire(cli).resolve(native)), "amp")
}

const settingsFile = Effect.promise(async () => {
  const file = join(await mkdtemp(join(tmpdir(), "amp-job-")), "settings.json")
  await writeFile(file, JSON.stringify({ "amp.tools.disable": ["*"] }))
  return file
})

// The thread and the answer from `--stream-json` output, after checking that the agent had no tools.
const readOutput = (lines: ReadonlyArray<string>) => {
  const messages = lines.flatMap((line) => Option.toArray(decodeLine(line)))
  const init = messages.map((m) => decodeInit(m)).find(Option.isSome)
  const result = messages.map((m) => decodeResult(m)).find(Option.isSome)
  if (init === undefined || result === undefined) {
    return Effect.fail(
      new AmpJobError({ reason: `amp printed no init or result line (${lines.length} lines)` })
    )
  }
  if (init.value.tools.length > 0) {
    return Effect.fail(
      new AmpJobError({ reason: `the agent had ${init.value.tools.length} tools; expected none` })
    )
  }
  if (result.value.is_error) {
    return Effect.fail(new AmpJobError({ reason: `the agent failed: ${result.value.result}` }))
  }
  return Effect.succeed({ threadId: result.value.session_id, output: result.value.result })
}

const PASSED = ["PATH", "HOME", "TMPDIR", "LANG", "AMP_URL"]
const passedEnv = () =>
  Object.fromEntries(
    PASSED.flatMap((name) => {
      const value = process.env[name]
      return value === undefined ? [] : [[name, value]]
    })
  )

export class AmpJob extends Context.Service<AmpJob, {
  run(prompt: string): Effect.Effect<AmpJobResult, AmpJobError>
}>()("pr-dashboard/enrich/AmpJob") {
  static readonly layer = Layer.effect(
    AmpJob,
    Effect.gen(function*() {
      const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
      const apiKey = yield* Config.Redacted("AMP_JOB_API_KEY")
      const model = yield* Config.String("AMP_JOB_MODEL").pipe(
        Config.withDefault("anthropic/claude-haiku-5-5")
      )
      const bin = ampBinary()
      const settings = yield* settingsFile
      const args = [
        "-x",
        "--stream-json",
        "--visibility",
        "private",
        "--model",
        model,
        "--settings-file",
        settings,
        "--no-ide",
        "--no-notifications"
      ]

      const run = Effect.fn("AmpJob.run")(function*(prompt: string) {
        // The prompt goes to stdin, which closes after it, because one command-line argument holds
        // at most 128 KB on Linux. `amp -x` without a prompt argument reads stdin to its end.
        // The child gets only what `amp` needs, not the dashboard's own secrets. A run that
        // outlives the timeout is sent SIGTERM, then SIGKILL 10 seconds later.
        const command = ChildProcess.make(bin, args, {
          env: { ...passedEnv(), AMP_API_KEY: Redacted.value(apiKey) },
          extendEnv: false,
          forceKillAfter: "10 seconds",
          stdin: Stream.make(new TextEncoder().encode(prompt))
        })
        const lines = yield* spawner.lines(command).pipe(
          Effect.mapError((cause) =>
            new AmpJobError({ reason: `amp did not run: ${cause.message}` })
          ),
          Effect.timeoutOrElse({
            duration: "2 minutes",
            orElse: () =>
              Effect.fail(new AmpJobError({ reason: "amp did not finish in 2 minutes" }))
          })
        )
        return yield* readOutput(lines)
      })

      return AmpJob.of({ run })
    })
  )
}
