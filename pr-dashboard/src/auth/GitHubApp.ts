import { Context, Effect, Layer, Schema } from "effect"
import { HttpClient, HttpClientRequest, HttpClientResponse } from "effect/http"
import { createPrivateKey, createSign } from "node:crypto"
import { AppCredentials } from "../domain/AppCredentials.ts"
import { Store } from "../store/Store.ts"

// The golemcloud GitHub App: its credentials, installation tokens for API reads, and user sign-in.

export class GitHubAppError
  extends Schema.TaggedError<GitHubAppError, { readonly brand: unique symbol }>()(
    "GitHubAppError",
    { reason: Schema.String }
  )
{}

const Conversion = Schema.Struct({
  id: Schema.Int,
  slug: Schema.String,
  client_id: Schema.String,
  client_secret: Schema.String,
  webhook_secret: Schema.String,
  pem: Schema.String
})
const Installations = Schema.Array(
  Schema.Struct({ id: Schema.Int, account: Schema.Struct({ login: Schema.String }) })
)
const InstallationToken = Schema.Struct({ token: Schema.String, expires_at: Schema.String })
const UserToken = Schema.Struct({
  access_token: Schema.optional(Schema.String),
  error: Schema.optional(Schema.String)
})
const User = Schema.Struct({ login: Schema.String })

const base64url = (data: string | Buffer) => Buffer.from(data).toString("base64url")

// A 9-minute JWT signed with the app's private key, which authenticates the app itself.
const appJwt = (app: AppCredentials) => {
  const now = Math.floor(Date.now() / 1000)
  const header = base64url(JSON.stringify({ alg: "RS256", typ: "JWT" }))
  const payload = base64url(JSON.stringify({ iat: now - 60, exp: now + 540, iss: String(app.id) }))
  const signature = createSign("RSA-SHA256")
    .update(`${header}.${payload}`)
    .sign(createPrivateKey(app.pem))
  return `${header}.${payload}.${base64url(signature)}`
}

type Api = HttpClient.HttpClient

const failWith = (cause: { readonly message: string }) =>
  cause instanceof GitHubAppError ? cause : new GitHubAppError({ reason: cause.message })

// A new token of the app's installation on the org, which lasts an hour.
const newInstallationToken = (api: Api, app: AppCredentials, org: string) =>
  Effect.gen(function*() {
    const appApi = api.pipe(
      HttpClient.mapRequest(HttpClientRequest.bearerToken(appJwt(app))),
      HttpClient.filterStatusOk
    )
    const installations = yield* appApi.get("/app/installations").pipe(
      Effect.flatMap(HttpClientResponse.schemaBodyJson(Installations))
    )
    const installation = installations.find((i) => i.account.login === org)
    if (installation === undefined) {
      return yield* new GitHubAppError({ reason: `the GitHub App is not installed on ${org}` })
    }
    return yield* HttpClientRequest.post(
      `/app/installations/${installation.id}/access_tokens`
    ).pipe(appApi.execute, Effect.flatMap(HttpClientResponse.schemaBodyJson(InstallationToken)))
  }).pipe(Effect.mapError(failWith))

// Exchanges the OAuth code for a user token, reads the user's login with it, and drops the token.
const userLogin = (http: Api, api: Api, app: AppCredentials, code: string) =>
  Effect.gen(function*() {
    const response = yield* HttpClientRequest.post(
      "https://github.com/login/oauth/access_token"
    ).pipe(
      HttpClientRequest.acceptJson,
      HttpClientRequest.bodyUrlParams({
        client_id: app.clientId,
        client_secret: app.clientSecret,
        code
      }),
      http.execute,
      Effect.flatMap(HttpClientResponse.schemaBodyJson(UserToken))
    )
    if (response.access_token === undefined) {
      return yield* new GitHubAppError({ reason: response.error ?? "no access token" })
    }
    const user = yield* api.execute(
      HttpClientRequest.get("/user").pipe(HttpClientRequest.bearerToken(response.access_token))
    ).pipe(
      Effect.flatMap(HttpClientResponse.filterStatusOk),
      Effect.flatMap(HttpClientResponse.schemaBodyJson(User))
    )
    return user.login
  }).pipe(Effect.mapError(failWith))

export class GitHubApp extends Context.Service<GitHubApp, {
  // Null until the app is created through /setup.
  readonly credentials: Effect.Effect<AppCredentials | null, GitHubAppError>
  // Exchanges the code GitHub returns after the manifest flow and stores the app's credentials.
  completeManifest(code: string): Effect.Effect<AppCredentials, GitHubAppError>
  // A token of the app's installation on the org, cached until shortly before it expires.
  installationToken(org: string): Effect.Effect<string, GitHubAppError>
  // The GitHub login of the user who authorized the app with this OAuth code.
  signIn(code: string): Effect.Effect<string, GitHubAppError>
  // Whether the login is a member of the org.
  isMember(login: string, org: string): Effect.Effect<boolean, GitHubAppError>
}>()("pr-dashboard/auth/GitHubApp") {
  static readonly layer = Layer.effect(
    GitHubApp,
    Effect.gen(function*() {
      const store = yield* Store
      const http = yield* HttpClient.HttpClient
      const api = http.pipe(
        HttpClient.mapRequest((request) =>
          request.pipe(
            HttpClientRequest.prependUrl("https://api.github.com"),
            HttpClientRequest.setHeader("user-agent", "golem-pr-dashboard"),
            HttpClientRequest.acceptJson
          )
        )
      )
      const fail = (cause: { readonly message: string }) =>
        new GitHubAppError({ reason: cause.message })

      const credentials = store.appCredentials.pipe(Effect.mapError(fail))
      const required = credentials.pipe(
        Effect.filterOrFail(
          (app): app is AppCredentials => app !== null,
          () => new GitHubAppError({ reason: "the GitHub App is not set up yet" })
        )
      )

      const completeManifest = (code: string) =>
        HttpClientRequest.post(`/app-manifests/${encodeURIComponent(code)}/conversions`).pipe(
          api.execute,
          Effect.flatMap(HttpClientResponse.filterStatusOk),
          Effect.flatMap(HttpClientResponse.schemaBodyJson(Conversion)),
          Effect.map((c): AppCredentials => ({
            id: c.id,
            slug: c.slug,
            clientId: c.client_id,
            clientSecret: c.client_secret,
            webhookSecret: c.webhook_secret,
            pem: c.pem
          })),
          Effect.tap((app) => store.putAppCredentials(app)),
          Effect.mapError(fail)
        )

      let cached: { readonly token: string; readonly expiresAt: number } | null = null
      const installationToken = (org: string) =>
        Effect.gen(function*() {
          if (cached !== null && cached.expiresAt - Date.now() > 5 * 60_000) return cached.token
          const fresh = yield* newInstallationToken(api, yield* required, org)
          cached = { token: fresh.token, expiresAt: Date.parse(fresh.expires_at) }
          return fresh.token
        })

      const signIn = (code: string) =>
        Effect.flatMap(required, (app) => userLogin(http, api, app, code))

      // GitHub answers 204 for a member and 404 for anyone else. Any other status, such as a rate
      // limit or a 5xx, fails: callers delete sessions and tokens on "not a member", so a GitHub
      // hiccup must not count as one. Asking with the installation token means the dashboard never
      // keeps a user's own token.
      const isMember = (login: string, org: string) =>
        installationToken(org).pipe(
          Effect.flatMap((token) =>
            api.execute(
              HttpClientRequest.get(
                `/orgs/${encodeURIComponent(org)}/members/${encodeURIComponent(login)}`
              ).pipe(HttpClientRequest.bearerToken(token))
            ).pipe(Effect.mapError(fail))
          ),
          Effect.flatMap((response) =>
            response.status === 204 || response.status === 404
              ? Effect.succeed(response.status === 204)
              : Effect.fail(
                new GitHubAppError({ reason: `membership check answered ${response.status}` })
              )
          )
        )

      return GitHubApp.of({ credentials, completeManifest, installationToken, signIn, isMember })
    })
  )
}
