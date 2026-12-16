import { Context, Effect, Layer } from "effect"
import type { AppConfig } from "../domain/Config.ts"
import {
  describeChange,
  type Settings,
  settingsProblems,
  type SettingsSave,
  type SettingsView
} from "../domain/Settings.ts"
import { Store, type StoreError } from "../store/Store.ts"

// The config from config.json, as the server read it at start.
export class AppConfigRef
  extends Context.Service<AppConfigRef, AppConfig>()("pr-dashboard/sync/AppConfigRef")
{}

// The config as it is now: config.json, with the repositories and review rules the team last
// saved on the settings page in place of the file's.

export type SaveResult =
  | { readonly _tag: "Saved"; readonly view: SettingsView }
  | { readonly _tag: "Invalid"; readonly problems: ReadonlyArray<string> }
  | { readonly _tag: "Stale" }

const HISTORY = 20

export class LiveConfig extends Context.Service<LiveConfig, {
  readonly config: Effect.Effect<AppConfig, StoreError>
  readonly view: Effect.Effect<SettingsView, StoreError>
  save(save: SettingsSave, by: string): Effect.Effect<SaveResult, StoreError>
}>()("pr-dashboard/sync/LiveConfig") {
  static readonly layer = Layer.effect(
    LiveConfig,
    Effect.gen(function*() {
      const file = yield* AppConfigRef
      const store = yield* Store
      const fromFile: Settings = {
        repositories: file.repositories,
        reviewRules: file.reviewRules
      }
      const current = Effect.map(store.settings, (saved) => ({
        version: saved?.version ?? null,
        settings: saved?.settings ?? fromFile
      }))
      const view = Effect.gen(function*() {
        const { version, settings } = yield* current
        return { version, settings, history: yield* store.settingsHistory(HISTORY) }
      })
      const save = (input: SettingsSave, by: string) =>
        Effect.gen(function*() {
          const problems = settingsProblems(input.settings)
          if (problems.length > 0) return { _tag: "Invalid", problems } as const
          const before = yield* current
          if (before.version !== input.base) return { _tag: "Stale" } as const
          const summary = describeChange(before.settings, input.settings)
          if (summary.length === 0) return { _tag: "Saved", view: yield* view } as const
          const at = new Date().toISOString()
          const version = yield* store.putSettings(input.base, input.settings, by, at, summary)
          if (version === null) return { _tag: "Stale" } as const
          yield* Effect.logInfo("settings saved", { version, by, summary })
          return { _tag: "Saved", view: yield* view } as const
        })
      return LiveConfig.of({
        config: Effect.map(current, ({ settings }) => ({ ...file, ...settings })),
        view,
        save
      })
    })
  )
}
