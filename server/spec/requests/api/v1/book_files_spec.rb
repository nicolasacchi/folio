require 'rails_helper'

RSpec.describe "API v1 book files", type: :request do
  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:book) { create(:book) }
  let!(:azw3) { create(:book_file, :on_disk, book: book, format: "azw3") }
  let!(:epub) { create(:book_file, :on_disk, book: book, format: "epub") }
  let!(:delivery) { create(:delivery, book: book, device: device) }

  it "serves the preferred Kindle file by default" do
    get "/api/v1/books/#{book.public_id}/file", headers: headers

    expect(response).to have_http_status(:ok)
    expect(response.body).to eq(File.read(azw3.absolute_path))
    expect(response.headers["Content-Disposition"]).to include("attachment")
  end

  it "serves an explicitly requested format" do
    get "/api/v1/books/#{book.public_id}/file", params: { fmt: "epub" }, headers: headers

    expect(response.body).to eq(File.read(epub.absolute_path))
  end

  it "404s for a format the book does not have" do
    get "/api/v1/books/#{book.public_id}/file", params: { fmt: "pdf" }, headers: headers

    expect(response).to have_http_status(:not_found)
  end

  describe "Range requests (daemon resume of an interrupted download)" do
    let(:body) { File.binread(azw3.absolute_path) }
    let(:url) { "/api/v1/books/#{book.public_id}/file" }

    it "advertises byte-range support on a full response" do
      get url, headers: headers

      expect(response).to have_http_status(:ok)
      expect(response.headers["Accept-Ranges"]).to eq("bytes")
    end

    it "answers an open-ended range with 206 and Content-Range" do
      get url, headers: headers.merge("Range" => "bytes=3-")

      expect(response).to have_http_status(:partial_content)
      expect(response.headers["Content-Range"]).to eq("bytes 3-#{body.bytesize - 1}/#{body.bytesize}")
      expect(response.body.b).to eq(body.byteslice(3..))
    end

    it "answers a closed range with exactly those bytes" do
      get url, headers: headers.merge("Range" => "bytes=2-5")

      expect(response).to have_http_status(:partial_content)
      expect(response.headers["Content-Range"]).to eq("bytes 2-5/#{body.bytesize}")
      expect(response.body.b).to eq(body.byteslice(2, 4))
    end

    it "stamps the delivery only when the last byte is served, never on an unsatisfiable range" do
      get url, headers: headers.merge("Range" => "bytes=0-1")
      expect(delivery.reload).not_to be_delivered

      get url, headers: headers.merge("Range" => "bytes=#{body.bytesize + 10}-")
      expect(response).to have_http_status(:range_not_satisfiable)
      expect(delivery.reload).not_to be_delivered

      get url, headers: headers.merge("Range" => "bytes=#{body.bytesize - 1}-")
      expect(delivery.reload).to be_delivered
    end

    it "stamps a full response" do
      get url, headers: headers

      expect(delivery.reload).to be_delivered
    end

    it "remembers which version the Kindle got, until it got another one whole" do
      get url, headers: headers
      first = azw3.sha256
      expect(delivery.reload.delivered_sha256).to eq(first)

      azw3.update!(sha256: "b" * 64)
      get url, headers: headers.merge("Range" => "bytes=0-1")
      expect(delivery.reload.delivered_sha256).to eq(first)

      get url, headers: headers.merge("Range" => "bytes=2-")
      expect(delivery.reload.delivered_sha256).to eq("b" * 64)
    end

    it "answers an unsatisfiable range with 416" do
      get url, headers: headers.merge("Range" => "bytes=#{body.bytesize + 10}-")

      expect(response).to have_http_status(:range_not_satisfiable)
      expect(response.headers["Content-Range"]).to eq("bytes */#{body.bytesize}")
    end

    it "honours ranges on the prepared (variant) file too" do
      prepared = Rails.root.join("tmp", "prepared-#{SecureRandom.hex(4)}.azw3")
      File.binwrite(prepared, "PREPARED-BYTES-0123456789")
      allow_any_instance_of(BookFile).to receive(:delivery_path).and_return(prepared)

      get url, headers: headers.merge("Range" => "bytes=9-13")

      expect(response).to have_http_status(:partial_content)
      expect(response.body).to eq("BYTES")
    ensure
      File.delete(prepared) if prepared && File.exist?(prepared)
    end
  end

  # Regression coverage for the device-API IDOR: a device token must not
  # reach a file for a book it was never queued (see BaseController#find_delivered_book!).
  describe "scoping to this device's manifest" do
    it "404s for a book never queued to any device" do
      unqueued = create(:book)
      create(:book_file, :on_disk, book: unqueued, format: "azw3")

      get "/api/v1/books/#{unqueued.public_id}/file", headers: headers

      expect(response).to have_http_status(:not_found)
    end

    it "404s for a book queued only to another device" do
      other_device = create(:device)
      other_book = create(:book)
      create(:book_file, :on_disk, book: other_book, format: "azw3")
      create(:delivery, book: other_book, device: other_device)

      get "/api/v1/books/#{other_book.public_id}/file", headers: headers

      expect(response).to have_http_status(:not_found)
    end

    it "404s once eviction of this book has been requested" do
      delivery.update!(delivered_at: 1.day.ago)
      delivery.request_eviction!("finished")

      get "/api/v1/books/#{book.public_id}/file", headers: headers

      expect(response).to have_http_status(:not_found)
    end
  end

  describe "delivery tracking" do
    let!(:other_device) { create(:device) }
    let!(:other_delivery) { create(:delivery, book: book, device: other_device) }

    it "marks this device's queued delivery as delivered on download" do
      get "/api/v1/books/#{book.public_id}/file", headers: headers

      expect(delivery.reload).to be_delivered
      expect(other_delivery.reload).not_to be_delivered
    end

    it "does not count a HEAD request as a delivery (no byte was served)" do
      head "/api/v1/books/#{book.public_id}/file", headers: headers

      expect(response).to have_http_status(:ok)
      expect(delivery.reload).not_to be_delivered
    end
  end
end
