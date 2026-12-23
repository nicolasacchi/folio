require "rails_helper"

# Reader profiles in the Kindle catalog: the `u` parameter, the reader's own
# front section and `foryou`, whose a book on the Kindle is, a send that makes
# it the sender's, and "Make it mine".
RSpec.describe "Kindle catalog: reader profiles", type: :request do
  include_context "with a catalog device"

  let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let(:memory) { ActiveSupport::Cache::MemoryStore.new }

  before do
    preparation_pending(false)
    allow(Rails).to receive(:cache).and_return(memory)
  end

  # What RefreshReaderPicksJob would have left for `reader`.
  def cache_picks(reader, books, built_at: Time.current)
    memory.write(KindleCatalog::Picks.cache_key(reader),
                 { book_ids: books.map(&:id), seeds: KindleCatalog::Picks.seed_ids(reader).sort, built_at: built_at })
  end

  def section_titles = json["sections"].map { |section| section["title"] }

  def rows_of(title) = json["sections"].find { |section| section["title"] == title }["rows"]

  def book_screen(book, **params) = screen("book:#{book.public_id}", **params)

  describe "u" do
    let!(:book) { kindle_book(title: "A Lantern for the Drowned") }

    before { deliver(book, delivered_at: 1.day.ago, owner: serena) }

    it "names the reader by the user's id" do
      book_screen(book, u: nicola.id.to_s)

      expect(json["reader"]).to eq("id" => serena.id.to_s, "name" => "Serena")
      expect(json["delivery"]["can_claim"]).to be(true)
    end

    it "means nobody when it is absent, malformed or unknown: the answer is the one without it" do
      book_screen(book)
      plain = json
      expect(plain).to include("reader" => nil)
      expect(plain["delivery"]).to include("can_claim" => false)

      [ "", "0", "abc", "-1", "1.0", " #{nicola.id}", "#{nicola.id} ", "0x1", "9" * 9, "9" * 10, "1" * 40,
        "#{nicola.id}'", "999999" ].each do |value|
        book_screen(book, u: value)

        expect(response).to have_http_status(:ok), value.inspect
        expect(json).to eq(plain), value.inspect
      end
    end

    it "counts as absent when it is not a plain string" do
      book_screen(book)
      plain = json

      get "/api/v1/catalog/screen", params: { k: "book:#{book.public_id}", u: [ nicola.id.to_s ] }, headers: headers
      expect(json).to eq(plain)

      get "/api/v1/catalog/screen", params: { k: "book:#{book.public_id}", u: { id: nicola.id.to_s } }, headers: headers
      expect(json).to eq(plain)
    end

    it "names nobody while the device's Reader profiles switch is off" do
      book_screen(book)
      plain = json
      device.update!(reader_profiles: false)

      book_screen(book, u: nicola.id.to_s)
      expect(json).to eq(plain)

      screen("front", u: nicola.id.to_s)
      expect(section_titles).not_to include("For Nicola")

      claim_book(book, u: nicola.id)
      expect(response).to have_http_status(422)
      expect(json).to eq("ok" => false, "error" => "no_reader")
    end

    it "is read from the query string only: a POST body names nobody" do
      post "/api/v1/catalog/books/#{book.public_id}/reader", params: { u: nicola.id.to_s }, headers: headers

      expect(response).to have_http_status(422)
      expect(json["error"]).to eq("no_reader")
    end
  end

  describe "kindled 0.5.0 (never sends u)" do
    let!(:series_one) { kindle_book(title: "The Salt Meridian", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 1) }
    let!(:series_two) { kindle_book(title: "A Lantern for the Drowned", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 2) }
    let!(:plain) { kindle_book(title: "Saltwater Catechism", author: "Bram Okafor-Lind") }

    before do
      deliver(series_one, delivered_at: 2.days.ago, owner: serena)
      cache_picks(nicola, [ plain ])
      cache_picks(serena, [ plain ])
    end

    it "gets the front it always got, whoever owns the books" do
      screen

      expect(section_titles).to eq([ "Next in your series", "New in Folio" ])
      expect(rows_of("Next in your series").map { |row| row["title"] }).to eq([ "A Lantern for the Drowned" ])
      expect(json["sections"].first["more"]).to be_nil
      expect(json["sections"].sum { |section| section["rows"].size }).to eq(3)
    end

    it "gets a book page with the two new keys saying nothing, and every key it had" do
      book_screen(series_one)

      expect(json).to have_shape_of("book-on-device")
      expect(json["reader"]).to be_nil
      expect(json["delivery"]).to eq(
        "state" => "on_device", "reason" => nil, "since" => device.deliveries.first.delivered_at.to_i,
        "needs_conversion" => false, "can_send" => false, "can_retry" => false, "can_remove" => true,
        "can_keep" => false, "can_claim" => false
      )
    end

    it "sends a book that then belongs to nobody, with the answer it always got" do
      send_book(plain)

      expect(json).to eq("ok" => true, "v" => 1, "result" => "queued", "state" => "ready")
      expect(device.deliveries.find_by(book: plain).owner).to be_nil
    end

    it "gets an empty list for foryou" do
      screen("foryou")

      expect(response).to have_http_status(:ok)
      expect(json).to have_shape_of("search-empty")
      expect(json).to include("screen" => "list", "key" => "foryou", "title" => "For you", "total" => 0, "rows" => [],
                              "empty" => "Nothing here yet.", "up" => { "k" => "front", "label" => "Catalog" })
    end

    it "keeps every other screen as it was with or without u" do
      [ "new", "authors", "authors:i", "device", "all:t" ].each do |key|
        screen(key)
        without = json

        screen(key, u: nicola.id.to_s)

        expect(json).to eq(without), key
      end
    end
  end

  describe "the reader's front section" do
    let!(:tide_one) { kindle_book(title: "The Salt Meridian", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 1) }
    let!(:tide_two) { kindle_book(title: "A Lantern for the Drowned", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 2) }
    let!(:ash_one) { kindle_book(title: "Cinder Law", author: "Marguerite Oyelaran", series: "Ashfall Chronicles", series_index: 1) }
    let!(:ash_two) { kindle_book(title: "Ember Tithe", author: "Marguerite Oyelaran", series: "Ashfall Chronicles", series_index: 2) }
    let!(:picks) do
      [ kindle_book(title: "Saltwater Catechism", author: "Bram Okafor-Lind"),
        kindle_book(title: "Nine Rooms of Quiet", author: "Dario Venturi"),
        kindle_book(title: "Thirteen Tides", author: "Ilse Varga") ]
    end

    def front_for(reader) = screen("front", u: reader.id.to_s)

    it "is 'For <Name>': the next of that reader's series, then picks, three rows; then New in Folio, five in all" do
      deliver(tide_one, delivered_at: 2.days.ago, owner: nicola)
      cache_picks(nicola, picks)

      front_for(nicola)

      expect(json).to have_shape_of("front-reader")
      expect(section_titles).to eq([ "For Nicola", "New in Folio" ])
      expect(json["sections"].first["more"]).to eq("k" => "foryou", "label" => "More for you")
      expect(rows_of("For Nicola").map { |row| row.slice("title", "sub") }).to eq([
        { "title" => "A Lantern for the Drowned", "sub" => "The Tidewater Quartet #2" },
        { "title" => "Saltwater Catechism", "sub" => "Bram Okafor-Lind" },
        { "title" => "Nine Rooms of Quiet", "sub" => "Dario Venturi" }
      ])
      expect(rows_of("New in Folio").size).to eq(2)
      expect(json["sections"].flat_map { |section| section["rows"] }.map { |row| row["id"] }.uniq.size).to eq(5)
    end

    it "takes at most two series rows, leaving the third to a pick" do
      deliver(tide_one, delivered_at: 2.days.ago, owner: nicola)
      deliver(ash_one, delivered_at: 1.day.ago, owner: nicola)
      cache_picks(nicola, picks)

      front_for(nicola)

      expect(rows_of("For Nicola").map { |row| row["title"] })
        .to eq([ "Ember Tithe", "A Lantern for the Drowned", "Saltwater Catechism" ])
    end

    it "follows the reader's own series and the shared ones, not another reader's" do
      deliver(tide_one, delivered_at: 2.days.ago, owner: serena)
      deliver(ash_one, delivered_at: 1.day.ago)

      front_for(nicola)
      expect(rows_of("For Nicola").map { |row| row["title"] }).to eq([ "Ember Tithe" ])

      front_for(serena)
      expect(rows_of("For Serena").map { |row| row["title"] }).to eq([ "Ember Tithe", "A Lantern for the Drowned" ])
    end

    it "does not suggest a book another reader already has on this Kindle" do
      deliver(tide_one, delivered_at: 3.days.ago, owner: nicola)
      deliver(tide_two, delivered_at: 1.day.ago, owner: serena)

      front_for(nicola)

      expect(section_titles).to eq([ "New in Folio" ])
    end

    it "has no 'more' link without picks, and only the series rows" do
      deliver(tide_one, delivered_at: 2.days.ago, owner: nicola)

      front_for(nicola)

      expect(json["sections"].first).to include("title" => "For Nicola", "more" => nil)
      expect(rows_of("For Nicola").size).to eq(1)
      expect(rows_of("New in Folio").size).to eq(4)
    end

    it "is left out when it would have no rows: New in Folio takes all five" do
      front_for(nicola)

      expect(section_titles).to eq([ "New in Folio" ])
      expect(rows_of("New in Folio").size).to eq(5)
    end

    it "drops the picks this Kindle already has, and keeps one that is only on its way" do
      deliver(picks[0], delivered_at: 1.day.ago, owner: serena)
      deliver(picks[1])
      cache_picks(nicola, picks)

      front_for(nicola)

      expect(rows_of("For Nicola").map { |row| row.slice("title", "state") }).to eq([
        { "title" => "Nine Rooms of Quiet", "state" => "queued" },
        { "title" => "Thirteen Tides", "state" => "none" }
      ])
    end

    it "does not show a pick twice when it is also the next book of a series" do
      deliver(tide_one, delivered_at: 2.days.ago, owner: nicola)
      cache_picks(nicola, [ tide_two ] + picks)

      front_for(nicola)

      titles = rows_of("For Nicola").map { |row| row["title"] }
      expect(titles).to eq([ "A Lantern for the Drowned", "Saltwater Catechism", "Nine Rooms of Quiet" ])
    end

    it "skips a pick whose book is gone" do
      cache_picks(nicola, picks)
      picks[0].destroy!

      front_for(nicola)

      expect(rows_of("For Nicola").map { |row| row["title"] }).to eq([ "Nine Rooms of Quiet", "Thirteen Tides" ])
    end

    it "keeps each reader's picks apart" do
      cache_picks(nicola, [ picks[0] ])
      cache_picks(serena, [ picks[2] ])

      front_for(serena)

      expect(rows_of("For Serena").map { |row| row["title"] }).to eq([ "Thirteen Tides" ])
    end
  end

  describe "foryou" do
    let!(:picks) { (1..11).map { |n| kindle_book(title: "Pick #{n.to_s.rjust(2, "0")}", author: "Author #{n}", published_year: 2000 + n) } }

    it "lists the reader's picks, best first, eight a page" do
      cache_picks(nicola, picks.reverse)

      screen("foryou", u: nicola.id.to_s)

      expect(json).to have_shape_of("list-foryou")
      expect(json).to include("screen" => "list", "key" => "foryou", "title" => "For Nicola", "meta" => "11 books",
                              "page" => 1, "pages" => 2, "total" => 11, "empty" => nil,
                              "up" => { "k" => "front", "label" => "Catalog" })
      expect(json["rows"].map { |row| row["title"] }).to eq((4..11).map { |n| "Pick #{n.to_s.rjust(2, "0")}" }.reverse)
      expect(json["rows"].first).to include("sub" => "Author 11 · 2011", "state" => "none")

      screen("foryou", u: nicola.id.to_s, p: "2")
      expect(json["rows"].map { |row| row["title"] }).to eq([ "Pick 03", "Pick 02", "Pick 01" ])
    end

    it "leaves out what this Kindle already has" do
      deliver(picks[0], delivered_at: 1.day.ago)
      cache_picks(nicola, picks.first(3))

      screen("foryou", u: nicola.id.to_s)

      expect(json["total"]).to eq(2)
      expect(json["rows"].map { |row| row["title"] }).to eq([ "Pick 02", "Pick 03" ])
    end

    it "is an empty list for a reader with nothing cached" do
      screen("foryou", u: nicola.id.to_s)

      expect(json).to include("title" => "For Nicola", "total" => 0, "rows" => [], "empty" => "Nothing here yet.")
    end

    it "takes no argument" do
      screen("foryou:x", u: nicola.id.to_s)

      expect(response).to have_http_status(:not_found)
      expect(json).to eq("ok" => false, "error" => "not_found")
    end
  end

  describe "picks are only ever read from the cache" do
    let!(:read_book) { kindle_book(title: "Read Lately") }

    before do
      ReaderPosition.create!(book: read_book, user: nicola, percent: 40.0)
      allow(Library::Embeddings).to receive(:available?).and_return(true)
    end

    it "never calls the embedder or the vector index while answering, cached or not" do
      expect(Library::Embeddings).not_to receive(:nearest)
      expect(Library::Embeddings).not_to receive(:nearest_chunks)
      expect(Library::Embeddings).not_to receive(:embed)
      expect(Library::Embeddings).not_to receive(:embedder)

      screen("front", u: nicola.id.to_s)
      screen("foryou", u: nicola.id.to_s)
      cache_picks(nicola, [ kindle_book ], built_at: 2.days.ago)
      screen("front", u: nicola.id.to_s)
      screen("foryou", u: nicola.id.to_s)

      expect(response).to have_http_status(:ok)
    end

    it "queues one refresh when nothing is cached, however many requests come" do
      expect {
        screen("front", u: nicola.id.to_s)
        screen("foryou", u: nicola.id.to_s)
        3.times { screen("front", u: nicola.id.to_s) }
      }.to have_enqueued_job(RefreshReaderPicksJob).with(nicola.id).exactly(:once)
    end

    it "queues nothing while the cached picks are fresh and made from the same seeds" do
      cache_picks(nicola, [ kindle_book ])

      expect { screen("front", u: nicola.id.to_s) }.not_to have_enqueued_job(RefreshReaderPicksJob)
    end

    it "serves picks older than twelve hours and queues their refresh" do
      pick = kindle_book(title: "Old Pick")
      cache_picks(nicola, [ pick ], built_at: 13.hours.ago)

      expect { screen("foryou", u: nicola.id.to_s) }.to have_enqueued_job(RefreshReaderPicksJob).with(nicola.id)

      expect(json["rows"].map { |row| row["title"] }).to eq([ "Old Pick" ])
    end

    it "queues a refresh when the reader has read something else since" do
      cache_picks(nicola, [ kindle_book ])
      ReaderPosition.create!(book: kindle_book, user: nicola, percent: 5.0)

      expect { screen("front", u: nicola.id.to_s) }.to have_enqueued_job(RefreshReaderPicksJob).with(nicola.id)
    end

    it "queues nothing for a call made for nobody" do
      expect { screen("front") }.not_to have_enqueued_job(RefreshReaderPicksJob)
      expect { screen("foryou", u: "999999") }.not_to have_enqueued_job(RefreshReaderPicksJob)
    end
  end

  describe "whose book it is" do
    let!(:book) { kindle_book(title: "A Lantern for the Drowned") }

    it "is the reader's own: named, nothing to claim" do
      deliver(book, delivered_at: 1.day.ago, owner: nicola)

      book_screen(book, u: nicola.id.to_s)

      expect(json["reader"]).to eq("id" => nicola.id.to_s, "name" => "Nicola")
      expect(json["delivery"]["can_claim"]).to be(false)
    end

    it "is nobody's: no reader, and it can be claimed" do
      deliver(book, delivered_at: 1.day.ago)

      book_screen(book, u: nicola.id.to_s)

      expect(json["reader"]).to be_nil
      expect(json["delivery"]["can_claim"]).to be(true)
    end

    it "can be claimed while it is on its way or being removed, too" do
      row = deliver(book, owner: serena)
      book_screen(book, u: nicola.id.to_s)
      expect(json["delivery"]).to include("state" => "ready", "can_claim" => true)

      row.update!(delivered_at: 1.day.ago, evict_requested_at: Time.current)
      book_screen(book, u: nicola.id.to_s)
      expect(json["delivery"]).to include("state" => "removing", "can_claim" => true)
      expect(json["reader"]).to eq("id" => serena.id.to_s, "name" => "Serena")
    end

    it "says nothing for a book that is not on this Kindle: not removed, not on another one" do
      deliver(book, delivered_at: 3.days.ago, removed_at: 1.day.ago, owner: serena)
      create(:delivery, book: book, device: create(:device), owner: serena, delivered_at: 1.day.ago)

      book_screen(book, u: nicola.id.to_s)

      expect(json["reader"]).to be_nil
      expect(json["delivery"]).to include("state" => "none", "can_claim" => false)
    end
  end

  describe "send" do
    it "makes a new delivery the reader's" do
      book = kindle_book

      send_book(book, u: serena.id)

      expect(json).to eq("ok" => true, "v" => 1, "result" => "queued", "state" => "ready")
      expect(device.deliveries.find_by(book: book)).to have_attributes(owner: serena, requested_via: "kindle")
    end

    it "makes a re-armed delivery the reader's" do
      book = kindle_book
      row = deliver(book, delivered_at: 3.days.ago, removed_at: 1.day.ago, owner: nicola)

      send_book(book, u: serena.id)

      expect(json["result"]).to eq("rearmed")
      expect(row.reload.owner).to eq(serena)
    end

    it "leaves an already active delivery with its owner" do
      book = kindle_book
      row = deliver(book, owner: nicola)

      send_book(book, u: serena.id)

      expect(json["result"]).to eq("already")
      expect(row.reload.owner).to eq(nicola)
    end

    it "leaves a book whose removal it takes back with its owner" do
      book = kindle_book
      row = deliver(book, delivered_at: 2.days.ago, evict_requested_at: 1.hour.ago, owner: nicola)

      send_book(book, u: serena.id)

      expect(json).to include("result" => "already", "state" => "on_device")
      expect(row.reload).to have_attributes(owner: nicola, evict_requested_at: nil)
    end

    it "queues for nobody with an unknown u, as without one" do
      book = kindle_book

      send_book(book, u: 999_999)

      expect(json["result"]).to eq("queued")
      expect(device.deliveries.find_by(book: book).owner).to be_nil
    end
  end

  describe "POST books/:public_id/reader (make it mine)" do
    let!(:book) { kindle_book(title: "A Lantern for the Drowned") }

    it "makes this Kindle's delivery the reader's and says claimed, with the state it is in" do
      row = deliver(book, delivered_at: 1.day.ago, owner: serena)

      claim_book(book, u: nicola.id)

      expect(response).to have_http_status(:ok)
      expect(json).to eq("ok" => true, "v" => 1, "result" => "claimed", "state" => "on_device")
      expect(row.reload.owner).to eq(nicola)
    end

    it "claims a shared book, and a queued one" do
      row = deliver(book)

      claim_book(book, u: nicola.id)

      expect(json).to include("result" => "claimed", "state" => "ready")
      expect(row.reload.owner).to eq(nicola)
    end

    it "says already when it is the reader's, and changes nothing" do
      row = deliver(book, delivered_at: 1.day.ago, owner: nicola)

      expect { claim_book(book, u: nicola.id) }.not_to change { row.reload.updated_at }

      expect(json).to eq("ok" => true, "v" => 1, "result" => "already", "state" => "on_device")
    end

    it "gives the reader the reading this Kindle recorded for nobody, and only that" do
      deliver(book, delivered_at: 5.days.ago)
      unowned = ReadingSample.create!(book: book, device: device, sampled_at: 2.days.ago, progress_percent: 30, source: "kindle")
      hers = ReadingSample.create!(book: book, device: device, user: serena, sampled_at: 1.day.ago, progress_percent: 40, source: "kindle")
      other_device = ReadingSample.create!(book: book, device: create(:device), sampled_at: 1.day.ago, progress_percent: 9, source: "kindle")

      claim_book(book, u: nicola.id)

      expect(unowned.reload.user).to eq(nicola)
      expect(hers.reload.user).to eq(serena)
      expect(other_device.reload.user).to be_nil
    end

    it "is 422 no_reader without u, with a malformed one, and with an unknown one" do
      row = deliver(book, delivered_at: 1.day.ago, owner: serena)

      [ nil, "abc", "0", "999999", "1e3" ].each do |value|
        claim_book(book, u: value)

        expect(response).to have_http_status(422), value.inspect
        expect(json).to eq("ok" => false, "error" => "no_reader")
      end
      expect(row.reload.owner).to eq(serena)
    end

    it "is 409 not_on_device without an active delivery on this Kindle" do
      claim_book(book, u: nicola.id)
      expect(response).to have_http_status(:conflict)
      expect(json).to eq("ok" => false, "error" => "not_on_device")

      removed = deliver(book, delivered_at: 3.days.ago, removed_at: 1.day.ago, owner: serena)
      elsewhere = create(:delivery, book: book, device: create(:device), owner: serena, delivered_at: 1.day.ago)
      claim_book(book, u: nicola.id)

      expect(response).to have_http_status(:conflict)
      expect([ removed.reload.owner, elsewhere.reload.owner ]).to eq([ serena, serena ])
    end

    it "is 404 not_found for an unknown book, before anything else" do
      post "/api/v1/catalog/books/#{"0" * 20}/reader", headers: headers

      expect(response).to have_http_status(:not_found)
      expect(json).to eq("ok" => false, "error" => "not_found")
    end

    it "is 404 catalog_off while the catalog is off, and 401 without a token" do
      deliver(book, delivered_at: 1.day.ago)
      device.update!(catalog_enabled: false)

      claim_book(book, u: nicola.id)
      expect(response).to have_http_status(:not_found)
      expect(json).to eq("ok" => false, "error" => "catalog_off")

      claim_book(book, u: nicola.id, headers: {})
      expect(response).to have_http_status(:unauthorized)
      expect(json).to eq("error" => "unauthorized")
    end

    it "never touches another Kindle's delivery of the same book" do
      deliver(book, delivered_at: 1.day.ago)
      theirs = create(:delivery, book: book, device: create(:device, catalog_enabled: true), owner: serena)

      claim_book(book, u: nicola.id)

      expect(theirs.reload.owner).to eq(serena)
    end
  end
end
