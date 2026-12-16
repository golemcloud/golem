import { Schema } from "effect"
import type { ReviewRule } from "../domain/Config.ts"
import type { Settings } from "../domain/Settings.ts"

// The settings as the page edits them: every field a string, as typed, and a stable `uid` per
// repository and rule so the kit fields keep their state while the list changes.

export const RepoForm = Schema.Struct({
  uid: Schema.String,
  name: Schema.String,
  branches: Schema.String
})
export type RepoForm = typeof RepoForm.Type

export const RuleForm = Schema.Struct({
  uid: Schema.String,
  id: Schema.String,
  name: Schema.String,
  reviewer: Schema.String,
  repos: Schema.String,
  paths: Schema.String,
  authors: Schema.String,
  titlePattern: Schema.String,
  minLines: Schema.String,
  minShare: Schema.String,
  why: Schema.String
})
export type RuleForm = typeof RuleForm.Type
export type RuleField = Exclude<keyof RuleForm, "uid">
export type RepoField = Exclude<keyof RepoForm, "uid">

const joined = (xs: ReadonlyArray<string> | undefined) => (xs ?? []).join(", ")
const split = (text: string) => text.split(",").map((x) => x.trim()).filter((x) => x !== "")

export const toRepoForm = (uid: string, r: Settings["repositories"][number]): RepoForm => ({
  uid,
  name: r.name,
  branches: joined(r.maintenanceBranches)
})

export const toRuleForm = (uid: string, r: ReviewRule): RuleForm => ({
  uid,
  id: r.id,
  name: r.name,
  reviewer: r.reviewer,
  repos: joined(r.repos),
  paths: joined(r.paths),
  authors: joined(r.authors),
  titlePattern: r.titlePattern ?? "",
  minLines: String(r.minLines),
  minShare: String(Math.round(r.minShare * 100)),
  why: r.why ?? ""
})

export const blankRule = (uid: string): RuleForm => ({
  uid,
  id: "",
  name: "",
  reviewer: "",
  repos: "",
  paths: "",
  authors: "",
  titlePattern: "",
  minLines: "150",
  minShare: "30",
  why: ""
})

// A list field is left out when empty, as in config.json: a rule without paths covers every file.
const optionalList = (text: string) => {
  const xs = split(text)
  return xs.length === 0 ? undefined : xs
}
const optionalText = (text: string) => (text.trim() === "" ? undefined : text.trim())

const whole = (text: string) => (/^\d+$/.test(text.trim()) ? Number(text.trim()) : null)

const toRule = (f: RuleForm): ReviewRule | string => {
  const minLines = whole(f.minLines)
  const share = whole(f.minShare)
  const label = f.name.trim() === "" ? "A rule" : `Rule "${f.name.trim()}"`
  if (minLines === null) return `${label}: the minimum lines must be a whole number.`
  if (share === null) return `${label}: the share must be a whole percentage.`
  const rule = {
    id: f.id.trim(),
    name: f.name.trim(),
    reviewer: f.reviewer.trim(),
    repos: optionalList(f.repos),
    paths: optionalList(f.paths),
    authors: optionalList(f.authors),
    titlePattern: optionalText(f.titlePattern),
    minLines,
    minShare: share / 100,
    why: optionalText(f.why)
  }
  return Object.fromEntries(
    Object.entries(rule).filter(([, v]) => v !== undefined)
  ) as unknown as ReviewRule
}

// The settings the forms describe, or the problems that stop them from being read.
export const fromForms = (
  repos: ReadonlyArray<RepoForm>,
  rules: ReadonlyArray<RuleForm>
): { readonly settings: Settings } | { readonly problems: ReadonlyArray<string> } => {
  const parsed = rules.map(toRule)
  const problems = parsed.filter((r): r is string => typeof r === "string")
  if (problems.length > 0) return { problems }
  return {
    settings: {
      repositories: repos.map((r) => ({
        name: r.name.trim(),
        maintenanceBranches: split(r.branches)
      })),
      reviewRules: parsed.filter((r): r is ReviewRule => typeof r !== "string")
    }
  }
}
