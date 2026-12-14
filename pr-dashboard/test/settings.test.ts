import { ConfigProvider, Effect, Layer } from "effect"
import { mkdtempSync, readFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { describe, expect, it } from "vitest"
import type { AppConfig } from "../src/domain/Config.ts"
import { describeChange, type Settings, settingsProblems } from "../src/domain/Settings.ts"
import { Store } from "../src/store/Store.ts"
import { AppConfigRef, LiveConfig } from "../src/sync/LiveConfig.ts"
import { fromForms, toRepoForm, toRuleForm } from "../src/ui/SettingsForm.ts"

const file: AppConfig = JSON.parse(
  readFileSync(join(import.meta.dirname, "../config.json"), "utf8")
)
const settings: Settings = { repositories: file.repositories, reviewRules: file.reviewRules }

describe("settings forms", () => {
  it("give back the same settings they were made from", () => {
    const repos = settings.repositories.map((r, i) => toRepoForm(`r${i}`, r))
    const rules = settings.reviewRules.map((r, i) => toRuleForm(`u${i}`, r))
    expect(fromForms(repos, rules)).toEqual({ settings })
  })

  it("read a share in percent, split lists and leave empty optional fields out", () => {
    const rule = {
      ...toRuleForm("u", settings.reviewRules[0]!),
      minShare: "45",
      paths: " cli/ , **/Cargo.toml ,",
      repos: "",
      why: "  "
    }
    const out = fromForms([], [rule])
    expect("settings" in out && out.settings.reviewRules[0]).toMatchObject({
      minShare: 0.45,
      paths: ["cli/", "**/Cargo.toml"]
    })
    const read = "settings" in out ? out.settings.reviewRules[0] : undefined
    expect(read !== undefined && ("repos" in read || "why" in read)).toBe(false)
    expect(fromForms([], [{ ...rule, minLines: "1.5" }])).toEqual({
      problems: [`Rule "${rule.name}": the minimum lines must be a whole number.`]
    })
  })
})

describe("settingsProblems", () => {
  it("accepts config.json and names each problem of a broken save", () => {
    expect(settingsProblems(settings)).toEqual([])
    const [cli] = settings.reviewRules
    const broken: Settings = {
      repositories: [...settings.repositories, { name: "golem", maintenanceBranches: [] }],
      reviewRules: [
        { ...cli!, repos: ["elsewhere"], titlePattern: "(" },
        { ...cli!, name: "Copy" }
      ]
    }
    expect(settingsProblems(broken)).toEqual([
      "golem is listed twice.",
      `Rule "${cli!.name}": the title pattern is not a valid regular expression.`,
      `Rule "${cli!.name}": elsewhere is not a watched repository.`,
      `Two rules have the ID ${cli!.id}.`
    ])
  })

  it("describes a save as one line per added, removed or changed item", () => {
    const after: Settings = {
      repositories: [settings.repositories[0]!, { name: "new-repo", maintenanceBranches: [] }],
      reviewRules: [{ ...settings.reviewRules[0]!, minLines: 999 }]
    }
    expect(describeChange(settings, after)).toEqual([
      "Added repository new-repo",
      `Removed repository ${settings.repositories[1]!.name}`,
      `Removed rule ${settings.reviewRules[1]!.id}`,
      `Changed rule ${settings.reviewRules[0]!.id}`
    ])
  })
})

describe("LiveConfig", () => {
  const run = <A, E>(effect: Effect.Effect<A, E, LiveConfig>) => {
    const dir = mkdtempSync(join(tmpdir(), "settings-"))
    const layer = LiveConfig.layer.pipe(
      Layer.provide(Layer.succeed(AppConfigRef, file)),
      Layer.provide(Store.layerSqlite),
      Layer.provide(
        ConfigProvider.layer(ConfigProvider.fromUnknown({ AMP_DEPLOYMENT_DATA_DIRECTORY: dir }))
      )
    )
    return Effect.runPromise(Effect.provide(effect, layer))
  }

  it("serves config.json until a save, then the saved version, and refuses a stale base", () =>
    run(Effect.gen(function*() {
      const live = yield* LiveConfig
      expect((yield* live.view).version).toBeNull()
      const changed = {
        ...settings,
        reviewRules: [{ ...settings.reviewRules[0]!, reviewer: "alice" }]
      }
      const first = yield* live.save({ base: null, settings: changed }, "bob")
      expect(first).toMatchObject({ _tag: "Saved", view: { version: 1 } })
      expect((yield* live.config).reviewRules.map((r) => r.reviewer)).toEqual(["alice"])
      expect((yield* live.config).org).toBe(file.org)
      // A second person still editing from config.json must not overwrite bob's save.
      expect(yield* live.save({ base: null, settings }, "carol")).toEqual({ _tag: "Stale" })
      expect((yield* live.view).history).toMatchObject([
        {
          version: 1,
          by: "bob",
          summary: [
            `Removed rule ${settings.reviewRules[1]!.id}`,
            `Changed rule ${settings.reviewRules[0]!.id}`
          ]
        }
      ])
    })))
})
