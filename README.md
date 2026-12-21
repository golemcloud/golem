<p align="center">
  <a href="https://golem.cloud/"><img src="website/public/golem-cloud-card.png" width="600" alt="Golem — A cloud for every app, whoever wrote it."></a>
</p>

**Golem is an application cloud for apps, services and AI agents.** Build with durable actors and functions. Golem runs them in lightweight WebAssembly VMs and recovers interrupted work. You set the permissions. The runtime enforces them, even when you don’t trust the code.

[Quickstart](https://learn.golem.cloud/v1.6/quickstart) · [Build a spending tracker](https://learn.golem.cloud/v1.6/spending-tracker) · [Use cases](https://golem.cloud/use-cases/) · [Documentation](https://learn.golem.cloud/)

## How it works

Take a spending tracker. A [function](https://learn.golem.cloud/v1.6/concepts/tools) handles the HTTP request. Each household has a [durable actor](https://learn.golem.cloud/v1.6/concepts/agents) that keeps its transaction history.

- **Control what code can do.** Give an AI-written importer read access to a bank statement and deny outbound HTTP. If the importer tries to upload the statement, [Golem blocks the request](https://learn.golem.cloud/v1.6/concepts/permissions).
- **Recover interrupted work.** If a server fails halfway through a report, the actor [resumes using recorded results](https://learn.golem.cloud/v1.6/concepts/durable-execution), including the exchange rate it already looked up.
- **Scale to zero.** Different households can import statements in parallel. Idle actors release compute and retain their state, so a small app can often skip a separate database.

The same model works for a check-in app you need for one afternoon or an [AI workflow](https://learn.golem.cloud/v1.6/concepts/harnesses) that waits days for human approval.

## Try it locally

[Install Golem 1.6.5 and your language toolchain](https://learn.golem.cloud/v1.6/quickstart#before-you-start). The TypeScript example below needs Node.js 24.11 or later and npm 11.6.2 or later. The quickstart also covers Effect TypeScript, Rust, Scala, MoonBit and Go.

Start the local server in one terminal.

```sh
golem server run
```

The first start downloads built-in tools and plugins. Wait for `Golem server is ready`, then create a counter and call it twice in a second terminal.

```sh
golem new --template ts --yes counter-example
cd counter-example
golem build
golem deploy --yes
golem actor invoke 'CounterAgent("my-counter")' increment
golem actor invoke 'CounterAgent("my-counter")' increment
```

The calls return `1` and `2`. Stop the server with Ctrl+C, restart it with `golem server run` using the same data directory, then repeat just the last command. The counter returns `3`.

`CounterAgent` is the actor type declared by the template. The [terminology guide](https://learn.golem.cloud/v1.6/terminology) explains why the CLI and SDKs still use `agent` and `tool` in some places.

## Deploy an app

Run Golem locally, [host it yourself](https://learn.golem.cloud/v1.6/deploy) or try [Golem Cloud](https://golem.cloud/cloud/), the managed service in Developer Preview.

## Develop Golem

The [contribution guide](CONTRIBUTING.md) explains how to build Golem from source. For the development branch, use the [unreleased documentation](https://learn.golem.cloud/next/).

- [Learn source and authoring guide](docs/README.md) · [Docs workflow](.github/workflows/docs.yaml)
- [Website source and preview guide](website/README.md)
- [License](LICENSE)
