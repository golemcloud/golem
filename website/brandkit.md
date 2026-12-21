# Golem website brand kit

The homepage pairs a hand-drawn Golem with a working app. It feels like a carefully printed page that you can use. Carry that combination of warmth and precision from the first impression to the API reference.

## Build the page

1. **Set the frame.** Center a 95% canvas up to 1320px. Use one-pixel rules, small crosses at structural intersections and generous space inside the edges. Below 720px leave 12px outside each rail. Align elements before adding borders.
2. **Give the reader a way in.** A 10px orange square opens a short uppercase mono label. Follow with one clear heading, a brief lead and the next action. Let the next section answer the question the first one raises.
3. **Show the product.** Prefer working examples, sequences and labelled comparisons. Keep diagrams meaningful without color. A protector is always the Golem from the logo. Use the original square-cutout horizontal SVG on light surfaces. Never invert a silhouette to manufacture that mark.
4. **Use contrast sparingly.** Reserve saturated orange for a decision, a small marker or a change of state. Use ink on orange. Dark panels can focus attention on a system diagram or code. Avoid glows and stacks of floating panels.
5. **Keep the task in charge.** A product page can fill the frame. Prose sits in a centered reading column. Learn can use up to 1440px for two navigation rails and the article. Keep its search, version and theme controls visible or reachable from the mobile menu. Use the breadcrumb as its label.

## Align the row

Whenever two or more items sit side by side, align the first lines of their headings. Align the first lines of their body copy on a second shared line. Give corresponding actions a common baseline. Break the grid only to draw attention to something specific.

Edit parallel headings together. If one wraps, try a shorter phrase that keeps the meaning. Let the tallest heading in each row determine where every body starts, so a change in screen width or font cannot stagger the copy. Once the items stack, let each heading take only the space it needs.

## Working values

| Role                  | Light     | Dark      |
| --------------------- | --------- | --------- |
| Page                  | `#faf9f4` | `#201f1c` |
| Ink                   | `#211f19` | `#faf9f3` |
| Secondary text        | `#595851` | `#c2c1b9` |
| Hairline              | `#dcdad1` | `#46443f` |
| Link or selected text | `#ba3e0d` | `#fcaf81` |
| Action and marker     | `#ff6428` | `#ff6428` |

- Set Helvetica Neue, Helvetica, Arial, sans-serif. Use medium weight, balanced display lines and tight tracking (−0.065em at hero size). Georgia italic can finish a short thought. Keep article headings looser and code literal.
- Start with 16px body type and 1.55–1.7 line height. Use 18–21px for a lead. Use system mono at 11–12px with 0.07em tracking for labels. Keep mono out of paragraphs except for identifiers.
- Use a solid ink header action, orange primary action and outlined secondary action. Use 7px corners, 52px standard height and 42px compact height on desktop. Underline links inside prose. Give keyboard focus a visible contrasting outline.
- On narrow screens collapse the menu at 860px and stack comparisons before text pinches. Let code and tables scroll within their own bounds. Keep reading order, theme choice and version status intact.

## Review a change

Scan across each row at the headings, then again at the first line of body copy. Narrow the screen until one heading wraps. Check that the bodies and actions still line up before the layout stacks.

Check that primary destinations still have direct links in the header and that the footer lists the rest of the site. A teaser on the homepage should lead to the complete page. Follow links across the two sites. From a Netlify PR preview, each Learn link should open the same PR’s Learn preview at the intended section. From production, it should open learn.golem.cloud.

Compare the homepage with the page at desktop, tablet and phone widths. Skim just the labels and headings. Check the logo, rails, text measure, first action and footer. Tab through controls, open the menu, run a search and inspect the results. In Learn also switch version and theme, read a table and switch a language tab. Inspect actual screenshots alongside overflow checks. A clean build cannot tell you when two pages look unrelated.

The [audit](brand-audit.md) records the starting point. Marketing uses [global styles](src/styles/global.css) and [the homepage](src/styles/next.css). Learn applies the same values in [its theme](../docs/src/styles/globals.css) and [root layout](../docs/src/app/layout.tsx).

### Repeat the route sweep

Build both projects first. From `website/`, serve the static output with `python3 -m http.server 4391 --bind 127.0.0.1 --directory dist`. In a separate terminal in `docs/`, run `bun run start --hostname 127.0.0.1 --port 3091`.

Run `node scripts/brand-qa.cjs` from `website/` with Playwright and Chromium installed. To keep the browser tools outside the application dependencies, use a temporary install.

```sh
tools=$(mktemp -d)
npm install --prefix "$tools" playwright
"$tools/node_modules/.bin/playwright" install chromium
NODE_PATH="$tools/node_modules" node scripts/brand-qa.cjs
```

The check reads both build directories. It opens every marketing and versioned Learn page in headless Chromium at 320, 390, 768 and 1440px. It checks the server-rendered page, SVG, font, background and document width. It checks aligned rows at extra widths near the breakpoints and verifies each distinct Learn destination and section ID against the local build. Follow up with the visual and interactive review above with JavaScript enabled.

To check the preview links locally, build marketing with `CONTEXT=deploy-preview REVIEW_ID=123 npm run build`. Run the same check with `LEARN_ORIGIN=https://golem-learn-pr-123.vercel.app`. Both servers still run locally. The Vercel alias is published only for same-repository PRs after the docs workflow succeeds.

### Browser tabs and shared links

Use the white Golem on solid black for the favicon. A transparent background loses the white shape on light browser tabs. Keep the SVG, PNG, multi-size ICO and Apple touch icon in `public/` in sync.

The default 1200 × 630 card pairs the homepage headline and guardian with the original light-background wordmark. Keep the headline clear of the illustration and legible at half size. With the same Playwright setup, run `NODE_PATH="$tools/node_modules" node scripts/share-card.cjs` from `website/` to render `public/golem-cloud-card.png`. Check the result before committing it. Each post needs its own short `description` in frontmatter. Use `image` for a dedicated article cover.
