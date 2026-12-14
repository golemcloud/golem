import type { Row } from "../domain/Dashboard.ts"
import { ChoiceGroup, Picker } from "./Kit.ts"
import { FIELDS, FILTERS } from "./logic.ts"
import { type Page, PageMessage, type PageModel } from "./PageMessage.ts"

// The controls above the list: view, whose work, filters and dependency mode. Each is an Effect UI
// Kit component from `Kit.ts`, which handles the keyboard, focus and ARIA.

const Label = ({ h }: Page, text: string) =>
  h.span.class("ui-label").style({ alignSelf: "center" }).children(text)

export const ViewSwitch = (page: Page, work: boolean) =>
  ChoiceGroup(page.h, {
    key: "view",
    label: "View",
    className: "views",
    value: work ? "work" : "order",
    choices: [{ value: "order", label: "Merge order" }, { value: "work", label: "My work" }],
    onPick: (view) => PageMessage.SelectedView({ view: view === "work" ? "work" : "order" })
  })

export const PersonPicker = (
  page: Page,
  everyone: ReadonlyArray<readonly [string, number]>,
  person: string | null
) =>
  page.h.div.class("filters").children(
    Label(page, "Show the work of:"),
    ChoiceGroup(page.h, {
      key: "person",
      label: "Whose work",
      value: person ?? "",
      choices: everyone.map(([p, n]) => ({
        value: p,
        label: p,
        count: n,
        title: `PRs ${p} has to merge, review or fix`
      })),
      onPick: (p) => PageMessage.SelectedPerson({ person: p })
    })
  )

const StatusFilters = (page: Page, model: PageModel, fieldRows: ReadonlyArray<Row>) =>
  ChoiceGroup(page.h, {
    key: "status",
    label: "Filter by status",
    value: model.status,
    choices: FILTERS(page.d).map(([value, label, f]) => ({
      value,
      label,
      count: fieldRows.filter(f).length
    })),
    onPick: (status) => PageMessage.SelectedStatus({ status })
  })

const FieldBar = (page: Page, model: PageModel) => {
  const { h } = page
  const anyField = Object.values(model.fields).some((v) => v !== "")
  return h.div.class("fbar").children(
    ...FIELDS(page.d, page.now).map(([k, label, opts]) =>
      Picker(h, {
        key: `field-${k}`,
        label,
        value: model.fields[k],
        choices: [
          { value: "", label: "any" },
          ...opts.map(([value, text]) => ({ value, label: text }))
        ],
        open: model.picker === k,
        onOpen: (open) => PageMessage.OpenedPicker({ field: open ? k : null }),
        onPick: (value) => PageMessage.ChangedField({ field: k, value })
      })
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
  page.h.div.class("filters").children(
    Label(page, "Count dependencies:"),
    ChoiceGroup(page.h, {
      key: "mode",
      label: "Which dependencies count",
      value: page.mode,
      choices: [
        {
          value: "t",
          label: "All downstream",
          title:
            "Issues and PRs that wait on this PR directly or through a chain of other blocked issues and stacked PRs"
        },
        {
          value: "d",
          label: "Direct only",
          title:
            "Only issues this PR's tickets block directly, and PRs stacked on or blocked by this one"
        }
      ],
      onPick: (mode) => PageMessage.SelectedMode({ mode: mode === "d" ? "d" : "t" })
    })
  )
