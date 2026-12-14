import type { Mode, Row } from "../domain/Dashboard.ts"
import { prLabel, prUrl, trackName } from "./logic.ts"
import type { Child, H, Page } from "./PageMessage.ts"

// Small view functions that several parts of the page use.

// The plural suffix for a count.
export const s = (n: number) => (n === 1 ? "" : "s")

export const pressed = (b: boolean) => (b ? "true" : "false")

export const external = { target: "_blank", rel: "noopener" } as const

export const Status = (h: H, text: string, tone: string | null) =>
  h.span.class("ui-status").attr("data-tone", tone ?? undefined).children(text)

export const PrLink = ({ h, d }: Page, k: string) =>
  h.a.attrs({ href: prUrl(d, k), ...external }).children(prLabel(d, k))

export const LinearLink = (h: H, id: string) =>
  h.a.attrs({ href: `https://linear.app/golem-cloud/issue/${id}`, ...external }).children(id)

export const PrList = (page: Page, ns: ReadonlyArray<string>): Array<Child> =>
  ns.length === 0
    ? [page.h.span.class("ui-muted").children("—")]
    : ns.flatMap((n, i) => [i > 0 ? " " : "", PrLink(page, n)])

export const waitTitle = (page: Page, k: string, v: number) =>
  `${v} open ${trackName(page.d, k)} issue${s(v)} wait${v === 1 ? "s" : ""} on this PR`

// A row's per-track counts in the mode, its own tracks first, then the largest.
export const tracksByCount = (r: Row, mode: Mode) => {
  const own = (k: string) => r.ownTracks.includes(k)
  return Object.entries(r.m[mode].t).sort((a, b) =>
    Number(own(b[0])) - Number(own(a[0])) || b[1] - a[1] || a[0].localeCompare(b[0])
  )
}

export const REQ = {
  missing: ["not reviewed", "danger"],
  commented: ["not approved", "warning"],
  stale: ["approval outdated", "warning"],
  ok: ["approved", "success"],
  author: ["is the author", "success"]
} as const
