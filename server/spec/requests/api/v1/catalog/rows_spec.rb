require "rails_helper"

# The `rows` parameter: a Kindle that shows Folio in full screen has room for
# nine rows and asks for them. Every other request gets the answer it always
# got.
RSpec.describe "Kindle catalog: nine rows a page", type: :request do
  include_context "with a catalog device"

  before { preparation_pending(false) }

  def digest(kind, name) = KindleCatalog::Keys.digest(kind, name)

  def ten_books(**attributes)
    (1..10).map { |n| create(:book, title: "Bell #{n.to_s.rjust(2, "0")}", **attributes) }
  end

  def titles = json["rows"].map { |row| row["title"] }

  def front_rows = json["sections"].to_h { |section| [ section["title"], section["rows"].size ] }

  # Ten entries asked for with rows=9: nine on page 1, the tenth on page 2.
  def expect_nine_then_one(key, **params)
    screen(key, rows: "9", **params)
    first = json
    expect(response).to have_http_status(:ok)
    expect(first).to include("screen" => "list", "page" => 1, "pages" => 2, "total" => 10)
    expect(first["rows"].size).to eq(9)

    screen(key, rows: "9", p: "2", **params)
    expect(json).to include("page" => 2, "pages" => 2, "total" => 10)
    expect(json["rows"].size).to eq(1)
    expect((first["rows"] + json["rows"]).map { |row| row["id"] || row["k"] }.uniq.size).to eq(10)
  end

  describe "a request that does not ask for exactly 9" do
    let!(:book) { create(:book, title: "Long", description: "word " * 300) }

    before { ten_books }

    it "gets eight rows a page, five on the front and 600 characters of a description" do
      screen("new")
      expect(json).to include("page" => 1, "pages" => 2, "total" => 11)
      expect(json["rows"].size).to eq(8)

      screen
      expect(front_rows).to eq("New in Folio" => 5)

      screen("book:#{book.public_id}")
      expect(json["blurb"].length).to eq(600)
    end

    it "gets the same bytes for any other value of rows as for none" do
      [ "front", "new", "book:#{book.public_id}" ].each do |key|
        screen(key)
        plain = response.body

        [ "", "8", "10", "500", "0", "-9", "+9", "09", "9.0", "9x", "x9", " 9", "9 ", "9\n", "nine", "٩",
          [ "9" ], { a: "9" } ].each do |value|
          screen(key, rows: value)

          expect(response).to have_http_status(:ok), "#{key} #{value.inspect}"
          expect(response.body).to eq(plain), "#{key} #{value.inspect}"
        end

        get "/api/v1/catalog/screen?k=#{key}&rows=[]", headers: headers
        expect(response.body).to eq(plain), "#{key} rows=[]"
      end
    end
  end

  describe "lists" do
    it "puts nine books on a page and the tenth on page 2, in the same order as ever" do
      ten_books

      screen("all:b", rows: "9")
      expect(json).to have_shape_of("list-books")
      expect(json).to include("page" => 1, "pages" => 2, "total" => 10, "meta" => "10 books")
      expect(titles).to eq((1..9).map { |n| "Bell 0#{n}" })

      screen("all:b", rows: "9", p: "2")
      expect(json).to include("page" => 2, "pages" => 2)
      expect(titles).to eq([ "Bell 10" ])
    end

    it "counts its pages by nine and clamps p to the last of them" do
      create_list(:book, 18)

      screen("new", rows: "9", p: "3")
      expect(json).to include("page" => 2, "pages" => 2, "total" => 18)
      expect(json["rows"].size).to eq(9)

      screen("new", p: "3")
      expect(json).to include("page" => 3, "pages" => 3, "total" => 18)
      expect(json["rows"].size).to eq(2)
    end

    it "has nine rows on every list of books" do
      ten_books(author: "Ilse Varga", series: "The Tidewater Quartet", category: "fiction/sf")
      SmartShelf.create!(name: "Authored", rules: { "match" => "all", "conditions" => [ { "field" => "author", "op" => "equals", "value" => "Ilse Varga" } ] })

      [ "new", "author:#{digest('author', 'Ilse Varga')}", "ser:#{digest('series', 'The Tidewater Quartet')}",
        "cat:fiction.sf", "catall:fiction", "shelf:#{digest('shelf', 'Authored')}" ].each do |key|
        expect_nine_then_one(key)
      end
    end

    it "has nine rows on the books without a category" do
      ten_books(category: nil)

      expect_nine_then_one("uncat")
    end

    it "has nine rows on a category that has no sub-shelves" do
      ten_books(category: "practical")

      expect_nine_then_one("cat:practical")
    end

    it "has nine rows on the authors and the series under a letter" do
      (1..10).each { |n| create(:book, author: "Varga #{n}", series: "Tides #{n}") }

      expect_nine_then_one("authors:v")
      expect_nine_then_one("series:t")
    end

    it "has nine rows on the shelves, and on a category's sub-shelves with 'All of' as the first" do
      (1..9).each { |n| create(:book, category: "fiction/tide#{n}") }
      (1..9).each do |n|
        SmartShelf.create!(name: "Shelf #{n}", rules: { "match" => "all", "conditions" => [ { "field" => "author", "op" => "equals", "value" => "Nobody" } ] })
      end

      expect_nine_then_one("shelves")
      expect_nine_then_one("cat:fiction")
    end

    it "has nine rows on This Kindle" do
      ten_books.each { |book| deliver(book) }

      expect_nine_then_one("device")
    end
  end

  describe "search" do
    before { ten_books.each { |book| BookSearch.index_book!(book, fulltext: "a lamplighter on the quay") } }

    it "has nine results a page, and the same heading as ever" do
      expect_nine_then_one("search", q: "bell")
      expect(json["title"]).to eq("10 results for \"bell\"")
    end

    it "has nine results a page inside books, each with its snippet" do
      expect_nine_then_one("fulltext", q: "lamplighter")

      screen("fulltext", q: "lamplighter", rows: "9")
      expect(json["rows"].map { |row| row["snippet"] }).to all(include([ "lamplighter", true ]))
    end
  end

  describe "for a reader" do
    let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
    let(:memory) { ActiveSupport::Cache::MemoryStore.new }

    before { allow(Rails).to receive(:cache).and_return(memory) }

    # What RefreshReaderPicksJob would have left for Nicola.
    def cache_picks(books)
      memory.write(KindleCatalog::Picks.cache_key(nicola),
                   { book_ids: books.map(&:id), seeds: KindleCatalog::Picks.seed_ids(nicola).sort, built_at: Time.current })
    end

    it "has nine picks a page" do
      cache_picks(ten_books)

      expect_nine_then_one("foryou", u: nicola.id.to_s)
    end

    it "gives each request its own page size from the same cached picks and names" do
      cache_picks(ten_books)
      (1..10).each { |n| create(:book, author: "Varga #{n}") }

      [ "foryou", "authors:v" ].each do |key|
        sizes = [ "9", nil, "9" ].map do |rows|
          screen(key, u: nicola.id.to_s, rows: rows)
          json["rows"].size
        end

        expect(sizes).to eq([ 9, 8, 9 ]), key
      end
    end

    it "keeps the reader's front section at three rows and gives the sixth to New in Folio" do
      cache_picks(ten_books)

      screen("front", u: nicola.id.to_s)
      expect(front_rows).to eq("For Nicola" => 3, "New in Folio" => 2)

      screen("front", u: nicola.id.to_s, rows: "9")
      expect(json).to have_shape_of("front-reader")
      expect(front_rows).to eq("For Nicola" => 3, "New in Folio" => 3)
    end
  end

  describe "front" do
    it "has six rows of New in Folio when it is the only section" do
      ten_books

      screen("front", rows: "9")

      expect(front_rows).to eq("New in Folio" => 6)
    end

    it "keeps Next in your series at two rows and gives the sixth to New in Folio" do
      %w[Ashfall Cinder Quartet].each do |series|
        deliver(kindle_book(title: "#{series} one", series: series, series_index: 1), delivered_at: Time.current)
        kindle_book(title: "#{series} two", series: series, series_index: 2)
      end

      screen("front", rows: "9")

      expect(front_rows).to eq("Next in your series" => 2, "New in Folio" => 4)
    end
  end

  describe "book" do
    it "sends up to 900 characters of the description, cut like the shorter one" do
      book = create(:book, description: "<p>#{"x" * 2_000}</p>")

      screen("book:#{book.public_id}", rows: "9")

      expect(json["blurb"]).to eq("#{"x" * 899}…")
    end

    it "sends a description of 700 characters whole" do
      book = create(:book, description: "x" * 700)

      screen("book:#{book.public_id}", rows: "9")
      expect(json["blurb"]).to eq("x" * 700)

      screen("book:#{book.public_id}")
      expect(json["blurb"]).to eq("#{"x" * 599}…")
    end
  end

  it "changes nothing about notes and letter grids" do
    book = create(:book, title: "Bell", author: "Ilse Varga", series: "Tides")
    10.times { |n| create(:annotation, book: book, device: device, content: "Passage #{n}", added_at: n.days.ago) }

    [ "notes", "notes:#{book.public_id}", "authors", "series", "all" ].each do |key|
      screen(key)
      plain = response.body

      screen(key, rows: "9")
      expect(response).to have_http_status(:ok), key
      expect(response.body).to eq(plain), key
    end
  end
end
