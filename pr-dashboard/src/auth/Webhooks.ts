import { Schema } from "effect"
import { createHmac, timingSafeEqual } from "node:crypto"

// Signature checks and the parts of webhook payloads the sync needs. A webhook only says what
// changed; the sync then reads that item from the API, so stored state never comes from a payload.

const equal = (a: string, b: string) => {
  const x = Buffer.from(a)
  const y = Buffer.from(b)
  return x.length === y.length && timingSafeEqual(x, y)
}

const hmac = (secret: string, body: string) =>
  createHmac("sha256", secret).update(body).digest("hex")

// GitHub sends "sha256=<hex HMAC of the raw body>" in X-Hub-Signature-256.
export const verifyGitHub = (secret: string, body: string, header: string | undefined) =>
  header !== undefined && equal(header, `sha256=${hmac(secret, body)}`)

// Linear sends the hex HMAC of the raw body in Linear-Signature, and a webhookTimestamp in the
// signed body that must be within a minute of now.
export const verifyLinear = (
  secret: string,
  body: string,
  header: string | undefined,
  now: number
) => {
  if (header === undefined || !equal(header, hmac(secret, body))) return false
  const timestamp = (JSON.parse(body) as { webhookTimestamp?: unknown }).webhookTimestamp
  return typeof timestamp === "number" && Math.abs(now - timestamp) <= 60_000
}

const Repo = Schema.Struct({ name: Schema.String, owner: Schema.Struct({ login: Schema.String }) })
const Numbered = Schema.Struct({ number: Schema.Int })

// Every event the app subscribes to carries the repository and, depending on the event, the pull
// request, the issue a comment is on, or the check suite with its pull requests.
const GitHubEvent = Schema.Struct({
  repository: Schema.optional(Repo),
  pull_request: Schema.optional(Numbered),
  issue: Schema.optional(
    Schema.Struct({ number: Schema.Int, pull_request: Schema.optional(Schema.Unknown) })
  ),
  check_suite: Schema.optional(Schema.Struct({ pull_requests: Schema.Array(Numbered) }))
})

// The keys, such as "golem#4845", of the watched pull requests a GitHub event is about.
export const gitHubPrKeys = (
  body: string,
  org: string,
  repositories: ReadonlyArray<string>
): Array<string> => {
  const event = Schema.decodeOption(Schema.fromJsonString(GitHubEvent))(body)
  if (event._tag === "None") return []
  const { repository, pull_request, issue, check_suite } = event.value
  if (repository === undefined || repository.owner.login !== org) return []
  if (!repositories.includes(repository.name)) return []
  const numbers = [
    pull_request?.number,
    issue?.pull_request === undefined ? undefined : issue.number,
    ...(check_suite?.pull_requests ?? []).map((p) => p.number)
  ].filter((n): n is number => n !== undefined)
  return [...new Set(numbers)].map((n) => `${repository.name}#${n}`)
}
