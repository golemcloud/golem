import { Context, Effect, Layer, Schema } from "effect"
import { HttpServerRequest } from "effect/http"
import { randomBytes } from "node:crypto"
import { Store } from "../store/Store.ts"
import { GitHubApp } from "./GitHubApp.ts"

// Sessions of people who signed in with GitHub. A session lasts 30 days, and org membership is
// checked again when the last check is older than an hour, so leaving the org ends access soon.

export const COOKIE = "prdash_session"
const SESSION_DAYS = 30
const RECHECK_MS = 60 * 60 * 1000

export class SessionError
  extends Schema.TaggedError<SessionError, { readonly brand: unique symbol }>()("SessionError", {
    reason: Schema.String
  })
{}

export class Sessions extends Context.Service<Sessions, {
  // Starts a session for a member of the org; null when the login is not a member.
  create(
    login: string,
    org: string
  ): Effect.Effect<{ id: string; maxAgeDays: number } | null, SessionError>
  // The signed-in login of the current request, or null.
  readonly viewer: (
    org: string
  ) => Effect.Effect<string | null, SessionError, HttpServerRequest.HttpServerRequest>
  end(id: string): Effect.Effect<void, SessionError>
}>()("pr-dashboard/auth/Sessions") {
  static readonly layer = Layer.effect(
    Sessions,
    Effect.gen(function*() {
      const store = yield* Store
      const app = yield* GitHubApp
      const fail = (cause: { readonly reason: string }) =>
        new SessionError({ reason: cause.reason })
      const days = (n: number) => new Date(Date.now() + n * 86_400_000).toISOString()

      const create = (login: string, org: string) =>
        Effect.gen(function*() {
          if (!(yield* app.isMember(login, org))) return null
          const id = randomBytes(32).toString("base64url")
          const now = new Date().toISOString()
          yield* store.putSession({ id, login, checkedAt: now, expiresAt: days(SESSION_DAYS) })
          return { id, maxAgeDays: SESSION_DAYS }
        }).pipe(Effect.mapError(fail))

      const viewer = (org: string) =>
        Effect.gen(function*() {
          const request = yield* HttpServerRequest.HttpServerRequest
          const id = request.cookies[COOKIE]
          if (id === undefined) return null
          const session = yield* store.session(id)
          if (session === null || Date.parse(session.expiresAt) < Date.now()) return null
          if (Date.now() - Date.parse(session.checkedAt) < RECHECK_MS) return session.login
          if (!(yield* app.isMember(session.login, org))) {
            yield* store.deleteSession(id)
            return null
          }
          yield* store.putSession({ ...session, checkedAt: new Date().toISOString() })
          return session.login
        }).pipe(Effect.mapError(fail))

      const end = (id: string) => store.deleteSession(id).pipe(Effect.mapError(fail))

      return Sessions.of({ create, viewer, end })
    })
  )
}
