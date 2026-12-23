require "rails_helper"

RSpec.describe "Queue", type: :request do
  let!(:user) { create(:user) }

  before do
    post session_path, params: { email_address: user.email_address, password: "password" }
  end

  it "hints at what an eviction reason means for a delivery pending removal" do
    device = create(:device)
    delivery = create(:delivery, :delivered, book: create(:book), device: device)
    delivery.request_eviction!("never opened")

    get queue_path

    expect(response.body).to include(
      %(title="Delivered more than 7 days ago and still never opened.">never opened)
    )
  end

  describe "whose book it is" do
    let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
    let(:device) { create(:device) }

    it "shows the owner of a queued book as the chosen name, and Everyone for a shared one" do
      hers = create(:delivery, book: create(:book), device: device, owner: serena)
      shared = create(:delivery, book: create(:book), device: device)

      get queue_path

      page = Nokogiri::HTML(response.body)
      expect(page.at_css("#owner_delivery_#{hers.id} option[selected]").text).to eq("Serena")
      expect(page.at_css("#owner_delivery_#{shared.id} option[selected]").text).to eq("Everyone")
      expect(page.css("#owner_delivery_#{hers.id} option").map(&:text)).to eq(%w[Everyone Serena User])
    end

    it "names the owner of a book being removed and of a delivered one" do
      create(:delivery, book: create(:book, title: "Going"), device: device, owner: serena, delivered_at: 2.days.ago,
                        evict_requested_at: 1.hour.ago)
      create(:delivery, book: create(:book, title: "Landed"), device: device, owner: user, delivered_at: 1.day.ago)

      get queue_path

      expect(response.body).to include("· Serena&#39;s").and include("· User&#39;s")
    end

    it "says nothing about owners while there is only one reader" do
      serena.destroy!
      create(:delivery, book: create(:book), device: device, owner: user)

      get queue_path

      expect(response.body).not_to include("owner-select")
      expect(response.body).not_to include("User&#39;s")
    end
  end
end
