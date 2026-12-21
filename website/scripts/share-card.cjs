const { chromium } = require("playwright");
const { resolve } = require("node:path");
const { readFileSync } = require("node:fs");

function asset(path, type) {
  const data = readFileSync(resolve(__dirname, "../src/assets", path));
  return `data:image/${type};base64,${data.toString("base64")}`;
}

async function render() {
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 1200, height: 630 } });
    await page.setContent(`<!doctype html>
      <style>
        body { margin: 0; background: #faf9f4; color: #211f19; }
        main { position: absolute; inset: 44px 52px; border: 1px solid #dcdad1; }
        .logo { position: absolute; left: 48px; top: 56px; width: 196px; }
        .guardian { position: absolute; right: 0; width: 548px; top: 38px; mix-blend-mode: multiply; }
        h1 { position: absolute; left: 46px; top: 167px; margin: 0;
          font: 500 96px/1.01 "Helvetica Neue", Helvetica, Arial, sans-serif; letter-spacing: -.053em; }
        em { font: italic 70px/1.22 Georgia, serif; letter-spacing: -.053em; }
        i { position: absolute; width: 9px; height: 9px; background: #ff6428; translate: -50% -50%; }
      </style>
      <main>
        <img class="guardian" src="${asset("home/guardian.png", "png")}" />
        <img class="logo" src="${asset("logo/golem-horizontal-black.svg", "svg+xml")}" />
        <h1>A cloud for<br>every app,<br><em>whoever wrote it.</em></h1>
        <i></i><i style="left:100%"></i><i style="top:100%"></i><i style="inset:100%"></i>
      </main>`);
    await page.evaluate(() => Promise.all(Array.from(document.images, (image) => image.decode())));
    await page.screenshot({ path: resolve(__dirname, "../public/golem-cloud-card.png") });
  } finally {
    await browser.close();
  }
}

render();
