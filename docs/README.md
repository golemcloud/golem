# Golem Learn

[learn.golem.cloud](https://learn.golem.cloud/) is the versioned documentation site for Golem. It uses Next.js, Nextra and Bun. The [marketing site](../website/README.md) builds separately.

## Run locally

Install [Bun](https://bun.sh/) and run these commands from `docs/`.

```sh
bun install --frozen-lockfile
bun run dev --port 3001
```

Open [localhost:3001](http://localhost:3001). The root redirects to the current release.

## Edit a guide

1. Choose a version in [src/content](src/content/). Use [v1.6](src/content/v1.6/) for the current release and [next](src/content/next/) for unreleased behavior. [versions.ts](src/lib/versions.ts) defines the supported versions and the default.
2. Edit the MDX file for the route. For example, [v1.6/quickstart.mdx](src/content/v1.6/quickstart.mdx) renders at [the v1.6 quickstart](https://learn.golem.cloud/v1.6/quickstart).
3. Add new pages to the directory’s [`_meta.js`](src/content/v1.6/_meta.js). Include the version in internal page links, such as `/v1.6/quickstart`. Assets in [public](public/) use paths from the site root.
4. Run `bun run check-links` and inspect the page, navigation and examples in the version you changed.

The REST API reference and how-to guides in `next` are generated. For API changes, run `cargo make generate-openapi` from the repository root to regenerate the [OpenAPI spec](../openapi/golem-service.yaml) and reference pages from the services. For how-to guides, edit the [skill catalog](../golem-skills/skills/) and run `cargo make generate-docs-skills`.

## Check and publish

Follow the [SDK preparation instructions](AGENTS.md) before running `bun run build:check`. Run `bun run build` for the production site and Pagefind search index.

The [Docs workflow](../.github/workflows/docs.yaml) checks changes and publishes eligible pull request previews to Vercel. The matching Netlify website preview links to that Learn preview. After a merge that changes Learn, check the production version at [learn.golem.cloud](https://learn.golem.cloud/).
