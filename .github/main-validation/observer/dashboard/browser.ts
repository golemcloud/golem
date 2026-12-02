/// <reference lib="dom" />
import { afterEach, beforeEach, expect, test } from "bun:test"
import { rm } from "node:fs/promises"
import { resolve } from "node:path"
import { chromium } from "playwright"
import type { Browser, Page } from "playwright"
import { observation, run, scratch, summary } from "../test-helpers.ts"
import { publicRun } from "./model.ts"
import { handler } from "./server.ts"
import { Store } from "./store.ts"

let browser: Browser | undefined, server: Bun.Server<undefined> | undefined
let chrome: ReturnType<typeof Bun.spawn> | undefined
let page: Page, store: Store, directory: string
let responses: Array<{ status: number; encoding: string | null }>

beforeEach(async () => {
  directory = await scratch("dashboard-browser")
  store = await run(Store.open(directory))
  await run(store.update({ _tag: "Observation", run: publicRun(observation()) }))
  responses = []
  const handle = handler(store, "test-only-token")
  server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      const response = await handle(request)
      if (new URL(request.url).pathname === "/data.json") {
        responses.push({ status: response.status, encoding: response.headers.get("Content-Encoding") })
      }
      return response
    }
  })
  chrome = Bun.spawn([
    chromium.executablePath(),
    "--no-sandbox",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-dev-shm-usage",
    "--remote-debugging-port=0",
    `--user-data-dir=${directory}`,
    "about:blank"
  ], { stdout: "ignore", stderr: Bun.file(resolve(directory, "chromium.log")) })
  let endpoint = ""
  for (let attempt = 0; attempt < 200; attempt++) {
    const portFile = Bun.file(resolve(directory, "DevToolsActivePort"))
    const [port, path] = await portFile.exists() ? (await portFile.text()).split("\n") : []
    if (port && path) {
      endpoint = `ws://127.0.0.1:${port}${path}`
      break
    }
    await Bun.sleep(50)
  }
  if (!endpoint) throw new Error(await Bun.file(resolve(directory, "chromium.log")).text())
  // Default focus emulation keeps background tabs visible; retain native visibility instead.
  browser = await chromium.connectOverCDP(endpoint, { noDefaults: true })
  const context = browser.contexts()[0]!
  page = context.pages()[0]!
  page.setDefaultTimeout(10_000)
  const start = new Date("2030-01-01T00:00:00Z")
  await page.clock.install({ time: start })
  await page.clock.pauseAt(new Date(start.getTime() + 1000))
  await page.goto(server.url.toString())
  await page.locator(".analysis-summary").waitFor()
  await page.locator("#refresh:enabled").waitFor()
})

afterEach(async () => {
  await browser?.close()
  browser = undefined
  chrome?.kill()
  await chrome?.exited
  chrome = undefined
  await server?.stop(true)
  server = undefined
  await rm(directory, { recursive: true, force: true })
})

test("browser revalidates cached snapshots and displays changed data on the next poll", async () => {
  expect(responses).toEqual([{ status: 200, encoding: "gzip" }])
  expect(await page.locator(".analysis-summary").textContent()).toBe(summary)

  await page.getByRole("button", { name: "Refresh" }).click()
  await page.locator("#refresh:enabled").waitFor()
  expect(responses.map((response) => response.status)).toEqual([200, 304])
  expect(await page.locator(".analysis-summary").textContent()).toBe(summary)

  const value = observation(), updated = "The observer published a new analysis."
  await run(
    store.update({
      _tag: "Observation",
      run: publicRun({ ...value, analysis: { ...value.analysis, summary: updated } })
    })
  )
  await page.clock.fastForward(30_000)
  await page.getByText(updated, { exact: true }).waitFor()
  expect(responses).toEqual([
    { status: 200, encoding: "gzip" },
    { status: 304, encoding: null },
    { status: 200, encoding: "gzip" }
  ])
})

test("background tabs send no polls and immediately load missed updates when shown", async () => {
  const foreground = await page.context().newPage()
  await foreground.goto("about:blank")
  await foreground.bringToFront()
  await page.waitForFunction(() => document.hidden, undefined, { polling: 50 })

  await page.clock.fastForward(60_000)
  await page.evaluate(() => fetch("/healthz").then((response) => response.json()))
  expect(responses).toEqual([{ status: 200, encoding: "gzip" }])

  const value = observation(), updated = "Analysis published while this tab was hidden."
  await run(
    store.update({
      _tag: "Observation",
      run: publicRun({ ...value, analysis: { ...value.analysis, summary: updated } })
    })
  )
  await page.bringToFront()
  await page.waitForFunction(() => !document.hidden, undefined, { polling: 50 })
  await page.getByText(updated, { exact: true }).waitFor()
  expect(responses.map((response) => response.status)).toEqual([200, 200])
})
