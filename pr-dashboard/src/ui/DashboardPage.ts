import { Schema } from "effect"
import { AsyncResult } from "effect/reactivity"
import { Component, UiSchema, type View as UiView } from "effect/ui"
import { Html } from "effect/ui/html"
import type { Dashboard, Mode, Row } from "../domain/Dashboard.ts"
import { GetDashboard } from "./GetDashboard.ts"
import {
  ACTION,
  ago,
  emptyFilters,
  FIELDS,
  FILTERS,
  formatUtc,
  GROUP_SUB,
  groupOf,
  passFields,
  pendingRules,
  people,
  prLabel,
  prUrl,
  ranks,
  stuck,
  trackName,
  trackShort,
  WORK,
  workGroup
} from "./logic.ts"

const View = Schema.Literals(["order", "work"])
const ModeSchema = Schema.Literals(["t", "d"])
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

const PageMessage = UiSchema.TaggedEnum({
  SelectedView: { view: View },
  SelectedMode: { mode: ModeSchema },
  SelectedStatus: { status: Schema.String },
  SelectedPerson: { person: Schema.String },
  ToggledRow: { key: Schema.String },
  ChangedField: { field: FieldName, value: Schema.String },
  ClearedFields: {}
})

const Filters = Schema.Struct({
  repo: Schema.String,
  author: Schema.String,
  reviewer: Schema.String,
  track: Schema.String,
  size: Schema.String,
  age: Schema.String,
  linear: Schema.String,
  q: Schema.String
})

type Child = UiView.Children<typeof PageMessage.Type, never>[number]

const REQ = {
  missing: ["not reviewed", "danger"],
  commented: ["not approved", "warning"],
  stale: ["approval outdated", "warning"],
  ok: ["approved", "success"],
  author: ["is the author", "success"]
} as const

export const DashboardPageNoDeps = Html.component({
  name: "DashboardPage",
  model: Schema.Struct({
    view: View,
    mode: ModeSchema,
    status: Schema.String,
    person: Schema.NullOr(Schema.String),
    open: Schema.Array(Schema.String),
    fields: Filters
  }),
  message: PageMessage,
  queries: { dashboard: { query: GetDashboard, args: () => ({}) } }
}).make({
  init: () => ({
    view: "order" as const,
    mode: "t" as const,
    status: "all",
    person: null,
    open: [],
    fields: emptyFilters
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
    ChangedField: ($, { field, value }) => $.evolve({ fields: (f) => ({ ...f, [field]: value }) }),
    ClearedFields: ($) => $.evolve({ fields: () => emptyFilters })
  },
  view: (h, model) => {
    const page = (d: Dashboard) => {
      const mode: Mode = model.mode
      const now = d.sources.github ?? d.computedAt
      const rank = ranks(d, mode)
      const label = (k: string) => prLabel(d, k)
      const prLink = (k: string) =>
        h.a.attrs({ href: prUrl(d, k), target: "_blank", rel: "noopener" }).children(label(k))
      const linear = (id: string) =>
        h.a.attrs({
          href: `https://linear.app/golem-cloud/issue/${id}`,
          target: "_blank",
          rel: "noopener"
        }).children(id)
      const status = (text: string, tone: string | null) =>
        h.span.class("ui-status").attr("data-tone", tone ?? undefined).children(text)
      const pressed = (b: boolean) => (b ? "true" : "false")
      const everyone = people(d)
      const person = model.person ??
        (everyone.some(([p]) => p === "vigoo") ? "vigoo" : everyone[0]?.[0] ?? null)
      const work = model.view === "work"

      const reqLine = (r: Row) =>
        r.rules.filter((x) => x.status !== "author").map((x) =>
          h.div.class("req").children(
            status(`${x.reviewer} required, ${REQ[x.status][0]}`, REQ[x.status][1])
          )
        )

      const reviewCell = (r: Row) => {
        if (r.reviewers.length === 0) {
          return [h.span.class("ui-muted").children("No comments yet"), ...reqLine(r)]
        }
        const fresh = r.newCommits === "rebased"
          ? h.span.class("warn").children("force-pushed since review")
          : (r.newCommits ?? 0) > 0
          ? h.span.class("warn").children(
            `${r.newCommits} new commit${r.newCommits === 1 ? "" : "s"} since review`
          )
          : h.span.class("ui-muted").children("no new commits")
        const threads = r.openThreads > 0
          ? ` · ${r.openThreads} open thread${r.openThreads > 1 ? "s" : ""}`
          : ""
        return [
          h.div.children(
            r.reviewers.flatMap((x, i) => [
              i > 0 ? ", " : "",
              x.who,
              x.state === "APPROVED"
                ? h.span.children(" ", status("approved", "success"))
                : x.state === "CHANGES_REQUESTED"
                ? h.span.children(" ", status("changes", "danger"))
                : ""
            ])
          ),
          h.div.style({ fontSize: "12px" }).children(
            fresh,
            h.span.class("ui-muted").children(`${threads} · ${ago(now, r.lastReview)} ago`)
          ),
          ...reqLine(r)
        ]
      }

      const unblockCell = (r: Row) => {
        const own = (k: string) => r.ownTracks.includes(k)
        const all = Object.entries(r.m[mode].t).sort((a, b) =>
          Number(own(b[0])) - Number(own(a[0])) || b[1] - a[1] || a[0].localeCompare(b[0])
        )
        if (all.length === 0) {
          return [
            h.span.class("ui-muted").children(r.tickets.length > 0 ? "None" : "No GOL ticket")
          ]
        }
        const shown = [...all.filter(([k]) => own(k)), ...all.filter(([k]) => !own(k)).slice(0, 2)]
        const rest = all.slice(shown.length)
        const n = r.m[mode].n
        return [
          h.div.class("ui-muted").style({ fontSize: "12px" }).attr(
            "title",
            mode === "d"
              ? "Open Linear issues that this PR's tickets block directly; startable ones have no other open blocker"
              : "Open Linear issues that wait on this PR's tickets through blocking links, directly or not; startable ones have no other open blocker"
          ).children(
            `${n} open issue${n === 1 ? "" : "s"}`,
            r.readyCount > 0
              ? h.span.children(
                " · ",
                h.span.style({ color: "var(--foreground)" }).children(`${r.readyCount} startable`)
              )
              : ""
          ),
          h.div.class("chips").children(
            ...shown.map(([k, v]) =>
              h.span.class("ui-chip", !own(k) && "chip-strong").attr(
                "title",
                `${v} open ${trackName(d, k)} issue${v === 1 ? "" : "s"} wait${
                  v === 1 ? "s" : ""
                } on this PR`
              ).children(`${trackShort(d, k)} ${v}`)
            ),
            rest.length > 0
              ? h.span.class("ui-muted").style({ fontSize: "11px" }).attr(
                "title",
                rest.map(([k, v]) => `${trackName(d, k)}: ${v}`).join(", ")
              ).children(`+${rest.length} more`)
              : ""
          )
        ]
      }

      const detail = (r: Row) => {
        const ph = r.phase === null ? undefined : d.phases[r.phase]
        const sec = (title: string, ...body: Array<Child>) => h.div.children(h.h4(title), ...body)
        const items = (xs: ReadonlyArray<Child>) => h.ul.children(...xs)
        const sections: Array<Child> = []
        if (r.note !== null) sections.push(sec("Why it ranks high", r.note))
        if (r.mismatches.length > 0) {
          sections.push(
            sec(
              "Ticket and PR disagree",
              items(r.mismatches.map((m) => h.li.class("warn").children(m)))
            )
          )
        }
        if (r.rules.length > 0) {
          sections.push(sec(
            "Reviewer rules that match",
            items(r.rules.map((x) => {
              const rule = d.rules.find((y) => y.id === x.id)
              return h.li.children(
                `${rule?.name ?? x.id}: ${x.lines} changed lines (${x.share}% of the PR) · ${
                  x.status === "author"
                    ? `${x.reviewer} is the author`
                    : `requires ${x.reviewer}, ${REQ[x.status][0]}`
                }`
              )
            }))
          ))
        }
        if (r.summary !== "") sections.push(sec("Summary", r.summary))
        if (r.tickets.length > 0) {
          sections.push(
            sec(
              "Linear tickets",
              items(
                r.tickets.map((t) =>
                  h.li.children(
                    linear(t.id),
                    ` ${t.title} `,
                    h.span.class("ui-muted").children(
                      `· ${t.status}${t.statusType === "completed" ? " (ticket already done)" : ""}`
                    )
                  )
                )
              )
            )
          )
        }
        const deps = [
          ...r.after.map((a) => h.li.children("After ", prLink(a.n), `: ${a.why}`)),
          ...r.blockers.filter((b) => b.prs.length === 0).map((b) =>
            h.li.children(linear(b.id), ` is still ${b.status} and has no open PR`)
          ),
          ...r.before.map((n) => h.li.class("need").children(prLink(n), " waits for this PR"))
        ]
        if (deps.length > 0) sections.push(sec("Prerequisites and dependents", items(deps)))
        if (r.directCount > 0) {
          sections.push(
            sec(
              `Directly blocked issues (${r.directCount}; ${r.m.t.n} open issues downstream in total)`,
              items([
                ...r.direct.map(([id, title, k, ready]) =>
                  h.li.children(
                    linear(id),
                    ` ${title} `,
                    h.span.class("ui-muted").children(
                      "· ",
                      h.span.attr("title", trackName(d, k)).children(trackShort(d, k)),
                      ready ? " · startable on merge" : ""
                    )
                  )
                ),
                r.directCount > r.direct.length
                  ? h.li.class("ui-muted").children(`${r.directCount - r.direct.length} more`)
                  : null
              ])
            )
          )
        }
        const byTrack = Object.entries(r.m[mode].t).sort((a, b) =>
          Number(r.ownTracks.includes(b[0])) - Number(r.ownTracks.includes(a[0])) || b[1] - a[1] ||
          a[0].localeCompare(b[0])
        )
        if (byTrack.length > 0) {
          const max = Math.max(...byTrack.map(([, v]) => v))
          sections.push(
            h.div.class("wide-sec").children(
              h.h4(
                `Open issues waiting on it${mode === "d" ? " directly" : ""}, by track (${
                  r.m[mode].n
                } in ${byTrack.length} track${
                  byTrack.length === 1 ? "" : "s"
                }; blue is the PR's own track)`
              ),
              h.div.class("trk").children(
                ...byTrack.map(([k, v]) =>
                  h.div.class("trk-row").attr(
                    "title",
                    `${v} open ${trackName(d, k)} issue${v === 1 ? "" : "s"} wait${
                      v === 1 ? "s" : ""
                    } on this PR`
                  ).children(
                    h.span.class("trk-name").children(d.tracks[k]?.name ?? k),
                    h.span.class("trk-bar").children(
                      h.i.class(!r.ownTracks.includes(k) && "other").style({
                        width: `${((100 * v) / max).toFixed(1)}%`
                      })
                    ),
                    h.span.class("num", "trk-n").children(String(v))
                  )
                )
              )
            )
          )
        }
        if (ph !== undefined) {
          const held = r.hardEdges.map((e) =>
            `${d.phases[e]?.title ?? e}${d.phases[e]?.label ? ` (${d.phases[e]?.label})` : ""}`
          ).join("; ")
          sections.push(
            sec(
              "Schedule",
              `${ph.owner}'s ${ph.title}${
                ph.label === null ? "" : ` (${ph.label})`
              } phase, planned from about ${ph.from} effort units for ${ph.units ?? "?"} units.${
                held === "" ? "" : ` Its finish holds back: ${held}.`
              }`
            )
          )
        }
        return h.div.class("detail").children(
          ...(sections.length > 0
            ? sections
            : [
              h.div.class("ui-muted").children(
                "No Linear ticket or schedule phase found for this PR."
              )
            ])
        )
      }

      const row = (r: Row) => {
        const isOpen = model.open.includes(r.n)
        const toggle = PageMessage.ToggledRow({ key: r.n })
        const [aLabel, tone] = ACTION[r.action]
        const actionText = r.action === "required"
          ? `Approved, needs ${pendingRules(r).map((x) => x.reviewer).join(" and ")}`
          : r.action === "re-review" && r.newCommits !== null
          ? (r.newCommits === "rebased"
            ? "Re-review after force-push"
            : `Re-review ${r.newCommits} new commit${r.newCommits === 1 ? "" : "s"}`)
          : aLabel
        const waiting = r.m[mode].w
        const tags = [
          r.maintenance
            ? h.span.class("ui-chip").attr("title", "Targets a maintenance branch").children(r.base)
            : null,
          r.before.length > 0
            ? h.span.class("ui-chip", "chip-strong").attr(
              "title",
              mode === "d"
                ? "Open PRs stacked on or blocked by this one"
                : "Open PRs that wait for this one, directly or through other PRs"
            ).children(`needed by ${waiting.length}`)
            : null,
          r.mismatches.length > 0
            ? h.span.class("ui-chip", "warn").attr("title", r.mismatches.join("; ")).children(
              "ticket mismatch"
            )
            : null,
          stuck(r)
            ? h.span.class("ui-chip", "warn").attr(
              "title",
              "Other PRs wait for this one, but it waits on its author"
            ).children("blocking, stuck")
            : null,
          r.after.length > 0
            ? h.span.class("ui-chip").attr(
              "title",
              r.after.map((a) => `${label(a.n)}: ${a.why}`).join("; ")
            ).children(`after ${r.after.map((a) => label(a.n)).join(", ")}`)
            : null
        ]
        const checks = [
          r.ci === "SUCCESS"
            ? "CI green"
            : r.ci === "FAILURE"
            ? h.span.class("warn").children("CI red")
            : r.ci === "PENDING"
            ? "CI running"
            : "no CI run",
          r.merge === "DIRTY"
            ? h.span.children(" · ", h.span.class("warn").children("conflicts"))
            : null
        ]
        return h.div.key(r.n).class("pr", isOpen && "open").attr("data-n", r.n).children(
          h.div.class("rank", "num", "tog").on("click", toggle).children(
            String(rank.get(r.n) ?? "")
          ),
          h.div.children(
            h.div.class("title").children(
              h.a.class("prn").attrs({
                href: prUrl(d, r.n),
                target: "_blank",
                rel: "noopener",
                title: `Open ${d.org}/${r.repo}#${r.num} on GitHub in a new tab`
              }).children(`#${r.num}`),
              r.repo !== d.repositories[0]
                ? h.span.class("ui-chip", "repo").attr(
                  "title",
                  `Pull request in ${d.org}/${r.repo}`
                ).children(r.repo)
                : null,
              h.button.class("title-btn").attr("aria-expanded", pressed(isOpen)).on("click", toggle)
                .children(r.title),
              ...tags
            ),
            h.div.class("meta").children(
              h.a.class("gh").attrs({
                href: prUrl(d, r.n),
                target: "_blank",
                rel: "noopener",
                "aria-label": `Open ${label(r.n)} on GitHub in a new tab`
              }).children("GitHub ↗"),
              h.span(r.author),
              h.span.class("ui-mono").style({ fontSize: "11px" }).children(`+${r.add} −${r.del}`),
              h.span(`opened ${ago(now, r.created)} ago`),
              r.base !== "main"
                ? h.span.children(
                  "into ",
                  h.span.class("ui-mono").style({ fontSize: "11px" }).children(
                    r.base.length > 32 ? `${r.base.slice(0, 30)}…` : r.base
                  )
                )
                : null,
              r.ownTracks.length > 0
                ? h.span.class("chips").children(
                  ...r.ownTracks.map((k) =>
                    h.span.class("ui-chip").attr("title", trackName(d, k)).children(
                      trackShort(d, k)
                    )
                  )
                )
                : null
            )
          ),
          h.div.class("c", "tog").on("click", toggle).children(
            h.span.class("cell-label").children("Next step"),
            status(actionText, tone),
            h.div.class("ui-muted").style({ fontSize: "12px" }).children(...checks)
          ),
          h.div.class("c", "tog").style({ fontSize: "12px" }).on("click", toggle).children(
            h.span.class("cell-label").children("Reviews"),
            ...reviewCell(r)
          ),
          h.div.class("c", "tog").on("click", toggle).children(
            h.span.class("cell-label").children("Linear issues waiting on it"),
            ...unblockCell(r)
          ),
          isOpen ? detail(r) : null
        )
      }

      // Rows in rank order for the current mode, with a group header where each group first appears.
      const ranked = [...d.rows].sort((a, b) => (rank.get(a.n) ?? 0) - (rank.get(b.n) ?? 0))
      const fieldPass = passFields(d, now, model.fields, mode)
      const filters = FILTERS(d)
      const statusTest = filters.find(([v]) => v === model.status)?.[2] ?? (() => true)
      const workOrder = new Map(WORK.map(([g], i) => [g, i]))
      const rows = work
        ? person === null ?
          [] :
          ranked.filter((r) => workGroup(r, person) !== undefined).sort((a, b) =>
            (workOrder.get(workGroup(a, person) ?? "") ?? 0) -
              (workOrder.get(workGroup(b, person) ?? "") ?? 0) ||
            (rank.get(a.n) ?? 0) - (rank.get(b.n) ?? 0)
          )
        : ranked.filter((r) => statusTest(r) && fieldPass(r))
      const seen = new Set<string>()
      const list = rows.flatMap((r) => {
        const g = work && person !== null ? workGroup(r, person) ?? "" : groupOf(r)
        const sub = work ? WORK.find(([w]) => w === g)?.[1] ?? "" : GROUP_SUB[g] ?? ""
        const head = seen.has(g)
          ? []
          : [h.div.key(`g:${g}`).class("grp").children(h.b(g), h.span(sub))]
        seen.add(g)
        return [...head, row(r)]
      })

      const nMerge =
        d.rows.filter((r) => r.action === "merge" || r.action === "merge-after-base").length
      const nReview =
        d.rows.filter((r) => ["review", "re-review", "required"].includes(r.action)).length
      const first = d.rows[0]
      const fieldRows = d.rows.filter(fieldPass)
      const anyField = Object.values(model.fields).some((v) => v !== "")
      const RL = d.reviewerLoad
      const prList = (
        ns: ReadonlyArray<string>
      ) => (ns.length === 0
        ? [h.span.class("ui-muted").children("—")]
        : ns.flatMap((n, i) => [i > 0 ? " " : "", prLink(n)]))

      return h.div.class("dash").children(
        h.div.class("ui-header").children(
          h.div.class("ui-title").children(
            `${
              first?.note ? `Start with ${label(first.n)}, then merge` : "Merge"
            } ${nMerge} approved PRs; ${nReview} more wait on a review`
          ),
          h.div.class("ui-sub").children(
            `${d.rows.length} open PRs in ${
              d.repositories.map((r) => `${d.org}/${r}`).join(", ")
            }. GitHub read ${formatUtc(d.sources.github)}, Linear ${
              formatUtc(d.sources.linear)
            }, schedule ${
              formatUtc(d.sources.planning)
            }. Ranked so a PR never comes before one it depends on; then by how close it is to merging and how much Golem 2 work it frees. Click a row for tickets, dependencies and schedule.`
          )
        ),
        h.div.class("ui-stack").children(
          h.div.class("filters", "views").attrs({ role: "group", "aria-label": "View" }).children(
            h.button.attr("aria-pressed", pressed(!work)).on(
              "click",
              PageMessage.SelectedView({ view: "order" })
            ).children("Merge order"),
            h.button.attr("aria-pressed", pressed(work)).on(
              "click",
              PageMessage.SelectedView({ view: "work" })
            ).children("My work")
          ),
          work
            ? h.div.class("filters").attrs({ role: "group", "aria-label": "Whose work" }).children(
              h.span.class("ui-label").style({ alignSelf: "center" }).children("Show the work of:"),
              ...everyone.map(([p, n]) =>
                h.button.attrs({
                  "aria-pressed": pressed(person === p),
                  title: `PRs ${p} has to merge, review or fix`
                }).on("click", PageMessage.SelectedPerson({ person: p })).children(
                  p,
                  h.span.class("num").children(String(n))
                )
              )
            )
            : h.div.class("ui-stack").children(
              h.div.class("filters").attrs({ role: "group", "aria-label": "Filter by status" })
                .children(
                  ...filters.map(([v, l, f]) =>
                    h.button.attr("aria-pressed", pressed(model.status === v)).on(
                      "click",
                      PageMessage.SelectedStatus({ status: v })
                    ).children(l, h.span.class("num").children(String(fieldRows.filter(f).length)))
                  )
                ),
              h.div.class("fbar").children(
                ...FIELDS(d, now).map(([k, l, opts]) =>
                  h.label.children(
                    l,
                    h.select.class(model.fields[k] !== "" && "on").value(model.fields[k]).on(
                      "change",
                      ({ value }) => PageMessage.ChangedField({ field: k, value })
                    ).children(
                      h.option.attr("value", "").children("any"),
                      ...opts.map(([v, text]) => h.option.attr("value", v).children(text))
                    )
                  )
                ),
                h.label.children(
                  "Search",
                  h.input.class(model.fields.q !== "" && "on").attrs({
                    type: "search",
                    placeholder: "title, # or GOL-…"
                  }).value(model.fields.q).on(
                    "input",
                    ({ value }) => PageMessage.ChangedField({ field: "q", value })
                  )
                ),
                anyField
                  ? h.button.class("clear").on("click", PageMessage.ClearedFields()).children(
                    "Clear filters"
                  )
                  : null
              )
            ),
          h.div.class("filters").attrs({ role: "group", "aria-label": "Which dependencies count" })
            .children(
              h.span.class("ui-label").style({ alignSelf: "center" }).children(
                "Count dependencies:"
              ),
              h.button.attrs({
                "aria-pressed": pressed(mode === "t"),
                title:
                  "Issues and PRs that wait on this PR directly or through a chain of other blocked issues and stacked PRs"
              }).on("click", PageMessage.SelectedMode({ mode: "t" })).children("All downstream"),
              h.button.attrs({
                "aria-pressed": pressed(mode === "d"),
                title:
                  "Only issues this PR's tickets block directly, and PRs stacked on or blocked by this one"
              }).on("click", PageMessage.SelectedMode({ mode: "d" })).children("Direct only")
            ),
          h.div.children(
            h.div.class("pr-head").attr("aria-hidden", "true").children(
              h.div("Rank"),
              h.div.children(
                "Pull request",
                h.span("title, tags, author, size, age and the PR's own Golem 2 track")
              ),
              h.div.children("Next step", h.span("what has to happen before it can merge")),
              h.div.children(
                "Reviews",
                h.span("who reviewed, new commits since, required reviewers")
              ),
              h.div.children(
                "Linear issues waiting on it",
                h.span(
                  `${
                    mode === "d"
                      ? "Open issues its tickets block directly."
                      : "Open issues it blocks, directly or through other issues."
                  } Chips count them per track: filled is the PR's own track, outlined are others. Startable: free to start once it merges`
                )
              )
            ),
            h.div.class("list").children(
              ...(list.length > 0
                ? list
                : [
                  h.div.class("empty").children(
                    work
                      ? (person === null
                        ? "Nobody has work right now."
                        : `Nothing waits on ${person} right now.`)
                      : "No PRs match these filters."
                  )
                ])
            )
          )
        ),
        h.details.class("more").children(
          h.summary("Reviewer load and required-reviewer rules"),
          h.div.class("ui-stack").style({ paddingTop: "8px" }).children(
            h.div.class("load").children(
              h.span.class("h").children("Reviewer"),
              h.span.class("h").children("Re-reviews owed"),
              h.span.class("h").children("Required, not approved"),
              h.span.class("h", "wide", "num").children("Approved"),
              h.span.class("h", "wide", "num").children("PRs reviewed"),
              ...RL.people.flatMap((p) => [
                h.span(p.who),
                h.span.children(...prList(p.waiting)),
                h.span.children(...prList(p.required)),
                h.span.class("num", "wide").children(String(p.approved)),
                h.span.class("num", "wide").children(String(p.active))
              ]),
              h.span.class("ui-muted").children("Nobody yet"),
              h.span.class("ui-muted").style({ gridColumn: "span 2" }).children(
                `${RL.unassigned.length} PRs need a first review and match no rule: `,
                ...prList(RL.unassigned)
              ),
              h.span.class("wide"),
              h.span.class("wide")
            ),
            h.div.class("caption").children(
              `Reviewer rules, from the dashboard's config file: ${
                d.rules.map((x) =>
                  `${x.name} requires ${x.reviewer}${
                    x.repos ? ` in ${x.repos.join(", ")}` : ""
                  } when a PR changes at least ${x.minLines} lines under ${
                    (x.paths ?? ["any path"]).join(", ")
                  }, or at least ${Math.round(x.minShare * 100)}% of its lines and 50 lines`
                ).join("; ")
              }. A PR whose author is the required reviewer needs no extra review. An approved PR stays unmergeable until every matching rule's reviewer has approved its current commits.`
            )
          )
        ),
        h.div.class("caption").children(
          "How this is computed. Each PR maps to Linear tickets by the GOL IDs in its title or branch, or in its description when those have none. All downstream counts open Linear issues reachable through \"blocks\" relations from those tickets, however many steps away, and PRs that wait on this one through other PRs. Direct only counts only the issues those tickets block themselves and the PRs stacked on or blocked by this one; the switch also changes the order. Startable on merge counts directly blocked issues whose other blockers are already closed. A PR comes after another when it is stacked on that PR's branch or its ticket is blocked by that PR's ticket. Review state counts reviews and comments from anyone except the author and bots. ",
          h.a.attrs({
            href: "https://golem-2-planning--vigoo.onamp.dev/golem-2-work-schedule.html",
            target: "_blank",
            rel: "noopener"
          }).children("Golem 2 work schedule"),
          ` snapshot of ${d.scheduleCheckedAt}. Input hash ${d.inputHash}, computed ${
            formatUtc(d.computedAt)
          }.`
        )
      )
    }

    return AsyncResult.match(h.queries.dashboard, {
      onInitial: () => h.p("Loading…"),
      onFailure: () =>
        h.p.attr("role", "alert").children(
          "Couldn't load the dashboard. The first sync may still be running."
        ),
      onSuccess: ({ value }) => page(value)
    })
  }
})

export const DashboardPage = DashboardPageNoDeps.pipe(Component.provide(GetDashboard.layer))
