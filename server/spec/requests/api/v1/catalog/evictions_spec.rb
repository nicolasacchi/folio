require "rails_helper"

RSpec.describe "Kindle catalog: remove and keep", type: :request do
  include_context "with a catalog device"

  let!(:book) { kindle_book }

  before { preparation_pending(false) }

  def result = json.slice("ok", "v", "result", "state")

  describe "POST eviction" do
    it "asks for removal of a delivered book, from the Kindle" do
      row = deliver(book, delivered_at: Time.current)

      remove_book(book)

      expect(result).to eq("ok" => true, "v" => 1, "result" => "requested", "state" => "removing")
      expect(row.reload).to have_attributes(evict_reason: "requested from Kindle")
      expect(row.evict_requested_at).to be_present
      expect(row.removed_at).to be_nil
    end

    it "is idempotent" do
      row = deliver(book, delivered_at: 1.day.ago, evict_requested_at: 1.hour.ago, evict_reason: "requested from web")
      asked = row.evict_requested_at

      remove_book(book)

      expect(json["result"]).to eq("already")
      expect(row.reload.evict_requested_at).to eq(asked)
      expect(row.evict_reason).to eq("requested from web")
    end

    it "is 409 not_on_device for a book with no delivery, a pending one, or a removed one" do
      remove_book(book)
      expect(response).to have_http_status(:conflict)
      expect(json).to eq("ok" => false, "error" => "not_on_device")

      other = kindle_book
      deliver(other)
      remove_book(other)
      expect(json["error"]).to eq("not_on_device")

      gone = kindle_book
      deliver(gone, delivered_at: 2.days.ago, removed_at: 1.day.ago)
      remove_book(gone)
      expect(json["error"]).to eq("not_on_device")
    end

    it "is 409 removals_off while the daemon last reported removals off, and allowed when it never reported" do
      row = deliver(book, delivered_at: Time.current)
      device.update!(daemon_features: { "removals" => false })

      remove_book(book)

      expect(response).to have_http_status(:conflict)
      expect(json).to eq("ok" => false, "error" => "removals_off")
      expect(row.reload.evict_requested_at).to be_nil

      device.update!(daemon_features: { "lipc" => true })
      remove_book(book)
      expect(json["result"]).to eq("requested")
    end

    it "is allowed when the daemon reported removals on" do
      deliver(book, delivered_at: Time.current)
      device.update!(daemon_features: { "removals" => true })

      remove_book(book)

      expect(json["result"]).to eq("requested")
    end

    it "is 404 for an unknown book" do
      post "/api/v1/catalog/books/#{'f' * 20}/eviction", headers: headers

      expect(response).to have_http_status(:not_found)
      expect(json["error"]).to eq("not_found")
    end

    it "never touches another device's delivery of the same book" do
      other = create(:device, catalog_enabled: true)
      theirs = create(:delivery, book: book, device: other, delivered_at: Time.current)

      post "/api/v1/catalog/books/#{book.public_id}/eviction", params: { device_id: other.id }, headers: headers

      expect(response).to have_http_status(:conflict)
      expect(theirs.reload.evict_requested_at).to be_nil
    end

    it "is allowed for a book delivered before its file was found protected" do
      deliver(book, delivered_at: Time.current)
      book.book_files.first.update_columns(drm: "adept")

      remove_book(book)

      expect(json["result"]).to eq("requested")
    end

    it "never deletes anything from the catalog" do
      deliver(book, delivered_at: Time.current)

      expect { remove_book(book) }.not_to change { [ Book.count, BookFile.count ] }
    end
  end

  describe "POST eviction/cancel" do
    it "takes a pending removal back" do
      row = deliver(book, delivered_at: 1.day.ago, evict_requested_at: Time.current, evict_reason: "requested from Kindle")

      keep_book(book)

      expect(result).to eq("ok" => true, "v" => 1, "result" => "cancelled", "state" => "on_device")
      expect(row.reload).to have_attributes(evict_requested_at: nil, evict_reason: nil)
    end

    it "answers already when nothing was requested" do
      deliver(book, delivered_at: 1.day.ago)

      keep_book(book)

      expect(json["result"]).to eq("already")
    end

    it "is 409 not_on_device for a book with no active delivery" do
      keep_book(book)
      expect(response).to have_http_status(:conflict)
      expect(json["error"]).to eq("not_on_device")

      deliver(kindle_book, delivered_at: 2.days.ago, removed_at: 1.day.ago).then { |row| keep_book(row.book) }
      expect(json["error"]).to eq("not_on_device")
    end

    it "does not touch another device's removal request" do
      other = create(:device, catalog_enabled: true)
      theirs = create(:delivery, book: book, device: other, delivered_at: 1.day.ago, evict_requested_at: Time.current)
      deliver(book, delivered_at: 1.day.ago)

      keep_book(book)

      expect(theirs.reload.evict_requested_at).to be_present
    end
  end
end
