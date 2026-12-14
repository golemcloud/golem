import type { Action, Dashboard, Mode, Row } from "../domain/Dashboard.ts"

// Short track labels for tight cells; the full Linear project name and spec section go in the tooltip.
const SHORT: Record<string, string> = {
  "Obfuscated oplog export": "Oplog export",
  "Multishot webhooks": "Webhooks",
  "Durable shell sessions and golem ssh": "Shell & ssh",
  "Data retention": "Retention",
  "Agent identity and addressing": "Identity",
  "First-class tools": "Tools",
  "End-to-end streaming": "Streaming",
  "MCP support for Golem 2.0": "MCP",
  "Unified exports": "Exports",
  "Self-hosted packaging and operations": "Packaging",
  "Packages and registry": "Packages",
  "Hierarchical accounts": "Accounts",
  "Standard tools and native toolchains": "Standard tools",
  "Golem CLI as a tool": "CLI as a tool",
  "Python SDK and pip": "Python",
  "Node.js compatibility": "Node.js",
  "HTTP mounts for tools": "HTTP mounts",
  "Caller-to-agent authorization": "Authorization",
  "Durable sockets": "Sockets",
  "Upgrades and data migration": "Upgrades",
  "Protected artifacts": "Artifacts",
  "Debugging for agents": "Debugging",
  "Agents acting on behalf of humans": "Delegation",
  "Phone support agent": "Phone agent",
  "True concurrency": "Concurrency",
  "A2A support": "A2A",
  "Secret-injected outgoing authentication": "Outgoing auth",
  "Golem 1.6 finalization": "1.6 finalization"
}

export const trackName = (d: Dashboard, k: string) => {
  const t = d.tracks[k]
  return t === undefined ? k : t.name + (t.ref === null ? "" : ` (spec ${t.ref})`)
}
export const trackShort = (d: Dashboard, k: string) => {
  const name = d.tracks[k]?.name
  return name === undefined ? k : SHORT[name] ?? name
}

const keyParts = (k: string): [string, string] => {
  const i = k.lastIndexOf("#")
  return [k.slice(0, i), k.slice(i + 1)]
}
export const prUrl = (d: Dashboard, k: string) => {
  const [repo, num] = keyParts(k)
  return `https://github.com/${d.org}/${repo}/pull/${num}`
}
// The first configured repository is shown without its name.
export const prLabel = (d: Dashboard, k: string) => {
  const [repo, num] = keyParts(k)
  return `${repo === d.repositories[0] ? "" : repo}#${num}`
}

export const ago = (now: string, t: string | null) => {
  if (t === null) return "—"
  const h = (Date.parse(now) - Date.parse(t.length === 13 ? `${t}:00:00Z` : t)) / 36e5
  if (h < 1) return "now"
  return h < 48 ? `${Math.round(h)}h` : `${Math.round(h / 24)}d`
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
// The same text on the server and in the browser, so hydration never sees a different time.
export const formatUtc = (iso: string | null) => {
  if (iso === null) return "never"
  const t = new Date(iso)
  return `${t.getUTCDate()} ${MONTHS[t.getUTCMonth()]}, ${
    String(t.getUTCHours()).padStart(2, "0")
  }:${String(t.getUTCMinutes()).padStart(2, "0")} UTC`
}

export const ACTION: Record<Action, readonly [string, "success" | "info" | "warning" | null]> = {
  merge: ["Ready to merge", "success"],
  "merge-after-base": ["Approved, merge after base", "info"],
  "ci-running": ["Approved, CI running", "info"],
  conflicts: ["Approved, has conflicts", "warning"],
  "re-review": ["Re-review", "warning"],
  review: ["Needs first review", "info"],
  author: ["Waiting on author", null],
  required: ["Approved, needs required reviewer", "warning"],
  draft: ["Draft", null]
}

export const pendingRules = (r: Row) =>
  r.rules.filter((x) => x.status !== "ok" && x.status !== "author")
export const stuck = (r: Row) =>
  r.before.length > 0 && (r.action === "author" || r.action === "draft")
const flagged = (r: Row) =>
  r.mismatches.length > 0 || stuck(r) || (!r.draft && pendingRules(r).length > 0)

const GROUP: Record<Action, string> = {
  merge: "Ready to merge",
  "merge-after-base": "Ready to merge",
  "ci-running": "Ready to merge",
  required: "Needs review",
  "re-review": "Needs review",
  review: "Needs review",
  conflicts: "Waiting on author",
  author: "Waiting on author",
  draft: "Drafts"
}
export const GROUP_SUB: Record<string, string> = {
  "Fix first": "unblocks every other merge",
  "Ready to merge": "approved by everyone required, no new commits; merge once CI is green",
  "Needs review": "first review, re-review after new commits, or a required reviewer",
  "Waiting on author": "open threads, conflicts or red CI",
  Drafts: "not ready for review"
}
export const groupOf = (r: Row) => (r.note !== null ? "Fix first" : GROUP[r.action])

export const FILTERS = (
  d: Dashboard
): ReadonlyArray<readonly [string, string, (r: Row) => boolean]> => [
  ["all", "All", () => true],
  ["merge", "Ready to merge", (r) => GROUP[r.action] === "Ready to merge"],
  ["review", "Needs review", (r) => GROUP[r.action] === "Needs review"],
  ["author", "Waiting on author", (r) => GROUP[r.action] === "Waiting on author"],
  ["draft", "Drafts", (r) => r.draft],
  ["flag", "Flagged", flagged],
  ["g2", "Golem 2", (r) => r.ownTracks.some((k) => d.tracks[k]?.g2 === true)],
  ["maint", "Maintenance branches", (r) => r.maintenance]
]

export interface FieldFilters {
  readonly repo: string
  readonly author: string
  readonly reviewer: string
  readonly track: string
  readonly size: string
  readonly age: string
  readonly linear: string
  readonly q: string
}
export const emptyFilters: FieldFilters = {
  repo: "",
  author: "",
  reviewer: "",
  track: "",
  size: "",
  age: "",
  linear: "",
  q: ""
}

const SIZES = [[200, "S"], [1000, "M"], [5000, "L"]] as const
const sizeOf = (r: Row) => SIZES.find(([max]) => r.add + r.del < max)?.[1] ?? "XL"
const peopleOn = (r: Row) =>
  new Set([
    ...r.reviewers.map((x) => x.who),
    ...r.rules.filter((x) => x.status !== "author").map((x) => x.reviewer)
  ])
const uniqSorted = (xs: Iterable<string>) =>
  [...new Set(xs)].filter((x) => x !== "").sort((a, b) => a.localeCompare(b))

const LINEAR_TESTS: Record<string, (r: Row, mode: Mode) => boolean> = {
  startable: (r) => r.readyCount > 0,
  blocks: (r, mode) => r.m[mode].n > 0,
  ticket: (r) => r.tickets.length > 0,
  none: (r) => r.tickets.length === 0
}

type FieldKey = Exclude<keyof FieldFilters, "q">
export const FIELDS = (
  d: Dashboard,
  now: string
): ReadonlyArray<
  readonly [
    FieldKey,
    string,
    ReadonlyArray<readonly [string, string]>,
    (r: Row, v: string, mode: Mode) => boolean
  ]
> => {
  const ageDays = (r: Row) => (Date.parse(now) - Date.parse(`${r.created}:00:00Z`)) / 864e5
  return [
    ["repo", "Repository", d.repositories.map((x) => [x, x] as const), (r, v) => r.repo === v],
    [
      "author",
      "Author",
      uniqSorted(d.rows.map((r) => r.author)).map((x) => [x, x] as const),
      (r, v) => r.author === v
    ],
    [
      "reviewer",
      "Reviewer",
      uniqSorted(d.rows.flatMap((r) => [...peopleOn(r)])).map((x) => [x, x] as const),
      (r, v) => peopleOn(r).has(v)
    ],
    [
      "track",
      "Track",
      uniqSorted(d.rows.flatMap((r) => r.ownTracks)).map((k) =>
        [k, d.tracks[k]?.name ?? k] as const
      ).sort((a, b) => a[1].localeCompare(b[1])),
      (r, v) => r.ownTracks.includes(v)
    ],
    ["size", "Size", [
      ["S", "S: under 200 lines"],
      ["M", "M: 200 to 999"],
      ["L", "L: 1,000 to 4,999"],
      ["XL", "XL: 5,000 or more"]
    ], (r, v) => sizeOf(r) === v],
    ["age", "Opened", [
      ["3", "in the last 3 days"],
      ["7", "in the last week"],
      ["14", "in the last 2 weeks"],
      ["old", "more than 2 weeks ago"]
    ], (r, v) => (v === "old" ? ageDays(r) > 14 : ageDays(r) <= Number(v))],
    [
      "linear",
      "Linear",
      [
        ["startable", "makes issues startable"],
        ["blocks", "has issues waiting on it"],
        ["ticket", "has a GOL ticket"],
        ["none", "no GOL ticket"]
      ],
      (r, v, mode) => LINEAR_TESTS[v]?.(r, mode) ?? false
    ]
  ]
}
export const passFields = (d: Dashboard, now: string, f: FieldFilters, mode: Mode) => (r: Row) =>
  FIELDS(d, now).every(([k, , , test]) => f[k] === "" || test(r, f[k], mode)) &&
  (f.q === "" ||
    `${r.n} ${r.title} ${r.tickets.map((t) => t.id).join(" ")}`.toLowerCase().includes(
      f.q.toLowerCase()
    ))

// My work: one task group per row, in order of urgency; a PR appears in the first group it matches.
export const WORK: ReadonlyArray<readonly [string, string, (r: Row, p: string) => boolean]> = [
  [
    "Merge your approved PRs",
    "approved by everyone required and green",
    (r, p) => r.author === p && ["merge", "merge-after-base"].includes(r.action)
  ],
  [
    "Reviews required from you",
    "a reviewer rule names you and you have not approved the current commits",
    (r, p) =>
      !r.draft && r.author !== p &&
      r.rules.some((x) => x.reviewer === p && ["missing", "commented", "stale"].includes(x.status))
  ],
  [
    "Re-reviews you owe",
    "you reviewed, and new commits arrived since",
    (r, p) => r.action === "re-review" && r.author !== p && r.reviewers.some((x) => x.who === p)
  ],
  [
    "Your PRs waiting on you",
    "open threads, conflicts or red CI",
    (r, p) => r.author === p && ["author", "conflicts"].includes(r.action)
  ],
  [
    "Your PRs waiting on others",
    "nothing to do but nudge the reviewers or wait for CI",
    (r, p) => r.author === p && ["review", "re-review", "required", "ci-running"].includes(r.action)
  ],
  [
    "First reviews nobody has picked up",
    "no comments yet and no rule assigns a reviewer",
    (r, p) =>
      r.action === "review" && r.author !== p && !r.rules.some((x) => x.status === "missing")
  ],
  ["Your drafts", "not ready for review", (r, p) => r.author === p && r.draft]
]
export const workGroup = (r: Row, person: string) => WORK.find(([, , test]) => test(r, person))?.[0]
export const ownWork = (d: Dashboard, p: string) =>
  d.rows.filter((r) => WORK.slice(0, 5).some(([, , test]) => test(r, p))).length
// People with something to merge, review or fix, busiest first.
export const people = (d: Dashboard) =>
  uniqSorted(d.rows.flatMap((r) => [r.author, ...peopleOn(r)]))
    .filter((p) => !/bot|agent$/i.test(p))
    .map((p) => [p, ownWork(d, p)] as const)
    .filter(([, n]) => n > 0)
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))

export const ranks = (d: Dashboard, mode: Mode) =>
  new Map(d.modes[mode].order.map((n, i) => [n, i + 1]))
