import { Schema } from "effect"

export const PrAction = Schema.Literals(["fix", "merge", "review", "author", "draft"])
export type PrAction = typeof PrAction.Type

export const PrRow = Schema.Struct({
  key: Schema.String,
  title: Schema.String,
  author: Schema.String,
  action: PrAction,
  ci: Schema.NullOr(Schema.String),
  additions: Schema.Int,
  deletions: Schema.Int,
  unblocksAll: Schema.Int,
  unblocksDirect: Schema.Int,
  summary: Schema.NullOr(Schema.String)
})
export type PrRow = typeof PrRow.Type

export const Order = Schema.Struct({
  generatedAt: Schema.String,
  rows: Schema.Array(PrRow)
})
export type Order = typeof Order.Type

export const prUrl = (key: string): string => {
  const [repo = "", num = ""] = key.split("#")
  return `https://github.com/golemcloud/${repo}/pull/${num}`
}
