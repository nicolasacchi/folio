require "rails_helper"

RSpec.describe "Reading history", type: :request do
  let!(:user) { create(:user) }
  let!(:device) { create(:device, name: "paperwhite") }
  let!(:book) { create(:book, title: "History Book") }

  before { post session_path, params: { email_address: user.email_address, password: "password" } }

  it "shows an empty state on the Reading page and no block on the book page" do
    get reading_path
    expect(response.body).to include("No reading history recorded yet")

    get book_path(book)
    expect(response.body).not_to include("Reading history")
  end

  it "renders the heatmap, sessions, finished books and device split" do
    ReadingSample.create!(book: book, device: device, sampled_at: 3.days.ago, progress_percent: 10, source: "kindle")
    ReadingSample.create!(book: book, device: device, sampled_at: 3.days.ago + 20.minutes, progress_percent: 98, source: "kindle")
    other = create(:book, title: "Single Update")
    ReadingSample.create!(book: other, device: device, sampled_at: 1.hour.ago, progress_percent: 5, source: "kindle")

    get reading_path

    expect(response).to have_http_status(:ok)
    expect(response.body).to include('class="heatmap"')
    expect(response.body).to include("Recent sessions", "Finished books", "By device", "duration unknown", "paperwhite")
    expect(response.body).to include("20 min")
  end

  it "shows the sparkline and dates on the book page" do
    ReadingSample.create!(book: book, device: device, sampled_at: 2.days.ago, progress_percent: 10, source: "kindle")
    ReadingSample.create!(book: book, device: device, sampled_at: 1.day.ago, progress_percent: 60, source: "kindle")

    get book_path(book)

    expect(response.body).to include("Reading history", 'class="sparkline"', "not finished")
  end

  it "does not leak another user's web samples" do
    other_user = create(:user, email_address: "other@example.com")
    ReadingSample.create!(book: book, device: Device.web_reader!, user: other_user, sampled_at: 1.day.ago,
      progress_percent: 50, source: "web")

    get reading_path
    expect(response.body).to include("No reading history recorded yet")
  end

  it "records a web sample when the reader saves a position" do
    expect {
      put read_book_position_path(book), params: { cfi: "epubcfi(/6/2)", fraction: 0.2, percent: 20 }
    }.to change { ReadingSample.where(source: "web", user: user).count }.by(1)

    expect {
      put read_book_position_path(book), params: { cfi: "epubcfi(/6/4)", fraction: 0.3, percent: 30 }
    }.not_to change(ReadingSample, :count) # inside the minimum interval
  end
end
