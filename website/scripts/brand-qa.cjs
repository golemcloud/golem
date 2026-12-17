// Run against both local production builds. See brandkit.md for setup.
const { chromium } = require("playwright");
const { readdirSync, readFileSync } = require("node:fs");
const { resolve } = require("node:path");
const assert = require("node:assert/strict");

const marketing = "http://127.0.0.1:4391";
const learn = "http://127.0.0.1:3091";
const widths = [390, 1440, 768, 320];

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

async function check(page, url) {
  const response = await page.goto(url);
  assert(response.ok(), `${response.status()} at ${url}`);
  if (url === marketing + "/") {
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
  for (const width of widths) {
    await page.setViewportSize({ width, height: 900 });
    const problem = await page.evaluate(() => {
      const style = getComputedStyle(document.body);
      const logo = document.querySelector("header img[alt=Golem]");
      if (!logo?.naturalWidth || !logo.currentSrc.includes("golem-horizontal-black")) return "logo";
      if (style.backgroundColor !== "rgb(250, 249, 244)") return "paper";
      if (!style.fontFamily.includes("Helvetica Neue")) return "font";
      if (document.documentElement.scrollWidth > innerWidth + 1) return "horizontal overflow";
    });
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
