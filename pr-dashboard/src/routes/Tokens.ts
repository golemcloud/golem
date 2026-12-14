import { Effect, Schema } from "effect"
import { HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/http"
import { Sessions } from "../auth/Session.ts"
import { Tokens } from "../auth/Tokens.ts"
import type { ApiToken } from "../store/Store.ts"
import { AppConfigRef } from "../sync/LiveConfig.ts"
import { formatUtc } from "../ui/logic.ts"
import { baseUrl, escape, page } from "./Auth.ts"

// /settings/tokens: a signed-in member creates, lists and revokes the API tokens of the MCP endpoint.

const PATH = "/settings/tokens"

const tokenRow = (
  t: ApiToken
) => `<tr><td>${escape(t.name)}</td><td>${formatUtc(t.createdAt)}</td><td>${
  formatUtc(t.lastUsedAt)
}</td>
<td><form method="post" action="${PATH}/revoke"><input type="hidden" name="id" value="${
  escape(t.id)
}"><button class="plain" type="submit">Revoke</button></form></td></tr>`

const tokenTable = (tokens: ReadonlyArray<ApiToken>) =>
  tokens.length === 0
    ? "<p>You have no tokens.</p>"
    : `<table><tr><th>Name</th><th>Created</th><th>Last used</th><th></th></tr>${
      tokens.map(tokenRow).join("")
    }</table>`

// The one-time display of a new token, with the command that adds the server to Amp.
const newTokenBlock = (
  base: string,
  token: string
) => `<div class="new"><p><strong>Copy this token now.</strong> The dashboard keeps only its hash, so it
cannot show it again.</p><pre>${escape(token)}</pre>
<p>Add the MCP server to Amp for all your threads, including orbs. The command reads the token from
standard input:</p>
<pre>amp mcp remote --personal add golem-prs ${
  escape(base)
}/mcp --auth bearer --bearer-token-file -</pre></div>`

const tokensPage = (
  base: string,
  login: string,
  tokens: ReadonlyArray<ApiToken>,
  created: string | null
) =>
  page(
    "API tokens",
    `<style>table{border-collapse:collapse;width:100%;margin:12px 0}td,th{text-align:left;padding:4px 8px;border-bottom:1px solid #d0d7de}
pre{background:#f6f8fa;padding:8px;border-radius:6px;white-space:pre-wrap;word-break:break-all}
.new{border:1px solid #1f883d;border-radius:6px;padding:0 12px;margin:16px 0}
button.plain{background:none;color:#cf222e;border-color:#d0d7de;padding:2px 8px}
input[type=text]{font:inherit;width:24rem;max-width:100%;padding:6px 8px;border:1px solid #d0d7de;border-radius:6px}</style>
<p><a href="/">← Dashboard</a></p>
<h1>API tokens</h1>
<p>A token lets an agent read the dashboard through its MCP server at <code>${
  escape(base)
}/mcp</code>, as <strong>${
  escape(login)
}</strong>. It can only read. It stops working when you revoke it or leave the organization.</p>
${
  created ===
    null
    ? ""
    : newTokenBlock(base, created)
}
${tokenTable(tokens)}
<form method="post" action="${PATH}"><input type="text" name="name" required maxlength="60"
placeholder="What the token is for, such as 'my laptop'"> <button type="submit">Create token</button></form>`
  )

const NameForm = Schema.Struct({ name: Schema.String })
const IdForm = Schema.Struct({ id: Schema.String })

export const TokenRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const base = yield* baseUrl
  const config = yield* AppConfigRef
  const sessions = yield* Sessions
  const tokens = yield* Tokens
  // Tokens belong to a GitHub login, so the page needs a real session, not the owner fallback.
  const signedIn = <A, E, R>(
    use: (login: string) => Effect.Effect<A, E, R>
  ) =>
    Effect.gen(function*() {
      const login = yield* sessions.viewer(config.org)
      if (login === null) return HttpServerResponse.redirect("/auth/signin")
      return yield* use(login)
    })
  const failed = (e: { readonly message: string }) =>
    Effect.succeed(HttpServerResponse.text(e.message, { status: 500 }))

  yield* router.add(
    "GET",
    PATH,
    signedIn((login) =>
      Effect.map(tokens.list(login), (list) => tokensPage(base, login, list, null))
    ).pipe(Effect.catch(failed))
  )
  yield* router.add(
    "POST",
    PATH,
    signedIn((login) =>
      Effect.gen(function*() {
        const form = yield* HttpServerRequest.schemaBodyUrlParams(NameForm)
        const name = form.name.trim().slice(0, 60) || "unnamed"
        const created = yield* tokens.create(login, name)
        const list = yield* tokens.list(login)
        return tokensPage(base, login, list, created).pipe(
          HttpServerResponse.setHeader("cache-control", "no-store")
        )
      })
    ).pipe(Effect.catch(failed))
  )
  yield* router.add(
    "POST",
    `${PATH}/revoke`,
    signedIn((login) =>
      Effect.gen(function*() {
        const form = yield* HttpServerRequest.schemaBodyUrlParams(IdForm)
        yield* tokens.revoke(login, form.id)
        return HttpServerResponse.redirect(PATH, { status: 303 })
      })
    ).pipe(Effect.catch(failed))
  )
}))
