import { Schema } from "effect"
import { Repository, ReviewRule } from "./Config.ts"

// The part of the config that the team edits on the settings page: the watched repositories and
// the required-reviewer rules. The rest of the config, such as the org whose members may sign in,
// stays in config.json, which also gives the settings until someone first saves them.

export const Settings = Schema.Struct({
  repositories: Schema.Array(Repository),
  reviewRules: Schema.Array(ReviewRule)
})
export type Settings = typeof Settings.Type

// One saved version of the settings, with who saved it and what changed.
export const SettingsChange = Schema.Struct({
  version: Schema.Int,
  by: Schema.String,
  at: Schema.String,
  summary: Schema.Array(Schema.String)
})
export type SettingsChange = typeof SettingsChange.Type

// What the settings page reads. `version` is null while the settings still come from config.json.
export const SettingsView = Schema.Struct({
  version: Schema.NullOr(Schema.Int),
  settings: Settings,
  history: Schema.Array(SettingsChange)
})
export type SettingsView = typeof SettingsView.Type

// What the page sends: the new settings and the version they were edited from.
export const SettingsSave = Schema.Struct({
  base: Schema.NullOr(Schema.Int),
  settings: Settings
})
export type SettingsSave = typeof SettingsSave.Type

// Why a save was refused, one sentence per problem.
export const SettingsProblems = Schema.Struct({ problems: Schema.Array(Schema.String) })

const REPO_NAME = /^[A-Za-z0-9._-]{1,100}$/
const LOGIN = /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$/
const RULE_ID = /^[a-z0-9][a-z0-9-]{0,39}$/

const duplicates = (values: ReadonlyArray<string>) => [
  ...new Set(values.filter((v, i) => values.indexOf(v) !== i))
]

const compiles = (pattern: string) => {
  try {
    new RegExp(pattern, "i")
    return true
  } catch {
    return false
  }
}

const repositoryProblems = (s: Settings): Array<string> => [
  ...(s.repositories.length === 0 ? ["Watch at least one repository."] : []),
  ...s.repositories.flatMap((r) => [
    ...(REPO_NAME.test(r.name) ? [] : [`"${r.name}" is not a repository name.`]),
    ...r.maintenanceBranches.filter((b) => b.trim() === "" || /\s/.test(b)).map(() =>
      `${r.name} has an empty branch name or one with spaces.`
    )
  ]),
  ...duplicates(s.repositories.map((r) => r.name)).map((n) => `${n} is listed twice.`)
]

// Each check gives the problem when the rule fails it, else null.
const RULE_CHECKS: ReadonlyArray<(r: ReviewRule) => string | null> = [
  (r) => (RULE_ID.test(r.id) ? null : "the ID takes lowercase letters, digits and -."),
  (r) => (r.name.trim() === "" ? "it needs a name." : null),
  (r) => (LOGIN.test(r.reviewer) ? null : `"${r.reviewer}" is not a GitHub login.`),
  (r) => (r.minLines >= 0 ? null : "the minimum lines can't be negative."),
  (r) => (r.minShare >= 0 && r.minShare <= 1 ? null : "the share is from 0% to 100%."),
  (r) => ((r.paths ?? []).some((p) => p.trim() === "") ? "a path is empty." : null),
  (r) =>
    r.titlePattern === undefined || compiles(r.titlePattern)
      ? null
      : "the title pattern is not a valid regular expression."
]

const ruleProblems = (s: Settings, r: ReviewRule): Array<string> => {
  const label = r.name.trim() === "" ? `Rule ${r.id}` : `Rule "${r.name}"`
  const watched = new Set(s.repositories.map((x) => x.name))
  return [
    ...RULE_CHECKS.flatMap((check) => {
      const problem = check(r)
      return problem === null ? [] : [`${label}: ${problem}`]
    }),
    ...(r.repos ?? []).filter((x) => !watched.has(x)).map((x) =>
      `${label}: ${x} is not a watched repository.`
    ),
    ...(r.authors ?? []).filter((a) => !LOGIN.test(a)).map((a) =>
      `${label}: "${a}" is not a GitHub login.`
    )
  ]
}

// Every problem with the settings, or none when they can be saved.
export const settingsProblems = (s: Settings): Array<string> => [
  ...repositoryProblems(s),
  ...s.reviewRules.flatMap((r) => ruleProblems(s, r)),
  ...duplicates(s.reviewRules.map((r) => r.id)).map((id) => `Two rules have the ID ${id}.`)
]

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b)

const listChanges = <A>(
  noun: string,
  key: (a: A) => string,
  before: ReadonlyArray<A>,
  after: ReadonlyArray<A>
): Array<string> => {
  const old = new Map(before.map((a) => [key(a), a]))
  const now = new Map(after.map((a) => [key(a), a]))
  return [
    ...[...now.keys()].filter((k) => !old.has(k)).map((k) => `Added ${noun} ${k}`),
    ...[...old.keys()].filter((k) => !now.has(k)).map((k) => `Removed ${noun} ${k}`),
    ...[...now.entries()].filter(([k, a]) => old.has(k) && !same(old.get(k), a)).map(([k]) =>
      `Changed ${noun} ${k}`
    )
  ]
}

// One line per added, removed or changed repository and rule.
export const describeChange = (before: Settings, after: Settings): Array<string> => [
  ...listChanges("repository", (r) => r.name, before.repositories, after.repositories),
  ...listChanges("rule", (r) => r.id, before.reviewRules, after.reviewRules)
]
