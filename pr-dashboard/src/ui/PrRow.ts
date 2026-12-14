import type { Row } from "../domain/Dashboard.ts"
import { Detail } from "./Detail.ts"
import { ACTION, ago, pendingRules, prLabel, prUrl, stuck, trackName, trackShort } from "./logic.ts"
import { type Page, PageMessage } from "./PageMessage.ts"
import { external, pressed, REQ, s, Status, tracksByCount, waitTitle } from "./Parts.ts"

// One PR in the list: its title line, the next step, reviews, what waits on it, and its detail panel
// when it is open.

const RequiredReviewers = ({ h }: Page, r: Row) =>
  r.rules.filter((x) => x.status !== "author").map((x) =>
    h.div.class("req").children(
      Status(h, `${x.reviewer} required, ${REQ[x.status][0]}`, REQ[x.status][1])
    )
  )

const NewCommits = ({ h }: Page, r: Row) => {
  if (r.newCommits === "rebased") return h.span.class("warn").children("force-pushed since review")
  if ((r.newCommits ?? 0) > 0) {
    return h.span.class("warn").children(
      `${r.newCommits} new commit${s(r.newCommits ?? 0)} since review`
    )
  }
  return h.span.class("ui-muted").children("no new commits")
}

const REVIEW_STATE: Record<string, readonly [string, string]> = {
  APPROVED: ["approved", "success"],
  CHANGES_REQUESTED: ["changes", "danger"]
}

const Reviews = (page: Page, r: Row) => {
  const { h } = page
  if (r.reviewers.length === 0) {
    return [h.span.class("ui-muted").children("No comments yet"), ...RequiredReviewers(page, r)]
  }
  const threads = r.openThreads > 0 ? ` · ${r.openThreads} open thread${s(r.openThreads)}` : ""
  const reviewer = (x: Row["reviewers"][number]) => {
    const state = x.state === null ? undefined : REVIEW_STATE[x.state]
    return state === undefined ? "" : h.span.children(" ", Status(h, state[0], state[1]))
  }
  return [
    h.div.children(r.reviewers.flatMap((x, i) => [i > 0 ? ", " : "", x.who, reviewer(x)])),
    h.div.style({ fontSize: "12px" }).children(
      NewCommits(page, r),
      h.span.class("ui-muted").children(`${threads} · ${ago(page.now, r.lastReview)} ago`)
    ),
    ...RequiredReviewers(page, r)
  ]
}

const WAITING_TITLE = {
  d: "Open Linear issues that this PR's tickets block directly; startable ones have no other open blocker",
  t: "Open Linear issues that wait on this PR's tickets through blocking links, directly or not; startable ones have no other open blocker"
} as const

const Waiting = (page: Page, r: Row) => {
  const { h, d, mode } = page
  const own = (k: string) => r.ownTracks.includes(k)
  const all = tracksByCount(r, mode)
  if (all.length === 0) {
    return [h.span.class("ui-muted").children(r.tickets.length > 0 ? "None" : "No GOL ticket")]
  }
  const shown = [...all.filter(([k]) => own(k)), ...all.filter(([k]) => !own(k)).slice(0, 2)]
  const rest = all.slice(shown.length)
  const n = r.m[mode].n
  const startable = r.readyCount > 0
    ? h.span.children(
      " · ",
      h.span.style({ color: "var(--foreground)" }).children(`${r.readyCount} startable`)
    )
    : ""
  const more = rest.length > 0
    ? h.span.class("ui-muted").style({ fontSize: "11px" })
      .attr("title", rest.map(([k, v]) => `${trackName(d, k)}: ${v}`).join(", "))
      .children(`+${rest.length} more`)
    : ""
  return [
    h.div.class("ui-muted").style({ fontSize: "12px" }).attr("title", WAITING_TITLE[mode])
      .children(`${n} open issue${s(n)}`, startable),
    h.div.class("chips").children(
      ...shown.map(([k, v]) =>
        h.span.class("ui-chip", !own(k) && "chip-strong").attr("title", waitTitle(page, k, v))
          .children(`${trackShort(d, k)} ${v}`)
      ),
      more
    )
  ]
}

const actionText = (r: Row) => {
  if (r.action === "required") {
    return `Approved, needs ${pendingRules(r).map((x) => x.reviewer).join(" and ")}`
  }
  if (r.action === "re-review" && r.newCommits !== null) {
    return r.newCommits === "rebased"
      ? "Re-review after force-push"
      : `Re-review ${r.newCommits} new commit${s(r.newCommits)}`
  }
  return ACTION[r.action][0]
}

const CI: Record<string, string> = {
  SUCCESS: "CI green",
  PENDING: "CI running"
}

const Checks = ({ h }: Page, r: Row) => [
  r.ci === "FAILURE" ? h.span.class("warn").children("CI red") : CI[r.ci ?? ""] ?? "no CI run",
  r.merge === "DIRTY" ? h.span.children(" · ", h.span.class("warn").children("conflicts")) : null
]

const NEEDED_BY_TITLE = {
  d: "Open PRs stacked on or blocked by this one",
  t: "Open PRs that wait for this one, directly or through other PRs"
} as const

const Tags = (page: Page, r: Row) => {
  const { h, d, mode } = page
  const chip = (title: string, ...classes: Array<string>) =>
    h.span.class("ui-chip", ...classes).attr("title", title)
  return [
    r.maintenance ? chip("Targets a maintenance branch").children(r.base) : null,
    r.before.length > 0
      ? chip(NEEDED_BY_TITLE[mode], "chip-strong").children(`needed by ${r.m[mode].w.length}`)
      : null,
    r.mismatches.length > 0
      ? chip(r.mismatches.join("; "), "warn").children("ticket mismatch")
      : null,
    stuck(r)
      ? chip("Other PRs wait for this one, but it waits on its author", "warn")
        .children("blocking, stuck")
      : null,
    r.after.length > 0
      ? chip(r.after.map((a) => `${prLabel(d, a.n)}: ${a.why}`).join("; "))
        .children(`after ${r.after.map((a) => prLabel(d, a.n)).join(", ")}`)
      : null
  ]
}

const Title = (page: Page, r: Row, isOpen: boolean) => {
  const { h, d } = page
  return h.div.class("title").children(
    h.a.class("prn").attrs({
      href: prUrl(d, r.n),
      ...external,
      title: `Open ${d.org}/${r.repo}#${r.num} on GitHub in a new tab`
    }).children(`#${r.num}`),
    r.repo !== d.repositories[0]
      ? h.span.class("ui-chip", "repo").attr("title", `Pull request in ${d.org}/${r.repo}`)
        .children(r.repo)
      : null,
    h.button.class("title-btn").attr("aria-expanded", pressed(isOpen))
      .on("click", PageMessage.ToggledRow({ key: r.n }))
      .children(r.title),
    ...Tags(page, r)
  )
}

const Meta = (page: Page, r: Row) => {
  const { h, d } = page
  const mono = (text: string) => h.span.class("ui-mono").style({ fontSize: "11px" }).children(text)
  return h.div.class("meta").children(
    h.a.class("gh").attrs({
      href: prUrl(d, r.n),
      ...external,
      "aria-label": `Open ${prLabel(d, r.n)} on GitHub in a new tab`
    }).children("GitHub ↗"),
    h.span(r.author),
    mono(`+${r.add} −${r.del}`),
    h.span(`opened ${ago(page.now, r.created)} ago`),
    r.base !== "main"
      ? h.span.children("into ", mono(r.base.length > 32 ? `${r.base.slice(0, 30)}…` : r.base))
      : null,
    r.ownTracks.length > 0
      ? h.span.class("chips").children(
        ...r.ownTracks.map((k) =>
          h.span.class("ui-chip").attr("title", trackName(d, k)).children(trackShort(d, k))
        )
      )
      : null
  )
}

export const PrRow = (page: Page, r: Row, isOpen: boolean) => {
  const { h } = page
  const toggle = PageMessage.ToggledRow({ key: r.n })
  const cell = (label: string) =>
    h.div.class("c", "tog").on("click", toggle).children(h.span.class("cell-label").children(label))
  return h.div.key(r.n).class("pr", isOpen && "open").attr("data-n", r.n).children(
    h.div.class("rank", "num", "tog").on("click", toggle)
      .children(String(page.rank.get(r.n) ?? "")),
    h.div.children(Title(page, r, isOpen), Meta(page, r)),
    cell("Next step").children(
      Status(h, actionText(r), ACTION[r.action][1]),
      h.div.class("ui-muted").style({ fontSize: "12px" }).children(...Checks(page, r))
    ),
    cell("Reviews").style({ fontSize: "12px" }).children(...Reviews(page, r)),
    cell("Linear issues waiting on it").children(...Waiting(page, r)),
    isOpen ? Detail(page, r) : null
  )
}
