import { createHmac } from "node:crypto"
import { describe, expect, it } from "vitest"
import { gitHubPrKeys, verifyGitHub, verifyLinear } from "../src/auth/Webhooks.ts"

const sign = (secret: string, body: string) =>
  createHmac("sha256", secret).update(body).digest("hex")

describe("verifyGitHub", () => {
  const body = `{"action":"opened"}`
  it("accepts the signature of the exact body and rejects any other", () => {
    expect(verifyGitHub("s3cret", body, `sha256=${sign("s3cret", body)}`)).toBe(true)
    expect(verifyGitHub("s3cret", body, sign("s3cret", body))).toBe(false)
    expect(verifyGitHub("other", body, `sha256=${sign("s3cret", body)}`)).toBe(false)
    expect(verifyGitHub("s3cret", `${body} `, `sha256=${sign("s3cret", body)}`)).toBe(false)
    expect(verifyGitHub("s3cret", body, undefined)).toBe(false)
  })
})

describe("verifyLinear", () => {
  const now = 1_765_000_000_000
  const body = (ts: number) => JSON.stringify({ type: "Issue", webhookTimestamp: ts })
  it("accepts a fresh signed body", () => {
    expect(verifyLinear("k", body(now - 30_000), sign("k", body(now - 30_000)), now)).toBe(true)
  })
  it("rejects a replayed body even when its signature is valid", () => {
    expect(verifyLinear("k", body(now - 61_000), sign("k", body(now - 61_000)), now)).toBe(false)
  })
  it("rejects a body signed with another secret or with a GitHub-style prefix", () => {
    expect(verifyLinear("k", body(now), sign("x", body(now)), now)).toBe(false)
    expect(verifyLinear("k", body(now), `sha256=${sign("k", body(now))}`, now)).toBe(false)
  })
})

describe("gitHubPrKeys", () => {
  const repository = { name: "golem", owner: { login: "golemcloud" } }
  const keys = (event: object) =>
    gitHubPrKeys(JSON.stringify({ repository, ...event }), "golemcloud", ["golem", "wasm-rquickjs"])

  it("names the PR of a PR, review or thread event", () => {
    expect(keys({ pull_request: { number: 4845 } })).toEqual(["golem#4845"])
  })
  it("names the PR of a comment on a PR, but not of a comment on an issue", () => {
    expect(keys({ issue: { number: 12, pull_request: { url: "x" } } })).toEqual(["golem#12"])
    expect(keys({ issue: { number: 13 } })).toEqual([])
  })
  it("names every PR of a check suite", () => {
    expect(keys({ check_suite: { pull_requests: [{ number: 1 }, { number: 2 }] } })).toEqual([
      "golem#1",
      "golem#2"
    ])
  })
  it("ignores unwatched repositories and other orgs", () => {
    const other = { repository: { name: "golem", owner: { login: "someone" } } }
    expect(
      gitHubPrKeys(JSON.stringify({ ...other, pull_request: { number: 1 } }), "golemcloud", [
        "golem"
      ])
    ).toEqual([])
    expect(
      gitHubPrKeys(
        JSON.stringify({
          repository: { name: "website", owner: { login: "golemcloud" } },
          pull_request: { number: 1 }
        }),
        "golemcloud",
        ["golem"]
      )
    ).toEqual([])
  })
})
