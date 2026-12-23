require "rails_helper"

RSpec.describe "Kindle catalog screens", type: :request do
  include_context "with a catalog device"

  before { preparation_pending(false) }

  def digest(kind, name) = KindleCatalog::Keys.digest(kind, name)

  describe "k, p and q" do
    it "defaults to the front, and so does a blank or non-string k" do
      screen
      expect(json).to include("screen" => "front", "key" => "front", "up" => nil)

      screen("")
      expect(json["screen"]).to eq("front")

      get "/api/v1/catalog/screen", params: { k: [ "new" ] }, headers: headers
      expect(json["screen"]).to eq("front")
    end

    it "is 404 not_found for an unknown key, a malformed one, and a key with an argument it does not take" do
      %w[nonsense new:x front:a all:é authors:aa author:xyz ser:0123456789abcdef shelf:0123456789abcdef
         book:short book:E7B5786676CAD3A14FD9 cat:fiction catall:fiction all:Z notes:xyz].each do |key|
        screen(key)

        expect(response).to have_http_status(:not_found), key
        expect(json).to eq("ok" => false, "error" => "not_found")
      end
    end

    it "clamps p to the last page and says which page it is" do
      create_list(:book, 9)

      screen("new", p: "999")
      expect(json).to include("page" => 2, "pages" => 2, "total" => 9)
      expect(json["rows"].size).to eq(1)

      screen("new", p: "0")
      expect(json["page"]).to eq(1)

      screen("new", p: "abc")
      expect(json["page"]).to eq(1)
    end

    it "pages by eight" do
      create_list(:book, 17)

      screen("new")

      expect(json).to include("page" => 1, "pages" => 3, "total" => 17, "meta" => "17 books")
      expect(json["rows"].size).to eq(8)
    end

    it "keeps q to 80 bytes, cut at a character boundary" do
      screen("search", q: "é" * 100)

      expect(response).to have_http_status(:ok)
      expect(json["title"].scan("é").size).to eq(40)
    end

    it "answers 'Type a word or two first.' to a search with an empty q" do
      screen("search", q: "   ")

      expect(json).to include("screen" => "list", "total" => 0, "empty" => "Type a word or two first.", "rows" => [])
    end

    it "survives q with FTS syntax characters" do
      create(:book, title: "Plain Title")

      [ %q(" OR *), "title:(a", "NEAR(", "'; DROP TABLE books; --" ].each do |query|
        screen("fulltext", q: query)

        expect(response).to have_http_status(:ok), query
      end
    end
  end

  describe "front" do
    it "puts the series' next book first, then the newest, five rows in all" do
      first = kindle_book(title: "One", author: "A. Author", series: "The Tidewater Quartet", series_index: 1)
      second = kindle_book(title: "Two", author: "A. Author", series: "The Tidewater Quartet", series_index: 2)
      kindle_book(title: "Three", author: "A. Author", series: "The Tidewater Quartet", series_index: 3)
      deliver(first, delivered_at: Time.current)
      create_list(:book, 6)

      screen

      next_row = json["sections"].first
      expect(next_row["title"]).to eq("Next in your series")
      expect(next_row["rows"].map { |row| row["id"] }).to eq([ second.public_id ])
      expect(next_row["rows"].first["sub"]).to eq("The Tidewater Quartet #2")
      expect(json["sections"].sum { |section| section["rows"].size }).to eq(5)
      expect(json["sections"].last["more"]).to eq("k" => "new", "label" => "All new")
    end

    it "skips a next book this Kindle has, an external entry, and a protected one" do
      first = kindle_book(title: "One", series: "S", series_index: 1)
      have = kindle_book(title: "Two", series: "S", series_index: 2)
      protected_book = create(:book, title: "Three", series: "S", series_index: 3)
      create(:book_file, book: protected_book, format: "epub", drm: "adept")
      create(:book, title: "Four", series: "S", series_index: 4, external_entry: true, store: "Kobo")
      fifth = kindle_book(title: "Five", series: "S", series_index: 5)
      deliver(first, delivered_at: Time.current)
      deliver(have, delivered_at: Time.current)

      screen

      expect(json["sections"].first["rows"].map { |row| row["id"] }).to eq([ fifth.public_id ])
    end

    it "keeps a next book that is queued but not yet delivered, as queued" do
      first = kindle_book(title: "One", series: "S", series_index: 1)
      queued = kindle_book(title: "Two", series: "S", series_index: 2)
      kindle_book(title: "Three", series: "S", series_index: 3)
      deliver(first, delivered_at: Time.current)
      deliver(queued)

      screen

      rows = json["sections"].first["rows"]
      expect(rows.map { |row| row["id"] }).to eq([ queued.public_id ])
      expect(rows.first["state"]).to eq("queued")
    end

    it "has Notes among the links only when notes are on, and In text only when something is indexed" do
      screen
      expect(json["nav"].map { |link| link["k"] }).to eq(%w[authors series shelves all notes device])
      expect(json["fulltext"]).to be(false)

      device.update!(catalog_notes: false)
      create(:book, has_fulltext: true)
      screen
      expect(json["nav"].map { |link| link["k"] }).to eq(%w[authors series shelves all device])
      expect(json["fulltext"]).to be(true)
    end

    it "sends no section without rows" do
      screen

      expect(json["sections"]).to eq([])
      expect(json["meta"]).to eq("0 books")
    end
  end

  describe "grids" do
    before do
      create(:book, title: "The Salt Meridian", author: "Émile Fontenoy", series: "Écho")
      create(:book, title: "Été", author: "Ilse Varga")
      create(:book, title: "42 Ways", author: "Zed")
      create(:book, title: "Apple", author: nil)
    end

    it "has 27 cells A to Z then #, a null key for an empty letter" do
      screen("authors")

      expect(json["cells"].size).to eq(27)
      expect(json["cells"].map { |cell| cell["label"] }).to eq(("A".."Z").to_a + [ "#" ])
      expect(json["cells"].find { |cell| cell["label"] == "X" }).to eq("k" => nil, "label" => "X", "count" => 0)
      expect(json["cells"].find { |cell| cell["label"] == "I" }).to eq("k" => "authors:i", "label" => "I", "count" => 1)
    end

    it "files authors and series under their transliterated letter, titles as stored" do
      screen("authors")
      expect(json["cells"].find { |cell| cell["label"] == "E" }["count"]).to eq(1)
      expect(json["meta"]).to eq("3 authors")

      screen("series")
      expect(json["cells"].find { |cell| cell["label"] == "E" }["count"]).to eq(1)

      screen("all")
      counts = json["cells"].to_h { |cell| [ cell["label"], cell["count"] ] }
      expect(counts).to include("T" => 1, "A" => 1, "#" => 2) # Été and 42 Ways
      expect(json["meta"]).to eq("4 books")
    end
  end

  describe "lists" do
    it "lists titles under a letter, ignoring case, by title" do
      create(:book, title: "banana")
      create(:book, title: "Apple")
      create(:book, title: "Avocado")

      screen("all:a")

      expect(json["rows"].map { |row| row["title"] }).to eq(%w[Apple Avocado])
      expect(json).to include("title" => "Books: A", "up" => { "k" => "all", "label" => "All books" })
    end

    it "lists authors under a letter as navigation rows with counts, resolving a digest to their books" do
      create(:book, title: "B", author: "Mabel Okonjo-Hart", series: "Tides", series_index: 2)
      create(:book, title: "A", author: "Mabel Okonjo-Hart", series: "Tides", series_index: 1)
      create(:book, title: "C", author: "Mabel Okonjo-Hart")
      create(:book, title: "Other", author: "Zed")

      screen("authors:m")
      row = json["rows"].first
      expect(row).to eq("t" => "nav", "k" => "author:#{digest('author', 'Mabel Okonjo-Hart')}",
                        "label" => "Mabel Okonjo-Hart", "meta" => "3 books")
      expect(json).to include("title" => "Authors: M", "meta" => "1 author")

      screen(row["k"])
      expect(json["rows"].map { |book| book["title"] }).to eq(%w[A B C])
      expect(json["rows"].map { |book| book["sub"] }).to eq([ "Tides #1", "Tides #2", "" ])
      expect(json).to include("title" => "Mabel Okonjo-Hart", "up" => { "k" => "authors:m", "label" => "Authors" })
    end

    it "lists a series in reading order" do
      create(:book, title: "Second", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 2)
      create(:book, title: "First", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 1)

      screen("series:t")
      expect(json["rows"].first).to include("t" => "nav", "label" => "The Tidewater Quartet", "meta" => "2 books",
                                            "k" => "ser:60608679b0675fc2")

      screen("ser:60608679b0675fc2")
      expect(json["rows"].map { |book| book["title"] }).to eq(%w[First Second])
      expect(json["rows"].first["sub"]).to eq("Ilse Varga · #1")
    end

    it "answers 404 for the digest of a name that is not there, and for a letter with nothing under it" do
      screen("author:0123456789abcdef")
      expect(response).to have_http_status(:not_found)

      screen("authors:q")
      expect(response).to have_http_status(:not_found)
    end

    it "lists books without a category, and the shelves" do
      create(:book, title: "Loose", category: nil)
      create(:book, title: "Filed", category: "fiction/sf")
      create(:book, title: "Filed too", category: "fiction")
      create(:book, title: "Practical one", category: "practical")
      SmartShelf.create!(name: "Everything", rules: { "match" => "all", "conditions" => [ { "field" => "author", "op" => "equals", "value" => "Nobody" } ] })

      screen("uncat")
      expect(json["rows"].map { |row| row["title"] }).to eq([ "Loose" ])

      screen("shelves")
      keys = json["rows"].map { |row| row["k"] }
      expect(keys).to include("cat:fiction", "cat:practical", "uncat")
      expect(keys.last).to eq("shelf:#{digest('shelf', 'Everything')}")
    end

    it "lists a category: sub-shelves with 'All of' first, then each sub, then the books" do
      create(:book, title: "Space", category: "fiction/sf")
      create(:book, title: "Plain fiction", category: "fiction")

      screen("cat:fiction")
      expect(json["rows"].first).to include("t" => "nav", "k" => "catall:fiction", "meta" => "2 books")
      expect(json["rows"].map { |row| row["k"] }).to include("cat:fiction.sf")

      screen("cat:fiction.sf")
      expect(json["rows"].map { |row| row["title"] }).to eq([ "Space" ])

      screen("catall:fiction")
      expect(json["rows"].map { |row| row["title"] }).to contain_exactly("Space", "Plain fiction")
    end

    it "lists a category that has no sub-shelves as books" do
      create(:book, title: "Manual", category: "practical")

      screen("cat:practical")

      expect(json["rows"].map { |row| row["title"] }).to eq([ "Manual" ])
    end

    it "never sends a key kindled would reject" do
      create(:book, title: "Long", category: "fiction/#{'x' * 60}")
      create(:book, title: "Fine", category: "fiction/sf")

      screen("cat:fiction")

      expect(json["rows"].map { |row| row["k"] }).to all(match(/\A[a-z]+:[a-z0-9._]{1,40}\z/))
      expect(json["rows"].map { |row| row["k"] }).not_to include(a_string_matching(/xxx/))
    end

    it "lists a smart shelf by its digest" do
      create(:book, title: "On the shelf", author: "Someone")
      shelf = SmartShelf.create!(name: "Authored", rules: { "match" => "all", "conditions" => [ { "field" => "author", "op" => "equals", "value" => "Someone" } ] })

      screen("shelf:#{digest('shelf', 'Authored')}")

      expect(json["title"]).to eq(shelf.name)
      expect(json["rows"].map { |row| row["title"] }).to eq([ "On the shelf" ])
    end

    it "says 'This Kindle' in order: on the way, being removed, delivered, newest delivery first" do
      queued = kindle_book(title: "Queued")
      removing = kindle_book(title: "Removing")
      old = kindle_book(title: "Old")
      recent = kindle_book(title: "Recent")
      deliver(old, delivered_at: 3.days.ago)
      deliver(recent, delivered_at: 1.day.ago)
      deliver(removing, delivered_at: 2.days.ago, evict_requested_at: Time.current)
      deliver(queued)
      create(:delivery, book: kindle_book(title: "Not mine"), device: create(:device), delivered_at: Time.current)

      screen("device")

      expect(json["rows"].map { |row| [ row["title"], row["state"] ] }).to eq(
        [ [ "Queued", "queued" ], [ "Removing", "removing" ], [ "Recent", "on_device" ], [ "Old", "on_device" ] ]
      )
      expect(json["meta"]).to eq("1 on the way · 1 being removed")
    end

    it "says there is nothing when it is empty" do
      screen("device")

      expect(json).to include("rows" => [], "meta" => nil, "empty" => "Nothing on the way, and nothing delivered yet.")
    end

    it "only ever shows this device's own state in a row" do
      mine = kindle_book(title: "Mine")
      create(:delivery, book: mine, device: create(:device), delivered_at: Time.current)

      screen("new")

      expect(json["rows"].first["state"]).to eq("none")
    end
  end

  describe "row sublines and states" do
    it "joins author and series, else the year" do
      create(:book, title: "Seriesed", author: "Ilse Varga", series: "Quartet", series_index: 2.0, published_year: 2020)
      create(:book, title: "Yeared", author: "Bram", published_year: 2025)
      create(:book, title: "Half", author: "Bram", series: "Quartet", series_index: 2.5)
      create(:book, title: "Bare", author: nil)

      screen("new")

      subs = json["rows"].to_h { |row| [ row["title"], row["sub"] ] }
      expect(subs).to eq("Seriesed" => "Ilse Varga · Quartet #2", "Yeared" => "Bram · 2025",
                         "Half" => "Bram · Quartet #2.5", "Bare" => "")
    end

    it "folds the delivery state into the six list states" do
      kindle_book(title: "None")
      queued = kindle_book(title: "Queued")
      here = kindle_book(title: "Here")
      going = kindle_book(title: "Going")
      failed = create(:book, title: "Failed")
      drm = create(:book, title: "Drm")
      create(:book_file, book: drm, format: "epub", drm: "adept")
      deliver(queued)
      deliver(here, delivered_at: Time.current)
      deliver(going, delivered_at: 1.day.ago, evict_requested_at: Time.current)
      deliver(failed).update_column(:updated_at, 1.hour.ago)

      screen("new")
      states = json["rows"].to_h { |row| [ row["title"], row["state"] ] }

      expect(states).to eq("None" => "none", "Queued" => "queued", "Here" => "on_device", "Going" => "removing",
                           "Failed" => "failed", "Drm" => "unsendable")
    end
  end

  describe "search" do
    let!(:varga_one) { kindle_book(title: "The Salt Meridian", author: "Ilse Varga") }
    let!(:varga_two) { kindle_book(title: "Thirteen Tides", author: "Ilse Varga") }
    let!(:other) { kindle_book(title: "Nine Rooms", author: "Dario Venturi") }

    before do
      BookSearch.index_book!(varga_one, fulltext: "the oldest lamplighter on Cooper's Quay")
      BookSearch.index_book!(varga_two)
      BookSearch.index_book!(other, fulltext: "a lamplighter and a ferry")
    end

    it "searches titles, authors and series" do
      screen("search", q: "varga")

      expect(json["title"]).to eq("2 results for \"varga\"")
      expect(json["rows"].map { |row| row["id"] }).to contain_exactly(varga_one.public_id, varga_two.public_id)
      expect(json["rows"].map { |row| row["snippet"] }).to all(be_nil)
      expect(json["meta"]).to be_nil
    end

    it "says so when nothing matches, and singular for one" do
      screen("search", q: "zzyzx")
      expect(json).to include("title" => "No results for \"zzyzx\"", "total" => 0, "pages" => 1,
                              "empty" => "Nothing in Folio matches those words. Try fewer words, or a name.")

      screen("search", q: "venturi")
      expect(json["title"]).to eq("1 result for \"venturi\"")
    end

    it "searches inside books with snippets of [text, is_hit] pairs" do
      screen("fulltext", q: "lamplighter")

      expect(json["title"]).to eq("2 results for \"lamplighter\" in text")
      pairs = json["rows"].flat_map { |row| row["snippet"] }
      expect(pairs).to all(satisfy { |text, hit| text.is_a?(String) && [ true, false ].include?(hit) })
      expect(pairs.select(&:last).map { |text, _| text.downcase }).to all(eq("lamplighter"))
    end

    it "caps results at 40" do
      45.times { |n| BookSearch.index_book!(create(:book, title: "Tide #{n}")) }

      screen("search", q: "tide")

      expect(json).to include("total" => 40, "pages" => 5)
    end
  end

  describe "hostile text" do
    let(:hostile) { "<script>alert(1)</script><mark>x</mark> \"quoted\"\u0007 &amp; tail" }

    it "crosses as plain strings, never as markup or control characters" do
      book = kindle_book(title: hostile, author: "<b>Author</b>", series: "<i>Series</i>", series_index: 1,
                         description: "<p onclick=\"x()\">Blurb &lt;b&gt;bold&lt;/b&gt; <script>steal()</script> text</p>")
      BookSearch.index_book!(book, fulltext: "before <mark>fake hit</mark> and real lamplighter and \u0002forged\u0003 after")

      screen("book:#{book.public_id}")
      expect(json["title"]).not_to match(/[[:cntrl:]]/)
      expect(json["blurb"]).not_to include("<p", "<script", "onclick")
      expect(json["blurb"]).to include("Blurb <b>bold</b>")
      expect(json["by"]).to eq("<b>Author</b>") # plain text; kindled escapes it

      screen("fulltext", q: "lamplighter")
      pairs = json["rows"].first["snippet"]
      hits = pairs.select(&:last).map(&:first)
      expect(hits).to eq([ "lamplighter" ])
      expect(pairs.flatten.grep(String).join).not_to match(/[[:cntrl:]]/)
    end

    it "truncates every string at its cap" do
      long = "x" * 500
      book = kindle_book(title: long, author: long, description: long * 3)

      screen("book:#{book.public_id}")

      expect(json["title"].length).to eq(200)
      expect(json["by"].length).to eq(200)
      expect(json["blurb"].length).to eq(600)
      expect(json["blurb"]).to end_with("…")
    end
  end

  describe "book" do
    it "is 404 for an unknown public id, and carries no integer id anywhere" do
      screen("book:#{'0' * 20}")
      expect(response).to have_http_status(:not_found)

      book = kindle_book(title: "Real")
      screen("book:#{book.public_id}")
      expect(response.body).not_to include("\"id\":#{book.id},")
      expect(json["id"]).to eq(book.public_id)
    end

    it "says what links follow: series with its count, author, notes only with notes on and some to read" do
      book = kindle_book(title: "Two", author: "Ilse Varga", series: "Quartet", series_index: 2)
      kindle_book(title: "One", author: "Ilse Varga", series: "Quartet", series_index: 1)
      create(:annotation, book: book, device: device)

      screen("book:#{book.public_id}")
      expect(json["links"]).to eq([
        { "k" => "ser:#{digest('series', 'Quartet')}", "label" => "More in this series (2)" },
        { "k" => "author:#{digest('author', 'Ilse Varga')}", "label" => "More by this author" },
        { "k" => "notes:#{book.public_id}", "label" => "Notes (1)" }
      ])

      device.update!(catalog_notes: false)
      screen("book:#{book.public_id}")
      expect(json["links"].map { |link| link["k"].split(":").first }).to eq(%w[ser author])
    end

    it "leaves the series link out of a book with none, and meta null for a book with neither series nor year" do
      book = kindle_book(title: "Bare", author: nil)

      screen("book:#{book.public_id}")

      expect(json["meta"]).to be_nil
      expect(json["by"]).to eq("Unknown author")
      expect(json["links"]).to eq([])
      expect(json["cover"]).to be_nil
    end

    it "gives the size of the file this device would download, null while there is none" do
      book = kindle_book
      book.book_files.first.update_columns(size: 1_389_420)
      screen("book:#{book.public_id}")
      expect(json["size_bytes"]).to eq(1_389_420)

      screen("book:#{epub_book.public_id}")
      expect(json["size_bytes"]).to be_nil
    end

    it "reports the daemon's removals feature as true, false or null" do
      book = kindle_book
      screen("book:#{book.public_id}")
      expect(json["device"]).to eq("paused" => false, "removals" => nil)

      device.update!(daemon_features: { "removals" => true })
      screen("book:#{book.public_id}")
      expect(json["device"]["removals"]).to be(true)

      device.update!(daemon_features: { "removals" => false })
      screen("book:#{book.public_id}")
      expect(json["device"]["removals"]).to be(false)
    end

    it "serves the book of any state of a book that is protected, naming it unsendable" do
      book = create(:book, title: "Locked")
      create(:book_file, book: book, format: "epub", drm: "adept")

      screen("book:#{book.public_id}")

      expect(json["delivery"]).to include("state" => "unsendable", "reason" => "drm", "can_send" => false)
    end
  end

  describe "notes" do
    let!(:book) { kindle_book(title: "A Lantern for the Drowned") }

    it "lists highlights and notes, four to a page, newest first" do
      6.times { |n| create(:annotation, book: book, device: device, content: "Passage #{n}", added_at: n.days.ago) }
      create(:annotation, book: book, device: device, kind: "bookmark", content: nil)

      screen("notes")

      expect(json).to include("screen" => "text", "page" => 1, "pages" => 2, "total" => 6, "meta" => "6 notes")
      expect(json["items"].size).to eq(4)
      expect(json["items"].first).to include("quote" => "Passage 0", "source" => "A Lantern for the Drowned",
                                             "book" => book.public_id, "kind" => "highlight")

      screen("notes", p: "2")
      expect(json["items"].size).to eq(2)
    end

    it "shows a note-kind row as a note without a quote, and a highlight's own note beside its quote" do
      create(:annotation, book: book, device: device, kind: "note", content: "Check the dates.", added_at: 1.day.ago)
      create(:annotation, book: book, device: device, content: "A passage.", note: "Compare with book one.",
                          location_start: 1877, location_end: 1879, added_at: Time.current)

      screen("notes:#{book.public_id}")

      first, second = json["items"]
      expect(first).to include("kind" => "highlight", "quote" => "A passage.", "note" => "Compare with book one.",
                               "source" => nil, "where" => "loc. 1877–1879")
      expect(second).to include("kind" => "note", "quote" => nil, "note" => "Check the dates.", "where" => nil)
      expect(json).to include("title" => "A Lantern for the Drowned",
                              "up" => { "k" => "book:#{book.public_id}", "label" => "Book" })
    end

    it "lists a row that matches no book under its own title, and a row without a date" do
      create(:annotation, book: nil, device: device, raw_title: "Pocket Tide Tables 1911 (clippings)", added_at: nil)

      screen("notes")

      expect(json["items"].first).to include("source" => "Pocket Tide Tables 1911 (clippings)", "book" => nil,
                                             "when" => nil)
    end

    it "names who made each one, for a Kindle told about more than one reader, and nobody for a row nobody is known to have made" do
      nicola = create(:user, email_address: "nik@example.com", name: "Nicola")
      serena = create(:user, email_address: "serena@example.com", name: "Serena")
      create(:annotation, book: book, device: device, user: serena, content: "Hers.", added_at: 1.minute.ago)
      create(:annotation, book: book, device: device, user: nicola, content: "His.", added_at: 2.minutes.ago)
      create(:annotation, book: book, device: device, content: "Nobody's.", added_at: 3.minutes.ago)

      screen("notes")
      expect(json["items"].map { |item| item["who"] }).to eq([ "Serena", "Nicola", nil ])

      screen("notes:#{book.public_id}")
      expect(json["items"].map { |item| item["who"] }).to eq([ "Serena", "Nicola", nil ])
    end

    it "names nobody for a Kindle whose reader profiles are off, and while there is one reader only" do
      only = create(:user, email_address: "nik@example.com", name: "Nicola")
      create(:annotation, book: book, device: device, user: only, content: "His.")

      screen("notes")
      expect(json["items"].first).to include("quote" => "His.", "who" => nil)

      create(:user, email_address: "serena@example.com", name: "Serena")
      device.update!(reader_profiles: false)

      screen("notes")
      expect(json["items"].first).to include("quote" => "His.", "who" => nil)
    end

    describe "the choice of whose notes are listed" do
      let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
      let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
      let!(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }

      before do
        5.times { |n| create(:annotation, book: book, device: device, user: nicola, content: "His #{n}.", added_at: n.days.ago) }
        create(:annotation, book: book, device: device, user: serena, content: "Hers.", added_at: 1.hour.ago)
        create(:annotation, book: nil, device: device, raw_title: "Loose", content: "Nobody's.", added_at: 2.hours.ago)
      end

      def choose(key, reader: nicola, **params)
        screen(key, u: reader.id.to_s, choice: "1", **params)
      end

      def tabs = json["choice"].map { |tab| tab.values_at("k", "label", "count", "on") }

      def quotes = json["items"].map { |item| item["quote"] }

      it "starts with the notes of whoever is reading, and offers everybody's and each reader's who made any" do
        choose("notes")

        expect(json).to include("key" => "notes:#{nicola.id}", "total" => 5, "pages" => 2, "meta" => "5 notes")
        expect(quotes).to eq([ "His 0.", "His 1.", "His 2.", "His 3." ])
        expect(tabs).to eq([ [ "notes:all", "Everybody", 7, false ], [ "notes:#{nicola.id}", "Nicola", 5, true ],
                             [ "notes:#{serena.id}", "Serena", 1, false ] ])
      end

      it "lists whose was chosen, whoever is reading, on every page" do
        choose("notes:#{serena.id}")
        expect(json).to include("key" => "notes:#{serena.id}", "total" => 1, "pages" => 1)
        expect(quotes).to eq([ "Hers." ])

        choose("notes:#{nicola.id}", reader: serena, p: "2")
        expect(json).to include("key" => "notes:#{nicola.id}", "page" => 2)
        expect(quotes).to eq([ "His 4." ])

        choose("notes:all", p: "2")
        expect(json).to include("key" => "notes:all", "total" => 7, "page" => 2)
        expect(tabs.first).to eq([ "notes:all", "Everybody", 7, true ])
      end

      it "starts with everybody's for a reader who has none, and for one who is gone" do
        choose("notes", reader: elmer)
        expect(json).to include("key" => "notes:all", "total" => 7)

        [ elmer.id, 999_999 ].each do |id|
          choose("notes:#{id}")
          expect(json).to include("key" => "notes:all", "total" => 7), id.to_s
        end
      end

      it "starts a book's notes with everybody's, as many as its page says, and narrows them to a reader" do
        choose("notes:#{book.public_id}")
        expect(json).to include("key" => "notes:#{book.public_id}.all", "total" => 6, "title" => book.title)
        expect(tabs.map(&:first)).to eq([ "all", nicola.id, serena.id ].map { |who| "notes:#{book.public_id}.#{who}" })

        choose("notes:#{book.public_id}.#{serena.id}")
        expect(json).to include("total" => 1, "up" => { "k" => "book:#{book.public_id}", "label" => "Book" })
        expect(quotes).to eq([ "Hers." ])
      end

      it "offers nothing to choose where all the notes are one reader's" do
        only = kindle_book(title: "The Weir")
        create(:annotation, book: only, device: device, user: serena, content: "Hers.")

        choose("notes:#{only.public_id}")

        expect(json).to include("key" => "notes:#{only.public_id}", "total" => 1, "choice" => [])
      end

      it "lists everybody's under the plain key for a kindled that does not ask for the choice" do
        screen("notes", u: nicola.id.to_s)

        expect(json).to include("key" => "notes", "total" => 7, "choice" => [])
      end

      it "lists everybody's while the device's reader profiles are off" do
        device.update!(reader_profiles: false)

        choose("notes")

        expect(json).to include("key" => "notes", "total" => 7, "choice" => [])
      end

      it "is 404 not_found for a malformed choice" do
        [ "notes:nobody", "notes:#{book.public_id}.", "notes:#{book.public_id}.x", "notes:12.all" ].each do |key|
          choose(key)

          expect(response).to have_http_status(:not_found), key
        end
      end
    end

    it "gives a unix time for a dated row" do
      time = Time.zone.parse("2026-12-10 10:00:00")
      create(:annotation, book: book, device: device, added_at: time)

      screen("notes")

      expect(json["items"].first["when"]).to eq(time.to_i)
    end

    it "says there is nothing yet" do
      screen("notes")

      expect(json).to include("total" => 0, "pages" => 1, "meta" => "0 notes", "items" => [],
                              "empty" => "No highlights or notes have reached Folio yet.")
    end

    it "is 404 notes_off, on every notes key, while the device's notes switch is off" do
      device.update!(catalog_notes: false)

      [ "notes", "notes:#{book.public_id}", "notes:nonsense" ].each do |key|
        screen(key)

        expect(response).to have_http_status(:not_found)
        expect(json).to eq("ok" => false, "error" => "notes_off")
      end
    end

    it "is 404 not_found for the notes of an unknown book" do
      screen("notes:#{'1' * 20}")

      expect(json["error"]).to eq("not_found")
    end
  end

  describe "scope" do
    it "ignores a device_id parameter everywhere" do
      other = create(:device, catalog_enabled: true)
      book = kindle_book
      create(:delivery, book: book, device: other, delivered_at: Time.current)

      get "/api/v1/catalog/screen", params: { k: "device", device_id: other.id }, headers: headers

      expect(json["rows"]).to eq([])

      get "/api/v1/catalog/screen", params: { k: "book:#{book.public_id}", device_id: other.id }, headers: headers
      expect(json["delivery"]["state"]).to eq("none")
    end
  end
end
