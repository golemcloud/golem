import { Config, Effect, Layer } from "effect"
import { HttpRouter, HttpServerRequest, HttpServerResponse } from "effect/http"
import { randomBytes } from "node:crypto"
import { GitHubApp } from "../auth/GitHubApp.ts"
import { COOKIE, Sessions } from "../auth/Session.ts"
import { AppConfigRef } from "../sync/LiveConfig.ts"

// Creating the GitHub App, signing in with it, and signing out.

const STATE_COOKIE = "prdash_state"

export const baseUrl = Config.String("AMP_DEPLOYMENT_URL").pipe(
  Config.withDefault("http://localhost:3000/"),
  Config.map((url) => url.replace(/\/$/, ""))
)

export const page = (title: string, body: string) =>
  HttpServerResponse.html(`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>${title}</title>
<style>body{font:15px/1.5 system-ui,sans-serif;max-width:640px;margin:48px auto;padding:0 16px;color:#1f2328}
button,.button{font:inherit;padding:8px 16px;border-radius:6px;border:1px solid #1f883d;background:#1f883d;color:#fff;cursor:pointer;text-decoration:none;display:inline-block}
code{background:#f6f8fa;padding:1px 4px;border-radius:4px}</style></head>
<body>${body}</body></html>`)

export const escape = (text: string) => text.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`)

const failed = (reason: string) =>
  page("Something went wrong", `<h1>Something went wrong</h1><p>${escape(reason)}</p>`)

const query = (request: HttpServerRequest.HttpServerRequest, name: string) =>
  new URL(request.url, "http://localhost").searchParams.get(name)

const withState = (response: HttpServerResponse.HttpServerResponse, state: string) =>
  HttpServerResponse.setCookieUnsafe(response, STATE_COOKIE, state, {
    httpOnly: true,
    secure: true,
    sameSite: "lax",
    path: "/",
    maxAge: "10 minutes"
  })

const stateMatches = (request: HttpServerRequest.HttpServerRequest) => {
  const expected = request.cookies[STATE_COOKIE]
  return expected !== undefined && expected === query(request, "state")
}

// The manifest that creates the app: read-only access to what the dashboard shows, the events that
// change it, and sign-in through the same app.
const manifest = (base: string, org: string) => ({
  name: `${org} PR dashboard`,
  url: base,
  description: "Merge order, review state and unblocked Golem 2 work for the open PRs.",
  public: false,
  hook_attributes: { url: `${base}/webhooks/github`, active: true },
  redirect_url: `${base}/setup/github/created`,
  callback_urls: [`${base}/auth/callback`],
  default_permissions: {
    metadata: "read",
    contents: "read",
    pull_requests: "read",
    issues: "read",
    checks: "read",
    statuses: "read",
    members: "read"
  },
  default_events: [
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "issue_comment",
    "check_suite",
    "status"
  ]
})

const setupPage = (base: string, org: string, state: string) =>
  page(
    "Set up the PR dashboard",
    `<h1>Create the GitHub App</h1>
<p>The dashboard reads pull requests and signs people in through a GitHub App owned by
<code>${
  escape(org)
}</code>. The button creates it with read-only access and the webhook already set.
Only an owner of <code>${escape(org)}</code> can create it.</p>
<form action="https://github.com/organizations/${
  escape(org)
}/settings/apps/new?state=${state}" method="post">
<input type="hidden" name="manifest" value="${escape(JSON.stringify(manifest(base, org)))}">
<button type="submit">Create the GitHub App on ${escape(org)}</button></form>`
  )

// The one-time creation of the GitHub App from its manifest.
const SetupRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const base = yield* baseUrl
  const config = yield* AppConfigRef
  const app = yield* GitHubApp
  const org = config.org

  // Shows the create button only until the app exists, so nobody can replace it.
  yield* router.add(
    "GET",
    "/setup",
    app.credentials.pipe(
      Effect.map((credentials) => {
        if (credentials !== null) {
          return page(
            "PR dashboard setup",
            `<h1>The GitHub App exists</h1><p><a class="button" href="https://github.com/apps/${
              escape(credentials.slug)
            }/installations/new">Install it on ${escape(org)}</a></p>`
          )
        }
        const state = randomBytes(16).toString("hex")
        return withState(setupPage(base, org, state), state)
      }),
      Effect.catch((e) => Effect.succeed(failed(e.reason)))
    )
  )

  yield* router.add("GET", "/setup/github/created", (request) =>
    Effect.gen(function*() {
      const code = query(request, "code")
      if (code === null || !stateMatches(request)) {
        return failed("The setup link expired. Open /setup again.")
      }
      if ((yield* app.credentials) !== null) return failed("The GitHub App already exists.")
      const created = yield* app.completeManifest(code)
      return HttpServerResponse.redirect(
        `https://github.com/apps/${created.slug}/installations/new`
      )
    }).pipe(Effect.catch((e) => Effect.succeed(failed(e.reason)))))
}))

// Sign-in with the GitHub App, and sign-out.
const SignInRoutes = HttpRouter.use(Effect.fn(function*(router) {
  const base = yield* baseUrl
  const config = yield* AppConfigRef
  const app = yield* GitHubApp
  const sessions = yield* Sessions
  const org = config.org
  yield* router.add("GET", "/auth/signin", () =>
    Effect.gen(function*() {
      const credentials = yield* app.credentials
      if (credentials === null) return failed("Sign-in is not set up yet.")
      const state = randomBytes(16).toString("hex")
      const url = new URL("https://github.com/login/oauth/authorize")
      url.searchParams.set("client_id", credentials.clientId)
      url.searchParams.set("redirect_uri", `${base}/auth/callback`)
      url.searchParams.set("state", state)
      return withState(HttpServerResponse.redirect(url), state)
    }).pipe(Effect.catch((e) => Effect.succeed(failed(e.reason)))))

  yield* router.add("GET", "/auth/callback", (request) =>
    Effect.gen(function*() {
      const code = query(request, "code")
      if (code === null || !stateMatches(request)) {
        return failed("The sign-in link expired. Try again.")
      }
      const login = yield* app.signIn(code)
      const session = yield* sessions.create(login, org)
      if (session === null) {
        return page(
          "Not a member",
          `<h1>Members of ${escape(org)} only</h1><p>${escape(login)} is not a member of the
<code>${escape(org)}</code> GitHub organization.</p>`
        )
      }
      return HttpServerResponse.redirect("/").pipe(
        HttpServerResponse.setCookieUnsafe(COOKIE, session.id, {
          httpOnly: true,
          secure: true,
          sameSite: "lax",
          path: "/",
          maxAge: `${session.maxAgeDays} days`
        }),
        HttpServerResponse.expireCookieUnsafe(STATE_COOKIE, { path: "/" })
      )
    }).pipe(Effect.catch((e) => Effect.succeed(failed(e.reason)))))

  yield* router.add("POST", "/auth/signout", (request) =>
    Effect.gen(function*() {
      const id = request.cookies[COOKIE]
      if (id !== undefined) yield* sessions.end(id)
      return HttpServerResponse.redirect("/", { status: 303 }).pipe(
        HttpServerResponse.expireCookieUnsafe(COOKIE, { path: "/" })
      )
    }).pipe(Effect.catch((e) => Effect.succeed(failed(e.reason)))))
}))

export const AuthRoutes = Layer.merge(SetupRoutes, SignInRoutes)

export const signInPage = (org: string) =>
  page(
    "Golem 2 PR dashboard",
    `<h1>Golem 2 PR dashboard</h1><p>Sign in with GitHub. Members of the <code>${
      escape(org)
    }</code> organization can open the dashboard.</p><p><a class="button" href="/auth/signin">Sign in with GitHub</a></p>`
  )
