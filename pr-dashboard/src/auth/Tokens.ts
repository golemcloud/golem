import { Context, Effect, Layer, Schema } from "effect"
import { createHash, randomBytes } from "node:crypto"
import { type ApiToken, Store } from "../store/Store.ts"
import { GitHubApp } from "./GitHubApp.ts"

// API tokens let agents call the MCP endpoint as the member who created them. The store keeps only
// a SHA-256 hash, so a token is shown once. Like a session, a token checks its owner's org
// membership again when the last check is older than an hour; leaving the org deletes the tokens.

const PREFIX = "prdash_"
const RECHECK_MS = 60 * 60 * 1000

export class TokenError
  extends Schema.TaggedError<TokenError, { readonly brand: unique symbol }>()("TokenError", {
    reason: Schema.String
  })
{}

const hashOf = (token: string) => createHash("sha256").update(token).digest("hex")

// The token in an "Authorization: Bearer <token>" header, or null.
const bearer = (authorization: string | undefined) => {
  const match = authorization?.match(/^Bearer\s+(\S+)$/i)
  const token = match?.[1]
  return token?.startsWith(PREFIX) === true ? token : null
}

export class Tokens extends Context.Service<Tokens, {
  // Creates a token and returns its secret value, which is not stored.
  create(login: string, name: string): Effect.Effect<string, TokenError>
  list(login: string): Effect.Effect<ReadonlyArray<ApiToken>, TokenError>
  revoke(login: string, id: string): Effect.Effect<void, TokenError>
  // The login that owns the bearer token in the header, or null.
  caller(authorization: string | undefined, org: string): Effect.Effect<string | null, TokenError>
}>()("pr-dashboard/auth/Tokens") {
  static readonly layer = Layer.effect(
    Tokens,
    Effect.gen(function*() {
      const store = yield* Store
      const app = yield* GitHubApp
      const fail = (cause: { readonly reason: string }) => new TokenError({ reason: cause.reason })

      const create = (login: string, name: string) =>
        Effect.gen(function*() {
          const token = PREFIX + randomBytes(32).toString("base64url")
          const now = new Date().toISOString()
          const id = randomBytes(8).toString("hex")
          yield* store.putToken(
            { id, login, name, createdAt: now, lastUsedAt: null, checkedAt: now },
            hashOf(token)
          )
          return token
        }).pipe(Effect.mapError(fail))

      const caller = (authorization: string | undefined, org: string) =>
        Effect.gen(function*() {
          const token = bearer(authorization)
          if (token === null) return null
          const stored = yield* store.tokenByHash(hashOf(token))
          if (stored === null) return null
          const now = new Date().toISOString()
          if (Date.now() - Date.parse(stored.checkedAt) < RECHECK_MS) {
            yield* store.touchToken(stored.id, now, stored.checkedAt)
            return stored.login
          }
          if (!(yield* app.isMember(stored.login, org))) {
            yield* store.deleteTokensOf(stored.login)
            return null
          }
          yield* store.touchToken(stored.id, now, now)
          return stored.login
        }).pipe(Effect.mapError(fail))

      return Tokens.of({
        create,
        list: (login) => store.tokens(login).pipe(Effect.mapError(fail)),
        revoke: (login, id) => store.deleteToken(login, id).pipe(Effect.mapError(fail)),
        caller
      })
    })
  )
}
