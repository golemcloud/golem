# Golem website

[**golem.cloud**](https://golem.cloud/) is a static Astro site. [Learn](../docs/README.md) lives in the same repository and deploys separately.

## Run locally

From this directory, use Node.js 22.12.0 or later and npm.

```sh
npm ci
npm run dev
```

Open [localhost:4321](http://localhost:4321). Run `npm run build` and then `npm run preview` to check the production output, including the Pagefind search index.

## Where to edit

- Start with the [brand kit](brandkit.md) and [visual audit](brand-audit.md) for layout, typography and responsive checks.
- Edit [homepage copy](src/data/next.ts) and [shared links and metadata](src/data/site.ts) in `src/data/`. The homepage route is [src/pages/index.astro](src/pages/index.astro).
- Find routes in [src/pages](src/pages/), shared UI in [src/components](src/components/), and blog posts in [src/content/blog](src/content/blog/).
- Check the [LLM index](src/pages/llms.txt.ts) and [social card](public/golem-cloud-card.png) when a message or destination changes.

Run `npm run format:check` to check source formatting and `npm run lint:md` to lint Markdown.

## Deployment and previews

Netlify builds from the `website/` directory and serves `dist/`. [netlify.toml](netlify.toml) pins Node.js and redirects `/next` to the homepage and `/post/*` to `/blog/*`.

On a Netlify deploy preview, [middleware](src/middleware.ts) uses the pull request number in `REVIEW_ID` to point Learn links, copied prompts and `/llms.txt` at the matching Vercel preview. Wait for the [Docs workflow](../.github/workflows/docs.yaml) to publish that preview before testing the links. Fork pull requests may lack a Learn preview.

Production links go to [learn.golem.cloud](https://learn.golem.cloud/). After a merge, check both domains and follow a link from the homepage into Learn.
