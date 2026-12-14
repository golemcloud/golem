import { NodeServices } from "@effect/platform-node"
import { Config, Context, Effect, Layer, Redacted, Schema } from "effect"
import { ChildProcess, ChildProcessSpawner } from "effect/process"
import { mkdtemp, writeFile } from "node:fs/promises"
import { createRequire } from "node:module"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"

export class AmpJobError extends Schema.TaggedError<AmpJobError, { readonly brand: unique symbol }>()("AmpJobError", {
  reason: Schema.String
}) {}

const InitLine = Schema.Struct({
  type: Schema.Literal("system"),
  subtype: Schema.Literal("init"),
  session_id: Schema.String,
  tools: Schema.Array(Schema.Unknown),
  agent_mode: Schema.String
})

const ResultLine = Schema.Struct({
  type: Schema.Literal("result"),
  is_error: Schema.Boolean,
  result: Schema.String,
  duration_ms: Schema.Finite,
  session_id: Schema.String
})

const JsonLine = Schema.fromJsonString(Schema.Unknown)
const decodeLine = Schema.decodeUnknownOption(JsonLine)
const decodeInit = Schema.decodeUnknownOption(InitLine)
const decodeResult = Schema.decodeUnknownOption(ResultLine)

export const AmpJobResult = Schema.Struct({
  threadId: Schema.String,
  model: Schema.String,
  toolCount: Schema.Int,
  durationMs: Schema.Finite,
  output: Schema.String
})
export type AmpJobResult = typeof AmpJobResult.Type

// One inference job: a single `amp -x` turn on a cheap model, with every tool disabled, so the
// prompt must carry all of the job's inputs.
export class AmpJob extends Context.Service<AmpJob, {
  run(prompt: string): Effect.Effect<AmpJobResult, AmpJobError>
}>()("pr-dashboard/spike/AmpJob") {
  static readonly layer = Layer.effect(
    AmpJob,
    Effect.gen(function*() {
      const spawner = yield* ChildProcessSpawner.ChildProcessSpawner
      const apiKey = yield* Config.Redacted("AMP_JOB_API_KEY")
      const model = yield* Config.String("AMP_JOB_MODEL").pipe(Config.withDefault("anthropic/claude-haiku-5-5"))
      const ampBin = join(dirname(createRequire(import.meta.url).resolve("@ampcode/cli/package.json")), "bin", "amp")
      const settingsFile = yield* Effect.promise(async () => {
        const dir = await mkdtemp(join(tmpdir(), "amp-job-"))
        const file = join(dir, "settings.json")
        await writeFile(file, JSON.stringify({ "amp.tools.disable": ["*"] }))
        return file
      })

      const run = Effect.fn("AmpJob.run")(function*(prompt: string) {
        const lines = yield* spawner.lines(
          ChildProcess.make(ampBin, [
            "-x",
            prompt,
            "--stream-json",
            "--visibility",
            "private",
            "--model",
            model,
            "--settings-file",
            settingsFile,
            "--no-ide",
            "--no-notifications"
          // `amp -x` also reads a prompt from a piped stdin and waits for it to close, so stdin
          // must not be a pipe.
          ], { env: { AMP_API_KEY: Redacted.value(apiKey) }, extendEnv: true, stdin: "ignore" })
        ).pipe(
          Effect.mapError((cause) => new AmpJobError({ reason: `amp did not run: ${cause.message}` })),
          Effect.timeoutOrElse({
            duration: "2 minutes",
            orElse: () => Effect.fail(new AmpJobError({ reason: "amp did not finish within 2 minutes" }))
          })
        )

        const messages = lines.flatMap((line) => decodeLine(line).pipe((option) => (option._tag === "Some" ? [option.value] : [])))
        const init = messages.map((message) => decodeInit(message)).find((option) => option._tag === "Some")
        const result = messages.map((message) => decodeResult(message)).find((option) => option._tag === "Some")
        if (init === undefined || result === undefined) {
          return yield* new AmpJobError({ reason: `amp printed no init or result line (${lines.length} lines)` })
        }
        if (init.value.tools.length > 0) {
          return yield* new AmpJobError({ reason: `the agent had ${init.value.tools.length} tools; expected none` })
        }
        if (result.value.is_error) {
          return yield* new AmpJobError({ reason: `the agent failed: ${result.value.result}` })
        }
        return {
          threadId: result.value.session_id,
          model: init.value.agent_mode,
          toolCount: init.value.tools.length,
          durationMs: result.value.duration_ms,
          output: result.value.result
        }
      })

      return AmpJob.of({ run })
    })
  ).pipe(Layer.provide(NodeServices.layer))
}
