require "rails_helper"

RSpec.describe "Kindle catalog: covers", type: :request do
  include_context "with a catalog device"

  let!(:book) { create(:book) }
  let(:cover_path) { Rails.root.join("tmp", "catalog_cover_spec_#{book.id}.jpg") }

  before { File.binwrite(cover_path, "fake-jpeg-bytes") }

  after { FileUtils.rm_f(cover_path) }

  def cover(target = book, with: headers)
    get "/api/v1/catalog/books/#{target.public_id}/cover", headers: with
  end

  it "serves the small cover of any catalog book, queued or not" do
    allow(Library::HomeCovers).to receive(:ensure).with(book).and_return(cover_path)

    cover

    expect(response).to have_http_status(:ok)
    expect(response.body).to eq("fake-jpeg-bytes")
    expect(response.media_type).to eq("image/jpeg")
  end

  it "serves the cover of a DRM-protected book: a cover is metadata, its file is never served" do
    create(:book_file, book: book, format: "epub", drm: "adept")
    allow(Library::HomeCovers).to receive(:ensure).with(book).and_return(cover_path)

    cover

    expect(response).to have_http_status(:ok)
  end

  it "serves exactly what the book screen's cover hash describes" do
    allow(Library::HomeCovers).to receive(:ensure).and_return(cover_path)
    allow_any_instance_of(Book).to receive(:cover?).and_return(true)

    get "/api/v1/catalog/screen", params: { k: "book:#{book.public_id}" }, headers: headers
    described = response.parsed_body["cover"]
    cover

    expect(described).to eq("sha256" => Digest::SHA256.hexdigest(response.body), "size" => response.body.bytesize)
  end

  it "is 404 not_found when the book has no cover" do
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)

    cover

    expect(response).to have_http_status(:not_found)
    expect(response.parsed_body).to eq("ok" => false, "error" => "not_found")
  end

  it "is 404 not_found for an unknown book" do
    get "/api/v1/catalog/books/#{'0' * 20}/cover", headers: headers

    expect(response).to have_http_status(:not_found)
    expect(response.parsed_body["error"]).to eq("not_found")
  end

  it "is 404 catalog_off with the switch off, and 401 without a token" do
    device.update!(catalog_enabled: false)
    cover
    expect(response.parsed_body["error"]).to eq("catalog_off")

    cover(book, with: {})
    expect(response).to have_http_status(:unauthorized)
  end
end
