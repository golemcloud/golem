# Golem website design audit

The reference is the application cloud homepage at `/`. Compare the first screen, a working section and the last action. A reader who follows a link should recognize Golem before reading a word.

## Before the sweep

The production builds contain 140 marketing HTML files and 1,169 versioned Learn pages. The blog and tags account for 132 of the marketing files. Reviewing the templates catches repeated discrepancies that a check of the top navigation would miss.

| Surface                                 | Observed difference                                                                                                                                  | Change                                                                                                                                                                   |
| --------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Every secondary marketing page          | Black and amber gradient, small raster mark, translucent sticky bar, different navigation and CTA. Below 720px the main links disappear.             | Share the home header, menu, skip link, original SVG and framed page edges. Keep company and community links in a ruled footer.                                          |
| Cloud and use cases                     | Rounded dark panels float apart. Highlighted offers glow. The first screen gives equal visual weight to everything.                                  | Use a large introduction, aligned comparisons, rule lines and a single action accent. Make linked examples easy to scan.                                                 |
| About, careers and legal                | Body text, intro and headings have similar weight in a narrow dark column.                                                                           | Retain the reading measure. Set off the introduction and distinguish notices from ordinary prose.                                                                        |
| Blog, individual posts and tag listings | Small heavy titles, dim metadata, low-contrast tags and repeated list styles.                                                                        | Use the same editorial hierarchy and ruled lists. Keep code, media and tables inside the column.                                                                         |
| Search and marketing 404                | Pagefind brings its own white field. The error heading depends on white gradient text.                                                               | Style the loaded search controls and results. Use the same title and button rules on error pages.                                                                        |
| Learn, all versions                     | Dark by default, Inter, blue navigation, a different mascot silhouette, stock cards, cool grey footer. The version list opens toward the right edge. | Share the light palette, type and cutout logo. Keep an explicit dark preference, version context, sidebar, search and copy controls. Anchor the menu inward.             |
| Learn articles and reference            | Long headings compete with Copy page on phones. Tables, code, tabs, callouts and diagrams have independent treatments.                               | Give headings room, keep overflow local and preserve syntax and warning semantics. Match the landing pages, guides, generated reference, releases and missing-page view. |

The audit covers public HTML in `website/` and `docs/`. Console, hosted support, external destinations and the app a reader builds from a downloadable example have separate interfaces. Preserve the content of historical releases, posts and legal terms.

See the [brand kit](brandkit.md) for design decisions and the review procedure.

## Route coverage

The homepage used an in-page link for Use cases and put Cloud in a short footer. Both pages still existed, but visitors could miss them. The shared header now links directly to both pages. The full footer directory includes About, Careers, Legal, Search and Tags. The route check protects both the pages and their links.

The Use Cases page starts with disposable and personal apps. It covers distributed services, long-running processes, AI workflows, agents and existing web apps. The original seven topic anchors remain. Cloud leads with a managed application and an interactive example of scale to zero. The pricing section retains the Developer Preview conditions, resource model and FAQ.

## Visual verification

The layout sweep covered every built marketing and versioned Learn page at 320, 390, 768 and 1440px in headless Chromium. It found horizontal scrolling in the manifest examples across all releases and in the homepage prompt at 320px. Commands now scroll inside their panel and the prompt wraps at long URLs.

The separate screenshot review compared desktop and phone views of the homepage, each marketing template, the three Learn entry pages, the tracker, quickstart and manifest. A long quickstart breadcrumb clipped beside the copy control even when the document width passed. It now wraps. Additional checks covered the pricing FAQ, code, API tables, both error pages, the mobile menu, version selection, language tabs, light and dark reading, both search results and the footers.

Repeat the [route sweep](brandkit.md#repeat-the-route-sweep) after changes to either layout. Use screenshots with JavaScript enabled to assess alignment, hierarchy, contrast and controls.
