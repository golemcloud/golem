import type { Row } from "../domain/Dashboard.ts"
import { trackName, trackShort } from "./logic.ts"
import type { Child, Page } from "./PageMessage.ts"
import { LinearLink, PrLink, REQ, s, tracksByCount, waitTitle } from "./Parts.ts"

// The panel under an open row: why it ranks where it does, its tickets, dependencies and schedule.
// Each section returns null when it has nothing to show.

type Section = Child | null

const Sec = ({ h }: Page, title: string, ...body: Array<Child>) =>
  h.div.children(h.h4(title), ...body)

const Items = ({ h }: Page, xs: ReadonlyArray<Child>) => h.ul.children(...xs)

const Mismatches = (page: Page, r: Row): Section =>
  r.mismatches.length === 0 ? null : Sec(
    page,
    "Ticket and PR disagree",
    Items(page, r.mismatches.map((m) => page.h.li.class("warn").children(m)))
  )

const Rules = (page: Page, r: Row): Section => {
  if (r.rules.length === 0) return null
  const line = (x: Row["rules"][number]) => {
    const rule = page.d.rules.find((y) => y.id === x.id)
    const who = x.status === "author"
      ? `${x.reviewer} is the author`
      : `requires ${x.reviewer}, ${REQ[x.status][0]}`
    return page.h.li.children(
      `${rule?.name ?? x.id}: ${x.lines} changed lines (${x.share}% of the PR) · ${who}`
    )
  }
  return Sec(page, "Reviewer rules that match", Items(page, r.rules.map(line)))
}

const Tickets = (page: Page, r: Row): Section => {
  const { h } = page
  if (r.tickets.length === 0) return null
  const ticket = (t: Row["tickets"][number]) =>
    h.li.children(
      LinearLink(h, t.id),
      ` ${t.title} `,
      h.span.class("ui-muted").children(
        `· ${t.status}${t.statusType === "completed" ? " (ticket already done)" : ""}`
      )
    )
  return Sec(page, "Linear tickets", Items(page, r.tickets.map(ticket)))
}

const Dependencies = (page: Page, r: Row): Section => {
  const { h } = page
  const deps = [
    ...r.after.map((a) => h.li.children("After ", PrLink(page, a.n), `: ${a.why}`)),
    ...r.blockers.filter((b) => b.prs.length === 0).map((b) =>
      h.li.children(LinearLink(h, b.id), ` is still ${b.status} and has no open PR`)
    ),
    ...r.before.map((n) => h.li.class("need").children(PrLink(page, n), " waits for this PR"))
  ]
  return deps.length === 0 ? null : Sec(page, "Prerequisites and dependents", Items(page, deps))
}

const DirectIssues = (page: Page, r: Row): Section => {
  const { h, d } = page
  if (r.directCount === 0) return null
  const issue = ([id, title, k, ready]: Row["direct"][number]) =>
    h.li.children(
      LinearLink(h, id),
      ` ${title} `,
      h.span.class("ui-muted").children(
        "· ",
        h.span.attr("title", trackName(d, k)).children(trackShort(d, k)),
        ready ? " · startable on merge" : ""
      )
    )
  const hidden = r.directCount - r.direct.length
  return Sec(
    page,
    `Directly blocked issues (${r.directCount}; ${r.m.t.n} open issues downstream in total)`,
    Items(page, [
      ...r.direct.map(issue),
      hidden > 0 ? h.li.class("ui-muted").children(`${hidden} more`) : null
    ])
  )
}

const ByTrack = (page: Page, r: Row): Section => {
  const { h, d, mode } = page
  const byTrack = tracksByCount(r, mode)
  if (byTrack.length === 0) return null
  const max = Math.max(...byTrack.map(([, v]) => v))
  const title = `Open issues waiting on it${mode === "d" ? " directly" : ""}, by track (${
    r.m[mode].n
  } in ${byTrack.length} track${s(byTrack.length)}; blue is the PR's own track)`
  const bar = ([k, v]: readonly [string, number]) =>
    h.div.class("trk-row").attr("title", waitTitle(page, k, v)).children(
      h.span.class("trk-name").children(d.tracks[k]?.name ?? k),
      h.span.class("trk-bar").children(
        h.i.class(!r.ownTracks.includes(k) && "other")
          .style({ width: `${((100 * v) / max).toFixed(1)}%` })
      ),
      h.span.class("num", "trk-n").children(String(v))
    )
  return h.div.class("wide-sec").children(
    h.h4(title),
    h.div.class("trk").children(...byTrack.map(bar))
  )
}

const Schedule = (page: Page, r: Row): Section => {
  const { d } = page
  const ph = r.phase === null ? undefined : d.phases[r.phase]
  if (ph === undefined) return null
  const phaseName = (e: string) => {
    const p = d.phases[e]
    return `${p?.title ?? e}${p?.label ? ` (${p.label})` : ""}`
  }
  const held = r.hardEdges.map(phaseName).join("; ")
  return Sec(
    page,
    "Schedule",
    `${ph.owner}'s ${ph.title}${
      ph.label === null ? "" : ` (${ph.label})`
    } phase, planned from about ${ph.from} effort units for ${ph.units ?? "?"} units.${
      held === "" ? "" : ` Its finish holds back: ${held}.`
    }`
  )
}

// A small form that accepts or removes a ticket link; the server redirects back to the page.
const LinkForm = ({ h }: Page, r: Row, ticket: string, op: "accept" | "remove") =>
  h.form.class("link-form").attrs({ method: "post", action: "/links" }).children(
    h.input.attrs({ type: "hidden", name: "pr", value: r.n }),
    h.input.attrs({ type: "hidden", name: "ticket", value: ticket }),
    h.input.attrs({ type: "hidden", name: "op", value: op }),
    h.button.attr("type", "submit").children(op === "accept" ? "Accept" : "Remove")
  )

const ThreadLink = ({ h }: Page, thread: string | null) =>
  thread === null || thread === "" ? "" : h.a.class("ui-muted").attrs({
    href: `https://ampcode.com/threads/${thread}`,
    target: "_blank",
    rel: "noopener"
  }).children(" (thread)")

const VERDICT = {
  changes: "Open threads ask for changes",
  minor: "Open threads are minor"
} as const

// Notes from inference jobs. They never change the order; an accepted ticket link does.
const ModelNotes = (page: Page, r: Row): Section => {
  const { h } = page
  const n = r.notes
  const items = [
    n.summary === null
      ? null
      : h.li.children(h.strong("Summary: "), n.summary.text, ThreadLink(page, n.summary.thread)),
    n.threads === null || r.openThreads === 0 ? null : h.li.children(
      h.strong(`${VERDICT[n.threads.verdict]}: `),
      n.threads.text,
      ThreadLink(page, n.threads.thread)
    ),
    ...n.suggestions.map((t) =>
      h.li.children(
        "Maybe implements ",
        LinearLink(h, t.id),
        ` ${t.title}: `,
        h.span.class("ui-muted").children(t.reason),
        ThreadLink(page, n.suggestionsThread),
        " ",
        LinkForm(page, r, t.id, "accept")
      )
    ),
    ...n.linked.map((t) =>
      h.li.children(
        "Linked on the dashboard: ",
        LinearLink(h, t),
        " ",
        LinkForm(page, r, t, "remove")
      )
    )
  ].filter((x) => x !== null)
  return items.length === 0 ? null : Sec(page, "Model notes", Items(page, items))
}

export const Detail = (page: Page, r: Row) => {
  const { h } = page
  const sections = [
    r.note === null ? null : Sec(page, "Why it ranks high", r.note),
    Mismatches(page, r),
    Rules(page, r),
    ModelNotes(page, r),
    r.summary === "" ? null : Sec(page, "Description", r.summary),
    Tickets(page, r),
    Dependencies(page, r),
    DirectIssues(page, r),
    ByTrack(page, r),
    Schedule(page, r)
  ].filter((x): x is Child => x !== null)
  return h.div.class("detail").children(
    ...(sections.length > 0
      ? sections
      : [h.div.class("ui-muted").children("No Linear ticket or schedule phase found for this PR.")])
  )
}
