require "rails_helper"

# One example per row of the state table (DESIGN 7.3) and per flag.
RSpec.describe KindleCatalog::BookStatus do
  include ActiveSupport::Testing::TimeHelpers

  let(:device) { create(:device, catalog_enabled: true) }
  let(:book) { create(:book) }

  def status(target = book) = described_class.for(target.reload, device)

  def kindle_file(format: "azw3", **attributes) = create(:book_file, book: book, format: format, **attributes)

  def delivery(**attributes) = create(:delivery, book: book, device: device, **attributes)

  def stale(row, age = 1.hour) = row.tap { |value| value.update_column(:updated_at, age.ago) }

  before { allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false) }

  describe "unsendable" do
    it "is external for an entry with no file, whatever else is true" do
      entry = create(:book, external_entry: true, store: "Kobo")
      create(:delivery, book: entry, device: device, delivered_at: Time.current)

      result = status(entry)

      expect(result).to have_attributes(state: "unsendable", reason: "external", can_send: false, can_remove: false)
    end

    it "is drm for a book with only a protected file and no delivery, or a pending one" do
      create(:book_file, book: book, format: "epub", drm: "adept")
      expect(status).to have_attributes(state: "unsendable", reason: "drm", can_send: false)

      delivery
      expect(status).to have_attributes(state: "unsendable", reason: "drm")
    end

    it "keeps on_device and removing for a book delivered before it was found protected" do
      kindle_file(drm: "adept")
      row = delivery(delivered_at: Time.current)
      expect(status.state).to eq("on_device")

      row.update!(evict_requested_at: Time.current)
      expect(status.state).to eq("removing")
    end

    it "is no_source for a book with no file and nothing to convert from" do
      expect(status).to have_attributes(state: "unsendable", reason: "no_source", can_send: false,
                                        needs_conversion: false)
    end

    it "is no_source when both Kindle slots are taken by files that cannot be used" do
      create(:book_file, book: book, format: "mobi", available: false)
      create(:book_file, book: book, format: "azw3", available: false)

      expect(status.reason).to eq("no_source")
    end
  end

  describe "no delivery" do
    it "is none, sendable, with no conversion needed, when a Kindle file exists" do
      kindle_file

      expect(status).to have_attributes(state: "none", reason: nil, needs_conversion: false, can_send: true,
                                        can_retry: false, can_remove: false, can_keep: false, since: nil)
    end

    it "is none with needs_conversion when only a convertible source exists" do
      kindle_file(format: "epub")

      expect(status).to have_attributes(state: "none", needs_conversion: true, can_send: true)
    end

    it "treats a removed delivery as none" do
      kindle_file
      delivery(delivered_at: 2.days.ago, removed_at: 1.day.ago)

      expect(status).to have_attributes(state: "none", can_send: true)
    end
  end

  describe "pending" do
    it "is ready when there is a Kindle file and nothing holds the manifest back" do
      kindle_file
      row = delivery

      expect(status).to have_attributes(state: "ready", since: row.updated_at.to_i, can_send: false)
    end

    it "is preparing while the Kindle copy is built, within the grace" do
      kindle_file
      delivery
      allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(true)

      expect(status.state).to eq("preparing")
    end

    it "is ready again once the preparation grace has run out" do
      file = kindle_file
      row = delivery
      allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(true)
      grace = Api::V1::ManifestsController::PREPARATION_GRACE

      row.update_column(:updated_at, (grace + 1.minute).ago)
      file.update_column(:updated_at, (grace + 1.minute).ago)
      expect(status.state).to eq("ready")

      file.update_column(:updated_at, (grace - 1.minute).ago)
      expect(status.state).to eq("preparing")
    end

    it "is converting while a conversion to mobi or azw3 is pending or running" do
      source = kindle_file(format: "epub")
      stale(delivery)
      conversion = create(:conversion, book: book, book_file: source, target_format: "azw3", status: "pending")
      expect(status.state).to eq("converting")

      conversion.update!(status: "running")
      expect(status.state).to eq("converting")
    end

    it "is converting for a delivery under two minutes old with no conversion row yet, failed after" do
      kindle_file(format: "epub")
      row = delivery

      expect(status.state).to eq("converting")

      row.update_column(:updated_at, 3.minutes.ago)
      expect(status.state).to eq("failed")
    end

    it "is converting for a just-queued delivery even when an older conversion failed" do
      source = kindle_file(format: "epub")
      create(:conversion, book: book, book_file: source, target_format: "mobi", status: "failed", error: "boom",
                          created_at: 1.hour.ago)
      row = delivery

      expect(status.state).to eq("converting")

      row.update_column(:updated_at, 3.minutes.ago)
      expect(status).to have_attributes(state: "failed", can_retry: true)
    end

    it "is failed when the conversion row made after the delivery failed within the grace" do
      source = kindle_file(format: "epub")
      delivery.update_column(:updated_at, 1.minute.ago)
      create(:conversion, book: book, book_file: source, target_format: "mobi", status: "failed", error: "boom")

      expect(status.state).to eq("failed")
    end

    it "is failed, retryable, when the conversion failed and a source remains" do
      source = kindle_file(format: "epub")
      stale(delivery)
      create(:conversion, book: book, book_file: source, target_format: "azw3", status: "failed", error: "boom")

      expect(status).to have_attributes(state: "failed", can_retry: true, can_send: false)
    end

    it "is failed, final, when Calibre refused the source for good" do
      source = kindle_file(format: "epub")
      stale(delivery)
      create(:conversion, book: book, book_file: source, target_format: "mobi", status: "failed",
                          error: Conversion::DRM_REFUSAL)

      expect(status).to have_attributes(state: "failed", can_retry: false)
    end

    it "is failed, final, when nothing is left to convert from" do
      stale(delivery)

      expect(status).to have_attributes(state: "failed", can_retry: false)
    end
  end

  describe "on the device" do
    let!(:row) { delivery(delivered_at: 1.day.ago) }

    before { kindle_file }

    it "is on_device with can_remove" do
      expect(status).to have_attributes(state: "on_device", can_remove: true, can_keep: false, can_send: false,
                                        since: row.delivered_at.to_i)
    end

    it "can_remove follows the daemon's removals report: on, off, never reported" do
      device.update!(daemon_features: { "removals" => true })
      expect(status.can_remove).to be(true)

      device.update!(daemon_features: { "removals" => false })
      expect(status.can_remove).to be(false)

      device.update!(daemon_features: nil)
      expect(status.can_remove).to be(true)

      device.update!(daemon_features: { "lipc" => false })
      expect(status.can_remove).to be(true)
    end

    it "is removing with can_keep once a removal is requested" do
      row.update!(evict_requested_at: Time.current)

      expect(status).to have_attributes(state: "removing", can_keep: true, can_remove: false, can_send: false,
                                        since: row.evict_requested_at.to_i)
    end
  end

  describe "the folded list state" do
    it "calls ready, preparing and converting queued, and keeps the rest" do
      folded = %w[ready preparing converting on_device removing failed unsendable none].map do |state|
        described_class::Result.new(state: state).list_state
      end

      expect(folded).to eq(%w[queued queued queued on_device removing failed unsendable none])
    end
  end

  it "reads the delivery handed to it, instead of asking the database again" do
    kindle_file
    row = delivery(delivered_at: Time.current)

    expect(device).not_to receive(:deliveries)

    expect(described_class.for(book.reload, device, delivery: row).state).to eq("on_device")
    expect(described_class.for(book, device, delivery: nil).state).to eq("none")
  end

  it "serializes the delivery hash with every key of the contract" do
    kindle_file

    expect(status.to_delivery.keys).to eq(%i[state reason since needs_conversion can_send can_retry can_remove can_keep])
  end
end
