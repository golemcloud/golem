import type { APIRoute } from "astro";
import { learn, urls } from "../data/site";
import { publicOrigin } from "../deployment";

export const GET: APIRoute = ({ site }) => {
  const origin = publicOrigin(site!).origin;
  return new Response(
    `# Golem

> Golem is an application cloud for apps, services and AI workflows, built on a WebAssembly runtime. Run it locally, host it yourself or use Golem Cloud, the managed service.

Use an actor for state that must survive restarts, such as a household budget or a conversation. Use a function for an independent job, such as handling an HTTP request. Put work that must recover in a durable actor method. Golem enforces permissions outside the application. Set explicit grants and review default shell bindings before running untrusted code.

These guides target Golem 1.6.5. Use \`golem actor\` and \`golem function\` for the commands listed as \`agent\` and \`tool\` in help. In TypeScript SDK 2.0.5 use \`defineActor\` and \`functionDefinition\`. Check an existing project's SDK version first. Keep declared actor names and manifest keys such as \`agents\` and \`tools\` unchanged.

## Start here

- [Golem Cloud agent skill](${origin}${urls.skill}): Build for Golem, test locally and deploy to managed Golem Cloud.
- [How Golem works](${learn}/what-is-golem): Trace a request from a browser to an actor and back.
- [Quickstart](${urls.quickstart}): Run a counter locally and recover its state after a restart.
- [Build a spending tracker](${urls.tracker}): Build a TypeScript app, block an upload and update code without losing transactions.
- [Names in the CLI and SDK](${learn}/terminology): Map actors, functions and harnesses to version-specific identifiers.

## Design an app

- [Actors](${learn}/concepts/agents): Choose an identity and decide which state belongs together.
- [Functions](${learn}/concepts/tools): Compare request handlers and functions with a command interface.
- [Permissions](${learn}/concepts/permissions): Limit access to files, network destinations and other components.
- [Durable execution](${learn}/concepts/durable-execution): Understand replay, recorded results and external side effects.
- [AI harnesses](${learn}/concepts/harnesses): Run model calls and controlled actions inside an actor.
- [Workloads](${learn}/workloads): Choose a design for personal apps, distributed services and AI workflows.

## Build and deploy

- [Application development](${learn}/develop): Create a project, build components and review a deployment.
- [HTTP routers](${learn}/invoke/making-custom-apis/http-routers): Expose request handlers as an HTTP API.
- [Application manifest](${learn}/app-manifest): Configure components and environments in golem.yaml.
- [CLI reference](${learn}/cli): Find commands and flags.
- [Hosting options](${learn}/deploy): Compare local, self-hosted and managed deployments.
- [Golem Cloud](${origin}/cloud/): Check Developer Preview limits and planned pricing before choosing a workload.

## Optional

- [Use cases](${origin}/use-cases/): See examples of applications and their trust boundaries.
- [Golem source](${urls.github}): Explore the runtime, SDKs and CLI.
- [Releases](${urls.releases}): Check version-specific changes and downloads.
`,
    { headers: { "Content-Type": "text/plain; charset=utf-8" } }
  );
};
