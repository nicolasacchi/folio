require 'rails_helper'

RSpec.describe "API v1 reading states", type: :request do
  let!(:device) { create(:device, name: "kindle-a") }
  let!(:other_device) { create(:device, name: "kindle-b") }
  let!(:book) { create(:book) }
  let!(:delivery) { create(:delivery, book: book, device: device) }
  let(:headers) { { "X-Api-Token" => device.raw_token, "CONTENT_TYPE" => "application/gzip" } }

  describe "PUT /api/v1/books/:public_id/reading_state" do
    it "stores the bundle and its content mtime" do
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "sdr-bundle-bytes",
        headers: headers.merge("X-Sdr-Mtime" => "1752150000")

      expect(response).to have_http_status(:ok)
      state = book.reading_states.sole
      expect(state.device).to eq(device)
      expect(state.content_mtime.to_i).to eq(1_752_150_000)
      expect(File.binread(state.absolute_path)).to eq("sdr-bundle-bytes")
    end

    it "answers ok with the mtime and the sha256 of the stored body" do
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "sdr-bundle-bytes",
        headers: headers.merge("X-Sdr-Mtime" => "1752150000")

      expect(response.parsed_body).to eq(
        "ok" => true, "mtime" => 1_752_150_000, "sha256" => Digest::SHA256.hexdigest("sdr-bundle-bytes")
      )
    end

    it "clamps an mtime from the future to the server clock plus the tolerated skew" do
      far = 1.year.from_now.to_i
      put "/api/v1/books/#{book.public_id}/reading_state", params: "sdr-bundle-bytes",
        headers: headers.merge("X-Sdr-Mtime" => far.to_s)

      expect(response).to have_http_status(:ok)
      stored = book.reading_states.find_by(device: device).content_mtime.to_i
      expect(stored).to be <= Time.current.to_i + Device::CLOCK_SKEW_WARNING_SECS
      expect(response.parsed_body["mtime"]).to eq(stored)
    end

    it "stores which file of the book the offsets count in, gives it back, and forgets it when it is not told" do
      push = lambda do |**more|
        put "/api/v1/books/#{book.public_id}/reading_state", params: "sdr-bundle-bytes",
          headers: headers.merge("X-Sdr-Mtime" => "1752150000", **more)
        get "/api/v1/books/#{book.public_id}/reading_state", headers: headers
        response.headers["X-Book-Sha256"]
      end

      expect(push.call("X-Book-Sha256" => "AB" * 32)).to eq("ab" * 32)
      expect(book.reading_states.sole.kindle_sha256).to eq("ab" * 32)
      expect(push.call("X-Book-Sha256" => "../etc/passwd")).to be_nil
      push.call("X-Book-Sha256" => "ab" * 32)
      expect(push.call).to be_nil
    end

    it "requires the X-Sdr-Mtime header" do
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "sdr-bundle-bytes", headers: headers

      expect(response).to have_http_status(:unprocessable_content)
    end

    it "404s for unknown books" do
      put "/api/v1/books/nope/reading_state",
        params: "x", headers: headers.merge("X-Sdr-Mtime" => "1")

      expect(response).to have_http_status(:not_found)
    end

    # Regression coverage for the device-API IDOR: a device token must not
    # be able to upload/overwrite reading state for a book it was never
    # queued (see BaseController#find_delivered_book!).
    it "404s for a book not queued to this device" do
      unqueued = create(:book)

      put "/api/v1/books/#{unqueued.public_id}/reading_state",
        params: "x", headers: headers.merge("X-Sdr-Mtime" => "1")

      expect(response).to have_http_status(:not_found)
    end
  end

  # The daemon pushes a book's final sidecar right before deleting an
  # evicted book; a 404 there would leave the removal retrying forever.
  describe "evict-requested deliveries" do
    before do
      create(:book_file, :on_disk, book: book, format: "azw3")
      delivery.update!(delivered_at: 1.day.ago)
      delivery.request_eviction!("finished")
    end

    it "still accepts the reading-state PUT" do
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "final-bundle",
        headers: headers.merge("X-Sdr-Mtime" => "1752150000")

      expect(response).to have_http_status(:ok)
      expect(File.binread(book.reading_states.sole.absolute_path)).to eq("final-bundle")
    end

    it "404s the reading-state GET" do
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "final-bundle",
        headers: headers.merge("X-Sdr-Mtime" => "1752150000")

      get "/api/v1/books/#{book.public_id}/reading_state", headers: headers

      expect(response).to have_http_status(:not_found)
      expect(response.parsed_body["error"]).to eq("book not found")
    end

    it "404s the file download" do
      get "/api/v1/books/#{book.public_id}/file", headers: headers

      expect(response).to have_http_status(:not_found)
    end

    it "404s the thumbnail" do
      get "/api/v1/books/#{book.public_id}/thumbnail", headers: headers

      expect(response).to have_http_status(:not_found)
    end

    it "404s the PUT once the delivery is removed" do
      delivery.mark_removed!

      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "x", headers: headers.merge("X-Sdr-Mtime" => "1")

      expect(response).to have_http_status(:not_found)
    end

    it "404s the PUT for a book another device is evicting" do
      theirs = create(:book)
      create(:delivery, :delivered, book: theirs, device: other_device).request_eviction!("finished")

      put "/api/v1/books/#{theirs.public_id}/reading_state",
        params: "x", headers: headers.merge("X-Sdr-Mtime" => "1")

      expect(response).to have_http_status(:not_found)
      expect(theirs.reading_states).to be_empty
    end
  end

  describe "GET /api/v1/books/:public_id/reading_state" do
    it "404s when no state exists" do
      get "/api/v1/books/#{book.public_id}/reading_state", headers: headers
      expect(response).to have_http_status(:not_found)
    end

    it "returns the newest bundle across devices" do
      create(:delivery, book: book, device: other_device)
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "old-bundle",
        headers: { "X-Api-Token" => device.raw_token, "CONTENT_TYPE" => "application/gzip", "X-Sdr-Mtime" => "1000" }
      put "/api/v1/books/#{book.public_id}/reading_state",
        params: "new-bundle",
        headers: { "X-Api-Token" => other_device.raw_token, "CONTENT_TYPE" => "application/gzip", "X-Sdr-Mtime" => "2000" }

      get "/api/v1/books/#{book.public_id}/reading_state", headers: headers

      expect(response).to have_http_status(:ok)
      expect(response.headers["X-Sdr-Mtime"]).to eq("2000")
      expect(response.headers["X-Sdr-Device-Id"]).to eq(other_device.id.to_s)
      expect(response.body).to eq("new-bundle")
    end

    # Regression coverage for the device-API IDOR: a device token must not
    # be able to download reading state for a book it was never queued.
    it "404s for a book not queued to this device" do
      unqueued = create(:book)

      get "/api/v1/books/#{unqueued.public_id}/reading_state", headers: headers

      expect(response).to have_http_status(:not_found)
    end
  end
end
