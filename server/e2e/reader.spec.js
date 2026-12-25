const { test, expect } = require("@playwright/test")
const fs = require("node:fs")
const path = require("node:path")

// IDs are written by e2e/seed.rb on every boot — read them lazily inside
// beforeAll (Playwright collects test files before the webServer has seeded).
let seed
test.beforeAll(() => {
  seed = JSON.parse(fs.readFileSync(path.join(__dirname, ".seed.json"), "utf8"))
})

async function signIn(page) {
  await page.goto("/session/new")
  await page.getByLabel("Email").fill("e2e@example.com")
  await page.getByLabel("Password").fill("e2e-password")
  await page.getByRole("button", { name: "Sign in" }).click()
  await expect(page).not.toHaveURL(/session\/new/)
}

async function openBook(page, id) {
  await page.goto(`/books/${id}/read`)
  // hideLoading() flips the `hidden` attribute once the book renders —
  // the one reliable "reader is interactive" signal.
  await expect(page.locator(".reader-loading")).toBeHidden({ timeout: 30_000 })
}

// The chrome bars auto-hide after a few seconds (AUTO_HIDE_MS); a tap in the
// middle tap zone toggles them back (onZoneTap). Needed before any click on
// top-bar buttons, which are translated off-viewport while hidden.
async function revealChrome(page) {
  const root = page.locator("#reader-root")
  const visible = await root.evaluate((el) => el.classList.contains("reader-chrome-visible"))
  if (!visible) {
    await page.mouse.click(400, 600)
    await expect(root).toHaveClass(/reader-chrome-visible/)
  }
}

test("fixed-layout book opens in the reader without JS errors", async ({ page }) => {
  const errors = []
  page.on("pageerror", (error) => errors.push(error))

  await signIn(page)
  await openBook(page, seed.fxlId)

  await expect(page.locator("foliate-view")).toBeVisible()
  await expect(page.locator(".reader-readout")).toHaveText(/\d+%/)
  expect(errors).toEqual([])
})

test("zoom mode shows the overlay, zoom steps apply, overlay turns pages; fit mode restores", async ({ page }) => {
  await signIn(page)
  await openBook(page, seed.fxlId)

  const root = page.locator("#reader-root")
  const controls = page.locator(".reader-fxl-controls")
  const readout = page.locator(".reader-readout")

  // Enter zoom mode from the settings sheet.
  await revealChrome(page)
  await page.getByRole("button", { name: "Display settings" }).click()
  await page.getByRole("button", { name: "Zoom", exact: true }).click()
  await expect(root).toHaveAttribute("data-page-mode", "zoom")
  await page.keyboard.press("Escape") // close the sheet — it sits above the overlay

  // The semi-transparent overlay is visible and stays so.
  await expect(controls).toBeVisible()

  // Zoom steps accumulate on top of the fit scale.
  await expect(root).toHaveAttribute("data-zoom-factor", "1")
  await page.locator(".reader-fxl-zoom .reader-fxl-btn").first().click() // zoom in
  await expect(root).toHaveAttribute("data-zoom-factor", "1.4")

  // The overlay's next-page button relocates the reader.
  await expect(readout).toHaveText(/\d+%/)
  const before = await readout.textContent()
  await page.locator(".reader-fxl-btn--next").click()
  await expect(readout).not.toHaveText(before)

  // Fit mode again: overlay hidden, zoom factor reset.
  await revealChrome(page)
  await page.getByRole("button", { name: "Display settings" }).click()
  await page.getByRole("button", { name: "Fit screen" }).click()
  await expect(root).toHaveAttribute("data-page-mode", "fit")
  await expect(root).toHaveAttribute("data-zoom-factor", "1")
  await page.keyboard.press("Escape")
  await expect(controls).toBeHidden()
})

test("reflowable book hides the page-mode settings row", async ({ page }) => {
  await signIn(page)
  await openBook(page, seed.reflowableId)

  await revealChrome(page)
  await page.getByRole("button", { name: "Display settings" }).click()
  await expect(page.locator('[data-reader-target="pageModeRow"]')).toBeHidden()
})

// -- A book that was replaced since the reader was last in it --------------

// The words on the screen: foliate-js keeps its pages in a closed shadow root,
// so they are taken from its own account of what is visible.
const wordsOnScreen = (page) => page.evaluate(() => {
  const root = document.querySelector("#reader-root")
  return window.Stimulus.getControllerForElementAndIdentifier(root, "reader").view.lastLocation.range.toString()
})

const savedPlace = async (page, id) => (await (await page.request.get(`/books/${id}/read/state`)).json()).web

test("a page of a replaced book is found again by its words, and is saved once the reader goes on", async ({ page }) => {
  await signIn(page)
  const before = await savedPlace(page, seed.movedId)
  await openBook(page, seed.movedId)

  expect(await wordsOnScreen(page)).toContain("Beta 6 begins.")
  await expect(page.locator(".reader-sync-toast")).not.toHaveClass(/is-open/)

  // Longer than the reader waits before it saves a page.
  await page.waitForTimeout(3000)
  expect(await savedPlace(page, seed.movedId)).toEqual(before)

  const saving = page.waitForRequest((request) => request.method() === "PUT" && request.url().endsWith("/read/position"))
  await page.keyboard.press("ArrowRight")
  await (await saving).response()
  expect((await savedPlace(page, seed.movedId)).cfi).not.toEqual(before.cfi)

  // From now on it is a place in the new file, and the book opens right there.
  const words = await wordsOnScreen(page)
  await openBook(page, seed.movedId)
  expect(await wordsOnScreen(page)).toBe(words)
})

test("a page that is gone opens about where it was, says so, and leaves the saved place alone", async ({ page }) => {
  await signIn(page)
  const before = await savedPlace(page, seed.shortenedId)
  await openBook(page, seed.shortenedId)

  await expect(page.locator(".reader-sync-toast")).toContainText("the page you were on is gone")
  // Where the chapter was: around the end of Alpha and the start of Gamma. A page
  // can hold only the end of a paragraph ("So ended Alpha 11.").
  expect(await wordsOnScreen(page)).toMatch(/(Alpha (9|1\d)|Gamma [0-2])\b/)
  await page.setViewportSize({ width: 700, height: 1000 }) // laid out again, not turned
  await page.waitForTimeout(3000)
  expect(await savedPlace(page, seed.shortenedId)).toEqual(before)
})

test("a place that names nothing in the file is no error", async ({ page }) => {
  await signIn(page)
  await openBook(page, seed.unknownId)

  await expect(page.locator(".reader-empty")).toHaveCount(0)
  expect(await wordsOnScreen(page)).toContain("Beta 6 begins.")
})

test("highlights of a replaced book are found again, the web's and the Kindle's, and stay one each", async ({ page }) => {
  await signIn(page)
  const file = page.waitForResponse((response) => response.url().endsWith("/read/file"))
  await openBook(page, seed.movedId)
  const version = (await file).headers()["x-file-sha256"]
  const rows = async () => (await page.request.get(`/books/${seed.movedId}/read/annotations?cfi_sha256=${version}`)).json()

  await expect.poll(async () => (await rows()).filter((row) => row.cfi).length).toBe(2)
  const all = await rows()
  expect(all).toHaveLength(3)
  expect(all.filter((row) => row.cfi).map((row) => [ row.source, row.content ]).sort())
    .toEqual([ [ "sidecar", "Beta 6 begins" ], [ "web", "Beta 6 begins" ] ])

  // The new place holds the very words.
  const marked = await page.evaluate(async (cfi) => {
    const view = window.Stimulus.getControllerForElementAndIdentifier(document.querySelector("#reader-root"), "reader").view
    const { index, anchor } = view.resolveNavigation(cfi)
    return anchor(await view.book.sections[index].createDocument()).toString()
  }, all.find((row) => row.source === "web" && row.cfi).cfi)
  expect(marked).toBe("Beta 6 begins")

  // The one whose words are gone is still in the list, only without a place.
  await revealChrome(page)
  await page.getByRole("button", { name: "Highlights and notes" }).click()
  await expect(page.locator(".reader-annotation-item")).toHaveCount(3)
  await expect(page.locator(".reader-annotation-item.is-unresolved")).toHaveText(/Words that nobody finds/)
})

test("a tap counts by where on the screen it is, on the first page of a chapter as on the last", async ({ page }) => {
  await signIn(page)
  await openBook(page, seed.movedId)
  const root = page.locator("#reader-root")
  const inView = (go) => page.evaluate((go) => {
    const view = window.Stimulus.getControllerForElementAndIdentifier(document.querySelector("#reader-root"), "reader").view
    return go === "first" ? view.goTo(2).then(() => null) : go === "last" ? view.renderer.goTo({ index: 2, anchor: 1 }) : null
  }, go)
  const tap = (x) => page.mouse.click(x, 600)

  for (const [ where, turn, back ] of [ [ "first", 700, 100 ], [ "last", 100, 700 ] ]) {
    await inView(where)
    const words = await wordsOnScreen(page)

    await tap(400)
    await expect(root).toHaveClass(/reader-chrome-visible/)
    await tap(400)
    await expect(root).not.toHaveClass(/reader-chrome-visible/)
    expect(await wordsOnScreen(page)).toBe(words)

    await tap(turn)
    await expect.poll(() => wordsOnScreen(page)).not.toBe(words)
    await page.waitForTimeout(300) // foliate-js goes nowhere for 100 ms after a turn
    await tap(back)
    await expect.poll(() => wordsOnScreen(page)).toBe(words)
    await page.waitForTimeout(300)
  }
})
