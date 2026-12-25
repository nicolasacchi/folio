import { Controller } from "@hotwired/stimulus"
import { Overlayer } from "foliate-overlayer"
import { Passages } from "passages"

// Hosts a <foliate-view> and wires it up to Folio's reading-position API,
// plus the Kindle-style reading chrome: tap zones, top/bottom overlay
// bars, TOC/search/annotations panels, settings sheet, and annotations
// (selection menu, highlight/underline overlays, popover, drawer).
const SAVE_DEBOUNCE_MS = 2000
const SEARCH_DEBOUNCE_MS = 350
const SELECTION_DEBOUNCE_MS = 120
const AUTO_HIDE_MS = 4000

// A tap that moved the pointer further than this before release is a
// swipe/drag, not a tap — see bindTapZone().
const TAP_DRAG_THRESHOLD_PX = 12
const LEFT_ZONE = 0.3
const RIGHT_ZONE = 0.7

// A byte-per-location estimate in the same ballpark as the Kindle
// firmware's own "locations" unit (there is no public exact constant;
// 150 bytes/location is the commonly cited approximation).
const BYTES_PER_LOCATION = 150

const SETTINGS_KEY = "folio.reader.settings"
const DEFAULT_SETTINGS = {
  fontSize: 100, // percent
  lineHeight: 1.5,
  margin: 24, // px, injected into the book's own document
  theme: "light", // light | sepia | dark
  flow: "paginated", // paginated | scrolled
  fontFamily: "publisher", // publisher | serif | sans | webfont keys
  justify: false,
  hyphenate: true,
  keepScreenOn: true,
  pageMode: "fit" // fit | zoom — fixed-layout books only (PDF/CBZ/fxl EPUB)
}

const PREFS_SAVE_DEBOUNCE_MS = 1000

// Literal stacks (not var(--serif)/var(--mono) — this is injected into the
// book's own cross-document iframe, same reasoning as THEMES above).
// "publisher" has no entry: buildContentCss() skips the override entirely
// and leaves the book's own stylesheet in charge of its font.
const FONT_FAMILY_STACKS = {
  serif: "Georgia, 'Iowan Old Style', 'Palatino Linotype', 'Book Antiqua', serif",
  sans: "ui-sans-serif, system-ui, -apple-system, 'Segoe UI', Roboto, Helvetica, Arial, sans-serif",
  literata: '"Literata", Georgia, "Iowan Old Style", "Palatino Linotype", serif',
  bitter: '"Bitter", Georgia, "Iowan Old Style", "Palatino Linotype", serif',
  garamond: '"EB Garamond", "Palatino Linotype", "Book Antiqua", Georgia, serif',
  atkinson: '"Atkinson Hyperlegible", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, Helvetica, Arial, sans-serif',
  opendyslexic: '"OpenDyslexic", ui-sans-serif, system-ui, -apple-system, "Segoe UI", Roboto, Helvetica, Arial, sans-serif'
}

// Lazy @font-face sources for webfont keys only (absolute same-origin URLs;
// relative would resolve against the section's blob: document).
const WEBFONT_FACES = {
  literata: [
    { file: "literata-regular.woff2", weight: 400, style: "normal" },
    { file: "literata-italic.woff2", weight: 400, style: "italic" },
    { file: "literata-700.woff2", weight: 700, style: "normal" },
    { file: "literata-700italic.woff2", weight: 700, style: "italic" }
  ],
  bitter: [
    { file: "bitter-regular.woff2", weight: 400, style: "normal" },
    { file: "bitter-italic.woff2", weight: 400, style: "italic" },
    { file: "bitter-700.woff2", weight: 700, style: "normal" },
    { file: "bitter-700italic.woff2", weight: 700, style: "italic" }
  ],
  garamond: [
    { file: "garamond-regular.woff2", weight: 400, style: "normal" },
    { file: "garamond-italic.woff2", weight: 400, style: "italic" },
    { file: "garamond-700.woff2", weight: 700, style: "normal" },
    { file: "garamond-700italic.woff2", weight: 700, style: "italic" }
  ],
  atkinson: [
    { file: "atkinson-regular.woff2", weight: 400, style: "normal" },
    { file: "atkinson-italic.woff2", weight: 400, style: "italic" },
    { file: "atkinson-700.woff2", weight: 700, style: "normal" },
    { file: "atkinson-700italic.woff2", weight: 700, style: "italic" }
  ],
  // OpenDyslexic ships no bold-italic face anywhere; browsers synthesize it.
  opendyslexic: [
    { file: "opendyslexic-regular.woff2", weight: 400, style: "normal" },
    { file: "opendyslexic-italic.woff2", weight: 400, style: "italic" },
    { file: "opendyslexic-700.woff2", weight: 700, style: "normal" }
  ]
}

const WEBFONT_FAMILY_NAMES = {
  literata: "Literata",
  bitter: "Bitter",
  garamond: "EB Garamond",
  atkinson: "Atkinson Hyperlegible",
  opendyslexic: "OpenDyslexic"
}

// Literal colors, not var(--token) — this CSS is injected into each
// section's own (cross-document, sandboxed-iframe) document via
// renderer.setStyles, which does not inherit our page's :root custom
// properties. Values mirror application.css's --paper/--ink tokens;
// "sepia" has no app-wide equivalent so it's defined only here.
const THEMES = {
  light: { background: "#f4efe3", color: "#221c12", link: "#b5442b" },
  sepia: { background: "#f2e6d0", color: "#3b2f1f", link: "#8a4b28" },
  dark: { background: "#171310", color: "#eae2cf", link: "#d97250" }
}

// Highlight colors offered by the selection menu — order and values mirror
// Annotation::COLORS server-side. Also literal (not var(--token)): these
// are handed to Overlayer.highlight/underline, which set them as raw SVG
// `fill`/`stroke` attributes inside each section's own sandboxed document,
// so they need to read reasonably on any of the three reader themes at
// once rather than being theme-reactive. Keep in sync with the
// `.reader-selection-dot--*` swatches in reader.css.
const HIGHLIGHT_COLORS = [ "yellow", "blue", "pink", "orange" ]
const COLOR_HEX = { yellow: "#f0c33c", blue: "#5a93d6", pink: "#e17ea6", orange: "#e2883f" }

// Selection text is capped before being sent as a highlight/note's
// `content` — long selections are unlikely to be useful excerpts and this
// keeps requests small.
const MAX_HIGHLIGHT_CONTENT_LENGTH = 1000

// How many highlights without a place in this file are looked for at one
// opening — see placeAnnotationsInBackground().
const MAX_LAZY_LOCATE_ROWS = 300

// Kindle-style "quick define": a fresh selection this short fetches its
// definition immediately (see maybeAutoLookup()) rather than waiting for
// an explicit "Look up" tap.
const LOOKUP_AUTO_MAX_WORDS = 2
const LOOKUP_AUTO_MAX_CHARS = 30

// Wikipedia panel is off until the user opts in once, per browser — see
// ensureWikipediaPane()/enableWikipedia().
const WIKIPEDIA_CONSENT_KEY = "folio.reader.wikipedia"

// -- Kindle sync (position context capture, open-time sync, live poll) --

// context.exact/before/after target lengths — see buildPositionContext().
// Raw text is walked a bit past each target (CONTEXT_WALK_SLACK) so that
// collapsing whitespace afterward still leaves roughly this many chars.
const CONTEXT_EXACT_CHARS = 150
const CONTEXT_BEFORE_CHARS = 100
const CONTEXT_AFTER_CHARS = 100
const CONTEXT_WALK_SLACK = 60

// How far below (open-time sync)/above (live poll) the Kindle's percent
// has to sit relative to the web position before we surface it — mirrors
// ReaderController::BACKWARD_SLACK_PERCENT server-side (a different
// direction/purpose, same order of magnitude to avoid noisy prompts for
// a percent-rounding wobble).
const SYNC_PERCENT_SLACK = 0.5

const LIVE_POLL_INTERVAL_MS = 30_000
const LIVE_POLL_MAX_FAILURES = 3
const SYNC_TOAST_AUTO_DISMISS_MS = 15_000

export default class extends Controller {
  static targets = [
    "viewport", "loading",
    "topBar", "bottomBar", "progressSlider", "readout",
    "backdrop",
    "tocPanel", "tocList",
    "searchPanel", "searchInput", "searchStatus", "searchResults",
    "settingsPanel", "fontSizeReadout", "lineHeightSlider", "lineHeightReadout",
    "marginSlider", "marginReadout", "themeButton", "flowButton",
    "fontButton", "justifyButton", "hyphenateButton",
    "pageModeRow", "pageModeButton", "fxlControls",
    "keepScreenOnRow", "keepScreenOnButton",
    "fullscreenButton",
    "selectionMenu",
    "annotationPopover", "annotationPopoverBody",
    "noteSheet", "noteTextarea",
    "annotationsPanel", "annotationsList",
    "lookupCard", "lookupTabDictionary", "lookupTabWikipedia",
    "lookupDictionaryPane", "lookupWikipediaPane",
    "syncBanner", "syncToast"
  ]
  static values = {
    fileUrl: String,
    filename: String,
    format: String,
    bookId: Number,
    positionUrl: String,
    annotationsUrl: String,
    lookupUrl: String,
    vocabUrl: String,
    stateUrl: String,
    bookLang: { type: String, default: "en" },
    csrfToken: String,
    preferencesUrl: String,
    serverPreferences: Object,
    // Which version of the book the page was made for, and the saved place in
    // it: a cfi (empty when it was saved in another version), the words of the
    // page { exact, before, after }, and how far into the book it was.
    fileSha256: String,
    cfi: String,
    context: Object,
    fraction: Number,
    textLength: Number,
    // "ocr" | "raw" | "none" — which BookFile variant this session is
    // reading (rendered by the server as data-reader-variant-value; see
    // BookFile#ocr_fresh?). Defaults to "none" so a page that doesn't set
    // the attribute (or an older cached page) behaves like any other
    // format rather than being mistaken for the raw scan below.
    variant: { type: String, default: "none" },
    // "" | "text" — which reader_positions row (scoped by [book_id, user_id,
    // variant]) this session reads/writes; see ReaderController#show. The
    // default keeps position saves on the shared "" row if the attribute
    // is ever missing (e.g. an older cached page).
    positionVariant: { type: String, default: "" }
  }

  connect() {
    this.pendingPosition = null
    this.saveTimer = null
    this.autoHideTimer = null
    this.searchDebounceTimer = null
    this.searchToken = 0
    this.sliderDragging = false
    this.boundDocs = new WeakSet()
    this.settings = this.loadSettings()

    // Annotations state — see the "-- Annotations --" section below.
    this.docIndex = new WeakMap()
    this.selectionBoundDocs = new WeakSet()
    this.selectionState = null
    this.selectionChangeTimer = null
    this.currentPopoverRow = null
    this.pendingNoteContext = null
    this.annotations = []
    this.annotationsById = new Map()
    this.annotationsByCfi = new Map()
    this.lazyLocateToken = 0

    // Dictionary/Wikipedia lookup card state — see the "-- Dictionary
    // lookup card --" section below.
    this.lookupState = null
    this.lookupToken = 0
    this.wikipediaToken = 0
    this.wikipediaEnabled = this.loadWikipediaConsent()

    // Kindle sync state — see the "-- Kindle sync --" section below.
    this.currentFraction = this.hasFractionValue ? this.fractionValue : 0
    this.kindleMtimeBaseline = null
    this.pollTimer = null
    this.pollFailures = 0
    this.syncToastTimer = null
    this.backwardPromptDismissed = false

    // Saved-place state — see the "-- Opening at the saved place --" section.
    this.forgetHeldPlace()

    // Screen Wake Lock state — see the "-- Wake lock --" section below.
    this.wakeLock = null

    // Fixed-layout page mode state — see the "-- Fixed-layout page mode --"
    // section below.
    this.zoomFactor = 1
    this.fxlPageSize = null

    this.onKeydown = this.onKeydown.bind(this)
    document.addEventListener("keydown", this.onKeydown)
    this.onFullscreenChange = this.onFullscreenChange.bind(this)
    document.addEventListener("fullscreenchange", this.onFullscreenChange)
    this.onReaderLookup = (event) => this.openLookupCard(event.detail)
    this.element.addEventListener("reader:lookup", this.onReaderLookup)
    this.onDocumentPointerDown = (event) => this.handleOutsideLookupPointerDown(event)
    document.addEventListener("pointerdown", this.onDocumentPointerDown)
    this.onVisibilityChange = () => this.handleVisibilityChange()
    document.addEventListener("visibilitychange", this.onVisibilityChange)
    // Reliable fallback for a real navigation-away (a `data-turbo="false"`
    // link, tab close, OS backgrounding a mobile tab/PWA) that discards the
    // whole document+JS realm before Stimulus's disconnect() (which only
    // fires on removal from a still-live document) ever gets a chance to
    // run — see flushPosition()'s keepalive fetch, which is what lets this
    // save actually complete after the page starts going away.
    this.onPageHide = () => this.flushPosition()
    window.addEventListener("pagehide", this.onPageHide)
    this.onWindowResize = this.onWindowResize.bind(this)
    window.addEventListener("resize", this.onWindowResize)
    this.onFxlWheel = this.onFxlWheel.bind(this)

    if (this.hasFullscreenButtonTarget) {
      this.fullscreenButtonTarget.hidden = !(document.fullscreenEnabled && this.element.requestFullscreen)
    }
    if (this.hasKeepScreenOnRowTarget) {
      this.keepScreenOnRowTarget.hidden = !("wakeLock" in navigator)
    }

    this.applyChromeTheme()
    this.renderSettingsUI()
    this.bindTapZone(this.viewportTarget)
    this.open()
  }

  disconnect() {
    document.removeEventListener("keydown", this.onKeydown)
    document.removeEventListener("fullscreenchange", this.onFullscreenChange)
    this.element.removeEventListener("reader:lookup", this.onReaderLookup)
    document.removeEventListener("pointerdown", this.onDocumentPointerDown)
    document.removeEventListener("visibilitychange", this.onVisibilityChange)
    window.removeEventListener("pagehide", this.onPageHide)
    window.removeEventListener("resize", this.onWindowResize)
    this.unbindFxlWheel()
    this.clearAutoHide()
    this.clearLivePoll()
    if (this.saveTimer) clearTimeout(this.saveTimer)
    if (this.searchDebounceTimer) clearTimeout(this.searchDebounceTimer)
    if (this.selectionChangeTimer) clearTimeout(this.selectionChangeTimer)
    if (this.syncToastTimer) clearTimeout(this.syncToastTimer)
    this.lazyLocateToken += 1 // abort any in-flight background clippings-locate pass
    this.lookupToken += 1 // abort any in-flight /lookup fetch
    this.wikipediaToken += 1 // abort any in-flight Wikipedia fetch
    this.releaseWakeLock()
    this.flushPosition()
  }

  // -- Opening the book --------------------------------------------------

  async open() {
    try {
      this.showLoading()
      const response = await fetch(this.fileUrlValue)
      if (!response.ok) throw new Error(`fetch ${this.fileUrlValue} -> ${response.status}`)
      // The page can be older than the file it gets (an open tab, a cached
      // page); every place saved from here on is one in this file.
      this.fileSha256 = response.headers.get("X-File-Sha256") || this.fileSha256Value
      const blob = await response.blob()
      const file = new File([ blob ], this.filenameValue || "book")

      // Importing registers the <foliate-view> custom element as a
      // side effect (view.js: `customElements.define('foliate-view', View)`).
      await import("foliate-view")

      this.view = document.createElement("foliate-view")
      this.viewportTarget.replaceChildren(this.view)

      // Each section renders in its own sandboxed iframe/document, which
      // never bubbles click/pointer events to this page — so tap zones
      // and text-selection handling need fresh listeners bound directly
      // inside every new document.
      this.view.addEventListener("load", (event) => {
        const { doc, index } = event.detail
        this.docIndex.set(doc, index)
        this.bindDocTapZone(doc)
        this.bindDocSelection(doc)
        this.captureFxlPageSize(doc)
      })

      await this.view.open(file)
      this.applyFlow()
      this.applyContentStyles()
      this.applyPageMode()
      this.view.addEventListener("relocate", (event) => this.onRelocate(event))
      // The view's own event does not say why the page changed. This one does,
      // and comes after it.
      this.view.renderer.addEventListener("relocate", (event) => this.onPageChange(event.detail.reason))
      this.view.addEventListener("draw-annotation", (event) => this.onDrawAnnotation(event))
      this.view.addEventListener("show-annotation", (event) => this.onShowAnnotation(event))
      // Fires once a section's overlayer is ready to draw into — see the
      // long comment on redrawAnnotations() for why this (rather than
      // drawing straight from the 'load' handler above) is required.
      this.view.addEventListener("create-overlay", () => this.redrawAnnotations())

      await this.openSavedPlace()

      this.populateToc()
      this.loadAnnotations() // not awaited — runs in the background, doesn't delay first paint
      this.hideLoading()

      this.syncWithKindleOnOpen() // not awaited — background banner/auto-jump, doesn't delay first paint
      this.armLivePoll()
      this.acquireWakeLock() // not awaited — best-effort, never blocks first paint
    } catch (error) {
      console.error("[reader] failed to open book", error)
      this.showError()
    }
  }

  retry() {
    this.view?.close?.()
    this.view = null
    this.boundDocs = new WeakSet()
    this.selectionBoundDocs = new WeakSet()
    this.docIndex = new WeakMap()
    this.lazyLocateToken += 1
    this.annotations = []
    this.annotationsById = new Map()
    this.annotationsByCfi = new Map()
    this.forgetHeldPlace()
    this.open()
  }

  // -- Opening at the saved place -----------------------------------------
  //
  // The book may have been replaced since the place was saved. Its cfi then
  // names another place in the new file, or none, so the page is found by its
  // words before anything is shown. When those are gone too, the book opens
  // about as far in as it was. Neither is saved over the place until the reader
  // goes somewhere: the guess may be wrong, and the page around the words that
  // were found begins a little before them, so that a book replaced again and
  // again would slip back a page each time it is opened.

  async openSavedPlace() {
    const cfi = this.fileSha256 === this.fileSha256Value ? this.cfiValue : ""
    if (cfi && await this.openAt(cfi)) return

    this.placeHeld = Boolean(this.contextValue.exact || this.cfiValue)
    const page = this.contextValue.exact && await this.findSavedPage()
    if (!(page && await this.openAt(page))) {
      const fraction = this.hasFractionValue ? this.fractionValue : 0
      if (!(fraction > 0 && await this.openAt({ fraction }))) await this.view.init({ showTextStart: true })
      if (this.placeHeld) {
        this.showSyncToast({ message: "This book has changed, and the page you were on is gone. It was about here." })
      }
    }
    this.placeShown = true
  }

  // False when the book has no such place.
  async openAt(target) {
    const place = this.view.resolveNavigation(target)
    if (!this.view.book.sections[place?.index]) return false
    try {
      await this.view.init({ lastLocation: target })
      return true
    } catch (error) {
      console.warn("[reader] the saved place is not in this file", error)
      return false
    }
  }

  async findSavedPage() {
    try {
      const passages = await this.readPassages()
      const page = passages.findPage(this.contextValue, this.fractionValue)
      return page && this.view.getCFI(page.index, page.range)
    } catch (error) {
      console.error("[reader] failed to look for the saved page", error)
      return null
    }
  }

  // The words of the whole book, read once and kept while there is something
  // to look for (see placeAnnotationsInBackground()).
  readPassages() {
    this.passages ||= Passages.read(this.view.book.sections)
    return this.passages
  }

  // "anchor" is the page being laid out again (a font arrived, the window
  // changed); everything else is the reader going somewhere.
  onPageChange(reason) {
    if (!this.placeHeld || !this.placeShown || reason === "anchor") return
    this.placeHeld = false
    this.queuePosition(this.heldPosition)
  }

  forgetHeldPlace() {
    this.placeHeld = false // the page the book opened at is not saved
    this.placeShown = false // and it is on the screen by now
    this.heldPosition = null
    this.passages = null
  }

  // -- Tap zones: left/right ~30% pages, the middle toggles chrome -------

  bindTapZone(target) {
    let startX = 0
    let startY = 0
    let dragDistance = 0

    const onDown = (event) => {
      startX = event.clientX
      startY = event.clientY
      dragDistance = 0
    }
    const onMove = (event) => {
      dragDistance = Math.max(dragDistance, Math.hypot(event.clientX - startX, event.clientY - startY))
    }
    // A plain click (not pointerup) so a link's own click handler — which
    // runs first on the same document and calls preventDefault — has
    // already had a chance to consume the tap before we see it.
    const onClick = (event) => {
      if (dragDistance > TAP_DRAG_THRESHOLD_PX) return
      if (event.defaultPrevented) return

      const isDocument = target.nodeType === Node.DOCUMENT_NODE
      const selection = isDocument ? target.defaultView?.getSelection?.() : target.ownerDocument?.getSelection?.()
      if (selection && !selection.isCollapsed) return

      // Authoritative check for "this tap landed on an existing highlight/
      // underline", independent of listener registration order: ours binds
      // on the view's 'load' event (see open(), above), while foliate-js's
      // own overlay hit-test listener binds later, on 'create-overlay' (see
      // View#createOverlayer in view.js) — so on the *first* tap of a given
      // highlight, isAnnotationPopoverOpen() below would still be judging
      // the previous tap, not this one, and we'd turn the page right before
      // foliate-js's own (later-run) listener opens the popover underneath
      // it. Overlayer#hitTest (overlayer.js) is public API built for
      // exactly this, so ask it directly instead of relying on ordering.
      if (isDocument && this.tappedAnnotation(target, event)) return

      const ratio = this.tapRatio(target, event)
      if (ratio !== null) this.onZoneTap(ratio)
    }

    target.addEventListener("pointerdown", onDown, { passive: true })
    target.addEventListener("pointermove", onMove, { passive: true })
    target.addEventListener("click", onClick)
  }

  // Where on the screen a tap was: 0 at the left edge of the reader, 1 at the
  // right. A section's own document is no measure of that: its frame is as wide
  // as all the pages of the chapter side by side, and most of it is off screen
  // (a page of a fixed-layout book is scaled instead).
  tapRatio(target, event) {
    const reader = this.viewportTarget.getBoundingClientRect()
    if (!reader.width) return null
    const frame = target.nodeType === Node.DOCUMENT_NODE ? target.defaultView?.frameElement : null
    let x = event.clientX
    if (frame) {
      const rect = frame.getBoundingClientRect()
      x = rect.left + x * rect.width / target.defaultView.innerWidth
    }
    return (x - reader.left) / reader.width
  }

  bindDocTapZone(doc) {
    if (!doc || this.boundDocs.has(doc)) return
    this.boundDocs.add(doc)
    this.bindTapZone(doc)
  }

  // doc's current overlayer (once foliate-js has created one for it — see
  // the 'create-overlay' comment above) exposes hitTest({x, y}); a
  // MouseEvent's own .x/.y are standard aliases for clientX/clientY, so it
  // can be passed straight through, same as foliate-js's own call. Also
  // (harmlessly) swallows a tap on a live search-result marker, which has
  // no popover of its own to protect — an acceptable trade-off against
  // duplicating view.js's private SEARCH_PREFIX check here.
  tappedAnnotation(doc, event) {
    const section = this.view?.renderer?.getContents().find((content) => content.doc === doc)
    const [ value ] = section?.overlayer?.hitTest(event) || []
    return Boolean(value)
  }

  onZoneTap(ratio) {
    // A tap that lands on an existing highlight/underline also reaches
    // View's own overlay hit-test listener (bound after ours — see the
    // 'show-annotation' handler below), which opens the popover; treat an
    // already-open popover as "this tap was about the annotation" and
    // swallow it here rather than also turning the page underneath it.
    // (tappedAnnotation() above already stops *this* tap from acting on the
    // page; this covers a *subsequent* tap while that popover is still up.)
    if (this.isAnnotationPopoverOpen()) {
      this.closeAnnotationPopover()
      return
    }
    // Same swallow-the-tap treatment as the annotation popover above: a tap
    // while the lookup card is showing dismisses it (and the selection menu
    // it's attached to) rather than also turning the page underneath it.
    if (this.isLookupCardOpen()) {
      this.closeLookupCard()
      this.hideSelectionMenu()
      return
    }
    if (ratio < LEFT_ZONE) this.prevPage()
    else if (ratio > RIGHT_ZONE) this.nextPage()
    else this.toggleChrome()
  }

  prevPage() {
    this.view?.goLeft()
  }

  nextPage() {
    this.view?.goRight()
  }

  onKeydown(event) {
    if (event.key === "Escape") {
      if (this.hasOpenPanel()) {
        this.closePanels()
        return
      }
      if (this.isLookupCardOpen()) {
        this.closeLookupCard()
        return
      }
      if (this.isAnnotationPopoverOpen()) {
        this.closeAnnotationPopover()
        return
      }
      if (this.isSelectionMenuOpen()) {
        this.hideSelectionMenu()
        return
      }
      if (this.isSyncToastOpen()) {
        this.closeSyncToast()
        return
      }
      if (this.isSyncBannerOpen()) {
        this.dismissSyncBanner(this.syncBannerTarget.dataset.syncBannerKind)
        return
      }
    }

    // Don't steal keys from the search input, note textarea, etc. — Escape
    // above still closes panels while typing; only page-turn navigation is
    // skipped here.
    const el = event.target
    if (el && (el.isContentEditable || el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.tagName === "SELECT")) return

    if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return
    if (!this.view) return

    if (event.key === "ArrowLeft") {
      event.preventDefault()
      this.prevPage()
    } else if (event.key === "ArrowRight" || event.key === " ") {
      event.preventDefault()
      this.nextPage()
    }
  }

  // -- Chrome (top/bottom overlay bars) -----------------------------------

  showChrome() {
    this.element.classList.add("reader-chrome-visible")
    this.scheduleAutoHide()
  }

  hideChrome() {
    if (this.hasOpenPanel()) return
    this.element.classList.remove("reader-chrome-visible")
    this.clearAutoHide()
  }

  toggleChrome() {
    if (this.element.classList.contains("reader-chrome-visible")) this.hideChrome()
    else this.showChrome()
  }

  scheduleAutoHide() {
    this.clearAutoHide()
    this.autoHideTimer = setTimeout(() => this.hideChrome(), AUTO_HIDE_MS)
  }

  clearAutoHide() {
    if (this.autoHideTimer) clearTimeout(this.autoHideTimer)
    this.autoHideTimer = null
  }

  // -- Panels: TOC drawer, search drawer, annotations drawer, settings
  //    sheet, note sheet ---------------------------------------------------

  panelElements() {
    return [
      this.tocPanelTarget, this.searchPanelTarget, this.settingsPanelTarget,
      this.annotationsPanelTarget, this.noteSheetTarget
    ]
  }

  hasOpenPanel() {
    return this.element.classList.contains("reader-panel-open")
  }

  openPanel(panelTarget) {
    for (const panel of this.panelElements()) {
      panel.classList.toggle("is-open", panel === panelTarget)
    }
    this.backdropTarget.classList.add("is-open")
    this.element.classList.add("reader-panel-open")
    this.hideSelectionMenu()
    this.closeAnnotationPopover()
    this.closeLookupCard()
    this.closeSyncBanner()
    this.closeSyncToast()
    this.showChrome()
    this.clearAutoHide()
  }

  closePanels() {
    for (const panel of this.panelElements()) {
      panel.classList.remove("is-open")
    }
    this.backdropTarget.classList.remove("is-open")
    this.element.classList.remove("reader-panel-open")
    this.pendingNoteContext = null
    this.searchToken += 1
    this.view?.clearSearch()
    this.scheduleAutoHide()
  }

  // -- TOC ------------------------------------------------------------

  openToc() {
    this.populateToc()
    this.openPanel(this.tocPanelTarget)
  }

  populateToc() {
    if (!this.hasTocListTarget) return
    this.tocListTarget.replaceChildren()
    const toc = this.view?.book?.toc
    if (!toc || !toc.length) {
      const empty = document.createElement("p")
      empty.className = "reader-empty-note"
      empty.textContent = "No table of contents."
      this.tocListTarget.append(empty)
      return
    }
    this.tocListTarget.append(this.buildTocList(toc))
  }

  buildTocList(items) {
    const ul = document.createElement("ul")
    ul.className = "reader-toc-tree"
    for (const item of items) {
      const li = document.createElement("li")
      const a = document.createElement("a")
      a.href = "#"
      a.textContent = item.label?.trim() || "Untitled"
      a.dataset.tocId = item.id
      a.dataset.href = item.href
      a.setAttribute("data-action", "click->reader#goToTocItem")
      li.append(a)
      if (item.subitems?.length) li.append(this.buildTocList(item.subitems))
      ul.append(li)
    }
    return ul
  }

  goToTocItem(event) {
    event.preventDefault()
    const href = event.currentTarget.dataset.href
    if (href) this.view?.goTo(href)
    this.closePanels()
  }

  updateTocHighlight(tocItem) {
    if (!this.hasTocListTarget) return
    this.tocListTarget.querySelectorAll(".is-current").forEach((el) => el.classList.remove("is-current"))
    if (tocItem == null) return
    const current = this.tocListTarget.querySelector(`a[data-toc-id="${tocItem.id}"]`)
    current?.classList.add("is-current")
  }

  // -- Search -----------------------------------------------------------

  openSearch() {
    this.openPanel(this.searchPanelTarget)
    this.searchInputTarget?.focus()
  }

  onSearchInput(event) {
    const query = event.target.value.trim()
    if (this.searchDebounceTimer) clearTimeout(this.searchDebounceTimer)
    this.searchDebounceTimer = setTimeout(() => {
      this.searchToken += 1
      this.runSearch(query, this.searchToken)
    }, SEARCH_DEBOUNCE_MS)
  }

  async runSearch(query, token) {
    if (!this.view) return
    this.searchResultsTarget.replaceChildren()
    if (!query) {
      this.searchStatusTarget.textContent = ""
      this.view.clearSearch()
      return
    }

    this.searchStatusTarget.textContent = "Searching…"
    try {
      let found = false
      for await (const result of this.view.search({ query })) {
        if (token !== this.searchToken) return // superseded by a newer search

        if (result === "done") {
          this.searchStatusTarget.textContent = found ? "" : this.emptySearchMessage()
          return
        }
        if (result.subitems) {
          found = true
          this.appendSearchGroup(result)
        } else if (typeof result.progress === "number") {
          this.searchStatusTarget.textContent = `Searching… ${Math.round(result.progress * 100)}%`
        }
      }
    } catch (error) {
      console.error("[reader] search failed", error)
      if (token === this.searchToken) this.searchStatusTarget.textContent = "Search failed."
    }
  }

  // Raw-scan PDFs have no OCR text layer, so every page's search document
  // is empty (see pdf.js's `createDocument`) and a plain "No matches."
  // reads as a bug rather than an explanation. Only raw PDFs hit this —
  // any other variant (or a page that never set the attribute) falls
  // through to the ordinary message.
  emptySearchMessage() {
    if (this.variantValue === "raw") {
      return "No matches — this is the original scan and has no text layer. Switch to the text-layer version (book page or reader badge) to search."
    }
    return "No matches."
  }

  appendSearchGroup({ label, subitems }) {
    const group = document.createElement("div")
    group.className = "reader-search-group"

    const heading = document.createElement("h3")
    heading.textContent = label || "Untitled section"
    group.append(heading)

    for (const { cfi, excerpt } of subitems) {
      const button = document.createElement("button")
      button.type = "button"
      button.className = "reader-search-hit"
      button.dataset.cfi = cfi
      button.setAttribute("data-action", "click->reader#goToSearchResult")

      const p = document.createElement("p")
      p.append(document.createTextNode(excerpt.pre))
      const mark = document.createElement("mark")
      mark.textContent = excerpt.match
      p.append(mark)
      p.append(document.createTextNode(excerpt.post))
      button.append(p)

      group.append(button)
    }

    this.searchResultsTarget.append(group)
  }

  goToSearchResult(event) {
    const cfi = event.currentTarget.dataset.cfi
    if (cfi) this.view?.goTo(cfi)
    this.closePanels()
  }

  // -- Text selection: floating menu --------------------------------------
  //
  // selectionchange fires on each section's own (sandboxed-iframe) document,
  // never on ours, so — like tap zones — it has to be bound fresh per
  // section doc from the 'load' handler in open(). pointerup/touchend show
  // the menu the moment a selection is made; the debounced selectionchange
  // listener re-shows it as the user drags the native selection handles
  // (notably on iOS, where handle drags don't fire pointerup on release).

  bindDocSelection(doc) {
    if (!doc || this.selectionBoundDocs.has(doc)) return
    this.selectionBoundDocs.add(doc)

    const onInteract = () => this.evaluateSelection(doc)
    doc.addEventListener("pointerup", onInteract, { passive: true })
    doc.addEventListener("touchend", onInteract, { passive: true })
    doc.addEventListener("selectionchange", () => {
      if (this.selectionChangeTimer) clearTimeout(this.selectionChangeTimer)
      this.selectionChangeTimer = setTimeout(() => this.evaluateSelection(doc), SELECTION_DEBOUNCE_MS)
    })
  }

  evaluateSelection(doc) {
    const selection = doc.defaultView?.getSelection?.()
    if (!selection || selection.rangeCount === 0 || selection.isCollapsed || !selection.toString().trim()) {
      this.hideSelectionMenu()
      this.closeLookupCard()
      return
    }
    const index = this.docIndex.get(doc)
    if (index == null) {
      this.hideSelectionMenu()
      return
    }
    this.selectionState = { doc, index }
    const range = selection.getRangeAt(0)
    this.showSelectionMenu(range)
    this.maybeAutoLookup(doc, range, selection.toString().trim())
  }

  // Re-reads the live selection at action time (rather than trusting a
  // Range captured earlier) — selecting text inside the section iframe
  // doesn't lose focus/selection when the user then taps a host-page
  // button, so the selection is still live when e.g. highlightSelection()
  // runs.
  captureSelectionText() {
    const state = this.selectionState
    if (!state) return null
    const selection = state.doc.defaultView?.getSelection?.()
    if (!selection || selection.rangeCount === 0 || selection.isCollapsed) return null
    const text = selection.toString()
    if (!text.trim()) return null
    return { doc: state.doc, index: state.index, range: selection.getRangeAt(0), text }
  }

  showSelectionMenu(range) {
    if (!this.hasSelectionMenuTarget) return
    const rect = this.hostRectForRange(range)
    if (!rect) {
      this.hideSelectionMenu()
      return
    }
    this.positionFloating(this.selectionMenuTarget, rect)
    this.selectionMenuTarget.classList.add("is-open")
  }

  hideSelectionMenu() {
    if (this.hasSelectionMenuTarget) this.selectionMenuTarget.classList.remove("is-open")
    this.selectionState = null
  }

  isSelectionMenuOpen() {
    return this.hasSelectionMenuTarget && this.selectionMenuTarget.classList.contains("is-open")
  }

  // Translates a Range's rects — which come from getClientRects() and are
  // relative to the section's own sandboxed-iframe viewport — into this
  // (top-level) document's viewport coordinates, for positioning host-page
  // floating UI (selection menu, annotation popover). The section iframe
  // has zero border/padding (see foliate-js's paginator.js View class), so
  // simply adding the iframe's own getBoundingClientRect() offset to the
  // in-iframe rect works for both paginated (columnized) and scrolled
  // flow, and regardless of how much the section is internally offset by
  // pagination/scroll — getBoundingClientRect() already nets that out.
  // `allow-same-origin` on the section iframe's sandbox (needed for
  // scripting anyway) is what makes `frameElement` reachable at all here.
  hostRectForRange(range) {
    const doc = range?.startContainer?.ownerDocument
    const frame = doc?.defaultView?.frameElement
    if (!frame) return null
    const rects = Array.from(range.getClientRects())
    if (!rects.length) return null

    const frameRect = frame.getBoundingClientRect()
    const left = Math.min(...rects.map((r) => r.left))
    const right = Math.max(...rects.map((r) => r.right))
    const top = Math.min(...rects.map((r) => r.top))
    const bottom = Math.max(...rects.map((r) => r.bottom))
    return {
      left: frameRect.left + left,
      right: frameRect.left + right,
      top: frameRect.top + top,
      bottom: frameRect.top + bottom,
      width: right - left,
      height: bottom - top
    }
  }

  // Shared positioning for both the selection menu and the annotation
  // popover: centers on the anchor rect, flips above/below to stay on
  // screen, and clamps horizontally. (On narrow viewports the annotation
  // popover overrides this via a CSS media query into a bottom sheet —
  // see reader.css — so this is mainly load-bearing on wider screens.)
  positionFloating(el, anchorRect) {
    const margin = 8
    const elRect = el.getBoundingClientRect()
    const width = elRect.width || 240
    const height = elRect.height || 44
    const viewportWidth = window.innerWidth
    const viewportHeight = window.innerHeight

    let left = anchorRect.left + anchorRect.width / 2 - width / 2
    left = Math.max(margin, Math.min(left, viewportWidth - width - margin))

    let top = anchorRect.top - height - margin
    if (top < margin) top = anchorRect.bottom + margin
    top = Math.max(margin, Math.min(top, viewportHeight - height - margin))

    el.style.left = `${Math.round(left)}px`
    el.style.top = `${Math.round(top)}px`
  }

  // Re-clamps the lookup card against the anchor rect it was opened with.
  // openLookupCard() only positions it once, before its async dictionary/
  // Wikipedia content (shimmer -> result, or a tab switch showing a
  // differently-sized pane) has loaded — a short initial measurement
  // followed by a much taller result can otherwise push the card's bottom
  // edge past the viewport with nothing to bring it back on screen. A
  // no-op once the card is closed (lookupState cleared) or on narrow
  // viewports where reader.css's bottom-sheet override ignores the inline
  // left/top this sets anyway.
  repositionLookupCard() {
    if (!this.hasLookupCardTarget || !this.lookupState?.anchorRect) return
    this.positionFloating(this.lookupCardTarget, this.lookupState.anchorRect)
  }

  // -- Highlight / note creation from the selection menu -------------------

  async highlightSelection(event) {
    const color = event.params.color
    const captured = this.captureSelectionText()
    this.hideSelectionMenu()
    this.view?.deselect()
    if (!captured) return

    const cfi = this.view.getCFI(captured.index, captured.range)
    const content = captured.text.trim().slice(0, MAX_HIGHLIGHT_CONTENT_LENGTH)
    const row = await this.createAnnotation({ kind: "highlight", cfi, content, color })
    if (!row) return
    this.upsertAnnotationState(row)
    await this.drawAnnotationRow(row)
    this.renderAnnotationsList()
  }

  noteSelection() {
    const captured = this.captureSelectionText()
    this.hideSelectionMenu()
    if (!captured) return

    const cfi = this.view.getCFI(captured.index, captured.range)
    const content = captured.text.trim().slice(0, MAX_HIGHLIGHT_CONTENT_LENGTH)
    this.view?.deselect()
    this.openNoteSheetForCreate(cfi, content)
  }

  async copySelection() {
    const captured = this.captureSelectionText()
    this.hideSelectionMenu()
    if (!captured) return
    try {
      await navigator.clipboard.writeText(captured.text.trim())
    } catch (error) {
      console.error("[reader] copy failed", error)
    }
  }

  // Look-up hand-off: dispatched on this.element (bubbles) as
  // "reader:lookup" with `{ word, lang, rect, range }` — `rect` is already
  // translated into this document's viewport ({left, top, right, bottom,
  // width, height}, position:fixed-compatible). `word` is the raw trimmed
  // selection (may be a phrase, not a single token) and `lang` is the
  // book's own section language when set, else null. `range` is the live
  // section-document Range the lookup was made from — openLookupCard()
  // only reads it synchronously (to capture surrounding-sentence context
  // for the vocab notebook, see buildLookupContext()) and never holds
  // onto it. This selection menu button doesn't itself call /lookup —
  // openLookupCard(), below, is the sole listener and does that (kept as
  // an event rather than a direct call so the hand-off contract stays
  // decoupled from how the card ends up wired). The menu is deliberately
  // left open: its color dots/Note/Copy stay reachable while the card is
  // showing, Kindle-style.
  lookupSelection() {
    const captured = this.captureSelectionText()
    if (!captured) return
    const text = captured.text.trim()
    if (!text) return
    this.dispatchLookup({ word: text, lang: captured.doc.documentElement?.lang || null, rect: this.hostRectForRange(captured.range), range: captured.range })
  }

  // -- Dictionary lookup card ----------------------------------------------
  //
  // Two entry points funnel into openLookupCard() via the "reader:lookup"
  // event: the selection menu's explicit "Look up" button (lookupSelection(),
  // above) and auto-mode for short selections (maybeAutoLookup(), called
  // from evaluateSelection()). The card anchors to the *selection menu's*
  // own rect (not the raw selection rect) whenever the menu is showing,
  // so it stacks below/above the menu instead of covering it — the menu is
  // always shown first in both entry points, so this is the common case;
  // the raw rect from the event is only a fallback.

  dispatchLookup(detail) {
    this.element.dispatchEvent(new CustomEvent("reader:lookup", { bubbles: true, detail }))
  }

  maybeAutoLookup(doc, range, text) {
    if (!this.isAutoLookupCandidate(text)) return
    this.dispatchLookup({ word: text, lang: doc.documentElement?.lang || null, rect: this.hostRectForRange(range), range })
  }

  isAutoLookupCandidate(text) {
    if (!text || text.length > LOOKUP_AUTO_MAX_CHARS) return false
    const words = text.split(/\s+/).filter(Boolean)
    return words.length >= 1 && words.length <= LOOKUP_AUTO_MAX_WORDS
  }

  openLookupCard({ word, lang, rect, range } = {}) {
    if (!this.hasLookupCardTarget) return
    const cleanWord = (word || "").trim()
    if (!cleanWord) return

    const resolvedLang = this.normalizeLookupLang(lang) || this.bookLangValue || "en"
    const previous = this.lookupState
    const sameWord = previous?.word === cleanWord
    const activeTab = sameWord ? previous.activeTab : "dictionary"
    // word::lang -- shared by both dictionaryFetchedFor and
    // wikipediaFetchedFor, so a language change (same literal selected
    // word, different resolvedLang) always refetches both instead of
    // wikipedia's fetch being skipped as a false cache hit on the bare word.
    const lookupKey = `${cleanWord}::${resolvedLang}`
    const needsDictionaryFetch = previous?.dictionaryFetchedFor !== lookupKey

    const anchorRect = this.isSelectionMenuOpen() ? this.selectionMenuTarget.getBoundingClientRect() : rect

    this.lookupState = {
      word: cleanWord,
      lang: resolvedLang,
      activeTab,
      dictionaryFetchedFor: needsDictionaryFetch ? null : lookupKey,
      wikipediaFetchedFor: previous?.wikipediaFetchedFor === lookupKey ? lookupKey : null,
      anchorRect, // re-used by repositionLookupCard() once async content changes the card's height
      // Surrounding-sentence snippet for the vocab notebook (see
      // saveVocabEntry(), below) — read from `range` right now, while it's
      // still live, rather than held onto for later.
      context: this.buildLookupContext(range)
    }

    if (anchorRect) this.positionFloating(this.lookupCardTarget, anchorRect)
    this.lookupCardTarget.classList.add("is-open")
    this.setLookupTab(activeTab)

    if (needsDictionaryFetch) {
      this.lookupToken += 1
      this.fetchDictionaryEntry(this.lookupToken)
    }
    if (activeTab === "wikipedia") this.ensureWikipediaPane()
  }

  // Best-effort "surrounding sentence" for the word being looked up,
  // reused straight from buildPositionContext() (see the "-- Position
  // context capture --" section below) — the same bounded DOM walk
  // position-saves already use, just joined into one snippet instead of
  // kept as separate exact/before/after pieces. Saved alongside the vocab
  // notebook entry (see saveVocabEntry()) so an export carries some
  // reading context, not just the bare word. `range` is null for callers
  // that don't have one; the walk itself is already wrapped in its own
  // try/catch and degrades to `{}` on any failure, so this never throws —
  // worst case the entry is saved without context, not hackily guessed.
  buildLookupContext(range) {
    if (!range) return null
    const { exact, before, after } = this.buildPositionContext(range)
    const joined = [ before, exact, after ].filter(Boolean).join(" ").trim()
    return joined || null
  }

  closeLookupCard() {
    if (this.hasLookupCardTarget) this.lookupCardTarget.classList.remove("is-open")
    this.lookupState = null
    this.lookupToken += 1
    this.wikipediaToken += 1
  }

  isLookupCardOpen() {
    return this.hasLookupCardTarget && this.lookupCardTarget.classList.contains("is-open")
  }

  // A pointerdown on the host page (chrome, backdrop, drawers…) outside
  // both the card and the selection menu it's attached to dismisses it —
  // taps *inside* a section iframe never reach this (separate document;
  // see bindDocTapZone/onZoneTap above for that path), and taps on the
  // menu itself (e.g. Note/Copy) are deliberately left alone.
  handleOutsideLookupPointerDown(event) {
    if (!this.isLookupCardOpen()) return
    const target = event.target
    if (this.hasLookupCardTarget && this.lookupCardTarget.contains(target)) return
    if (this.hasSelectionMenuTarget && this.selectionMenuTarget.contains(target)) return
    this.closeLookupCard()
  }

  // GET /lookup only understands Dictionary::SUPPORTED_LANGS ("en"/"it")
  // and falls back to "en" server-side for anything else — mirrored here
  // so a section's raw `lang` (possibly "en-US", "IT", empty…) resolves to
  // something the "try the other language" retry can actually offer.
  normalizeLookupLang(raw) {
    const code = (raw || "").toLowerCase().slice(0, 2)
    if (code === "it") return "it"
    if (code === "en") return "en"
    return null
  }

  showLookupDictionaryTab() {
    this.setLookupTab("dictionary")
  }

  showLookupWikipediaTab() {
    this.setLookupTab("wikipedia")
    this.ensureWikipediaPane()
  }

  setLookupTab(tab) {
    if (this.lookupState) this.lookupState.activeTab = tab
    if (this.hasLookupTabDictionaryTarget) {
      this.lookupTabDictionaryTarget.classList.toggle("is-active", tab === "dictionary")
      this.lookupTabDictionaryTarget.setAttribute("aria-pressed", String(tab === "dictionary"))
    }
    if (this.hasLookupTabWikipediaTarget) {
      this.lookupTabWikipediaTarget.classList.toggle("is-active", tab === "wikipedia")
      this.lookupTabWikipediaTarget.setAttribute("aria-pressed", String(tab === "wikipedia"))
    }
    if (this.hasLookupDictionaryPaneTarget) this.lookupDictionaryPaneTarget.hidden = tab !== "dictionary"
    if (this.hasLookupWikipediaPaneTarget) this.lookupWikipediaPaneTarget.hidden = tab !== "wikipedia"
    this.repositionLookupCard() // switching panes can change the card's height
  }

  async fetchDictionaryEntry(token) {
    const state = this.lookupState
    if (!state || !this.hasLookupDictionaryPaneTarget) return
    const { word, lang } = state
    const dictionaryKey = `${word}::${lang}`
    this.renderLookupShimmer(this.lookupDictionaryPaneTarget)
    try {
      const url = `${this.lookupUrlValue}?word=${encodeURIComponent(word)}&lang=${encodeURIComponent(lang)}`
      const response = await fetch(url, { headers: { Accept: "application/json" } })
      if (token !== this.lookupToken) return // superseded by a newer lookup
      if (response.status === 404) {
        if (this.lookupState) this.lookupState.dictionaryFetchedFor = dictionaryKey
        this.renderLookupDictionaryNotFound(word, lang)
        return
      }
      if (!response.ok) throw new Error(`fetch ${url} -> ${response.status}`)
      const data = await response.json()
      if (token !== this.lookupToken) return
      if (this.lookupState) this.lookupState.dictionaryFetchedFor = dictionaryKey
      this.renderLookupDictionaryResult(data)
      this.saveVocabEntry(state, data)
    } catch (error) {
      console.error("[reader] lookup failed", error)
      if (token === this.lookupToken) this.renderLookupDictionaryError()
    }
  }

  retryLookupOtherLang() {
    if (!this.lookupState) return
    this.lookupState.lang = this.lookupState.lang === "en" ? "it" : "en"
    this.lookupState.dictionaryFetchedFor = null
    this.lookupToken += 1
    this.fetchDictionaryEntry(this.lookupToken)
  }

  // -- Vocab notebook capture ----------------------------------------------
  //
  // Fire-and-forget: once a dictionary lookup actually resolves (called
  // from fetchDictionaryEntry(), above, right after the popup itself has
  // already rendered), silently POST it to the vocab notebook so tapping
  // words while reading builds a per-book study list with no explicit
  // "save" step. GET /lookup stays a pure read — this is the only place
  // that writes a vocab_entries row, and it must never disrupt the lookup
  // popup: every failure mode here (missing URL, rejected fetch, thrown
  // error) is swallowed rather than surfaced to the reader.
  saveVocabEntry(state, data) {
    if (!this.hasVocabUrlValue) return
    try {
      const gloss = data.entries?.[0]?.glosses?.[0] || null
      const payload = { word: data.word, lemma: data.lemma, lang: data.lang, gloss, context: state.context || null }
      if (this.hasBookIdValue) payload.book_id = this.bookIdValue

      fetch(this.vocabUrlValue, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-CSRF-Token": this.csrfTokenValue,
          "Accept": "application/json"
        },
        body: JSON.stringify(payload),
        keepalive: true
      }).catch((error) => console.error("[reader] failed to save vocab entry", error))
    } catch (error) {
      console.error("[reader] failed to save vocab entry", error)
    }
  }

  renderLookupShimmer(target) {
    if (!target) return
    const shimmer = document.createElement("div")
    shimmer.className = "reader-lookup-shimmer"
    for (let i = 0; i < 3; i++) {
      const line = document.createElement("div")
      line.className = "reader-lookup-shimmer__line"
      shimmer.append(line)
    }
    target.replaceChildren(shimmer)
  }

  renderLookupDictionaryResult(data) {
    if (!this.hasLookupDictionaryPaneTarget) return
    this.lookupDictionaryPaneTarget.replaceChildren(this.buildLookupDictionaryContent(data))
    this.repositionLookupCard()
  }

  // Built with DOM calls, not innerHTML — headword/lemma/glosses come from
  // the dictionary DB (ultimately Wiktionary-derived), not trusted enough
  // to interpolate into markup.
  buildLookupDictionaryContent(data) {
    const frag = document.createDocumentFragment()

    const head = document.createElement("div")
    head.className = "reader-lookup-head"
    const headword = document.createElement("span")
    headword.className = "reader-lookup-headword"
    headword.textContent = data.word
    head.append(headword)
    if (data.lemma && data.lemma !== data.word) {
      const arrow = document.createElement("span")
      arrow.className = "reader-lookup-lemma-arrow"
      arrow.textContent = "→"
      const lemma = document.createElement("span")
      lemma.className = "reader-lookup-lemma"
      lemma.textContent = data.lemma
      head.append(arrow, lemma)
    }
    frag.append(head)

    const entries = document.createElement("div")
    entries.className = "reader-lookup-entries"
    for (const entry of (data.entries || [])) {
      const entryEl = document.createElement("div")
      entryEl.className = "reader-lookup-entry"
      if (entry.pos) {
        const pos = document.createElement("span")
        pos.className = "reader-lookup-pos"
        pos.textContent = entry.pos
        entryEl.append(pos)
      }
      const glosses = document.createElement("ol")
      glosses.className = "reader-lookup-glosses"
      for (const gloss of (entry.glosses || [])) {
        const li = document.createElement("li")
        li.textContent = gloss
        glosses.append(li)
      }
      entryEl.append(glosses)
      entries.append(entryEl)
    }
    frag.append(entries)

    return frag
  }

  renderLookupDictionaryNotFound(word, lang) {
    if (!this.hasLookupDictionaryPaneTarget) return
    const frag = document.createDocumentFragment()

    const empty = document.createElement("p")
    empty.className = "reader-empty-note"
    empty.textContent = "No definition found."
    frag.append(empty)

    const otherLang = lang === "en" ? "it" : "en"
    const retry = document.createElement("button")
    retry.type = "button"
    retry.className = "btn btn--quiet"
    retry.textContent = otherLang === "en" ? "Try English" : "Try Italian"
    retry.setAttribute("data-action", "reader#retryLookupOtherLang")
    frag.append(retry)

    this.lookupDictionaryPaneTarget.replaceChildren(frag)
    this.repositionLookupCard()
  }

  renderLookupDictionaryError() {
    if (!this.hasLookupDictionaryPaneTarget) return
    const p = document.createElement("p")
    p.className = "reader-empty-note"
    p.textContent = "Couldn't load definition."
    this.lookupDictionaryPaneTarget.replaceChildren(p)
    this.repositionLookupCard()
  }

  // -- Wikipedia panel: off by default, opt-in persisted in localStorage --

  ensureWikipediaPane() {
    if (!this.lookupState) return
    if (!this.wikipediaEnabled) {
      this.renderLookupWikipediaConsent()
      return
    }
    if (this.lookupState.wikipediaFetchedFor === `${this.lookupState.word}::${this.lookupState.lang}`) return
    this.fetchWikipediaSummary()
  }

  enableWikipedia() {
    this.wikipediaEnabled = true
    try {
      window.localStorage.setItem(WIKIPEDIA_CONSENT_KEY, "1")
    } catch (error) {
      console.error("[reader] failed to persist wikipedia consent", error)
    }
    this.fetchWikipediaSummary()
  }

  loadWikipediaConsent() {
    try {
      return window.localStorage.getItem(WIKIPEDIA_CONSENT_KEY) === "1"
    } catch (error) {
      // Safari private mode (and similar) can throw on localStorage access.
      return false
    }
  }

  async fetchWikipediaSummary() {
    const state = this.lookupState
    if (!state || !this.hasLookupWikipediaPaneTarget) return
    const word = state.word
    const lang = state.lang || "en"
    const key = `${word}::${lang}` // mirrors dictionaryFetchedFor's word::lang keying
    this.wikipediaToken += 1
    const token = this.wikipediaToken
    this.renderLookupShimmer(this.lookupWikipediaPaneTarget)
    try {
      const url = `https://${lang}.wikipedia.org/api/rest_v1/page/summary/${encodeURIComponent(word)}`
      const response = await fetch(url, { headers: { Accept: "application/json" } })
      if (token !== this.wikipediaToken) return // superseded by a newer lookup
      if (response.status === 404) {
        this.renderLookupWikipediaNotFound()
        return
      }
      if (!response.ok) throw new Error(`fetch ${url} -> ${response.status}`)
      const data = await response.json()
      if (token !== this.wikipediaToken) return
      if (this.lookupState) this.lookupState.wikipediaFetchedFor = key
      this.renderLookupWikipediaResult(data)
    } catch (error) {
      console.error("[reader] wikipedia lookup failed", error)
      if (token === this.wikipediaToken) this.renderLookupWikipediaError()
    }
  }

  renderLookupWikipediaConsent() {
    if (!this.hasLookupWikipediaPaneTarget) return
    const wrap = document.createElement("div")
    wrap.className = "reader-lookup-consent"

    const text = document.createElement("p")
    text.className = "reader-lookup-consent__text"
    text.textContent = "Fetches from wikipedia.org"
    wrap.append(text)

    const enable = document.createElement("button")
    enable.type = "button"
    enable.className = "btn btn--primary"
    enable.textContent = "Enable"
    enable.setAttribute("data-action", "reader#enableWikipedia")
    wrap.append(enable)

    this.lookupWikipediaPaneTarget.replaceChildren(wrap)
  }

  // Built with DOM calls, not innerHTML — extract/title/thumbnail come
  // from Wikipedia's API, never trusted enough to interpolate into markup.
  renderLookupWikipediaResult(data) {
    if (!this.hasLookupWikipediaPaneTarget) return
    const wrap = document.createElement("div")
    wrap.className = "reader-lookup-wiki"

    if (data.thumbnail?.source) {
      const img = document.createElement("img")
      img.className = "reader-lookup-wiki__thumb"
      img.src = data.thumbnail.source
      img.alt = ""
      img.loading = "lazy"
      // The thumbnail has no reserved dimensions, so its own load can still
      // shift the card's height after the rest of this render already ran.
      img.addEventListener("load", () => this.repositionLookupCard())
      wrap.append(img)
    }

    const title = document.createElement("h3")
    title.className = "reader-lookup-wiki__title"
    title.textContent = data.title || this.lookupState?.word || ""
    wrap.append(title)

    if (data.extract) {
      const extract = document.createElement("p")
      extract.className = "reader-lookup-wiki__extract"
      extract.textContent = data.extract
      wrap.append(extract)
    } else {
      const empty = document.createElement("p")
      empty.className = "reader-empty-note"
      empty.textContent = "No article found."
      wrap.append(empty)
    }

    const pageUrl = data.content_urls?.desktop?.page
    if (pageUrl) {
      const link = document.createElement("a")
      link.className = "reader-lookup-wiki__link"
      link.href = pageUrl
      link.target = "_blank"
      link.rel = "noopener noreferrer"
      link.textContent = "Read on Wikipedia →"
      wrap.append(link)
    }

    this.lookupWikipediaPaneTarget.replaceChildren(wrap)
    this.repositionLookupCard()
  }

  renderLookupWikipediaNotFound() {
    if (!this.hasLookupWikipediaPaneTarget) return
    const p = document.createElement("p")
    p.className = "reader-empty-note"
    p.textContent = "No Wikipedia article found."
    this.lookupWikipediaPaneTarget.replaceChildren(p)
    this.repositionLookupCard()
  }

  renderLookupWikipediaError() {
    if (!this.hasLookupWikipediaPaneTarget) return
    const p = document.createElement("p")
    p.className = "reader-empty-note"
    p.textContent = "Couldn't load Wikipedia."
    this.lookupWikipediaPaneTarget.replaceChildren(p)
    this.repositionLookupCard()
  }

  // -- Annotations: loading, drawing, popover, drawer ----------------------

  async loadAnnotations() {
    if (!this.annotationsUrlValue) return
    try {
      const url = `${this.annotationsUrlValue}?cfi_sha256=${encodeURIComponent(this.fileSha256)}`
      const response = await fetch(url, { headers: { Accept: "application/json" } })
      if (!response.ok) throw new Error(`fetch ${this.annotationsUrlValue} -> ${response.status}`)
      const rows = await response.json()
      this.annotations = rows
      this.annotationsById = new Map(rows.map((row) => [ row.id, row ]))
      this.annotationsByCfi = new Map(rows.filter((row) => row.cfi).map((row) => [ row.cfi, row ]))
      this.renderAnnotationsList()
      await this.drawAnnotations(rows)
      await this.placeAnnotationsInBackground(rows)
    } catch (error) {
      console.error("[reader] failed to load annotations", error)
    }
  }

  async drawAnnotations(rows) {
    await Promise.all(rows.filter((row) => row.cfi).map((row) => this.drawAnnotationRow(row)))
  }

  async drawAnnotationRow(row) {
    if (!this.view || !row.cfi) return
    try {
      // Only `value` is read by addAnnotation() itself — `color`/`source`
      // ride along untouched to the 'draw-annotation' event below, which
      // is where the actual color/style choice happens.
      await this.view.addAnnotation({ value: row.cfi, color: row.color || "yellow", source: row.source })
    } catch (error) {
      console.error("[reader] failed to draw annotation", row.id, error)
    }
  }

  // A freshly-mounted section's overlayer only auto-redraws foliate-js's
  // own search-result markers (see View#createOverlayer in view.js) — not
  // our annotations. Worse, calling addAnnotation() synchronously from the
  // 'load' handler races the section's overlayer creation and silently
  // no-ops (the overlayer doesn't exist yet at that point in foliate-js's
  // own load sequence). 'create-overlay' fires once the overlayer for a
  // section genuinely exists, so redrawing everything then is both correct
  // and — since addAnnotation() is a no-op for any cfi that doesn't
  // resolve into the section that just mounted — cheap enough not to
  // bother filtering by section first.
  redrawAnnotations() {
    if (this.annotations.length) this.drawAnnotations(this.annotations)
  }

  onDrawAnnotation(event) {
    const { draw, annotation } = event.detail
    const hex = COLOR_HEX[annotation.color] || COLOR_HEX.yellow
    if (annotation.source === "web") draw(Overlayer.highlight, { color: hex })
    else draw(Overlayer.underline, { color: hex, width: 3 })
  }

  onShowAnnotation(event) {
    const { value, range } = event.detail
    const row = this.annotationsByCfi.get(value)
    if (!row) return
    this.openAnnotationPopover(row, range)
  }

  openAnnotationPopover(row, range) {
    if (!this.hasAnnotationPopoverTarget) return
    this.currentPopoverRow = row
    this.renderAnnotationPopoverBody(row)
    const rect = this.hostRectForRange(range)
    this.hideSelectionMenu()
    if (rect) this.positionFloating(this.annotationPopoverTarget, rect)
    this.annotationPopoverTarget.classList.add("is-open")
  }

  closeAnnotationPopover() {
    if (this.hasAnnotationPopoverTarget) this.annotationPopoverTarget.classList.remove("is-open")
    this.currentPopoverRow = null
  }

  isAnnotationPopoverOpen() {
    return this.hasAnnotationPopoverTarget && this.annotationPopoverTarget.classList.contains("is-open")
  }

  renderAnnotationPopoverBody(row) {
    if (!this.hasAnnotationPopoverBodyTarget) return
    this.annotationPopoverBodyTarget.replaceChildren(this.buildAnnotationPopoverContent(row))
  }

  // Built with DOM calls, not innerHTML — annotation content (highlighted
  // passages, notes) is book- and user-authored text, never trusted enough
  // to interpolate into markup.
  buildAnnotationPopoverContent(row) {
    const frag = document.createDocumentFragment()

    const badge = document.createElement("div")
    badge.className = "reader-annotation-popover__badge"
    badge.textContent = this.annotationOrigin(row, "Folio Web")
    frag.append(badge)

    if (row.content) {
      const excerpt = document.createElement("p")
      excerpt.className = "reader-annotation-popover__excerpt"
      excerpt.textContent = row.content
      frag.append(excerpt)
    }

    if (row.note) {
      const note = document.createElement("p")
      note.className = "reader-annotation-popover__note"
      note.textContent = row.note
      frag.append(note)
    }

    // Editing/deleting is web-rows-only server-side (ReaderAnnotationsController
    // 403s #update/#destroy for any other source) — clippings rows only ever
    // get a badge + excerpt here, never actionable buttons.
    if (row.source === "web") {
      const colors = document.createElement("div")
      colors.className = "reader-annotation-popover__colors"
      for (const color of HIGHLIGHT_COLORS) {
        const dot = document.createElement("button")
        dot.type = "button"
        dot.className = `reader-selection-dot reader-selection-dot--${color}`
        if (row.color === color) dot.classList.add("is-active")
        dot.setAttribute("aria-label", `Change highlight color to ${color}`)
        dot.setAttribute("data-action", "click->reader#changeAnnotationColor")
        dot.dataset.readerColorParam = color
        colors.append(dot)
      }
      frag.append(colors)

      const actions = document.createElement("div")
      actions.className = "reader-annotation-popover__actions"

      const editNote = document.createElement("button")
      editNote.type = "button"
      editNote.className = "reader-icon-btn"
      editNote.textContent = row.note ? "Edit note" : "Add note"
      editNote.setAttribute("data-action", "click->reader#editAnnotationNote")
      actions.append(editNote)

      const del = document.createElement("button")
      del.type = "button"
      del.className = "btn btn--danger"
      del.textContent = "Delete"
      del.setAttribute("data-action", "click->reader#deleteCurrentAnnotation")
      actions.append(del)

      frag.append(actions)
    }

    return frag
  }

  async changeAnnotationColor(event) {
    const row = this.currentPopoverRow
    if (!row || row.source !== "web") return
    const color = event.params.color

    const updated = await this.patchAnnotation(row.id, { color })
    if (!updated) return
    this.upsertAnnotationState(updated)
    if (updated.cfi) {
      await this.view?.deleteAnnotation({ value: updated.cfi })
      await this.drawAnnotationRow(updated)
    }
    this.currentPopoverRow = updated
    this.renderAnnotationPopoverBody(updated)
    this.renderAnnotationsList()
  }

  editAnnotationNote() {
    const row = this.currentPopoverRow
    if (!row || row.source !== "web") return
    this.closeAnnotationPopover()
    this.openNoteSheetForEdit(row)
  }

  async deleteCurrentAnnotation() {
    const row = this.currentPopoverRow
    if (!row || row.source !== "web") return

    const ok = await this.destroyAnnotation(row.id)
    if (!ok) return
    if (row.cfi) await this.view?.deleteAnnotation({ value: row.cfi })
    this.removeAnnotationState(row)
    this.closeAnnotationPopover()
    this.renderAnnotationsList()
  }

  // -- Note sheet -----------------------------------------------------

  openNoteSheetForCreate(cfi, content) {
    if (!this.hasNoteSheetTarget) return
    this.pendingNoteContext = { mode: "create", cfi, content }
    if (this.hasNoteTextareaTarget) this.noteTextareaTarget.value = ""
    this.openPanel(this.noteSheetTarget)
    this.focusNoteTextarea()
  }

  openNoteSheetForEdit(row) {
    if (!this.hasNoteSheetTarget) return
    this.pendingNoteContext = { mode: "edit", annotationId: row.id }
    if (this.hasNoteTextareaTarget) this.noteTextareaTarget.value = row.note || ""
    this.openPanel(this.noteSheetTarget)
    this.focusNoteTextarea()
  }

  // Focusing while the sheet is still off-screen must not let the browser
  // scroll #reader-root (overflow:hidden but still focus-scrollable) — that
  // shift is never undone and misaligns every absolutely-positioned overlay.
  focusNoteTextarea() {
    if (!this.hasNoteTextareaTarget) return
    this.noteTextareaTarget.focus({ preventScroll: true })
    this.element.scrollTop = 0
    this.element.scrollLeft = 0
  }

  async saveNote() {
    const ctx = this.pendingNoteContext
    const noteText = this.hasNoteTextareaTarget ? this.noteTextareaTarget.value.trim() : ""
    this.closePanels() // also clears pendingNoteContext, so grab ctx first
    if (!ctx) return

    if (ctx.mode === "create") {
      const row = await this.createAnnotation({ kind: "note", cfi: ctx.cfi, content: ctx.content, note: noteText || null })
      if (!row) return
      this.upsertAnnotationState(row)
      await this.drawAnnotationRow(row)
    } else {
      const updated = await this.patchAnnotation(ctx.annotationId, { note: noteText || null })
      if (!updated) return
      this.upsertAnnotationState(updated)
    }
    this.renderAnnotationsList()
  }

  // -- Annotations drawer -----------------------------------------------

  openAnnotations() {
    this.renderAnnotationsList()
    this.openPanel(this.annotationsPanelTarget)
  }

  renderAnnotationsList() {
    if (!this.hasAnnotationsListTarget) return
    this.annotationsListTarget.replaceChildren()
    if (!this.annotations.length) {
      const empty = document.createElement("p")
      empty.className = "reader-empty-note"
      empty.textContent = "No highlights, notes or bookmarks yet."
      this.annotationsListTarget.append(empty)
      return
    }
    for (const row of this.annotations) this.annotationsListTarget.append(this.buildAnnotationListItem(row))
  }

  buildAnnotationListItem(row) {
    const button = document.createElement("button")
    button.type = "button"
    button.className = "reader-annotation-item"
    button.disabled = !row.cfi
    if (!row.cfi) button.classList.add("is-unresolved")
    if (row.cfi) {
      button.dataset.cfi = row.cfi
      button.setAttribute("data-action", "click->reader#goToAnnotation")
    }

    const chip = document.createElement("span")
    chip.className = "reader-annotation-item__chip"
    if (row.source === "web") {
      chip.classList.add(`reader-annotation-item__chip--${row.color || "yellow"}`)
    } else {
      chip.classList.add("reader-annotation-item__chip--kindle")
      chip.textContent = "K"
    }
    button.append(chip)

    const body = document.createElement("span")
    body.className = "reader-annotation-item__body"

    if (row.content) {
      const excerpt = document.createElement("span")
      excerpt.className = "reader-annotation-item__excerpt"
      excerpt.textContent = row.content
      body.append(excerpt)
    }
    if (row.note) {
      const note = document.createElement("span")
      note.className = "reader-annotation-item__note"
      note.textContent = row.note
      body.append(note)
    }

    const meta = document.createElement("span")
    meta.className = "reader-annotation-item__meta"
    meta.textContent = [ this.annotationOrigin(row, "Web"), this.formatAnnotationTimestamp(row.added_at) ].filter(Boolean).join(" · ")
    body.append(meta)

    button.append(body)
    return button
  }

  goToAnnotation(event) {
    const cfi = event.currentTarget.dataset.cfi
    if (cfi) this.view?.goTo(cfi)
    this.closePanels()
  }

  // Where a highlight or note was made and who made it: "kindle-pw12 ·
  // Serena". reader_name is null for nobody's, and while Folio has a single
  // reader.
  annotationOrigin(row, webLabel) {
    const place = row.source === "web" ? webLabel : (row.device_name || "Kindle")
    return [ place, row.reader_name ].filter(Boolean).join(" · ")
  }

  formatAnnotationTimestamp(value) {
    if (!value) return ""
    try {
      return new Date(value).toLocaleDateString(undefined, { year: "numeric", month: "short", day: "numeric" })
    } catch (error) {
      return ""
    }
  }

  // -- Highlights without a place in this file: found in the background ----
  //
  // A highlight from a Kindle comes with its passage but no CFI, and any CFI is
  // good only in the file it was made in. Both are found by the words of the
  // passage, one row after the other, and the place is saved so that the next
  // opening has it. A passage that is not there any more, or is there twice
  // with nothing to tell which is meant, stays in the list without a place.
  // Doesn't use view.search(): that clears and overwrites the one search the
  // reader's own search panel shows.
  async placeAnnotationsInBackground(rows) {
    const targets = rows
      // A Kindle note's content is what was typed, not a passage of the book.
      .filter((row) => !row.cfi && row.content?.trim() && (row.source === "web" || row.kind === "highlight"))
      .slice(0, MAX_LAZY_LOCATE_ROWS)

    const token = this.lazyLocateToken
    try {
      if (!targets.length || !this.view) return
      const passages = await this.readPassages()
      for (const row of targets) {
        // Aborted by disconnect()/retry() bumping the token — leaving the
        // reader or reopening the book mid-pass.
        if (token !== this.lazyLocateToken || !this.view) return
        await this.placeAnnotation(row, passages)
      }
    } finally {
      if (token === this.lazyLocateToken) this.passages = null
    }
  }

  async placeAnnotation(row, passages) {
    try {
      const section = row.stale_cfi ? this.view.resolveNavigation(row.stale_cfi)?.index : undefined
      const found = passages.findPassage(row.content, section)
      if (!found) return
      const updated = await this.patchAnnotationLocate(row.id, this.view.getCFI(found.index, found.range))
      if (!updated?.cfi || !this.view) return
      this.upsertAnnotationState(updated)
      await this.drawAnnotationRow(updated)
      this.renderAnnotationsList()
    } catch (error) {
      console.error("[reader] failed to locate highlight", row.id, error)
    }
  }

  // -- Annotation CRUD (fetch helpers) -----------------------------------

  upsertAnnotationState(row) {
    this.annotationsById.set(row.id, row)
    if (row.cfi) this.annotationsByCfi.set(row.cfi, row)
    const index = this.annotations.findIndex((a) => a.id === row.id)
    if (index === -1) this.annotations.push(row)
    else this.annotations[index] = row
  }

  removeAnnotationState(row) {
    this.annotationsById.delete(row.id)
    if (row.cfi) this.annotationsByCfi.delete(row.cfi)
    this.annotations = this.annotations.filter((a) => a.id !== row.id)
  }

  createAnnotation(payload) {
    return this.mutateAnnotation(this.annotationsUrlValue, "POST", { ...payload, cfi_sha256: this.fileSha256 })
  }

  patchAnnotation(id, payload) {
    return this.mutateAnnotation(`${this.annotationsUrlValue}/${id}`, "PATCH", payload)
  }

  patchAnnotationLocate(id, cfi) {
    return this.mutateAnnotation(`${this.annotationsUrlValue}/${id}/locate`, "PATCH", { cfi, cfi_sha256: this.fileSha256 })
  }

  async destroyAnnotation(id) {
    try {
      const response = await fetch(`${this.annotationsUrlValue}/${id}`, {
        method: "DELETE",
        headers: { "X-CSRF-Token": this.csrfTokenValue, "Accept": "application/json" }
      })
      return response.ok
    } catch (error) {
      console.error("[reader] failed to delete annotation", id, error)
      return false
    }
  }

  async mutateAnnotation(url, method, payload) {
    try {
      const response = await fetch(url, {
        method,
        headers: {
          "Content-Type": "application/json",
          "X-CSRF-Token": this.csrfTokenValue,
          "Accept": "application/json"
        },
        body: JSON.stringify(payload)
      })
      if (!response.ok) {
        console.error(`[reader] annotation request failed: ${method} ${url} -> ${response.status}`)
        return null
      }
      return await response.json()
    } catch (error) {
      console.error(`[reader] annotation request errored: ${method} ${url}`, error)
      return null
    }
  }

  // -- Settings -----------------------------------------------------------

  openSettings() {
    this.renderSettingsUI()
    this.openPanel(this.settingsPanelTarget)
  }

  loadSettings() {
    const server = this.normalizeSettings(this.hasServerPreferencesValue ? this.serverPreferencesValue : null)
    const local = this.readLocalSettings()
    const serverIsDefault = this.settingsMatch(server, DEFAULT_SETTINGS)

    // One-shot migration: pure server defaults + existing localStorage → adopt
    // local once and push it to the server. Otherwise server wins.
    if (serverIsDefault && local && !this.settingsMatch(local, DEFAULT_SETTINGS)) {
      this.writeLocalSettings(local)
      this.queuePreferencesSave(local)
      return local
    }
    this.writeLocalSettings(server)
    return server
  }

  readLocalSettings() {
    try {
      const raw = window.localStorage.getItem(SETTINGS_KEY)
      if (!raw) return null
      return this.normalizeSettings(JSON.parse(raw))
    } catch (error) {
      // Safari private mode (and similar) can throw on localStorage access.
      console.error("[reader] failed to read settings", error)
      return null
    }
  }

  normalizeSettings(raw) {
    const merged = { ...DEFAULT_SETTINGS, ...(raw && typeof raw === "object" ? raw : {}) }
    if (!FONT_FAMILY_STACKS[merged.fontFamily] && merged.fontFamily !== "publisher") {
      merged.fontFamily = "publisher"
    }
    return merged
  }

  settingsMatch(a, b) {
    return Object.keys(DEFAULT_SETTINGS).every((key) => a[key] === b[key])
  }

  writeLocalSettings(settings) {
    try {
      window.localStorage.setItem(SETTINGS_KEY, JSON.stringify(settings))
    } catch (error) {
      console.error("[reader] failed to save settings", error)
    }
  }

  saveSettings() {
    this.writeLocalSettings(this.settings)
    this.queuePreferencesSave(this.settings)
  }

  queuePreferencesSave(settings) {
    if (!this.hasPreferencesUrlValue || !this.preferencesUrlValue) return
    if (this.prefsSaveTimer) clearTimeout(this.prefsSaveTimer)
    this.prefsSaveTimer = setTimeout(() => {
      this.prefsSaveTimer = null
      this.putPreferences(settings)
    }, PREFS_SAVE_DEBOUNCE_MS)
  }

  async putPreferences(settings) {
    try {
      const response = await fetch(this.preferencesUrlValue, {
        method: "PUT",
        headers: {
          "Content-Type": "application/json",
          "X-CSRF-Token": this.csrfTokenValue,
          "Accept": "application/json"
        },
        body: JSON.stringify({ preferences: settings }),
        keepalive: true
      })
      if (!response.ok) throw new Error(`PUT ${this.preferencesUrlValue} -> ${response.status}`)
    } catch (error) {
      console.error("[reader] failed to save preferences", error)
    }
  }

  updateSetting(key, value) {
    this.settings = { ...this.settings, [key]: value }
    this.saveSettings()
    if (key === "theme") this.applyChromeTheme()
    if (key === "flow") this.applyFlow()
    if (key === "pageMode") this.applyPageMode()
    if (key === "keepScreenOn") this.applyWakeLockSetting() // applies immediately, not just on next open()/visibility flip
    this.applyContentStyles()
    this.renderSettingsUI()
  }

  increaseFontSize() {
    this.updateSetting("fontSize", Math.min(200, this.settings.fontSize + 10))
  }

  decreaseFontSize() {
    this.updateSetting("fontSize", Math.max(70, this.settings.fontSize - 10))
  }

  onLineHeightInput(event) {
    this.updateSetting("lineHeight", parseFloat(event.target.value))
  }

  onMarginInput(event) {
    this.updateSetting("margin", parseInt(event.target.value, 10))
  }

  setTheme(event) {
    this.updateSetting("theme", event.params.theme)
  }

  setFlow(event) {
    this.updateSetting("flow", event.params.flow)
  }

  setPageMode(event) {
    this.updateSetting("pageMode", event.params.pageMode)
  }

  setFontFamily(event) {
    this.updateSetting("fontFamily", event.params.font)
  }

  // Stimulus casts "true"/"false" data-*-param values to real booleans
  // before they land in event.params (it JSON-parses each param), so these
  // are already booleans here — unlike theme/font/flow's plain-string params.
  setJustify(event) {
    this.updateSetting("justify", event.params.justify)
  }

  setHyphenate(event) {
    this.updateSetting("hyphenate", event.params.hyphenate)
  }

  setKeepScreenOn(event) {
    this.updateSetting("keepScreenOn", event.params.keepScreenOn)
  }

  renderSettingsUI() {
    if (this.hasFontSizeReadoutTarget) this.fontSizeReadoutTarget.textContent = `${this.settings.fontSize}%`
    if (this.hasLineHeightSliderTarget) this.lineHeightSliderTarget.value = this.settings.lineHeight
    if (this.hasLineHeightReadoutTarget) this.lineHeightReadoutTarget.textContent = this.settings.lineHeight.toFixed(1)
    if (this.hasMarginSliderTarget) this.marginSliderTarget.value = this.settings.margin
    if (this.hasMarginReadoutTarget) this.marginReadoutTarget.textContent = `${this.settings.margin}px`
    this.themeButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerThemeParam === this.settings.theme))
    this.flowButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerFlowParam === this.settings.flow))
    this.fontButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerFontParam === this.settings.fontFamily))
    this.justifyButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerJustifyParam === String(this.settings.justify)))
    this.hyphenateButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerHyphenateParam === String(this.settings.hyphenate)))
    this.keepScreenOnButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerKeepScreenOnParam === String(this.settings.keepScreenOn)))
    this.pageModeButtonTargets.forEach((btn) =>
      btn.classList.toggle("is-active", btn.dataset.readerPageModeParam === this.settings.pageMode))
  }

  // Chrome (our own page) can use CSS custom properties; the book's
  // content (a separate document via renderer.setStyles) cannot see them.
  applyChromeTheme() {
    document.body.dataset.theme = this.settings.theme
  }

  applyFlow() {
    this.view?.renderer?.setAttribute("flow", this.settings.flow === "scrolled" ? "scrolled" : "paginated")
  }

  // -- Fixed-layout page mode --------------------------------------------
  // Two display modes for fixed-layout books (PDF/CBZ/fxl EPUB), driven by
  // the renderer's native `zoom` attribute (foliate fixed-layout.js):
  // "fit"  — zoom="fit-page", the whole page always fits the screen;
  // "zoom" — numeric zoom (fit scale × this.zoomFactor) with panning via the
  //          renderer's overflow:auto, plus an always-visible semi-transparent
  //          overlay (.reader-fxl-controls) for page turns and zoom steps.
  // Reflowable books have no meaningful zoom (font size covers it), so the
  // settings row is hidden for them and everything below is a no-op.

  applyPageMode() {
    const fixed = Boolean(this.view?.isFixedLayout)
    if (this.hasPageModeRowTarget) this.pageModeRowTarget.hidden = !fixed
    if (!fixed) return
    const zoomMode = this.settings.pageMode === "zoom"
    if (this.hasFxlControlsTarget) this.fxlControlsTarget.hidden = !zoomMode
    // Reflected on the root as state hooks for CSS and e2e tests — the
    // renderer itself lives in foliate's closed shadow root and its `zoom`
    // attribute is unreachable from the outside.
    this.element.dataset.pageMode = zoomMode ? "zoom" : "fit"
    // The root stylesheet pins touch-action to pan-y; zoom mode needs
    // horizontal panning too. Inline style beats the stylesheet rule.
    this.element.style.touchAction = zoomMode ? "pan-x pan-y pinch-zoom" : ""
    if (!zoomMode) {
      this.zoomFactor = 1
      this.unbindFxlWheel()
      this.view.renderer.setAttribute("zoom", "fit-page")
    } else {
      this.bindFxlWheel()
      this.applyFxlZoom()
    }
    this.element.dataset.zoomFactor = String(this.zoomFactor)
  }

  // Remember the natural page size from each section's load event (same
  // sources as foliate's getViewport: viewport meta, then the bare img) so
  // computeFitScale() can express zoom steps relative to the fit scale —
  // foliate keeps that scale private inside the renderer.
  captureFxlPageSize(doc) {
    if (!this.view?.isFixedLayout || !doc) return
    let width = null, height = null
    const meta = doc.querySelector('meta[name="viewport"]')?.getAttribute("content")
    if (meta) {
      const entries = Object.fromEntries(meta.split(/[,;\s]/).filter(Boolean).map((x) => x.split("=").map((s) => s.trim())))
      width = parseFloat(entries.width)
      height = parseFloat(entries.height)
    }
    if (!(width > 0) || !(height > 0)) {
      const img = doc.querySelector("img")
      if (img) { width = img.naturalWidth; height = img.naturalHeight }
    }
    if (!(width > 0) || !(height > 0)) return
    this.fxlPageSize = { width, height }
    // A page turn in zoom mode can load a page of a different size — re-apply
    // so the zoom stays a consistent multiple of the new page's fit scale.
    if (this.settings.pageMode === "zoom") this.applyFxlZoom()
  }

  computeFitScale() {
    const size = this.fxlPageSize
    const renderer = this.view?.renderer
    if (!size || !renderer) return null
    const { width, height } = renderer.getBoundingClientRect()
    if (!(width > 0) || !(height > 0)) return null
    return Math.min(width / size.width, height / size.height)
  }

  applyFxlZoom() {
    const renderer = this.view?.renderer
    const fit = this.computeFitScale()
    if (!renderer || !fit) return // size unknown yet; captureFxlPageSize re-applies
    renderer.setAttribute("zoom", String(fit * this.zoomFactor))
  }

  setFxlZoomFactor(factor) {
    this.zoomFactor = Math.min(5, Math.max(1, factor))
    this.element.dataset.zoomFactor = String(this.zoomFactor)
    this.applyFxlZoom()
  }

  fxlZoomIn(event) {
    event?.stopPropagation()
    this.setFxlZoomFactor(this.zoomFactor * 1.4)
  }

  fxlZoomOut(event) {
    event?.stopPropagation()
    this.setFxlZoomFactor(this.zoomFactor / 1.4)
  }

  // The overlay buttons sit above the book iframes; stopPropagation keeps a
  // tap on them from also reaching any host-level tap/click listener.
  fxlPrevPage(event) {
    event?.stopPropagation()
    this.prevPage()
  }

  fxlNextPage(event) {
    event?.stopPropagation()
    this.nextPage()
  }

  // Ctrl+wheel is also what desktop trackpads emit for pinch gestures.
  onFxlWheel(event) {
    if (!event.ctrlKey) return
    event.preventDefault()
    this.setFxlZoomFactor(this.zoomFactor * (event.deltaY < 0 ? 1.15 : 1 / 1.15))
  }

  bindFxlWheel() {
    this.viewportTarget.addEventListener("wheel", this.onFxlWheel, { passive: false })
  }

  unbindFxlWheel() {
    // disconnect() can run while targets are already gone — removing a
    // listener that was never added is harmless, a missing target is not.
    if (this.hasViewportTarget) this.viewportTarget.removeEventListener("wheel", this.onFxlWheel)
  }

  onWindowResize() {
    // The fit scale depends on the renderer's box; keep the numeric zoom a
    // constant multiple of it across rotations/resizes.
    if (this.view?.isFixedLayout && this.settings.pageMode === "zoom") this.applyFxlZoom()
  }

  applyContentStyles() {
    this.view?.renderer?.setStyles?.(this.buildContentCss())
  }

  buildContentCss() {
    const { fontSize, lineHeight, margin, fontFamily, justify, hyphenate } = this.settings
    const palette = THEMES[this.settings.theme] ?? THEMES.light
    const fontStack = FONT_FAMILY_STACKS[fontFamily]
    // !important: the book's own stylesheet frequently sets these same
    // properties on html/body/a, at equal-or-higher specificity.
    return `
      ${this.webfontFaceCss(fontFamily)}
      html, body { background: ${palette.background} !important; color: ${palette.color} !important; }
      body { font-size: ${fontSize}% !important; line-height: ${lineHeight} !important; margin: ${margin}px !important; }
      a, a:link, a:visited { color: ${palette.link} !important; }
      ${fontStack ? `body, body *:not(pre):not(code):not(kbd):not(samp):not(tt) { font-family: ${fontStack} !important; }` : ""}
      ${justify ? "p { text-align: justify !important; }" : ""}
      ${hyphenate
        ? "html { -webkit-hyphens: auto; hyphens: auto; } body { overflow-wrap: break-word; }"
        : "html { -webkit-hyphens: manual; hyphens: manual; }"}
      ${this.coverImageCss()}
    `
  }

  // Inject only the active webfont's faces (lazy). Absolute URLs so the
  // section iframe's blob: base doesn't break resolution.
  webfontFaceCss(fontFamily) {
    const faces = WEBFONT_FACES[fontFamily]
    const familyName = WEBFONT_FAMILY_NAMES[fontFamily]
    if (!faces || !familyName) return ""
    const origin = window.location.origin
    return faces.map(({ file, weight, style }) => `
      @font-face {
        font-family: "${familyName}";
        src: url("${origin}/reader/fonts/${fontFamily}/${file}") format("woff2");
        font-weight: ${weight};
        font-style: ${style};
        font-display: swap;
      }
    `).join("")
  }

  // Calibre titlepages/cover sections are typically a single img/svg,
  // sometimes wrapped in one div — nothing else in a normal text section
  // matches ":only-child" all the way down, so this can't misfire there.
  // The multicol paginated view otherwise pins that lone image inside the
  // first column of the spread; :has() reaches the wrapper div itself
  // (rather than just the image inside it) so column-span actually pulls
  // the whole thing out of column flow instead of leaving an empty
  // full-width div with a still-column-width image inside it.
  coverImageCss() {
    return `
      body > img:only-child,
      body > svg:only-child,
      body > div:only-child:has(> img:only-child),
      body > div:only-child:has(> svg:only-child) {
        column-span: all;
        display: block;
        margin-inline: auto;
        text-align: center;
      }
    `
    // No sizing rules here: foliate's setImageSize() pins per-image
    // max-width/max-height as inline !important on every relayout, which
    // outranks anything a stylesheet can say.
  }

  // -- Fullscreen -----------------------------------------------------------

  toggleFullscreen() {
    if (document.fullscreenElement) {
      document.exitFullscreen()
    } else {
      this.element.requestFullscreen?.().catch((error) => console.error("[reader] fullscreen failed", error))
    }
  }

  onFullscreenChange() {
    this.element.classList.toggle("reader-fullscreen", document.fullscreenElement === this.element)
  }

  // -- Wake lock: keep the screen on while reading -------------------------
  //
  // The Screen Wake Lock API is unsupported on a lot of the reading crowd
  // (iOS Safari as of this writing, notably) — feature-detected once in
  // connect() to hide the settings row, and re-checked here since a stale
  // reference could otherwise be requested on a browser that never had it.
  // A held lock is a live browser resource tied to page visibility: the
  // platform itself releases it (firing 'release') the moment the tab is
  // hidden, so it has to be re-acquired every time the tab becomes visible
  // again (handleVisibilityChange()) rather than once per session.

  applyWakeLockSetting() {
    if (this.settings.keepScreenOn) this.acquireWakeLock()
    else this.releaseWakeLock()
  }

  async acquireWakeLock() {
    if (!("wakeLock" in navigator)) return
    if (!this.settings.keepScreenOn) return
    if (document.visibilityState !== "visible") return
    if (this.wakeLock) return // already held

    try {
      const lock = await navigator.wakeLock.request("screen")
      // Guards against a stale release (e.g. the platform revoking this
      // exact lock on visibility change) later nulling out a *newer* lock
      // acquired in between — only clear the field if this is still it.
      lock.addEventListener("release", () => {
        if (this.wakeLock === lock) this.wakeLock = null
      })
      this.wakeLock = lock
    } catch (error) {
      // Browsers reject wakeLock.request for reasons outside our control
      // (low battery, OS policy…) — never let that throw out of here.
      this.wakeLock = null
    }
  }

  releaseWakeLock() {
    const lock = this.wakeLock
    this.wakeLock = null
    if (lock) lock.release().catch(() => {})
  }

  // -- Position / progress -----------------------------------------------

  onProgressInput(event) {
    this.sliderDragging = true
    const percent = Math.round(Number(event.target.value) * 100)
    if (this.hasReadoutTarget) this.readoutTarget.textContent = `${percent}%`
  }

  onProgressChange(event) {
    this.sliderDragging = false
    this.view?.goToFraction(Number(event.target.value))
  }

  onRelocate(event) {
    this.hideSelectionMenu()
    this.closeAnnotationPopover()
    this.closeLookupCard()

    const { cfi, fraction, tocItem, range } = event.detail
    const percent = Math.round((fraction ?? 0) * 100)
    this.currentFraction = fraction ?? 0

    this.updateReadout(percent, fraction ?? 0, tocItem)
    this.updateTocHighlight(tocItem)
    if (this.hasProgressSliderTarget && !this.sliderDragging) this.progressSliderTarget.value = fraction ?? 0

    const position = { cfi, fraction, percent, context: this.buildPositionContext(range) }
    if (this.placeHeld) this.heldPosition = position
    else this.queuePosition(position)
  }

  queuePosition(position) {
    this.pendingPosition = position
    if (this.saveTimer) clearTimeout(this.saveTimer)
    this.saveTimer = setTimeout(() => this.flushPosition(), SAVE_DEBOUNCE_MS)
  }

  updateReadout(percent, fraction, tocItem) {
    if (!this.hasReadoutTarget) return

    if (this.hasTextLengthValue && this.textLengthValue > 0) {
      const total = Math.floor(this.textLengthValue / BYTES_PER_LOCATION) + 1
      const current = Math.floor((fraction * this.textLengthValue) / BYTES_PER_LOCATION) + 1
      this.readoutTarget.textContent = `${percent}% · Loc ${current} of ${total}`
    } else {
      this.readoutTarget.textContent = tocItem?.label ? `${percent}% · ${tocItem.label}` : `${percent}%`
    }
  }

  async flushPosition() {
    const position = this.pendingPosition
    this.pendingPosition = null
    if (!position) return

    // context {exact, before, after} — captured at relocate time by
    // buildPositionContext() — is what lets the server resolve this
    // position back to a raw byte offset in the Kindle's own MOBI text
    // stream for write-back (Reader::Anchor.locate, driven by
    // KindleWritebackJob); an empty context just means "no write-back
    // this time" server-side (ReaderController#update_position's
    // "no_context" outcome), never an error here.
    const body = {
      cfi: position.cfi, fraction: position.fraction, percent: position.percent,
      cfi_sha256: this.fileSha256, context: position.context || {}, variant: this.positionVariantValue
    }
    try {
      const data = await this.putPosition(body)
      this.handleWritebackDecision(data?.writeback, body)
    } catch (error) {
      console.error("[reader] failed to save position", error)
      // Re-queue for the next debounced/pagehide flush so a transient
      // network/5xx failure doesn't drop reading progress — unless a newer
      // relocate already queued a fresher position, which wins.
      if (!this.pendingPosition) this.pendingPosition = position
    }
  }

  // -- Kindle sync ----------------------------------------------------------
  //
  // Three independent pieces, all funneling through goToKindlePosition()
  // for "jump to where the Kindle is": (1) open-time — once the book has
  // opened, a one-shot GET /state either surfaces a dismissible top banner
  // ("Kindle is further ahead — Go?") or, if this is the very first time
  // this book has been opened on the web (no saved web position at all),
  // silently jumps there; (2) a 30s live poll while the tab is visible,
  // surfacing a non-modal auto-dismissing toast when the Kindle's own
  // last-synced reading state has moved further than the web position
  // since the poll started; (3) the "skipped_backward" write-back outcome
  // (a *web* position landing behind the Kindle's, handled by
  // handleWritebackDecision(), below) offering to move the Kindle back —
  // the opposite direction from (1)/(2), but the same banner UI.

  async fetchReaderState() {
    if (!this.hasStateUrlValue) return null
    try {
      const response = await fetch(this.stateUrlValue, { headers: { Accept: "application/json" } })
      if (!response.ok) throw new Error(`fetch ${this.stateUrlValue} -> ${response.status}`)
      return await response.json()
    } catch (error) {
      console.error("[reader] failed to fetch reader state", error)
      return null
    }
  }

  async syncWithKindleOnOpen() {
    const state = await this.fetchReaderState()
    if (!state) return
    this.rememberKindleMtime(state.kindle)
    const kindle = state.kindle
    if (!kindle) return

    if (state.web == null) {
      // No web position at all — this book has only ever been read on
      // the Kindle, so there's nothing to compare against; just go there.
      await this.goToKindlePosition(kindle)
      return
    }
    if (typeof kindle.percent !== "number") return

    const webPercent = state.web.percent ?? 0
    if (kindle.percent > webPercent + SYNC_PERCENT_SLACK) {
      this.showSyncBanner({
        kind: "open-sync",
        message: `${kindle.device_name || "Kindle"} is at ${Math.round(kindle.percent)}% — Go there?`,
        actionLabel: "Go",
        onAction: () => this.goToKindlePosition(kindle)
      })
    }
  }

  // -- Live poll: GET /state every 30s while the tab is visible -----------

  armLivePoll() {
    this.clearLivePoll()
    if (document.visibilityState !== "visible" || !this.view) return
    this.pollFailures = 0
    this.pollTimer = setInterval(() => this.pollKindleState(), LIVE_POLL_INTERVAL_MS)
  }

  clearLivePoll() {
    if (this.pollTimer) clearInterval(this.pollTimer)
    this.pollTimer = null
  }

  handleVisibilityChange() {
    if (document.visibilityState === "visible") {
      this.armLivePoll()
      this.acquireWakeLock() // released while hidden — the platform lock doesn't survive a background tab
      return
    }
    this.clearLivePoll()
    this.releaseWakeLock()
    // The same reliable-fallback reasoning as the pagehide listener in
    // connect() — visibilitychange -> hidden fires for tab switches, tab
    // close, and OS backgrounding alike (including on iOS Safari, where
    // beforeunload/pagehide aren't dependable), so this is the one place
    // guaranteed to catch a pending debounced save before Stimulus's own
    // disconnect() might never run. No-op via flushPosition()'s own guard
    // when there's nothing pending.
    this.flushPosition()
  }

  async pollKindleState() {
    // Unobtrusive: skip this tick entirely (rather than showing something
    // over it) while any drawer/sheet/selection/annotation/lookup UI is
    // up — the next tick, 30s later, re-evaluates from scratch.
    if (this.hasOpenPanel() || this.isSelectionMenuOpen() || this.isLookupCardOpen() || this.isAnnotationPopoverOpen()) return

    const state = await this.fetchReaderState()
    if (!state) {
      this.pollFailures += 1
      if (this.pollFailures >= LIVE_POLL_MAX_FAILURES) this.clearLivePoll()
      return
    }
    this.pollFailures = 0

    const kindle = state.kindle
    if (!kindle || typeof kindle.percent !== "number") return
    if (!this.rememberKindleMtime(kindle)) return // not newer than the mtime already considered

    const currentPercent = this.currentFraction * 100
    if (kindle.percent > currentPercent + SYNC_PERCENT_SLACK) {
      this.showSyncToast({
        message: `${kindle.device_name || "Kindle"} kept reading — now at ${Math.round(kindle.percent)}%`,
        actionLabel: "Go",
        onAction: () => this.goToKindlePosition(kindle)
      })
    }
  }

  // Advances this.kindleMtimeBaseline to kindle.content_mtime and returns
  // true, but only if it's actually newer than what's already been
  // considered (open-time sync's own fetch counts as the first "seen"
  // value) — false means "nothing new, don't re-toast the same mtime".
  rememberKindleMtime(kindle) {
    if (!kindle?.content_mtime) return false
    const mtime = Date.parse(kindle.content_mtime)
    if (Number.isNaN(mtime)) return false
    if (this.kindleMtimeBaseline != null && mtime <= this.kindleMtimeBaseline) return false
    this.kindleMtimeBaseline = mtime
    return true
  }

  // Shared "go to where the Kindle is" resolution for the open-time
  // banner, the live-poll toast, and (from the opposite direction — see
  // handleWritebackDecision()) nothing yet, since moving the Kindle back
  // doesn't move the web view. Prefers a text search hit for the synced
  // position's own snippet (precise, survives re-pagination/EPUB-vs-MOBI
  // offset differences) and falls back to the coarser percent when there's
  // no snippet or none of its words are there. Either way,
  // the resulting 'relocate' event feeds the normal debounced-save flow
  // (onRelocate/flushPosition, above), persisting the jump like any other
  // navigation.
  async goToKindlePosition(kindle) {
    if (!this.view || !kindle) return
    try {
      const cfi = kindle.snippet?.exact ? await this.locateSnippetCfi(kindle.snippet, (kindle.percent || 0) / 100) : null
      if (cfi) await this.view.goTo(cfi)
      else if (typeof kindle.percent === "number") await this.view.goToFraction(kindle.percent / 100)
    } catch (error) {
      console.error("[reader] failed to go to kindle position", error)
    }
  }

  async locateSnippetCfi(snippet, fraction) {
    try {
      const passages = await Passages.read(this.view.book.sections)
      const page = passages.findPage(snippet, fraction)
      return page && this.view.getCFI(page.index, page.range)
    } catch (error) {
      console.error("[reader] failed to locate kindle snippet", error)
      return null
    }
  }

  // -- Sync banner (top, dismissible) --------------------------------------

  showSyncBanner({ kind, message, actionLabel, onAction }) {
    if (!this.hasSyncBannerTarget) return
    this.syncBannerTarget.replaceChildren()
    this.syncBannerTarget.dataset.syncBannerKind = kind || ""

    const text = document.createElement("span")
    text.className = "reader-sync-banner__text"
    text.textContent = message
    this.syncBannerTarget.append(text)

    if (actionLabel && onAction) {
      const action = document.createElement("button")
      action.type = "button"
      action.className = "btn btn--primary reader-sync-banner__action"
      action.textContent = actionLabel
      action.addEventListener("click", () => {
        this.dismissSyncBanner(kind)
        onAction()
      })
      this.syncBannerTarget.append(action)
    }

    const dismiss = document.createElement("button")
    dismiss.type = "button"
    dismiss.className = "reader-icon-btn reader-sync-banner__dismiss"
    dismiss.setAttribute("aria-label", "Dismiss")
    dismiss.textContent = "✕"
    dismiss.addEventListener("click", () => this.dismissSyncBanner(kind))
    this.syncBannerTarget.append(dismiss)

    this.syncBannerTarget.classList.add("is-open")
  }

  // User-initiated dismiss or action (as opposed to closeSyncBanner(),
  // which is also called incidentally e.g. when a drawer opens over it) —
  // for the "backward" kind (see handleWritebackDecision()) this is what
  // makes the prompt "one-time-per-session": once acted on or dismissed,
  // it won't ask again for the rest of this page's lifetime.
  dismissSyncBanner(kind) {
    if (kind === "backward") this.backwardPromptDismissed = true
    this.closeSyncBanner()
  }

  closeSyncBanner() {
    if (this.hasSyncBannerTarget) this.syncBannerTarget.classList.remove("is-open")
  }

  isSyncBannerOpen() {
    return this.hasSyncBannerTarget && this.syncBannerTarget.classList.contains("is-open")
  }

  // -- Sync toast (non-modal, auto-dismissing) -----------------------------

  showSyncToast({ message, actionLabel, onAction }) {
    if (!this.hasSyncToastTarget) return
    this.syncToastTarget.replaceChildren()

    const text = document.createElement("span")
    text.className = "reader-sync-toast__text"
    text.textContent = message
    this.syncToastTarget.append(text)

    if (actionLabel && onAction) {
      const action = document.createElement("button")
      action.type = "button"
      action.className = "btn btn--primary reader-sync-toast__action"
      action.textContent = actionLabel
      action.addEventListener("click", () => {
        this.closeSyncToast()
        onAction()
      })
      this.syncToastTarget.append(action)
    }

    const dismiss = document.createElement("button")
    dismiss.type = "button"
    dismiss.className = "reader-icon-btn reader-sync-toast__dismiss"
    dismiss.setAttribute("aria-label", "Dismiss")
    dismiss.textContent = "✕"
    dismiss.addEventListener("click", () => this.closeSyncToast())
    this.syncToastTarget.append(dismiss)

    this.syncToastTarget.classList.add("is-open")
    if (this.syncToastTimer) clearTimeout(this.syncToastTimer)
    this.syncToastTimer = setTimeout(() => this.closeSyncToast(), SYNC_TOAST_AUTO_DISMISS_MS)
  }

  closeSyncToast() {
    if (this.syncToastTimer) clearTimeout(this.syncToastTimer)
    this.syncToastTimer = null
    if (this.hasSyncToastTarget) this.syncToastTarget.classList.remove("is-open")
  }

  isSyncToastOpen() {
    return this.hasSyncToastTarget && this.syncToastTarget.classList.contains("is-open")
  }

  // -- Write-back decision (opposite direction: web position behind the
  //    Kindle's own) ---------------------------------------------------

  // {"writeback": "disabled"|"no_context"|"skipped_backward"|"enqueued"} —
  // see ReaderController#update_position. Only "skipped_backward" needs a
  // client reaction: the server declined to push this web position to the
  // Kindle because it's further behind than the Kindle's own last-synced
  // position, so offer to override with confirm_backward.
  handleWritebackDecision(decision, payload) {
    if (decision !== "skipped_backward") {
      // A "backward" banner shown by an earlier flush is now stale: either
      // this flush caught up (decision is "enqueued") or write-back no
      // longer applies at all. Its onAction closure still captures that
      // earlier flush's payload, so leaving the banner up risks the user
      // confirming a move with a stale cfi/fraction/context -- overwriting
      // the current, further-along saved position (and regressing the
      // physical Kindle to match it) on tap.
      if (this.hasSyncBannerTarget && this.syncBannerTarget.dataset.syncBannerKind === "backward") {
        this.closeSyncBanner()
      }
      return
    }
    if (this.backwardPromptDismissed) return
    this.showSyncBanner({
      kind: "backward",
      message: "Kindle is further ahead — move it back to here?",
      actionLabel: "Move Kindle back",
      onAction: () => this.confirmMoveKindleBack(payload)
    })
  }

  async confirmMoveKindleBack(payload) {
    try {
      await this.putPosition({ ...payload, confirm_backward: true })
    } catch (error) {
      console.error("[reader] failed to confirm move-kindle-back", error)
    }
  }

  async putPosition(body) {
    const response = await fetch(this.positionUrlValue, {
      method: "PUT",
      headers: {
        "Content-Type": "application/json",
        "X-CSRF-Token": this.csrfTokenValue,
        "Accept": "application/json"
      },
      body: JSON.stringify(body),
      keepalive: true
    })
    if (!response.ok) throw new Error(`PUT ${this.positionUrlValue} -> ${response.status}`)
    return response.json()
  }

  // -- Position context capture --------------------------------------------
  //
  // context.exact/before/after ride along on every debounced position save
  // (flushPosition(), above) as plain rendered-text snippets anchored at
  // the relocate event's own `range` — foliate-js's "visible range", i.e.
  // this page's/viewport's start (see paginator.js's #getVisibleRange).
  // Server-side, Reader::Anchor.locate() compares letters and digits only,
  // to resolve a raw byte offset in the text of the Kindle's own file, for
  // write-back (KindleWritebackJob) and for a Kindle that opens the book at
  // this page (Reader::WebPlace) — so this only needs a best-effort, *bounded* walk
  // of the rendered DOM text near that point, not anything byte-precise.
  buildPositionContext(range) {
    if (!range?.startContainer) return {}
    try {
      const doc = range.startContainer.ownerDocument
      const root = doc?.body || doc?.documentElement
      if (!root) return {}

      const exact = this.walkTextForward(root, range.startContainer, range.startOffset, CONTEXT_EXACT_CHARS)
      const exactText = this.collapseWhitespace(exact.text).trim()
      if (!exactText) return {}

      const before = this.walkTextBackward(root, range.startContainer, range.startOffset, CONTEXT_BEFORE_CHARS)
      const after = this.walkTextForward(root, exact.endContainer, exact.endOffset, CONTEXT_AFTER_CHARS)

      return {
        exact: exactText,
        before: this.collapseWhitespace(before.text).trim(),
        after: this.collapseWhitespace(after.text).trim()
      }
    } catch (error) {
      console.error("[reader] failed to capture position context", error)
      return {}
    }
  }

  // Collects rendered text forward from (container, offset), stopping as
  // soon as maxChars (+ some whitespace-collapsing slack) is reached —
  // bounded, so this stays cheap even on relocate events that fire
  // rapidly during a scroll. Returns where it stopped (endContainer/
  // endOffset) so a caller can chain a second walk onward from there (see
  // the "after" snippet in buildPositionContext(), above). `container` may
  // be a text node (the common case — foliate-js's own visible-range
  // start is usually bisected into one) or an element (offset always 0
  // there — see getVisibleRange() in paginator.js), in which case this
  // starts from the first text node inside/after it.
  walkTextForward(root, container, offset, maxChars) {
    const doc = root.ownerDocument || root
    const budget = maxChars + CONTEXT_WALK_SLACK
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT)
    walker.currentNode = container
    let node = container.nodeType === Node.TEXT_NODE ? container : walker.nextNode()

    let text = ""
    let endContainer = container
    let endOffset = offset

    while (node && text.length < budget) {
      const value = node.nodeValue || ""
      const startInNode = node === container ? offset : 0
      const remaining = budget - text.length
      const slice = value.slice(startInNode, startInNode + remaining)
      text += slice
      endContainer = node
      endOffset = startInNode + slice.length
      node = walker.nextNode()
    }

    return { text: text.slice(0, budget), endContainer, endOffset }
  }

  // Same idea, backward — collects rendered text preceding (container,
  // offset), keeping only the tail (the part closest to that point) once
  // the budget is met.
  walkTextBackward(root, container, offset, maxChars) {
    const doc = root.ownerDocument || root
    const budget = maxChars + CONTEXT_WALK_SLACK
    const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT)
    walker.currentNode = container
    let node = container.nodeType === Node.TEXT_NODE ? container : walker.previousNode()

    let text = ""
    while (node && text.length < budget) {
      const value = node.nodeValue || ""
      const endInNode = node === container ? offset : value.length
      const remaining = budget - text.length
      const start = Math.max(0, endInNode - remaining)
      text = value.slice(start, endInNode) + text
      node = walker.previousNode()
    }

    return { text: text.slice(-budget) }
  }

  collapseWhitespace(text) {
    return text.replace(/\s+/g, " ")
  }

  // -- Loading / error states ----------------------------------------------

  showLoading() {
    if (this.hasLoadingTarget) this.loadingTarget.hidden = false
  }

  hideLoading() {
    if (this.hasLoadingTarget) this.loadingTarget.hidden = true
  }

  // Built with DOM calls (not innerHTML/template strings) since book- and
  // server-controlled text (titles, TOC labels, search excerpts) is never
  // trusted enough to interpolate into markup.
  showError() {
    this.hideLoading()
    this.viewportTarget.replaceChildren()
    const wrap = document.createElement("div")
    wrap.className = "reader-empty"
    const message = document.createElement("p")
    message.textContent = this.formatValue === "pdf"
      ? "This file couldn't be opened for reading. PDF reading isn't fully supported yet."
      : "This file couldn't be opened for reading."
    const retry = document.createElement("button")
    retry.type = "button"
    retry.className = "btn btn--quiet"
    retry.textContent = "Try again"
    retry.addEventListener("click", () => this.retry())
    wrap.append(message, retry)
    this.viewportTarget.append(wrap)
  }
}
