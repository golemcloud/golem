import { Schema } from "effect"
import type { View as UiView } from "effect/ui"
import { UiSchema } from "effect/ui"
import { Html } from "effect/ui/html"
import type { Dashboard, Mode } from "../domain/Dashboard.ts"

// The page's model and messages, and the context that its view functions share.

export const View = Schema.Literals(["order", "work"])
export const ModeSchema = Schema.Literals(["t", "d"])
const FieldName = Schema.Literals([
  "repo",
  "author",
  "reviewer",
  "track",
  "size",
  "age",
  "linear",
  "q"
])

export const PageMessage = UiSchema.TaggedEnum({
  SelectedView: { view: View },
  SelectedMode: { mode: ModeSchema },
  SelectedStatus: { status: Schema.String },
  SelectedPerson: { person: Schema.String },
  ToggledRow: { key: Schema.String },
  ChangedField: { field: FieldName, value: Schema.String },
  ClearedFields: {},
  // Which filter select is open; null when none is.
  OpenedPicker: { field: Schema.NullOr(Schema.String) },
  ToggledRules: { open: Schema.Boolean }
})

export const Filters = Schema.Struct({
  repo: Schema.String,
  author: Schema.String,
  reviewer: Schema.String,
  track: Schema.String,
  size: Schema.String,
  age: Schema.String,
  linear: Schema.String,
  q: Schema.String
})

export const PageModel = Schema.Struct({
  view: View,
  mode: ModeSchema,
  status: Schema.String,
  person: Schema.NullOr(Schema.String),
  open: Schema.Array(Schema.String),
  fields: Filters,
  picker: Schema.NullOr(Schema.String),
  rulesOpen: Schema.Boolean
})
export type PageModel = typeof PageModel.Type

type Msg = typeof PageMessage.Type
export type H = Html.H<Msg>
export type Child = UiView.Children<Msg, never>[number]

// What every view function of the page needs: the builder, the data and the dependency mode.
export interface Page {
  readonly h: H
  readonly d: Dashboard
  readonly model: PageModel
  readonly mode: Mode
  // The time the data is from, which relative ages count from.
  readonly now: string
  readonly rank: ReadonlyMap<string, number>
}
