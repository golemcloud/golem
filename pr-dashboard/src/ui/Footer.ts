import { Fold } from "./Kit.ts"
import { formatUtc } from "./logic.ts"
import { type Page, PageMessage } from "./PageMessage.ts"
import { external, PrList } from "./Parts.ts"

// The parts below the list: reviewer load, the reviewer rules and how the ranking is computed.

const ReviewerLoad = (page: Page) => {
  const { h } = page
  const load = page.d.reviewerLoad
  return h.div.class("load").children(
    h.span.class("h").children("Reviewer"),
    h.span.class("h").children("Re-reviews owed"),
    h.span.class("h").children("Required, not approved"),
    h.span.class("h", "wide", "num").children("Approved"),
    h.span.class("h", "wide", "num").children("PRs reviewed"),
    ...load.people.flatMap((p) => [
      h.span(p.who),
      h.span.children(...PrList(page, p.waiting)),
      h.span.children(...PrList(page, p.required)),
      h.span.class("num", "wide").children(String(p.approved)),
      h.span.class("num", "wide").children(String(p.active))
    ]),
    h.span.class("ui-muted").children("Nobody yet"),
    h.span.class("ui-muted").style({ gridColumn: "span 2" }).children(
      `${load.unassigned.length} PRs need a first review and match no rule: `,
      ...PrList(page, load.unassigned)
    ),
    h.span.class("wide"),
    h.span.class("wide")
  )
}

const rulesText = (page: Page) =>
  page.d.rules.map((x) => {
    const where = x.repos ? ` in ${x.repos.join(", ")}` : ""
    const paths = (x.paths ?? ["any path"]).join(", ")
    const share = Math.round(x.minShare * 100)
    return `${x.name} requires ${x.reviewer}${where} when a PR changes at least ${x.minLines} lines under ${paths}, or at least ${share}% of its lines and 50 lines`
  }).join("; ")

export const MoreDetails = (page: Page) =>
  Fold(page.h, {
    key: "rules",
    open: page.model.rulesOpen,
    title: ["Reviewer load and required-reviewer rules"],
    onToggle: (open) => PageMessage.ToggledRules({ open }),
    body: () => [
      page.h.div.class("ui-stack").style({ paddingTop: "8px" }).children(
        ReviewerLoad(page),
        page.h.div.class("caption").children(
          `Reviewer rules: ${
            rulesText(page)
          }. A PR whose author is the required reviewer needs no extra review. An approved PR stays unmergeable until every matching rule's reviewer has approved its current commits. `,
          page.h.a.attr("href", "/settings").children("Change the repositories and rules")
        )
      )
    ]
  })

const HOW =
  "How this is computed. Each PR maps to Linear tickets by the GOL IDs in its title or branch, or in its description when those have none. All downstream counts open Linear issues reachable through \"blocks\" relations from those tickets, however many steps away, and PRs that wait on this one through other PRs. Direct only counts only the issues those tickets block themselves and the PRs stacked on or blocked by this one; the switch also changes the order. Startable on merge counts directly blocked issues whose other blockers are already closed. A PR comes after another when it is stacked on that PR's branch or its ticket is blocked by that PR's ticket. Review state counts reviews and comments from anyone except the author and bots. "

export const HowComputed = ({ h, d }: Page) =>
  h.div.class("caption").children(
    HOW,
    h.a.attrs({
      href: "https://golem-2-planning--vigoo.onamp.dev/golem-2-work-schedule.html",
      ...external
    }).children("Golem 2 work schedule"),
    ` snapshot of ${d.scheduleCheckedAt}. Input hash ${d.inputHash}, computed ${
      formatUtc(d.computedAt)
    }.`
  )
