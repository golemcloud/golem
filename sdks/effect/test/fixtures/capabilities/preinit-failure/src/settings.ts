import { Effect } from "effect"
import { getConfigValue } from "golem:agent/host@2.0.0"
import { boolean } from "./graph.js"

interface Settings {
  readonly verbose: unknown
}

const readSettings = Effect.sync(
  (): Settings => ({
    verbose: getConfigValue(["verbose"], boolean),
  }),
)

export const settings = Effect.runSync(readSettings)
