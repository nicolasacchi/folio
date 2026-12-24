require "rails_helper"

# One example per fixture of the shared contract: the answer has the fixture's
# key set (recursively), its JSON types, and its status. Content is checked in
# the other specs of this directory.
RSpec.describe "Kindle catalog contract", type: :request do
  include_context "with a catalog device"

  def expect_answer(name, status)
    expect(response).to have_http_status(status)
    expect(json).to have_shape_of(name)
  end

  describe "screens" do
    let!(:series_one) { kindle_book(title: "The Salt Meridian", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 1) }
    let!(:series_two) { kindle_book(title: "A Lantern for the Drowned", author: "Ilse Varga", series: "The Tidewater Quartet", series_index: 2, published_year: 2020) }
    let!(:plain) { kindle_book(title: "Saltwater Catechism", author: "Bram Okafor-Lind", published_year: 2025) }

    before do
      preparation_pending(false)
      deliver(series_one, delivered_at: Time.current)
    end

    it "front.json" do
      series_two.update!(has_fulltext: true)
      screen
      expect_answer("front", 200)
      expect(json["sections"].map { |section| section["title"] }).to eq([ "Next in your series", "New in Folio" ])
    end

    it "front-reader.json" do
      reader = create(:user, email_address: "nik@example.com", name: "Nicola")
      memory = ActiveSupport::Cache::MemoryStore.new
      allow(Rails).to receive(:cache).and_return(memory)
      memory.write(KindleCatalog::Picks.cache_key(reader), { book_ids: [ plain.id ], seeds: [], built_at: Time.current })
      series_two.update!(has_fulltext: true)

      screen("front", u: reader.id.to_s)

      expect_answer("front-reader", 200)
      expect(json["sections"].map { |section| section["title"] }).to eq([ "For Nicola", "New in Folio" ])
      expect(json["sections"].first["more"]).to eq("k" => "foryou", "label" => "More for you")
    end

    it "list-foryou.json" do
      reader = create(:user, email_address: "nik@example.com", name: "Nicola")
      memory = ActiveSupport::Cache::MemoryStore.new
      allow(Rails).to receive(:cache).and_return(memory)
      memory.write(KindleCatalog::Picks.cache_key(reader), { book_ids: [ plain.id, series_two.id ], seeds: [], built_at: Time.current })

      screen("foryou", u: reader.id.to_s, p: "1")

      expect_answer("list-foryou", 200)
      expect(json).to include("key" => "foryou", "title" => "For Nicola", "total" => 2)
    end

    it "front-minimal.json" do
      device.update!(catalog_notes: false)
      device.deliveries.destroy_all
      screen("front")
      expect_answer("front-minimal", 200)
      expect(json["nav"].map { |link| link["k"] }).not_to include("notes")
      expect(json["fulltext"]).to be(false)
    end

    it "grid.json" do
      screen("authors")
      expect_answer("grid", 200)
    end

    it "list-books.json" do
      screen("new")
      expect_answer("list-books", 200)
    end

    it "list-nav.json" do
      screen("authors:i")
      expect_answer("list-nav", 200)
    end

    it "list-device.json" do
      deliver(plain)
      screen("device")
      expect_answer("list-device", 200)
    end

    it "search-results.json" do
      BookSearch.index_book!(series_one)
      screen("search", q: "varga")
      expect_answer("search-results", 200)
    end

    it "search-fulltext.json" do
      BookSearch.index_book!(series_one, fulltext: "the oldest lamplighter on the quay")
      screen("fulltext", q: "lamplighter")
      expect_answer("search-fulltext", 200)
      expect(json["rows"].first["snippet"]).to include([ "lamplighter", true ])
    end

    it "search-empty.json" do
      screen("search", q: "zzyzx")
      expect_answer("search-empty", 200)
    end

    describe "notes" do
      it "text-notes.json" do
        reader = create(:user, email_address: "nik@example.com", name: "Nicola")
        create(:user, email_address: "serena@example.com", name: "Serena")
        create(:annotation, book: series_two, device: device, user: reader, content: "A coast is an argument between two maps.")
        create(:annotation, book: nil, device: device, raw_title: "Pocket Tide Tables 1911 (clippings)", added_at: nil)
        screen("notes")
        expect_answer("text-notes", 200)
      end

      it "text-notes-book.json" do
        create(:annotation, book: series_two, device: device, content: "A passage.", note: "Compare with book one.")
        create(:annotation, book: series_two, device: device, kind: "note", content: "Check the dates in chapter 9.")
        screen("notes:#{series_two.public_id}")
        expect_answer("text-notes-book", 200)
      end

      it "text-notes-choice.json" do
        reader = create(:user, email_address: "nik@example.com", name: "Nicola")
        serena = create(:user, email_address: "serena@example.com", name: "Serena")
        2.times { create(:annotation, book: series_two, device: device, user: reader) }
        create(:annotation, book: series_two, device: device, user: serena)
        screen("notes", u: reader.id.to_s, choice: "1")
        expect_answer("text-notes-choice", 200)
        expect(json["choice"].map { |tab| tab["label"] }).to eq(%w[Everybody Nicola Serena])
      end

      it "text-notes-empty.json" do
        screen("notes")
        expect_answer("text-notes-empty", 200)
      end
    end
  end

  describe "books" do
    before { preparation_pending(false) }

    let(:cover) { { sha256: "c9ed5e5fce39e7270bdd2029bacc91e4fb61bdb7136bdd9742bc3472d23cee38", size: 20_121 } }

    def book_screen(book)
      screen("book:#{book.public_id}")
    end

    it "book-none.json" do
      book = kindle_book(title: "A Lantern for the Drowned", author: "Ilse Varga", series: "The Tidewater Quartet",
                         series_index: 2, published_year: 2020, description: "Nell Rask returns to the flooded quarter.")
      create(:annotation, book: book, device: device)
      allow_any_instance_of(Book).to receive(:cover?).and_return(true)
      allow(Library::HomeCovers).to receive(:summary).and_return(cover)
      book_screen(book)
      expect_answer("book-none", 200)
      expect(json["cover"]).to eq(cover.stringify_keys)
    end

    it "book-none-needs-conversion.json" do
      book_screen(epub_book)
      expect_answer("book-none-needs-conversion", 200)
      expect(json["delivery"]).to include("needs_conversion" => true, "can_send" => true)
    end

    it "book-converting.json" do
      book = epub_book
      deliver(book)
      create(:conversion, book: book, book_file: book.book_files.first, target_format: "azw3", status: "running")
      book_screen(book)
      expect_answer("book-converting", 200)
      expect(json["delivery"]["state"]).to eq("converting")
    end

    it "book-preparing.json" do
      preparation_pending(true)
      book = kindle_book
      deliver(book)
      book_screen(book)
      expect_answer("book-preparing", 200)
      expect(json["delivery"]["state"]).to eq("preparing")
    end

    it "book-queued.json" do
      book = kindle_book
      deliver(book)
      book_screen(book)
      expect_answer("book-queued", 200)
      expect(json["delivery"]["state"]).to eq("ready")
    end

    it "book-queued-paused.json" do
      device.update!(paused: true)
      book = kindle_book
      deliver(book)
      book_screen(book)
      expect_answer("book-queued-paused", 200)
      expect(json["device"]["paused"]).to be(true)
    end

    it "book-on-device.json" do
      device.update!(daemon_features: { "removals" => true })
      book = kindle_book
      deliver(book, delivered_at: Time.current)
      book_screen(book)
      expect_answer("book-on-device", 200)
      expect(json["delivery"]).to include("state" => "on_device", "can_remove" => true)
    end

    it "book-on-device-removal-off.json" do
      device.update!(daemon_features: { "removals" => false })
      book = kindle_book
      deliver(book, delivered_at: Time.current)
      book_screen(book)
      expect_answer("book-on-device-removal-off", 200)
      expect(json["delivery"]).to include("can_remove" => false)
      expect(json["device"]).to include("removals" => false)
    end

    describe "asked for a reader" do
      let(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
      let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
      let(:book) { kindle_book }

      before { device.update!(daemon_features: { "removals" => true }) }

      it "book-on-device-mine.json" do
        deliver(book, delivered_at: Time.current, owner: nicola)
        screen("book:#{book.public_id}", u: nicola.id.to_s)
        expect_answer("book-on-device-mine", 200)
        expect(json["reader"]).to eq("id" => nicola.id.to_s, "name" => "Nicola")
        expect(json["delivery"]).to include("state" => "on_device", "can_claim" => false)
      end

      it "book-on-device-theirs.json" do
        deliver(book, delivered_at: Time.current, owner: serena)
        screen("book:#{book.public_id}", u: nicola.id.to_s)
        expect_answer("book-on-device-theirs", 200)
        expect(json["reader"]).to eq("id" => serena.id.to_s, "name" => "Serena")
        expect(json["delivery"]).to include("can_claim" => true)
      end

      it "book-on-device-shared.json" do
        deliver(book, delivered_at: Time.current)
        screen("book:#{book.public_id}", u: nicola.id.to_s)
        expect_answer("book-on-device-shared", 200)
        expect(json["reader"]).to be_nil
        expect(json["delivery"]).to include("can_claim" => true)
      end
    end

    it "book-removing.json" do
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago, evict_requested_at: Time.current, evict_reason: "requested from Kindle")
      book_screen(book)
      expect_answer("book-removing", 200)
      expect(json["delivery"]).to include("state" => "removing", "can_keep" => true)
    end

    it "book-failed-retry.json" do
      book = epub_book
      deliver(book).update_column(:updated_at, 1.hour.ago)
      book_screen(book)
      expect_answer("book-failed-retry", 200)
      expect(json["delivery"]).to include("state" => "failed", "can_retry" => true)
    end

    it "book-failed-final.json" do
      book = create(:book)
      deliver(book).update_column(:updated_at, 1.hour.ago)
      book_screen(book)
      expect_answer("book-failed-final", 200)
      expect(json["delivery"]).to include("state" => "failed", "can_retry" => false)
    end

    it "book-unsendable-drm.json" do
      book = create(:book)
      create(:book_file, book: book, format: "epub", drm: "adept")
      book_screen(book)
      expect_answer("book-unsendable-drm", 200)
      expect(json["delivery"]).to include("state" => "unsendable", "reason" => "drm")
    end

    it "book-unsendable-external.json" do
      book_screen(create(:book, external_entry: true, store: "Kobo"))
      expect_answer("book-unsendable-external", 200)
      expect(json["delivery"]).to include("state" => "unsendable", "reason" => "external")
    end

    it "book-unsendable-no-source.json" do
      book_screen(create(:book))
      expect_answer("book-unsendable-no-source", 200)
      expect(json["delivery"]).to include("state" => "unsendable", "reason" => "no_source")
    end
  end

  describe "actions" do
    before { preparation_pending(false) }

    it "action-send-queued.json" do
      send_book(kindle_book)
      expect_answer("action-send-queued", 200)
      expect(json["result"]).to eq("queued")
    end

    it "action-send-queued-converting.json" do
      send_book(epub_book)
      expect_answer("action-send-queued-converting", 200)
      expect(json).to include("result" => "queued", "state" => "converting")
    end

    it "action-send-rearmed.json" do
      book = kindle_book
      deliver(book, delivered_at: 2.days.ago, removed_at: 1.day.ago)
      send_book(book)
      expect_answer("action-send-rearmed", 200)
      expect(json["result"]).to eq("rearmed")
    end

    it "action-send-already.json" do
      book = kindle_book
      deliver(book)
      send_book(book)
      expect_answer("action-send-already", 200)
      expect(json["result"]).to eq("already")
    end

    it "action-remove-requested.json" do
      book = kindle_book
      deliver(book, delivered_at: Time.current)
      remove_book(book)
      expect_answer("action-remove-requested", 200)
      expect(json).to include("result" => "requested", "state" => "removing")
    end

    it "action-remove-already.json" do
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago, evict_requested_at: Time.current)
      remove_book(book)
      expect_answer("action-remove-already", 200)
      expect(json["result"]).to eq("already")
    end

    it "action-keep-cancelled.json" do
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago, evict_requested_at: Time.current)
      keep_book(book)
      expect_answer("action-keep-cancelled", 200)
      expect(json).to include("result" => "cancelled", "state" => "on_device")
    end

    it "action-keep-already.json" do
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago)
      keep_book(book)
      expect_answer("action-keep-already", 200)
      expect(json["result"]).to eq("already")
    end

    it "action-claim-claimed.json" do
      reader = create(:user)
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago)
      claim_book(book, u: reader.id)
      expect_answer("action-claim-claimed", 200)
      expect(json).to include("result" => "claimed", "state" => "on_device")
    end

    it "action-claim-already.json" do
      reader = create(:user)
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago, owner: reader)
      claim_book(book, u: reader.id)
      expect_answer("action-claim-already", 200)
      expect(json).to include("result" => "already", "state" => "on_device")
    end
  end

  describe "errors" do
    before { preparation_pending(false) }

    it "error-catalog-off.json" do
      device.update!(catalog_enabled: false)
      screen
      expect_answer("error-catalog-off", 404)
    end

    it "error-notes-off.json" do
      device.update!(catalog_notes: false)
      screen("notes")
      expect_answer("error-notes-off", 404)
    end

    it "error-not-found.json" do
      screen("nonsense")
      expect_answer("error-not-found", 404)
    end

    it "error-unauthorized.json" do
      screen(headers: {})
      expect_answer("error-unauthorized", 401)
    end

    it "error-database-busy.json" do
      allow(KindleCatalog::Screen).to receive(:call).and_raise(ActiveRecord::StatementTimeout)
      screen
      expect_answer("error-database-busy", 503)
      expect(response.headers["Retry-After"]).to eq("60")
    end

    it "error-unsendable-drm.json" do
      book = create(:book)
      create(:book_file, book: book, format: "epub", drm: "adept")
      send_book(book)
      expect_answer("error-unsendable-drm", 422)
      expect(json["reason"]).to eq("drm")
    end

    it "error-unsendable-external.json" do
      send_book(create(:book, external_entry: true, store: "Kobo"))
      expect_answer("error-unsendable-external", 422)
      expect(json["reason"]).to eq("external")
    end

    it "error-unsendable-no-source.json" do
      send_book(create(:book))
      expect_answer("error-unsendable-no-source", 422)
      expect(json["reason"]).to eq("no_source")
    end

    it "error-send-cap.json" do
      allow(KindleCatalog::SendCaps).to receive(:exhausted?).and_return(true)
      send_book(kindle_book)
      expect_answer("error-send-cap", 429)
      expect(response.headers["Retry-After"]).to be_nil
    end

    it "error-queue-full.json" do
      allow(KindleCatalog::SendCaps).to receive(:queue_full?).and_return(true)
      send_book(kindle_book)
      expect_answer("error-queue-full", 429)
      expect(response.headers["Retry-After"]).to be_nil
    end

    it "error-not-on-device.json" do
      remove_book(kindle_book)
      expect_answer("error-not-on-device", 409)
    end

    it "error-no-reader.json" do
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago)
      claim_book(book)
      expect_answer("error-no-reader", 422)
    end

    it "error-not-on-device.json for a claim" do
      claim_book(kindle_book, u: create(:user).id)
      expect_answer("error-not-on-device", 409)
    end

    it "error-removals-off.json" do
      device.update!(daemon_features: { "removals" => false })
      book = kindle_book
      deliver(book, delivered_at: Time.current)
      remove_book(book)
      expect_answer("error-removals-off", 409)
    end
  end

  it "has an example for every fixture but the rate-limited one (see rate_limit_spec)" do
    source = File.read(__FILE__)
    missing = catalog_fixture_names.reject { |name| name == "error-rate-limited" || source.include?("\"#{name}.json\"") }

    expect(missing).to be_empty
  end
end
