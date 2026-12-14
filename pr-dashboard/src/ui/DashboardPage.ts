import { Schema } from "effect"
import { AsyncResult } from "effect/reactivity"
import { Component } from "effect/ui"
import { Html } from "effect/ui/html"
import type { Dashboard, Row } from "../domain/Dashboard.ts"
import { ModeSwitch, OrderFilters, PersonPicker, ViewSwitch } from "./Controls.ts"
import { HowComputed, MoreDetails } from "./Footer.ts"
import { GetDashboard } from "./GetDashboard.ts"
import {
  emptyFilters,
  FILTERS,
  formatUtc,
  GROUP_SUB,
  groupOf,
  passFields,
  people,
  prLabel,
  ranks,
  WORK,
  workGroup
} from "./logic.ts"
import {
  type H,
  type Page,
  PageMessage,
  type PageModel,
  PageModel as PageModelSchema
} from "./PageMessage.ts"
import { PrRow } from "./PrRow.ts"

const SignedIn = (h: H, viewer: string) =>
  h.form.class("signed-in").attrs({ method: "post", action: "/auth/signout" }).children(
    `Signed in as ${viewer} `,
    h.a.attr("href", "/settings").children("Settings"),
    h.a.attr("href", "/settings/tokens").children("API tokens"),
    h.button.attr("type", "submit").children("Sign out")
  )

const Header = (page: Page) => {
  const { h, d } = page
  const nMerge =
    d.rows.filter((r) => r.action === "merge" || r.action === "merge-after-base").length
  const nReview =
    d.rows.filter((r) => ["review", "re-review", "required"].includes(r.action)).length
  const first = d.rows[0]
  const start = first?.note ? `Start with ${prLabel(d, first.n)}, then merge` : "Merge"
  const repos = d.repositories.map((r) => `${d.org}/${r}`).join(", ")
  return h.div.class("ui-header").children(
    h.div.class("ui-title").children(
      `${start} ${nMerge} approved PRs; ${nReview} more wait on a review`
    ),
    h.div.class("ui-sub").children(
      `${d.rows.length} open PRs in ${repos}. GitHub read ${formatUtc(d.sources.github)}, Linear ${
        formatUtc(d.sources.linear)
      }, schedule ${
        formatUtc(d.sources.planning)
      }. Ranked so a PR never comes before one it depends on; then by how close it is to merging and how much Golem 2 work it frees. Click a row for tickets, dependencies and schedule.`
    )
  )
}

const ColumnHeader = ({ h, mode }: Page) => {
  const waiting = mode === "d"
    ? "Open issues its tickets block directly."
    : "Open issues it blocks, directly or through other issues."
  return h.div.class("pr-head").attr("aria-hidden", "true").children(
    h.div("Rank"),
    h.div.children(
      "Pull request",
      h.span("title, tags, author, size, age and the PR's own Golem 2 track")
    ),
    h.div.children("Next step", h.span("what has to happen before it can merge")),
    h.div.children("Reviews", h.span("who reviewed, new commits since, required reviewers")),
    h.div.children(
      "Linear issues waiting on it",
      h.span(
        `${waiting} Chips count them per track: filled is the PR's own track, outlined are others. Startable: free to start once it merges`
      )
    )
  )
}

// The person whose work My work shows: the one picked, else the signed-in person, even with no
// work, else the busiest.
const personOf = (
  model: PageModel,
  viewer: string | null,
  everyone: ReadonlyArray<readonly [string, number]>
) => model.person ?? viewer ?? everyone[0]?.[0] ?? null

// The picker lists the signed-in person first, also when nothing waits on them.
const pickable = (viewer: string | null, everyone: ReadonlyArray<readonly [string, number]>) =>
  viewer === null || everyone.some(([p]) => p === viewer)
    ? everyone
    : [[viewer, 0] as const, ...everyone]

const workRows = (page: Page, person: string | null): Array<Row> => {
  if (person === null) return []
  const workOrder = new Map(WORK.map(([g], i) => [g, i]))
  const groupRank = (r: Row) => workOrder.get(workGroup(r, person) ?? "") ?? 0
  return page.d.rows
    .filter((r) => workGroup(r, person) !== undefined)
    .sort((a, b) =>
      groupRank(a) - groupRank(b) || (page.rank.get(a.n) ?? 0) - (page.rank.get(b.n) ?? 0)
    )
}

const orderRows = (page: Page, model: PageModel): Array<Row> => {
  const fieldPass = passFields(page.d, page.now, model.fields, page.mode)
  const statusTest = FILTERS(page.d).find(([v]) => v === model.status)?.[2] ?? (() => true)
  return [...page.d.rows]
    .sort((a, b) => (page.rank.get(a.n) ?? 0) - (page.rank.get(b.n) ?? 0))
    .filter((r) => statusTest(r) && fieldPass(r))
}

const emptyText = (work: boolean, person: string | null) => {
  if (!work) return "No PRs match these filters."
  return person === null ? "Nobody has work right now." : `Nothing waits on ${person} right now.`
}

// Rows with a group header where each group first appears.
const List = (page: Page, model: PageModel, person: string | null) => {
  const { h } = page
  const work = model.view === "work"
  const rows = work ? workRows(page, person) : orderRows(page, model)
  const seen = new Set<string>()
  const list = rows.flatMap((r) => {
    const g = work && person !== null ? workGroup(r, person) ?? "" : groupOf(r)
    const sub = work ? WORK.find(([w]) => w === g)?.[1] ?? "" : GROUP_SUB[g] ?? ""
    const head = seen.has(g) ? [] : [h.div.key(`g:${g}`).class("grp").children(h.b(g), h.span(sub))]
    seen.add(g)
    return [...head, PrRow(page, r, model.open.includes(r.n))]
  })
  return h.div.class("list").children(
    ...(list.length > 0 ? list : [h.div.class("empty").children(emptyText(work, person))])
  )
}

const Body = (h: H, model: PageModel, viewer: string | null, d: Dashboard) => {
  const now = d.sources.github ?? d.computedAt
  const page: Page = { h, d, model, mode: model.mode, now, rank: ranks(d, model.mode) }
  const everyone = pickable(viewer, people(d))
  const person = personOf(model, viewer, everyone)
  const work = model.view === "work"
  const fieldRows = d.rows.filter(passFields(d, now, model.fields, model.mode))
  return h.div.class("dash").children(
    viewer === null ? null : SignedIn(h, viewer),
    Header(page),
    h.div.class("ui-stack").children(
      ViewSwitch(page, work),
      work ? PersonPicker(page, everyone, person) : OrderFilters(page, model, fieldRows),
      ModeSwitch(page),
      h.div.children(ColumnHeader(page), List(page, model, person))
    ),
    MoreDetails(page),
    HowComputed(page)
  )
}

export const DashboardPageNoDeps = Html.component({
  name: "DashboardPage",
  // The signed-in GitHub login; null before sign-in is set up.
  props: Schema.Struct({ viewer: Schema.NullOr(Schema.String) }),
  model: PageModelSchema,
  message: PageMessage,
  queries: { dashboard: { query: GetDashboard, args: () => ({}) } }
}).make({
  init: () => ({
    view: "order" as const,
    mode: "t" as const,
    status: "all",
    person: null,
    open: [],
    fields: emptyFilters,
    picker: null,
    rulesOpen: false
  }),
  update: {
    SelectedView: ($, { view }) => $.evolve({ view: () => view }),
    SelectedMode: ($, { mode }) => $.evolve({ mode: () => mode }),
    SelectedStatus: ($, { status }) => $.evolve({ status: () => status }),
    SelectedPerson: ($, { person }) => $.evolve({ person: () => person }),
    ToggledRow: ($, { key }) =>
      $.evolve({
        open: (open) => (open.includes(key) ? open.filter((k) => k !== key) : [...open, key])
      }),
    ChangedField: ($, { field, value }) =>
      $.evolve({ fields: (f) => ({ ...f, [field]: value }), picker: () => null }),
    OpenedPicker: ($, { field }) => $.evolve({ picker: () => field }),
    ToggledRules: ($, { open }) => $.evolve({ rulesOpen: () => open }),
    ClearedFields: ($) => $.evolve({ fields: () => emptyFilters })
  },
  view: (h, model) =>
    AsyncResult.match(h.queries.dashboard, {
      onInitial: () => h.p("Loading…"),
      onFailure: () =>
        h.p.attr("role", "alert").children(
          "Couldn't load the dashboard. The first sync may still be running."
        ),
      onSuccess: ({ value }) => Body(h, model, h.props.viewer, value)
    })
})

export const DashboardPage = DashboardPageNoDeps.pipe(Component.provide(GetDashboard.layer))
