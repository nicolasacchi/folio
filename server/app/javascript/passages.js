// Finds a passage in a book by its words, whatever became of the markup around
// it: a book can be replaced by a new version, and a CFI saved in the old one
// then names another place or none. Letters and digits alone are compared, as
// Reader::Anchor does on the server: white space, quotes, dashes and accents
// differ between two versions, and between the Kindle's text and the EPUB's.

// Letters of the passage looked for as they are.
const NEEDLE = 80
// When those are not in the book word for word: the length of the pieces looked
// for one by one, and how far apart two of them may place the passage and still
// agree.
const PIECE = 24
const DRIFT = 10

const NOT_LETTERS = /[^\p{L}\p{Nd}]/gu
const EDGES = /^([^\p{L}\p{Nd}]*).*?([^\p{L}\p{Nd}]*)$/su

const folds = new Map()

// The letters one character stands for, in one form for all the ways it can be
// written; "" for anything else.
function fold(character) {
  let folded = folds.get(character)
  if (folded === undefined) {
    folded = character.normalize("NFKD").replace(NOT_LETTERS, "").toLowerCase()
    folds.set(character, folded)
  }
  return folded
}

function lettersOf(text) {
  let letters = ""
  for (const character of text || "") letters += fold(character)
  return letters
}

function isText(node) {
  const parent = node.parentElement?.localName
  return parent !== "script" && parent !== "style"
}

// The letters of one section, and which character of which text node each is.
function readSection(index, doc) {
  const root = doc.body || doc.documentElement
  const walker = doc.createTreeWalker(root, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_CDATA_SECTION)
  const nodes = []
  const parts = []
  const at = [] // node number and offset, by turns
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (!isText(node)) continue
    let offset = 0
    for (const character of node.nodeValue) {
      const folded = fold(character)
      parts.push(folded)
      for (let i = 0; i < folded.length; i++) at.push(nodes.length, offset)
      offset += character.length
    }
    nodes.push(node)
  }
  return { index, doc, nodes, letters: parts.join(""), at: Uint32Array.from(at) }
}

export class Passages {
  // sections: a foliate-js book's.
  static async read(sections) {
    const read = []
    for (const [ index, section ] of (sections || []).entries()) {
      const doc = await section.createDocument?.()
      if (doc) read.push(readSection(index, doc))
    }
    return new Passages(read)
  }

  constructor(sections) {
    this.sections = sections
    this.length = 0
    for (const section of sections) {
      section.start = this.length // letters before it in the book
      this.length += section.letters.length
    }
  }

  // Where the page that began with the words `exact` begins now: { index, range },
  // or null. fraction: how far into the book it was, which settles between
  // places that fit equally. With its first words gone, the unchanged words
  // nearest to it say where it was.
  findPage({ exact, before, after }, fraction) {
    const nearest = (hits) => {
      const wanted = (fraction || 0) * this.length
      const distance = ({ section, at }) => Math.abs(section.start + at - wanted)
      return hits.reduce((best, hit) => distance(hit) < distance(best) ? hit : best)
    }
    const start = this.start(exact, before, after, nearest) || this.startByPieces(exact, before, after, true)
    if (!start) return null

    const { section, at } = start
    return { index: section.index, range: this.range(section, at, Math.min(at + PIECE, section.letters.length) - 1) }
  }

  // The whole passage as { index, range }, or null when it is not there or
  // nothing says which of several it is. sectionIndex: where it was, if known.
  findPassage(text, sectionIndex) {
    const sameSection = (hits) => {
      const there = hits.filter(({ section }) => section.index === sectionIndex)
      return there.length === 1 ? there[0] : null
    }
    const letters = lettersOf(text)
    const start = this.start(text, "", "", sameSection) || this.startByPieces(text, "", "", false)
    if (!start) return null

    const { section, at } = start
    const end = this.end(section, at, letters)
    return end === null ? null : { index: section.index, range: this.range(section, at, end, text) }
  }

  start(exact, before, after, settle) {
    const letters = lettersOf(exact)
    if (!letters) return null
    const needle = letters.slice(0, NEEDLE)
    const hits = this.hits(needle)
    if (hits.length < 2) return hits[0] || null

    const left = lettersOf(before)
    const right = (letters + lettersOf(after)).slice(needle.length)
    let best = []
    let most = -1
    for (const hit of hits) {
      const same = sameBefore(hit.section.letters, hit.at, left) + sameAfter(hit.section.letters, hit.at + needle.length, right)
      if (same > most) best = []
      if (same >= most) best.push(hit)
      most = Math.max(most, same)
    }
    return best.length === 1 ? best[0] : settle(best)
  }

  // By pieces of the passage and of what stood around it that are in the book
  // once: the one nearest to its start that a second one agrees with, or, when
  // `alone` will do, the nearest.
  startByPieces(exact, before, after, alone) {
    const left = lettersOf(before)
    const all = left + lettersOf(exact) + lettersOf(after)
    const found = []
    for (let first = 0; first + PIECE <= all.length; first += PIECE) {
      const hits = this.hits(all.slice(first, first + PIECE), 2)
      if (hits.length !== 1) continue
      const fromStart = first - left.length
      found.push({ section: hits[0].section, at: hits[0].at - fromStart, distance: Math.abs(fromStart) })
    }
    found.sort((a, b) => a.distance - b.distance)
    const agreed = found.find((one) => found.some((other) =>
      other !== one && other.section === one.section && Math.abs(other.at - one.at) <= DRIFT))
    const start = agreed || (alone ? found[0] : null)
    if (!start) return null
    return { section: start.section, at: Math.min(Math.max(start.at, 0), start.section.letters.length - 1) }
  }

  // The last letter of the passage that starts at `at`: where it ends as it was,
  // else where its last words are.
  end(section, at, letters) {
    if (section.letters.startsWith(letters, at)) return at + letters.length - 1
    const tail = letters.slice(-Math.min(NEEDLE, Math.floor(letters.length / 2)))
    if (tail.length < PIECE) return null
    const found = section.letters.indexOf(tail, at)
    return found === -1 || found + tail.length - at > letters.length * 2 ? null : found + tail.length - 1
  }

  hits(needle, most = Infinity) {
    const hits = []
    for (const section of this.sections) {
      for (let at = section.letters.indexOf(needle); at !== -1; at = section.letters.indexOf(needle, at + 1)) {
        hits.push({ section, at })
        if (hits.length >= most) return hits
      }
    }
    return hits
  }

  // From one letter to another, with the quotes and full stops `text` has at
  // its two ends.
  range(section, first, last, text = "") {
    const [ , lead, trail ] = text.trim().match(EDGES) || [ "", "", "" ]
    const start = this.letterAt(section, first)
    const end = this.letterAt(section, last)
    let from = start.offset
    if (lead && start.node.nodeValue.slice(0, from).endsWith(lead)) from -= lead.length
    let to = end.offset + String.fromCodePoint(end.node.nodeValue.codePointAt(end.offset)).length
    if (trail && end.node.nodeValue.startsWith(trail, to)) to += trail.length

    const range = section.doc.createRange()
    range.setStart(start.node, from)
    range.setEnd(end.node, to)
    return range
  }

  letterAt(section, letter) {
    return { node: section.nodes[section.at[letter * 2]], offset: section.at[letter * 2 + 1] }
  }
}

function sameBefore(letters, at, other) {
  let count = 0
  while (count < other.length && count < at && letters[at - count - 1] === other[other.length - count - 1]) count += 1
  return count
}

function sameAfter(letters, at, other) {
  let count = 0
  while (count < other.length && letters[at + count] === other[count]) count += 1
  return count
}
