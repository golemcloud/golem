// Run against both local production builds. See brandkit.md for setup.
const { chromium } = require("playwright");
const { readdirSync, readFileSync } = require("node:fs");
const { resolve } = require("node:path");
const assert = require("node:assert/strict");

const marketing = "http://127.0.0.1:4391";
const learn = "http://127.0.0.1:3091";
const widths = [390, 1440, 768, 320];
const expectedLearn = process.env.LEARN_ORIGIN || "https://learn.golem.cloud";
const destinations = new Set();
const rows = ".aligned-row, main ol:has(> li > strong + span)";

function html(dir) {
  return readdirSync(resolve(__dirname, dir), { recursive: true })
    .filter((file) => file.endsWith(".html"))
    .map((file) => file.replaceAll("\\", "/"));
}

const sitePages = html("../dist").map((file) => marketing + "/" + file.replace(/index\.html$/, ""));
const articles = html("../../docs/.next/server/app")
  .filter((file) => /^(next|v\d+\.\d+)[./]/.test(file))
  .map((file) => learn + "/" + file.slice(0, -5));
assert(sitePages.includes(marketing + "/") && articles.length, "Build both sites first");
assert.deepEqual(
  readFileSync(resolve(__dirname, "../src/assets/logo/golem-horizontal-black.svg")),
  readFileSync(resolve(__dirname, "../../docs/public/golem-horizontal-black.svg")),
  "Learn and marketing must publish the same SVG"
);

// Start a fresh comparison when a grid wraps or becomes a single column.
function checkAlignment(selector) {
  for (const grid of document.querySelectorAll(selector)) {
    let previousLeft = Infinity;
    const tops = new Map();
    for (const item of grid.children) {
      const { left } = item.getBoundingClientRect();
      if (left <= previousLeft) tops.clear();
      previousLeft = left;
      const cells = item.querySelectorAll(
        ":scope > :is(h2,h3,strong,span,p,a,figure), .offer-topline > *, .offer-price, .offer-features li"
      );
      for (const [index, cell] of cells.entries()) {
        const top = cell.getBoundingClientRect().top;
        if (tops.has(index) && Math.abs(top - tops.get(index)) > 1) {
          return `${grid.className} — ${cell.textContent.trim().slice(0, 40)} is off by ${Math.round(top - tops.get(index))}px`;
        }
        tops.set(index, top);
      }
    }
  }
}

async function collectLearnLinks(page, url) {
  const hrefs = await page.locator("a[href]").evaluateAll((links) => links.map((a) => a.href));
  for (const href of hrefs) {
    const target = new URL(href);
    if (!/^(learn\.golem\.cloud|golem-learn-pr-\d+\.vercel\.app)$/.test(target.hostname)) continue;
    assert.equal(target.origin, expectedLearn, `${url} links to ${href}`);
    destinations.add(target.pathname + target.search + target.hash);
  }
}

async function checkLearnLinks(page) {
  assert(destinations.has("/v1.6/workloads#personal-apps"), "Missing personal apps destination");
  for (const path of destinations) {
    const [route, id] = path.split("#");
    const response = await page.goto(learn + route);
    assert(response?.ok(), `Broken Learn link: ${path}`);
    if (id) {
      assert(
        await page.evaluate((id) => !!document.getElementById(id), decodeURIComponent(id)),
        `Missing Learn anchor: ${path}`
      );
    }
  }
  console.log(`Checked ${destinations.size} Learn destinations from ${expectedLearn}`);
}

async function check(page, url) {
  const response = await page.goto(url);
  assert(response.ok(), `${response.status()} at ${url}`);
  if (url.startsWith(marketing)) await collectLearnLinks(page, url);
  if (url === learn + "/v1.6/spending-tracker") {
    const setup = await page.locator("pre").first().textContent();
    assert(
      setup.includes(`base=${expectedLearn}/examples/tracker`),
      "Tracker downloads must use the same Learn build"
    );
  }
  if (url === marketing + "/") {
    assert(
      (await page.locator("#instruction").textContent()).includes(
        expectedLearn + "/v1.6/spending-tracker"
      )
    );
    const links = await page
      .locator("header nav a, footer a")
      .evaluateAll((anchors) => anchors.map((a) => a.href));
    for (const path of [
      "use-cases",
      "cloud",
      "about",
      "careers",
      "legal",
      "blog",
      "search",
      "tags",
    ]) {
      assert(sitePages.includes(marketing + "/" + path + "/"), "Missing page " + path);
      assert(
        links.some((href) => href.replace(/\/$/, "") === marketing + "/" + path),
        "Missing homepage link to " + path
      );
    }
    for (const path of ["use-cases", "cloud"]) {
      assert.equal(await page.locator(`header nav a[href="/${path}/"]`).count(), 1);
    }
  }
  const hasRows = await page.locator(rows).count();
  for (const width of hasRows ? [...widths, 601, 721, 761, 891, 1024, 1130, 1611] : widths) {
    await page.setViewportSize({ width, height: 900 });
    const problem = await page.evaluate(() => {
      const style = getComputedStyle(document.body);
      const logo = document.querySelector("header img[alt=Golem]");
      if (!logo?.naturalWidth || !logo.currentSrc.includes("golem-horizontal-black")) return "logo";
      if (style.backgroundColor !== "rgb(250, 249, 244)") return "paper";
      if (!style.fontFamily.includes("Helvetica Neue")) return "font";
      if (document.documentElement.scrollWidth > innerWidth + 1) return "horizontal overflow";
    });
    if (hasRows) {
      const offset = await page.evaluate(checkAlignment, rows);
      assert(!offset, `${url} at ${width}px — ${offset}`);
    }
    if (problem) {
      console.error(`${url} at ${width}px — ${problem}`);
      process.exitCode = 1;
    }
  }
}

async function run() {
  const browser = await chromium.launch({ headless: true });
  try {
    // Test server-rendered HTML and CSS without analytics, hydration or link prefetches.
    const context = await browser.newContext({ javaScriptEnabled: false });
    await context.route("**/*", (route) => {
      const { origin } = new URL(route.request().url());
      return origin === learn || origin === marketing ? route.continue() : route.abort();
    });
    const pages = [...sitePages, ...articles].values();
    await Promise.all(
      Array.from({ length: 4 }, async () => {
        const page = await context.newPage();
        for (const url of pages) await check(page, url);
      })
    );
    await checkLearnLinks(await context.newPage());
    console.log(
      `Checked ${sitePages.length} marketing and ${articles.length} Learn pages at ${widths.join(", ")}px`
    );
  } finally {
    await browser.close();
  }
}

run().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
