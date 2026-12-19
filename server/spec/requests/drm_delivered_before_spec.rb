require "rails_helper"

# A book delivered to a Kindle before its file was found DRM-protected: Folio
# stops serving it, but the copy on the device must stay removable.
RSpec.describe "DRM label after delivery", type: :request do
  let!(:user) { create(:user, password: "password") }
  let!(:device) { create(:device) }
  let(:api_headers) { { "X-Api-Token" => device.raw_token } }
  let!(:book) { create(:book, title: "Already On Device") }
  let!(:file) { create(:book_file, :on_disk, book: book, format: "azw3", drm: nil) }
  let!(:delivery) { create(:delivery, book: book, device: device, delivered_at: 1.day.ago) }

  before do
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
    file.update_columns(drm: "mobi")
  end

  def sign_in
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  it "drops the book from the manifest items but still lists its removal" do
    delivery.request_eviction!("requested from web")

    get "/api/v1/manifest", headers: api_headers

    expect(response.parsed_body["items"]).to be_empty
    expect(response.parsed_body["removals"].map { |r| r["id"] }).to eq([ book.public_id ])
    expect(response.parsed_body["removals"].first["filename"]).to end_with(".azw3")
  end

  it "shows the delivery with its remove button on the book page, not just 'not sent'" do
    sign_in
    get book_path(book)

    expect(response.body).to include("On #{device.name}")
    expect(response.body).to include(evictions_path(delivery_id: delivery.id))
  end

  it "still says nothing was sent when there is no delivery" do
    delivery.destroy
    sign_in
    get book_path(book)

    expect(response.body).to include("Not sent to a Kindle")
  end

  it "lets the eviction planner see the size of the copy on the device" do
    delivery.update_columns(delivered_at: 10.days.ago)
    suggestions = Library::EvictionPlanner.new(device).candidates
    expect(suggestions.map(&:book)).to eq([ book ])
    expect(suggestions.first.size).to eq(file.size)
  end
end
