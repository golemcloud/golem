---
name: deploy-to-golem-cloud
description: Build for Golem Cloud, test locally, or deploy to Golem Cloud. Use for Golem apps, actors, functions, routers and golem.yaml.
---

# Golem Cloud

Golem is an open-source application cloud. Durable execution lets simple code survive failures and scale to zero compute mid-job without losing progress. Runtime-enforced permissions constrain even AI-written code. Golem Cloud manages the servers.

[Learn](https://learn.golem.cloud/v1.6) · [Docs index](https://golem.cloud/llms.txt) · [Source](https://github.com/golemcloud/golem) (match the release tag)

## Compose before provisioning

- **Actor** — stateful object with methods, private memory and files in a durable WebAssembly VM. Use one stable ID per independent entity.
- **Function** — stateless work in a fresh sandbox per call.
- **Router** — dispatch HTTP or serve static assets. Actor methods can expose routes directly.

### Services you can often omit

- Database → actor memory or embedded SQLite (TypeScript, Effect, Rust). Consider shared storage for cross-actor queries.
- Queue → updates to one actor queue automatically.
- Scheduler → [schedule a call](https://learn.golem.cloud/v1.6/concepts/communication) on another actor.
- Worker pool → trigger a job actor and return its ID.
- Workflow → await a durable promise in one method. Complete it from outside the waiting actor.
- Web server → router plus request functions.
- Execution sandbox → restrict files, network and tools via permission cards. Defaults are broad.
- File storage → actor filesystem.
- Cache → pure read-only methods can return cached results.

In-flight writes can repeat. Use provider-enforced idempotency keys.

## Build locally

Check `golem --version` (full [binary](https://github.com/golemcloud/golem/releases), 1.6.x ≥1.6.5), SDK pins and [toolchains](https://learn.golem.cloud/v1.6/develop/setup).

- `ts` TypeScript / `effect` Effect — Node ≥24.11, npm ≥11.6.2
- `rust` — Rust 1.99.1, Cargo, `wasm32-wasip2`
- `scala` — Scala.js, sbt, JDK ≥17
- `moonbit` — MoonBit RC1 with matching core. `go` — CLI downloads patched Go. Both use `wasm-tools` ≥1.227.1.

Reuse the project or run `golem new --template ts --yes myapp`. Work beside the root `golem.yaml`. Consult generated `AGENTS.md` and relevant `.agents/skills/`. Preserve actor names, IDs and literal `agents`/`tools` keys. Disable unused default shells per environment with `tools: { defaults: [] }`.

Run `golem server run` separately, then `golem -L deploy` (includes build). Test the TS starter with `golem -L actor invoke 'CounterAgent("test")' increment`.

## Deploy to [managed Cloud](https://learn.golem.cloud/v1.6/deploy/golem-cloud)

Build-only requests stop locally. Use disposable data in [Developer Preview](https://golem.cloud/cloud/). Verify owner, app, Git version and `server: cloud` under `environments.cloud`. For HTTP configure `httpApi.deployments.cloud` with a unique `subdomain` and intended `agents` mounts. Authenticate visitors and authorize record access.

1. `golem -C account get` — verify identity via GitHub sign-in. Scope `GOLEM_AUTH_TOKEN` to trusted Cloud commands.
2. `golem -C deploy --plan` can create app/environment records. Review grants, components and routes. Replan if only grants appear.
3. `golem -C deploy` — apply reviewed changes. Existing actors retain their revision by default. Reset discards state.
4. `golem -C component list` — verify, then test the reported URL or a fresh actor. Report target, revision and result.
