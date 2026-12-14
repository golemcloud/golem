import type { Row } from "../domain/Dashboard.ts"
import { FIELDS, FILTERS } from "./logic.ts"
import { type Page, PageMessage, type PageModel } from "./PageMessage.ts"
import { pressed } from "./Parts.ts"

// The buttons and selects above the list: view, whose work, filters and dependency mode.

const Group = ({ h }: Page, label: string, ...classes: Array<string>) =>
  h.div.class("filters", ...classes).attrs({ role: "group", "aria-label": label })

const Label = ({ h }: Page, text: string) =>
  h.span.class("ui-label").style({ alignSelf: "center" }).children(text)

export const ViewSwitch = (page: Page, work: boolean) =>
  Group(page, "View", "views").children(
    page.h.button.attr("aria-pressed", pressed(!work))
      .on("click", PageMessage.SelectedView({ view: "order" }))
      .children("Merge order"),
    page.h.button.attr("aria-pressed", pressed(work))
      .on("click", PageMessage.SelectedView({ view: "work" }))
      .children("My work")
  )

export const PersonPicker = (
  page: Page,
  everyone: ReadonlyArray<readonly [string, number]>,
  person: string | null
) =>
  Group(page, "Whose work").children(
    Label(page, "Show the work of:"),
    ...everyone.map(([p, n]) =>
      page.h.button
        .attrs({
          "aria-pressed": pressed(person === p),
          title: `PRs ${p} has to merge, review or fix`
        })
        .on("click", PageMessage.SelectedPerson({ person: p }))
        .children(p, page.h.span.class("num").children(String(n)))
    )
  )

const StatusFilters = (page: Page, model: PageModel, fieldRows: ReadonlyArray<Row>) =>
  Group(page, "Filter by status").children(
    ...FILTERS(page.d).map(([v, l, f]) =>
      page.h.button.attr("aria-pressed", pressed(model.status === v))
        .on("click", PageMessage.SelectedStatus({ status: v }))
        .children(l, page.h.span.class("num").children(String(fieldRows.filter(f).length)))
    )
  )

const FieldBar = (page: Page, model: PageModel) => {
  const { h } = page
  const anyField = Object.values(model.fields).some((v) => v !== "")
  return h.div.class("fbar").children(
    ...FIELDS(page.d, page.now).map(([k, l, opts]) =>
      h.label.children(
        l,
        h.select.class(model.fields[k] !== "" && "on").value(model.fields[k])
          .on("change", ({ value }) => PageMessage.ChangedField({ field: k, value }))
          .children(
            h.option.attr("value", "").children("any"),
            ...opts.map(([v, text]) => h.option.attr("value", v).children(text))
          )
      )
    ),
    h.label.children(
      "Search",
      h.input.class(model.fields.q !== "" && "on")
        .attrs({ type: "search", placeholder: "title, # or GOL-…" })
        .value(model.fields.q)
        .on("input", ({ value }) => PageMessage.ChangedField({ field: "q", value }))
    ),
    anyField
      ? h.button.class("clear").on("click", PageMessage.ClearedFields()).children("Clear filters")
      : null
  )
}

export const OrderFilters = (page: Page, model: PageModel, fieldRows: ReadonlyArray<Row>) =>
  page.h.div.class("ui-stack").children(
    StatusFilters(page, model, fieldRows),
    FieldBar(page, model)
  )

export const ModeSwitch = (page: Page) =>
  Group(page, "Which dependencies count").children(
    Label(page, "Count dependencies:"),
    page.h.button
      .attrs({
        "aria-pressed": pressed(page.mode === "t"),
        title:
          "Issues and PRs that wait on this PR directly or through a chain of other blocked issues and stacked PRs"
      })
      .on("click", PageMessage.SelectedMode({ mode: "t" }))
      .children("All downstream"),
    page.h.button
      .attrs({
        "aria-pressed": pressed(page.mode === "d"),
        title:
          "Only issues this PR's tickets block directly, and PRs stacked on or blocked by this one"
      })
      .on("click", PageMessage.SelectedMode({ mode: "d" }))
      .children("Direct only")
  )
