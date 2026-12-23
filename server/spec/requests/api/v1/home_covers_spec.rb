require 'rails_helper'

RSpec.describe "API v1 Folio Home covers", type: :request do
  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:book) { create(:book) }
  let!(:delivery) { create(:delivery, book: book, device: device) }
  let(:cover_path) { Rails.root.join("tmp", "home_covers_spec_#{book.id}.jpg") }

  before do
    File.binwrite(cover_path, "fake-jpeg-bytes")
    allow(Library::HomeCovers).to receive(:ensure).and_return(cover_path)
  end

  after { FileUtils.rm_f(cover_path) }

  def fetch(target = book, with: headers)
    get "/api/v1/books/#{target.public_id}/home_cover", headers: with
  end

  it "serves the cover for a queued book" do
    fetch

    expect(response).to have_http_status(:ok)
    expect(response.body).to eq("fake-jpeg-bytes")
    expect(response.headers["Content-Type"]).to include("image/jpeg")
    expect(response.headers["Content-Disposition"]).to start_with("inline")
  end

  it "serves the large rendition for ?size=large and the thumbnail otherwise" do
    expect(Library::HomeCovers).to receive(:ensure).with(book, large: true).and_return(cover_path)
    get "/api/v1/books/#{book.public_id}/home_cover?size=large", headers: headers
    expect(response).to have_http_status(:ok)

    expect(Library::HomeCovers).to receive(:ensure).with(book, large: false).and_return(cover_path)
    get "/api/v1/books/#{book.public_id}/home_cover?size=huge", headers: headers
    expect(response).to have_http_status(:ok)
  end

  it "accepts the bearer form of the device token" do
    fetch(book, with: { "Authorization" => "Bearer #{device.raw_token}" })

    expect(response).to have_http_status(:ok)
  end

  it "401s without a token and with a wrong one" do
    fetch(book, with: {})
    expect(response).to have_http_status(:unauthorized)

    fetch(book, with: { "X-Api-Token" => "nope" })
    expect(response).to have_http_status(:unauthorized)
  end

  it "404s with 'no cover' when there is none" do
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)

    fetch

    expect(response).to have_http_status(:not_found)
    expect(response.parsed_body).to eq("error" => "no cover")
  end

  it "404s for a book never queued to any device" do
    fetch(create(:book))

    expect(response).to have_http_status(:not_found)
    expect(response.parsed_body).to eq("error" => "book not found")
  end

  it "404s for a book queued only to another device" do
    other_book = create(:book)
    create(:delivery, book: other_book, device: create(:device))

    fetch(other_book)

    expect(response).to have_http_status(:not_found)
  end

  it "404s once eviction of this book has been requested" do
    delivery.update!(delivered_at: 1.day.ago)
    delivery.request_eviction!("finished")

    fetch

    expect(response).to have_http_status(:not_found)
  end
end
