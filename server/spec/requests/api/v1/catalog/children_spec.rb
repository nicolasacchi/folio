require "rails_helper"

# The Kindle catalog for a child (`u` names a user marked as one): only the
# books of ChildCatalog exist, on every screen and every route.
RSpec.describe "Kindle catalog: a child", type: :request do
  include_context "with a catalog device"

  let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
  let!(:egon) { create(:user, email_address: "egon@example.com", name: "Egon", child: true) }
  let(:memory) { ActiveSupport::Cache::MemoryStore.new }

  before do
    preparation_pending(false)
    allow(Rails).to receive(:cache).and_return(memory)
  end

  def kids_book(**attributes) = kindle_book(category: "fiction/kids_ya", **attributes)

  def show_to_egon(book) = ChildBook.create!(user: egon, book: book, allowed: true)

  def hide_from_egon(book) = ChildBook.create!(user: egon, book: book, allowed: false)

  def titles = json["rows"].map { |row| row["title"] }

  describe "with a hidden book beside a visible one everywhere" do
    # Both kinds share an author, a series, a first letter, a smart shelf, the
    # words a search looks for, this Kindle, and the cached picks. The third
    # hidden book also has an author, a series, a category and a shelf that no
    # visible book has.
    let!(:shown) do
      { lights: kids_book(title: "Harbour Lights", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 1),
        songs: kids_book(title: "Harbour Songs", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 3),
        kites: kindle_book(title: "Harbour Kites", author: "Dario Venturi"),
        bells: kindle_book(title: "Harbour Bells", author: "Bram Okafor-Lind", category: "fiction/fantasy") }
    end
    let!(:hidden) do
      [ kindle_book(title: "Harbour Murders", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 2,
                    category: "fiction/crime"),
        kids_book(title: "Harbour Nights", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 4),
        kindle_book(title: "Harbour Debts", author: "Vesna Crane", series: "Ledger Trilogy", series_index: 1,
                    category: "practical/parenting") ]
    end
    let(:secrets) do
      hidden.flat_map { |book| [ book.title, book.public_id ] } +
        [ "Vesna Crane", "Ledger Trilogy", "For grown-ups", "Practical", "Genitori", "His passage", "A lost page",
          "Egon read this too", "in the cellar" ]
    end

    before do
      show_to_egon(shown[:kites])
      hide_from_egon(hidden[1])

      deliver(shown[:lights], delivered_at: 5.days.ago)
      deliver(shown[:bells], delivered_at: 4.days.ago, owner: egon)
      deliver(hidden[0], delivered_at: 3.days.ago)
      deliver(hidden[1], delivered_at: 2.days.ago, evict_requested_at: 1.hour.ago, owner: egon)
      deliver(hidden[2], owner: nicola)

      create(:smart_shelf, name: "By the sea", rules: { "match" => "any", "conditions" => [
        { "field" => "author", "op" => "contains", "value" => "Varga" },
        { "field" => "author", "op" => "contains", "value" => "Crane" }
      ] })
      create(:smart_shelf, name: "For grown-ups", rules: { "match" => "all", "conditions" => [
        { "field" => "author", "op" => "equals", "value" => "Vesna Crane" }
      ] })

      6.times { |n| create(:annotation, book: shown[:lights], device: device, user: egon, content: "Egon's #{n}.") }
      create(:annotation, book: shown[:lights], device: device, user: nicola, content: "His passage in a visible book.")
      hidden.each { |book| create(:annotation, book: book, device: device, user: nicola, content: "His passage.") }
      create(:annotation, book: hidden[1], device: device, user: egon, content: "Egon read this too.")
      create(:annotation, book: nil, device: device, raw_title: "A lost page", content: "Whose?")

      shown.each_value { |book| BookSearch.index_book!(book, fulltext: "the harbour at dusk") }
      hidden.each { |book| BookSearch.index_book!(book, fulltext: "the harbour in the cellar") }
      cache_picks
    end

    def cache_picks
      picks = @picks ||= [ hidden[2], shown[:songs], hidden[0], shown[:kites] ].map(&:id)
      [ nicola, egon ].each do |reader|
        memory.write(KindleCatalog::Picks.cache_key(reader), { book_ids: picks, seeds: [], built_at: Time.current })
      end
    end

    # The screens no answer links to: where the Kindle starts, and the two its
    # search form opens.
    let(:starts) { %w[front search fulltext] }

    # Every key an answer names, wherever in it, and the page of every book it
    # names by its public id (a row has no key of its own).
    def keys_in(node)
      case node
      when Hash then node.flat_map { |name, value| name == "k" && value ? [ value ] : keys_in(value) }
      when Array then node.flat_map { |value| keys_in(value) }
      when KindleCatalog::Keys::PUBLIC_ID then [ "book:#{node}" ]
      else []
      end
    end

    # key => [ [status, answer] of each of its pages ], for these keys and every
    # one they lead to. Knows nothing of which screens there are, so it goes
    # through a new one as soon as another screen links to it.
    def crawl(reader, from)
      answers = {}
      waiting = from.dup
      while (key = waiting.shift)
        next if answers.key?(key)

        first = ask(key, reader, 1)
        answers[key] = [ first ] + (2..first.last["pages"].to_i).map { |page| ask(key, reader, page) }
        waiting.concat(keys_in(answers[key]))
      end
      answers
    end

    def ask(key, reader, page)
      screen(key, u: reader&.id&.to_s, p: page, q: "harbour", choice: "1")
      [ response.status, json ]
    end

    # What a child can be asked to try: every key the grown-ups' screens lead
    # to, the hidden ones among them.
    def everybodys_keys = (crawl(nil, starts).keys + crawl(nicola, starts).keys).uniq

    it "a child reaches no hidden book from any screen" do
      known = everybodys_keys
      expect(known).to include(*hidden.map { |book| "book:#{book.public_id}" }, "shelves", "cat:practical")

      answers = crawl(egon, known)

      expect(answers.keys).to include("foryou", "device", "notes", "new", "all:h", "authors:i",
                                      *shown.values.map { |book| "book:#{book.public_id}" })
      expect(answers.values_at("front", "search", "fulltext", "foryou", "device", "notes").flatten(1).map(&:first))
        .to all(eq(200))
      answers.each do |key, pages|
        next if hidden.any? { |book| key.include?(book.public_id) } && pages.all? { |status, _| status == 404 }

        expect(secrets.select { |secret| pages.to_json.include?(secret) }).to eq([]), "#{key} tells a child about a hidden book"
      end
      hidden.each { |book| expect(answers.fetch("book:#{book.public_id}").first.first).to eq(404) }
    end

    it "every answer to a child is the one of a library that never had the hidden books" do
      known = everybodys_keys
      with_hidden = crawl(egon, known)

      hidden.each(&:destroy!)
      memory.clear
      cache_picks
      without = crawl(egon, known)

      with_hidden.each { |key, pages| expect(pages).to eq(without[key]), "#{key} differs:\n#{pages}\n#{without[key]}" }
      expect(without.keys).to match_array(with_hidden.keys)
    end

    it "every count a child sees is of their own books" do
      ask("front", egon, 1)
      expect(json["meta"]).to eq("4 books")
      expect(json["nav"].map { |link| link["k"] }).to eq(%w[authors series all notes device])

      ask("all", egon, 1)
      expect(json["meta"]).to eq("4 books")
      expect(json["cells"].sum { |cell| cell["count"] }).to eq(4)

      ask("authors:i", egon, 1)
      expect(json["rows"].map { |row| row.slice("label", "meta") }).to eq([ { "label" => "Ilse Varga", "meta" => "2 books" } ])

      ask("shelves", egon, 1)
      expect(json["rows"].map { |row| [ row["label"], row["meta"] ] })
        .to eq([ [ "Fiction", "3 books" ], [ "Uncategorized", "1 book" ], [ "By the sea", "2 books" ] ])

      ask("book:#{shown[:lights].public_id}", egon, 1)
      expect(json["links"].map { |link| link["label"] })
        .to eq([ "More in this series (2)", "More by this author", "Notes (6)" ])

      ask("search", egon, 1)
      expect(json["total"]).to eq(4)
    end

    it "the next book of a series is the next one the child may see" do
      ask("front", egon, 1)

      expect(json["sections"].first).to include("title" => "For Egon")
      expect(json["sections"].first["rows"].map { |row| row["title"] }).to eq([ "Harbour Songs", "Harbour Kites" ])
    end

    it "a child's Notes screen shows only what they marked, with nobody else's to choose" do
      ask("notes", egon, 1)

      expect(json).to include("key" => "notes", "total" => 6, "pages" => 2, "choice" => [])
      expect(json["items"].map { |item| item["quote"] }).to all(start_with("Egon's"))

      [ "notes:all", "notes:#{nicola.id}", "notes:#{shown[:lights].public_id}.#{nicola.id}" ].each do |key|
        ask(key, egon, 1)
        expect(json).to include("total" => 6, "choice" => []), key
      end
    end

    it "a grown-up, and a Kindle that names nobody, still see every book" do
      [ nicola, nil ].each do |reader|
        ask("front", reader, 1)

        expect(json["meta"]).to eq("7 books")
        expect(json["nav"].map { |link| link["k"] }).to include("shelves")
      end
    end
  end

  describe "a hidden book" do
    let!(:book) { kindle_book(title: "Harbour Murders", category: "fiction/crime") }
    let!(:delivery) { deliver(book, delivered_at: 1.day.ago, owner: nicola) }
    let(:cover_path) { Rails.root.join("tmp", "catalog_children_spec_#{book.id}.jpg") }

    before do
      File.binwrite(cover_path, "fake-jpeg-bytes")
      allow(Library::HomeCovers).to receive(:ensure).and_return(cover_path)
      create(:annotation, book: book, device: device, user: nicola)
    end

    after { FileUtils.rm_f(cover_path) }

    def routes(id)
      [ [ :get, "/api/v1/catalog/screen?k=book:#{id}&" ],
        [ :get, "/api/v1/catalog/screen?k=notes:#{id}&" ],
        [ :get, "/api/v1/catalog/books/#{id}/cover?" ],
        [ :post, "/api/v1/catalog/books/#{id}/eviction?" ],
        [ :post, "/api/v1/catalog/books/#{id}/eviction/cancel?" ],
        [ :post, "/api/v1/catalog/books/#{id}/delivery?" ],
        [ :post, "/api/v1/catalog/books/#{id}/reader?" ] ]
    end

    def answers(id, reader)
      routes(id).map do |verb, path|
        public_send(verb, "#{path}u=#{reader.id}", headers: headers)
        [ response.status, response.body ]
      end
    end

    it "a hidden book answers like one that does not exist" do
      expect { expect(answers(book.public_id, egon)).to eq(answers("0" * 20, egon)) }
        .not_to change { delivery.reload.attributes }

      expect(answers("0" * 20, egon).uniq).to eq([ [ 404, { ok: false, error: "not_found" }.to_json ] ])
      expect(answers(book.public_id, nicola).map(&:first)).to all(eq(200))
    end
  end

  describe "search" do
    it "a search finds a child's book that a hundred better matches would push out" do
      mine = kids_book(title: "The Very Long Story of How a Small Dragon Learned to Read")
      BookSearch.index_book!(mine)
      101.times { BookSearch.index_book!(create(:book, title: "Dragon")) }
      expect(BookSearch.search("dragon", scope: :metadata).map { |hit| hit[:book_id] }).not_to include(mine.id)

      screen("search", q: "dragon", u: egon.id.to_s)

      expect(json).to include("total" => 1, "title" => "1 result for \"dragon\"")
      expect(titles).to eq([ mine.title ])
    end
  end

  describe "what a parent changes" do
    let!(:book) { kids_book(title: "Harbour Lights", author: "Ilse Varga") }
    let(:author_key) { "author:#{KindleCatalog::Keys.digest("author", "Ilse Varga")}" }

    def visible?(book)
      screen("book:#{book.public_id}", u: egon.id.to_s)
      response.status == 200
    end

    it "a book that is hidden is gone from the next answer, and so is its author" do
      screen(author_key, u: egon.id.to_s)
      expect(titles).to eq([ "Harbour Lights" ])

      hide_from_egon(book)

      screen("new", u: egon.id.to_s)
      expect(titles).to eq([])
      screen(author_key, u: egon.id.to_s)
      expect(response).to have_http_status(:not_found)
      screen("authors", u: egon.id.to_s)
      expect(json["meta"]).to eq("0 authors")
    end

    it "a book given to a child is theirs to see, also after it left the Kindle, until a parent hides it" do
      plain = kindle_book(title: "Saltwater Catechism")
      delivery = deliver(plain, delivered_at: 1.day.ago, owner: nicola)
      expect(visible?(plain)).to be(false)

      delivery.give_to!(egon)
      expect(visible?(plain)).to be(true)

      delivery.mark_removed!
      expect(visible?(plain)).to be(true)

      hide_from_egon(plain)
      expect(visible?(plain)).to be(false)
    end

    it "a child's shelf is their own: a sister sees what is hidden from her brother" do
      serena = create(:user, email_address: "serena@example.com", name: "Serena", child: true)
      hide_from_egon(book)

      screen("book:#{book.public_id}", u: serena.id.to_s)

      expect(response).to have_http_status(:ok)
      expect(visible?(book)).to be(false)
    end
  end

  it "a child sends a book of theirs to the Kindle, and it is theirs" do
    book = kids_book

    send_book(book, u: egon.id)

    expect(json).to include("ok" => true, "result" => "queued")
    expect(device.deliveries.find_by(book: book).owner).to eq(egon)
  end
end
