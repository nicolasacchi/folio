require "rails_helper"

RSpec.describe Device, "Kindle catalog support" do
  describe "#regenerate_token!" do
    let!(:device) { create(:device) }

    it "swaps the digest, leaves the plaintext in raw_token, and keeps the row" do
      old_digest = device.token_digest

      device.regenerate_token!

      expect(device.raw_token).to match(/\A\h{40}\z/)
      expect(device.token_digest).to eq(Device.digest_token(device.raw_token))
      expect(device.token_digest).not_to eq(old_digest)
      expect(Device.authenticate_by_token(device.raw_token)).to eq(device)
    end

    it "stops the old token at once" do
      old = device.raw_token

      device.regenerate_token!

      expect(Device.authenticate_by_token(old)).to be_nil
    end

    it "never stores the plaintext" do
      device.regenerate_token!

      expect(Device.connection.select_values("SELECT token_digest FROM devices")).not_to include(device.raw_token)
    end
  end

  describe "#catalog_available?" do
    it "needs the switch and a physical Kindle" do
      expect(build(:device)).not_to be_catalog_available
      expect(build(:device, catalog_enabled: true)).to be_catalog_available
      expect(build(:device, kind: "web", catalog_enabled: true)).not_to be_catalog_available
    end
  end

  describe "#reported_removals" do
    it "is true, false, or nil when never reported" do
      expect(build(:device, daemon_features: nil).reported_removals).to be_nil
      expect(build(:device, daemon_features: { "lipc" => true }).reported_removals).to be_nil
      expect(build(:device, daemon_features: { "removals" => true }).reported_removals).to be(true)
      expect(build(:device, daemon_features: { "removals" => false }).reported_removals).to be(false)
    end
  end
end

RSpec.describe Delivery, "held back for preparation" do
  let(:book) { create(:book) }
  let!(:file) { create(:book_file, book: book, format: "azw3") }
  let(:delivery) { create(:delivery, book: book) }
  let(:grace) { Api::V1::ManifestsController::PREPARATION_GRACE }

  it "holds an undelivered book back while its copy is being prepared, inside the grace" do
    expect(delivery.held_back_for_preparation?(file, preparing: true)).to be(true)
    expect(delivery.held_back_for_preparation?(file, preparing: false)).to be(false)
  end

  it "stops holding it back once the grace has run out, counted from the later of delivery and file" do
    delivery.update_column(:updated_at, (grace + 1.minute).ago)
    file.update_column(:updated_at, (grace + 1.minute).ago)
    expect(delivery.held_back_for_preparation?(file, preparing: true)).to be(false)

    file.update_column(:updated_at, 1.minute.ago)
    expect(delivery.held_back_for_preparation?(file, preparing: true)).to be(true)
  end

  it "never holds back a book the device already has" do
    delivery.update!(delivered_at: Time.current)

    expect(delivery.held_back_for_preparation?(file, preparing: true)).to be(false)
  end

  it "holds back a text-variant delivery of a pdf whose companion is not built yet" do
    pdf = create(:book_file, book: book, format: "pdf")
    delivery.update!(variant: "text")

    expect(delivery.held_back_for_preparation?(pdf, preparing: false)).to be(true)
    expect(delivery.held_back_for_preparation?(file, preparing: false)).to be(false)
  end

  it "says whether it was asked for from the Kindle" do
    expect(build(:delivery, requested_via: "kindle")).to be_sent_from_kindle
    expect(build(:delivery, requested_via: "web")).not_to be_sent_from_kindle
    expect(build(:delivery, requested_via: nil)).not_to be_sent_from_kindle
  end
end

RSpec.describe BookSearch, "hit markers" do
  let(:book) { create(:book, title: "Plain") }

  it "marks hits with HTML for the web and with control characters for the catalog" do
    BookSearch.index_book!(book, fulltext: "the oldest lamplighter on the quay")

    html = BookSearch.search("lamplighter").first[:snippet]
    plain = BookSearch.search("lamplighter", marks: :plain).first[:snippet]

    expect(html).to include("<mark>lamplighter</mark>")
    expect(plain).to include("\u0002lamplighter\u0003")
  end

  it "drops the marker characters from indexed text, so text cannot forge a hit" do
    BookSearch.index_book!(book, fulltext: "a \u0002forged\u0003 hit beside lamplighter")

    snippet = BookSearch.search("lamplighter", marks: :plain).first[:snippet]

    expect(snippet).to include("forged hit")
    expect(snippet.scan("\u0002").size).to eq(1)
  end

  it "refuses an unknown marker style" do
    expect { BookSearch.search("x", marks: :weird) }.to raise_error(KeyError)
  end
end
