require "rails_helper"

RSpec.describe Deliveries::Expiry do
  include ActiveSupport::Testing::TimeHelpers

  let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }
  let(:device) { create(:device) }
  let(:book) { create(:book) }
  let!(:delivery) { create(:delivery, book: book, device: device, owner: serena, delivered_at: 15.days.ago, keep_days: 14) }

  def leaves?
    described_class.call(device)
    delivery.reload.evict_requested?
  end

  it "asks for the book on the day after its last one, by the calendar at home and however old the send is" do
    # 27 December in Rome, so the last day is 10 January.
    delivery.update!(created_at: Time.utc(2026, 11, 1), delivered_at: Time.utc(2026, 12, 26, 23, 30))

    travel_to(Time.utc(2027, 1, 10, 22, 30)) { expect(leaves?).to be(false) }
    travel_to(Time.utc(2027, 1, 10, 23, 30)) { expect(leaves?).to be(true) }
    expect(delivery.evict_reason).to eq("expired")
  end

  it "leaves alone a book that has not arrived, one that stays, and one on another Kindle" do
    waiting = create(:delivery, book: create(:book), device: device, created_at: 40.days.ago, keep_days: 14)
    staying = create(:delivery, book: create(:book), device: device, delivered_at: 1.year.ago)
    elsewhere = create(:delivery, book: book, device: create(:device), delivered_at: 1.year.ago, keep_days: 14)

    described_class.call(device)

    expect([ waiting, staying, elsewhere ].map { |row| row.reload.evict_requested? }).to all(be(false))
  end

  it "keeps the date of a removal somebody asked for already" do
    delivery.update!(evict_requested_at: 1.day.ago, evict_reason: "requested from web")

    expect { described_class.call(device) }.not_to(change { delivery.reload.attributes })
  end

  describe "a highlight or a note" do
    {
      "of the reader who has the book, on this Kindle" => -> { { user: serena, source: "sidecar" } },
      "of another reader" => -> { { user: elmer, kind: "note" } },
      "of nobody known" => -> { { user: nil } },
      "made on the website" => -> { { user: elmer, device: Device.web_reader!, source: "web", color: "yellow" } }
    }.each do |whose, attributes|
      it "#{whose} keeps the book for good" do
        create(:annotation, book: book, device: device, **instance_exec(&attributes))

        expect(leaves?).to be(false)
        expect(delivery.keep_days).to be_nil
      end
    end

    it "is not a bookmark, nor one in another book" do
      create(:annotation, book: book, device: device, kind: "bookmark", content: nil)
      create(:annotation, book: create(:book), device: device)

      expect(leaves?).to be(true)
    end
  end

  describe "a reader in the middle of it" do
    def opened_on_a_kindle(at:, percent:, user: elmer)
      create(:reading_state, book: book, device: device, user: user, content_mtime: at, progress_percent: percent)
    end

    def opened_on_the_website(at:, percent:, user: elmer)
      create(:reader_position, book: book, user: user, percent: percent, updated_at: at)
    end

    it "on a Kindle or on the website puts it off, until they have not opened it for 14 days" do
      %i[opened_on_a_kindle opened_on_the_website].each do |way|
        place = send(way, at: 13.days.ago, percent: 40)
        expect(leaves?).to be(false), way.to_s
        expect(delivery.keep_days).to eq(14)
        place.destroy!
      end

      opened_on_a_kindle(at: 15.days.ago, percent: 40)
      opened_on_the_website(at: 15.days.ago, percent: 40)
      expect(leaves?).to be(true)
    end

    it "counts when Folio does not know how far they are" do
      opened_on_a_kindle(at: 1.day.ago, percent: nil, user: nil)

      expect(leaves?).to be(false)
    end

    it "is not one who finished it, also when their place on the website stayed behind" do
      opened_on_the_website(at: 3.days.ago, percent: 40)
      opened_on_a_kindle(at: 1.day.ago, percent: 99)
      expect(leaves?).to be(true)
    end

    it "keeps it although another reader has finished it" do
      opened_on_a_kindle(at: 1.day.ago, percent: 99)
      opened_on_a_kindle(at: 2.days.ago, percent: 40, user: serena)

      expect(leaves?).to be(false)
    end
  end

  it "asks nothing of a Kindle that deletes no book or does not send its reading, and asks once it does" do
    [ { "removals" => false }, { "removals" => true, "sdr_push" => false } ].each do |features|
      device.update!(daemon_features: features)
      expect(leaves?).to be(false), features.inspect
      expect(delivery.keep_days).to eq(14)
    end

    device.update!(daemon_features: { "removals" => true, "sdr_push" => true })
    expect(leaves?).to be(true)
  end
end
