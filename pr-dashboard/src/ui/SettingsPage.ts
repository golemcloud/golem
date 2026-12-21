import { Effect, Schema } from "effect"
import { HttpClient, HttpClientRequest, HttpClientResponse } from "effect/http"
import { Command, Component, UiSchema } from "effect/ui"
import { Html } from "effect/ui/html"
import { SettingsChange, SettingsProblems, SettingsView } from "../domain/Settings.ts"
import { Action, Fold, TextField } from "./Kit.ts"
import { formatUtc } from "./logic.ts"
import {
  blankRule,
  fromForms,
  type RepoField,
  RepoForm,
  type RuleField,
  RuleForm,
  toRepoForm,
  toRuleForm
} from "./SettingsForm.ts"

// The settings page: the watched repositories and the required-reviewer rules, which every
// signed-in member may change. A save sends the version it was edited from, so a concurrent save
// by someone else is refused instead of overwritten.

const RepoFieldName = Schema.Literals(["name", "branches"])
const RuleFieldName = Schema.Literals([
  "id",
  "name",
  "reviewer",
  "repos",
  "paths",
  "authors",
  "titlePattern",
  "minLines",
  "minShare",
  "why"
])

export const SettingsMessage = UiSchema.TaggedEnum({
  EditedRepo: { uid: Schema.String, field: RepoFieldName, value: Schema.String },
  EditedRule: { uid: Schema.String, field: RuleFieldName, value: Schema.String },
  ClickedAddRepo: {},
  ClickedRemoveRepo: { uid: Schema.String },
  ClickedAddRule: {},
  ClickedRemoveRule: { uid: Schema.String },
  ToggledRule: { uid: Schema.String, open: Schema.Boolean },
  ClickedSave: {},
  SucceededSave: { view: SettingsView },
  FailedSave: { problems: Schema.Array(Schema.String) }
})
type Msg = typeof SettingsMessage.Type

const Model = Schema.Struct({
  version: Schema.NullOr(Schema.Int),
  repos: Schema.Array(RepoForm),
  rules: Schema.Array(RuleForm),
  history: Schema.Array(SettingsChange),
  next: Schema.Int,
  openRule: Schema.NullOr(Schema.String),
  problems: Schema.Array(Schema.String),
  notice: Schema.NullOr(Schema.String),
  saving: Schema.Boolean
})
type Model = typeof Model.Type

export class SaveSettings extends Command.Service<SaveSettings>()("pr-dashboard/SaveSettings", {
  args: { base: Schema.NullOr(Schema.Int), settings: SettingsView.fields.settings },
  success: SettingsMessage,
  mode: "queue"
}) {
  static readonly layer = this.toLayer(
    Effect.gen(function*() {
      const client = yield* HttpClient.HttpClient
      return ({ base, settings }) =>
        HttpClientRequest.post("/api/settings").pipe(
          HttpClientRequest.bodyJsonUnsafe({ base, settings }),
          client.execute,
          Effect.flatMap((response): Effect.Effect<Msg, unknown> =>
            response.status === 200
              ? Effect.map(
                HttpClientResponse.schemaBodyJson(SettingsView)(response),
                (view) => SettingsMessage.SucceededSave({ view })
              )
              : Effect.map(
                HttpClientResponse.schemaBodyJson(SettingsProblems)(response),
                ({ problems }) => SettingsMessage.FailedSave({ problems })
              )
          ),
          Effect.catchCause(() =>
            Effect.succeed<Msg>(
              SettingsMessage.FailedSave({ problems: ["The save didn't reach the server."] })
            )
          )
        )
    })
  )
}

const fromView = (view: SettingsView, next: number) => {
  const repos = view.settings.repositories.map((r, i) => toRepoForm(`r${next + i}`, r))
  const start = next + repos.length
  const rules = view.settings.reviewRules.map((r, i) => toRuleForm(`u${start + i}`, r))
  return {
    version: view.version,
    repos,
    rules,
    history: view.history,
    next: start + rules.length
  }
}

const editRepo = (m: Model, uid: string, field: RepoField, value: string) =>
  m.repos.map((r) => (r.uid === uid ? { ...r, [field]: value } : r))
const editRule = (m: Model, uid: string, field: RuleField, value: string) =>
  m.rules.map((r) => (r.uid === uid ? { ...r, [field]: value } : r))

type H = Html.H<Msg>

const RepoRow = (h: H, r: RepoForm) =>
  h.div.key(r.uid).class("settings-row").children(
    TextField(h, {
      key: `${r.uid}-name`,
      label: "Repository",
      value: r.name,
      placeholder: "golem",
      onUpdate: (value) => SettingsMessage.EditedRepo({ uid: r.uid, field: "name", value })
    }),
    TextField(h, {
      key: `${r.uid}-branches`,
      label: "Maintenance branches",
      value: r.branches,
      placeholder: "1.6.x, 1.5.x",
      hint: "PRs into these branches count as maintenance work.",
      onUpdate: (value) => SettingsMessage.EditedRepo({ uid: r.uid, field: "branches", value })
    }),
    Action(h, { onPress: SettingsMessage.ClickedRemoveRepo({ uid: r.uid }), tone: "danger" })
      .children("Remove")
  )

const RULE_FIELDS: ReadonlyArray<readonly [RuleField, string, string?]> = [
  ["name", "Name"],
  ["id", "ID", "Lowercase letters, digits and -; must stay the same across edits."],
  ["reviewer", "Required reviewer", "A GitHub login."],
  ["paths", "Paths", "Comma-separated prefixes such as cli/ or globs such as **/Cargo.toml."],
  ["minLines", "Minimum changed lines", "The rule applies at this many lines under its paths..."],
  ["minShare", "Or minimum share (%)", "...or at this share of the PR's lines and 50 lines."],
  ["repos", "Repositories", "Comma-separated; empty means every watched repository."],
  ["authors", "Only for authors", "Comma-separated logins; empty means everyone."],
  ["titlePattern", "Only for titles matching", "A regular expression; empty means any title."],
  ["why", "Why", "Shown with the rule."]
]

const RuleBody = (h: H, r: RuleForm) => [
  h.div.class("settings-grid").children(
    ...RULE_FIELDS.map(([field, label, hint]) =>
      TextField(h, {
        key: `${r.uid}-${field}`,
        label,
        hint,
        value: r[field],
        onUpdate: (value) => SettingsMessage.EditedRule({ uid: r.uid, field, value })
      })
    )
  ),
  Action(h, { onPress: SettingsMessage.ClickedRemoveRule({ uid: r.uid }), tone: "danger" })
    .children("Remove this rule")
]

const RuleItem = (h: H, model: Model, r: RuleForm) =>
  h.div.key(r.uid).class("settings-rule").children(
    Fold(h, {
      key: `fold-${r.uid}`,
      open: model.openRule === r.uid,
      title: [
        h.b(r.name || "New rule"),
        h.span.class("ui-muted").children(
          r.reviewer === "" ? "" : ` requires ${r.reviewer} for ${r.paths || "any path"}`
        )
      ],
      onToggle: (open) => SettingsMessage.ToggledRule({ uid: r.uid, open }),
      body: () => RuleBody(h, r)
    })
  )

const History = (h: H, model: Model) =>
  h.section.class("settings-section").children(
    h.h2("Recent changes"),
    model.history.length === 0
      ? h.p.class("ui-muted").children("No saved changes yet: the settings come from config.json.")
      : h.ul.children(
        ...model.history.map((c) =>
          h.li.key(String(c.version)).children(
            h.b(`${c.by}, ${formatUtc(c.at)}: `),
            c.summary.join("; ")
          )
        )
      )
  )

const SaveBar = (h: H, model: Model) =>
  h.div.class("settings-save").children(
    Action(h, { onPress: SettingsMessage.ClickedSave(), tone: "primary", disabled: model.saving })
      .children(model.saving ? "Saving…" : "Save"),
    model.notice === null ? null : h.span.attr("role", "status").children(model.notice),
    model.problems.length === 0 ? null : h.ul.class("settings-problems").attr("role", "alert")
      .children(...model.problems.map((p) => h.li.key(p).children(p)))
  )

const view = (h: H, model: Model) =>
  h.div.class("dash", "settings").children(
    h.p.children(h.a.attr("href", "/").children("← Back to the dashboard")),
    h.div.class("ui-header").children(
      h.div.class("ui-title").children("Dashboard settings"),
      h.div.class("ui-sub").children(
        "The repositories the dashboard watches and the rules that require a reviewer. Any team member can change them; a save takes effect within a minute, and every change is kept below."
      )
    ),
    h.section.class("settings-section").children(
      h.h2("Watched repositories"),
      ...model.repos.map((r) => RepoRow(h, r)),
      Action(h, { onPress: SettingsMessage.ClickedAddRepo() }).children("Add a repository")
    ),
    h.section.class("settings-section").children(
      h.h2("Required-reviewer rules"),
      ...model.rules.map((r) => RuleItem(h, model, r)),
      Action(h, { onPress: SettingsMessage.ClickedAddRule() }).children("Add a rule")
    ),
    SaveBar(h, model),
    History(h, model)
  )

const save = ($: { readonly model: Model }) => {
  const parsed = fromForms($.model.repos, $.model.rules)
  if ("problems" in parsed) return { kind: "problems", problems: parsed.problems } as const
  return { kind: "save", settings: parsed.settings } as const
}

export const SettingsPageNoDeps = Html.component({
  name: "SettingsPage",
  props: Schema.Struct({ initial: SettingsView }),
  model: Model,
  message: SettingsMessage
}).make({
  init: ({ props }) => ({
    ...fromView(props.initial, 0),
    openRule: null,
    problems: [],
    notice: null,
    saving: false
  }),
  update: {
    EditedRepo: ($, { uid, field, value }) =>
      $.evolve({ repos: () => editRepo($.model, uid, field, value), notice: () => null }),
    EditedRule: ($, { uid, field, value }) =>
      $.evolve({ rules: () => editRule($.model, uid, field, value), notice: () => null }),
    ClickedAddRepo: ($) =>
      $.evolve({
        repos: (rs) => [...rs, { uid: `r${$.model.next}`, name: "", branches: "" }],
        next: (n) => n + 1
      }),
    ClickedRemoveRepo: ($, { uid }) => $.evolve({ repos: (rs) => rs.filter((r) => r.uid !== uid) }),
    ClickedAddRule: ($) =>
      $.evolve({
        rules: (rs) => [...rs, blankRule(`u${$.model.next}`)],
        openRule: () => `u${$.model.next}`,
        next: (n) => n + 1
      }),
    ClickedRemoveRule: ($, { uid }) => $.evolve({ rules: (rs) => rs.filter((r) => r.uid !== uid) }),
    ToggledRule: ($, { uid, open }) => $.evolve({ openRule: () => (open ? uid : null) }),
    ClickedSave: ($) => {
      const out = save($)
      if (out.kind === "problems") return $.evolve({ problems: () => out.problems })
      return $.evolve({ saving: () => true, problems: () => [], notice: () => null }).run(
        SaveSettings.make({ base: $.model.version, settings: out.settings })
      )
    },
    SucceededSave: ($, { view: saved }) =>
      $.set({
        ...$.model,
        ...fromView(saved, $.model.next),
        saving: false,
        problems: [],
        notice: "Saved. The dashboard recomputes within a minute."
      }),
    FailedSave: ($, { problems }) => $.evolve({ saving: () => false, problems: () => problems })
  },
  view
})

export const SettingsPage = SettingsPageNoDeps.pipe(Component.provide(SaveSettings.layer))
