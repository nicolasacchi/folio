require "rails_helper"

RSpec.describe "Kindle catalog: send", type: :request do
  include ActiveSupport::Testing::TimeHelpers
  include_context "with a catalog device"

  before { preparation_pending(false) }

  def result = json.slice("ok", "v", "result", "state")

  describe "queueing" do
    it "queues a book with a Kindle file for the calling device, marked as sent from the Kindle" do
      book = kindle_book

      expect { send_book(book) }.to change { device.deliveries.count }.by(1)

      expect(response).to have_http_status(:ok)
      expect(result).to eq("ok" => true, "v" => 1, "result" => "queued", "state" => "ready")
      expect(device.deliveries.find_by(book: book)).to have_attributes(requested_via: "kindle", delivered_at: nil,
                                                                       variant: "auto")
    end

    it "builds the Kindle copy, like the web button" do
      book = kindle_book

      expect { send_book(book) }.to have_enqueued_job(PrepareKindleFileJob).with(book.id)
    end

    it "converts a book that has no Kindle file, forcing the job" do
      book = epub_book

      expect { send_book(book) }.to have_enqueued_job(EnsureKindleFormatJob).with(book.id, force: true)

      expect(result).to include("result" => "queued", "state" => "converting")
    end

    it "says preparing while the Kindle copy is being built" do
      preparation_pending(true)

      send_book(kindle_book)

      expect(json["state"]).to eq("preparing")
    end

    it "is idempotent: the second send changes nothing" do
      book = kindle_book
      send_book(book)

      expect { send_book(book) }.not_to change { Delivery.count }

      expect(json["result"]).to eq("already")
      expect(Delivery.where(book: book).count).to eq(1)
    end

    it "re-arms a removed delivery" do
      book = kindle_book
      deliver(book, delivered_at: 2.days.ago, removed_at: 1.day.ago, requested_via: "web")

      send_book(book)

      expect(json["result"]).to eq("rearmed")
      expect(device.deliveries.find_by(book: book)).to have_attributes(removed_at: nil, delivered_at: nil,
                                                                       requested_via: "kindle")
    end

    it "retries a failed conversion: an existing pending row is queued again with force" do
      book = epub_book
      deliver(book).update_column(:updated_at, 1.hour.ago)

      expect { send_book(book) }.to have_enqueued_job(EnsureKindleFormatJob).with(book.id, force: true)

      expect(json["result"]).to eq("already")
      expect(json["state"]).to eq("converting")
    end

    it "says converting for a fresh send of a book whose earlier conversion failed" do
      book = epub_book
      source = book.book_files.first
      create(:conversion, book: book, book_file: source, target_format: "mobi", status: "failed", error: "boom",
                          created_at: 1.hour.ago)

      send_book(book)

      expect(result).to include("result" => "queued", "state" => "converting")
    end

    it "never sets or changes the variant of an existing delivery" do
      book = kindle_book
      deliver(book, variant: "original")

      send_book(book)

      expect(device.deliveries.find_by(book: book).variant).to eq("original")
    end

    it "takes a pending removal back and keeps delivered_at of a book still on the Kindle" do
      book = kindle_book
      delivered = 3.days.ago.change(usec: 0)
      row = deliver(book, delivered_at: delivered, evict_requested_at: Time.current, evict_reason: "requested from Kindle")

      expect { send_book(book) }.not_to have_enqueued_job(PrepareKindleFileJob)

      expect(result).to eq("ok" => true, "v" => 1, "result" => "already", "state" => "on_device")
      expect(row.reload).to have_attributes(evict_requested_at: nil, evict_reason: nil, delivered_at: delivered)
    end

    it "does not count a send that queues nothing against the day" do
      book = kindle_book
      deliver(book)

      expect(KindleCatalog::SendCaps).not_to receive(:reserve!)

      send_book(book)
    end
  end

  describe "refusals" do
    it "is 404 not_found for an unknown book" do
      post "/api/v1/catalog/books/#{'0' * 20}/delivery", headers: headers

      expect(response).to have_http_status(:not_found)
      expect(json).to eq("ok" => false, "error" => "not_found")
    end

    it "does not take an integer id for a public id" do
      book = kindle_book

      post "/api/v1/catalog/books/#{book.id}/delivery", headers: headers

      expect(response).to have_http_status(:not_found)
    end

    it "refuses a DRM-protected book, naming the reason, and queues nothing" do
      book = create(:book)
      create(:book_file, book: book, format: "epub", drm: "adept")

      expect { send_book(book) }.not_to change { Delivery.count }

      expect(response).to have_http_status(422)
      expect(json).to eq("ok" => false, "error" => "unsendable", "reason" => "drm")
    end

    it "refuses an external entry" do
      send_book(create(:book, external_entry: true, store: "Kobo"))

      expect(response).to have_http_status(422)
      expect(json["reason"]).to eq("external")
    end

    it "refuses a book with nothing to send or to convert from" do
      expect { send_book(create(:book)) }.not_to change { Delivery.count }

      expect(response).to have_http_status(422)
      expect(json["reason"]).to eq("no_source")
    end
  end

  describe "caps" do
    let(:memory) { ActiveSupport::Cache::MemoryStore.new }

    before { allow(Rails).to receive(:cache).and_return(memory) }

    it "refuses the 31st new send of a UTC day with 429 send_cap and no Retry-After" do
      30.times { send_book(kindle_book) }
      expect(response).to have_http_status(:ok)

      expect { send_book(kindle_book) }.not_to change { Delivery.count }

      expect(response).to have_http_status(:too_many_requests)
      expect(json).to eq("ok" => false, "error" => "send_cap")
      expect(response.headers["Retry-After"]).to be_nil
    end

    it "counts per device, and starts again the next UTC day" do
      30.times { send_book(kindle_book) }
      other = create(:device, catalog_enabled: true)

      send_book(kindle_book, headers: { "X-Api-Token" => other.raw_token })
      expect(response).to have_http_status(:ok)

      travel_to(Time.now.utc.end_of_day + 1.hour) do
        send_book(kindle_book)
        expect(response).to have_http_status(:ok)
      end
    end

    it "does not count an already-queued send, nor a refusal" do
      book = kindle_book
      send_book(book)
      expect(KindleCatalog::SendCaps.sent_today(device)).to eq(1)

      send_book(book)
      send_book(create(:book))

      expect(KindleCatalog::SendCaps.sent_today(device)).to eq(1)
    end

    it "still lets a send that only takes a removal back through when the cap is spent" do
      30.times { send_book(kindle_book) }
      book = kindle_book
      deliver(book, delivered_at: 1.day.ago, evict_requested_at: Time.current)

      send_book(book)

      expect(response).to have_http_status(:ok)
      expect(json["result"]).to eq("already")
    end

    it "refuses the 51st pending delivery with 429 queue_full and no Retry-After" do
      50.times { deliver(create(:book)) }

      expect { send_book(kindle_book) }.not_to change { Delivery.count }

      expect(response).to have_http_status(:too_many_requests)
      expect(json).to eq("ok" => false, "error" => "queue_full")
      expect(response.headers["Retry-After"]).to be_nil
    end

    it "lets an already-queued book be re-sent while the queue is full (a retry)" do
      book = kindle_book
      deliver(book)
      49.times { deliver(create(:book)) }

      send_book(book)

      expect(response).to have_http_status(:ok)
      expect(json["result"]).to eq("already")
    end
  end

  describe "scope" do
    it "acts on the calling device only, whatever device_id says" do
      other = create(:device, catalog_enabled: true)
      book = kindle_book

      post "/api/v1/catalog/books/#{book.public_id}/delivery", params: { device_id: other.id }, headers: headers

      expect(other.deliveries.count).to eq(0)
      expect(device.deliveries.where(book: book)).to exist
    end

    it "ignores a body, and never touches another device's delivery of the same book" do
      other = create(:device, catalog_enabled: true)
      book = kindle_book
      theirs = create(:delivery, book: book, device: other, delivered_at: 1.day.ago, evict_requested_at: Time.current)

      post "/api/v1/catalog/books/#{book.public_id}/delivery", params: { variant: "text", device_id: other.id }.to_json,
        headers: headers.merge("Content-Type" => "application/json")

      expect(theirs.reload.evict_requested_at).to be_present
      expect(device.deliveries.find_by(book: book).variant).to eq("auto")
    end
  end
end
