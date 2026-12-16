import { Context, Effect, Layer, Schema } from "effect"
import { McpProtocol, McpServer, Tool, Toolkit } from "effect/ai"
import { HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/http"
import { Tokens } from "../auth/Tokens.ts"
import { forViewer } from "../domain/Dashboard.ts"
import { Store } from "../store/Store.ts"
import { AppConfigRef } from "../sync/LiveConfig.ts"
import {
  detail,
  findRow,
  order,
  OrderAnswer,
  OrderQuery,
  PrDetail,
  work,
  WorkAnswer
} from "./Answers.ts"

// The MCP endpoint for agents at /mcp. A request needs "Authorization: Bearer <token>" with a
// token from /settings/tokens; the tools then know the caller's GitHub login.

export class Caller extends Context.Service<Caller, { readonly login: string }>()(
  "pr-dashboard/mcp/Caller"
) {}

export class ToolProblem
  extends Schema.TaggedError<ToolProblem, { readonly brand: unique symbol }>()("ToolProblem", {
    message: Schema.String
  })
{}

// The tools only read the stored dashboard: no writes, the same answer until the next compute, and
// no calls to outside services.
const GetOrder = Tool.make("get_order", {
  description: "The open PRs in the dashboard's review and merge order, best first. " +
    "mode: 'transitive' (default) ranks by all Linear work a PR unblocks through chains of " +
    "blockers and PR stacks; 'direct' counts only what waits on the PR itself. " +
    "filter: all, merge (ready to merge), review (needs review), author (waiting on author), " +
    "draft, flag (needs attention), g2 (Golem 2 tracks), maint (maintenance branches). " +
    "repo, author, reviewer and track (a Linear project name) narrow the list; text searches " +
    "titles and ticket IDs. limit defaults to 20.",
  parameters: OrderQuery,
  success: OrderAnswer,
  failure: ToolProblem
}).annotate(Tool.Readonly, true)
  .annotate(Tool.Idempotent, true)
  .annotate(Tool.OpenWorld, false)

const GetPr = Tool.make("get_pr", {
  description: "Everything the dashboard knows about one PR: its rank in both modes, next step, " +
    "reviews, new commits since the last review, required reviewers, Linear tickets, which PRs " +
    "must merge before or after it, the Linear issues per track it unblocks, and model notes " +
    "(a summary, the open threads' verdict, suggested tickets). pr is " +
    "'golem#123', '#123', '123' (golem) or the GitHub URL.",
  parameters: Schema.Struct({ pr: Schema.String }),
  success: PrDetail,
  failure: ToolProblem,
  dependencies: [Caller]
}).annotate(Tool.Readonly, true)
  .annotate(Tool.Idempotent, true)
  .annotate(Tool.OpenWorld, false)

const MyWork = Tool.make("my_work", {
  description: "A person's tasks, grouped as on the dashboard's My work view: PRs to merge, " +
    "reviews required from them, re-reviews they owe, their PRs waiting on them or on others, " +
    "unclaimed first reviews and their drafts. person is a GitHub login and defaults to the " +
    "owner of the token.",
  parameters: Schema.Struct({ person: Schema.optional(Schema.String) }),
  success: WorkAnswer,
  failure: ToolProblem,
  dependencies: [Caller]
}).annotate(Tool.Readonly, true)
  .annotate(Tool.Idempotent, true)
  .annotate(Tool.OpenWorld, false)

export const DashboardTools = Toolkit.make(GetOrder, GetPr, MyWork)

const ToolHandlers = DashboardTools.toLayer(Effect.gen(function*() {
  const store = yield* Store
  const config = yield* AppConfigRef
  const dashboard = store.dashboard.pipe(
    Effect.mapError((e) => new ToolProblem({ message: e.reason })),
    Effect.filterOrFail(
      (d) => d !== null,
      () => new ToolProblem({ message: "The dashboard is not computed yet." })
    )
  )
  return {
    get_order: (query) => Effect.map(dashboard, (d) => order(d, query)),
    // Only get_pr returns notes, so only it removes the thread IDs the caller cannot open.
    get_pr: ({ pr }) =>
      Effect.gen(function*() {
        const caller = yield* Caller
        const d = forViewer(yield* dashboard, caller.login, config.ampKeyOwner)
        const row = findRow(d, pr)
        if (row === null) {
          return yield* new ToolProblem({ message: `${pr} is not an open PR on the dashboard.` })
        }
        return detail(d, row)
      }),
    my_work: ({ person }) =>
      Effect.gen(function*() {
        const d = yield* dashboard
        const caller = yield* Caller
        return work(d, person ?? caller.login)
      })
  }
}))

const unauthorized = HttpServerResponse.text(
  "Send Authorization: Bearer <token>; create a token at /settings/tokens.",
  { status: 401, headers: { "www-authenticate": "Bearer" } }
)

// Answers 401 without a valid token, so the MCP server only sees callers with a login.
const BearerAuth = HttpRouter.middleware<{ provides: Caller }>()(Effect.gen(function*() {
  const tokens = yield* Tokens
  const config = yield* AppConfigRef
  return (httpEffect) =>
    Effect.gen(function*() {
      const request = yield* HttpServerRequest.HttpServerRequest
      const login = yield* tokens.caller(request.headers.authorization, config.org).pipe(
        Effect.orElseSucceed(() => null)
      )
      if (login === null) return unauthorized
      return yield* Effect.provideService(httpEffect, Caller, { login })
    })
}))

export const McpRoutes = McpServer.layerHttp({
  name: "golem-pr-dashboard",
  version: "1.0.0",
  instructions: "Review and merge order of the open golemcloud PRs, with review state and the " +
    "Golem 2 work each PR unblocks. Start with get_order or my_work; use get_pr for one PR.",
  path: "/mcp",
  protocols: [
    McpProtocol.v2026_07_28,
    McpProtocol.v2025_11_25,
    McpProtocol.v2025_06_18,
    McpProtocol.v2025_03_26
  ],
  registrations: McpServer.toolkit(DashboardTools).pipe(Layer.provide(ToolHandlers))
}).pipe(Layer.provide(BearerAuth.layer))
