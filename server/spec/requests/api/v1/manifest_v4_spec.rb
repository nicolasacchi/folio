require 'rails_helper'

RSpec.describe "API v1 manifest (v4 fields)", type: :request do
  include ActiveJob::TestHelper

  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }

  def manifest
    get "/api/v1/manifest", headers: headers
    response.parsed_body
  end

  def stub_preparation_pending(file, pending)
    allow_any_instance_of(BookFile).to receive(:needs_preparation?) { |bf| bf.id == file.id ? pending : false }
  end

  describe "queue version" do
    it "changes when the owner pauses or unpauses, without any other change" do
      get "/api/v1/queue_version", headers: headers
      running = response.parsed_body["version"]

      device.update_column(:paused, true)
      get "/api/v1/queue_version", headers: headers
      expect(response.parsed_body["version"]).not_to eq(running)

      device.update_column(:paused, false)
      get "/api/v1/queue_version", headers: headers
      expect(response.parsed_body["version"]).to eq(running)
    end

    it "is not moved by a web-reader write-back the device did not opt in to" do
      book = create(:book)
      create(:book_file, :on_disk, book: book, format: "azw3")
      create(:delivery, :delivered, book: book, device: device)
      get "/api/v1/queue_version", headers: headers
      before = response.parsed_body["version"]

      create(:reading_state, book: book, device: Device.web_reader!, content_mtime: 1.minute.ago,
                             updated_at: 1.hour.from_now)
      get "/api/v1/queue_version", headers: headers
      expect(response.parsed_body["version"]).to eq(before)

      device.update!(reader_writeback: true)
      get "/api/v1/queue_version", headers: headers
      expect(response.parsed_body["version"]).not_to eq(before)
    end
  end

  describe "paused" do
    it "is false by default" do
      expect(manifest["paused"]).to be(false)
    end

    it "reflects the owner's pause switch" do
      device.update!(paused: true)
      expect(manifest["paused"]).to be(true)
    end
  end

  describe "books whose preparation is pending" do
    let!(:book) { create(:book, title: "Fresh") }
    let!(:azw3) { create(:book_file, :on_disk, book: book, format: "azw3") }

    before { stub_preparation_pending(azw3, true) }

    it "omits a not-yet-delivered book but still enqueues the preparation" do
      delivery = create(:delivery, book: book, device: device)

      expect { expect(manifest["items"]).to be_empty }
        .to have_enqueued_job(PrepareKindleFileJob).with(book.id)
      expect(delivery.reload).not_to be_delivered
    end

    it "keeps listing an already-delivered book" do
      create(:delivery, :delivered, book: book, device: device)

      expect(manifest["items"].map { |i| i["id"] }).to eq([ book.public_id ])
    end

    it "gives up waiting after the grace period and offers the raw file (a failed preparation must not strand it)" do
      delivery = create(:delivery, book: book, device: device)
      aged = (Api::V1::ManifestsController::PREPARATION_GRACE + 1.minute).ago
      delivery.update_column(:updated_at, aged)
      azw3.update_column(:updated_at, aged)

      expect(manifest["items"].map { |i| i["id"] }).to eq([ book.public_id ])
    end

    it "measures the grace from when the Kindle file appeared, not from the click on Send" do
      delivery = create(:delivery, book: book, device: device)
      delivery.update_column(:updated_at, (Api::V1::ManifestsController::PREPARATION_GRACE + 5.minutes).ago)
      azw3.update_column(:updated_at, 1.minute.ago) # the conversion landed just now

      expect(manifest["items"]).to be_empty
    end

    it "lists the book once preparation is done" do
      create(:delivery, book: book, device: device)
      stub_preparation_pending(azw3, false)

      expect(manifest["items"].map { |i| i["id"] }).to eq([ book.public_id ])
    end
  end

  describe "unique filenames per device" do
    let!(:first) { create(:book, title: "Same") }
    let!(:second) { create(:book, title: "Same") }
    let!(:first_file) { create(:book_file, :on_disk, book: first, format: "azw3", path: "a/Same.azw3") }
    let!(:second_file) { create(:book_file, :on_disk, book: second, format: "azw3", path: "b/Same.azw3") }
    let!(:first_delivery) { create(:delivery, book: first, device: device, created_at: 2.days.ago) }
    let!(:second_delivery) { create(:delivery, book: second, device: device, created_at: 1.day.ago) }

    # Pending deliveries are only listed once prepared; names are the subject here.
    before { allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false) }

    def item_names
      manifest["items"].to_h { |i| [ i["id"], i["filename"] ] }
    end

    it "keeps the plain name for the delivery created first and suffixes the other" do
      expect(item_names).to eq(
        first.public_id => "Same.azw3",
        second.public_id => "Same [#{second.public_id.first(6)}].azw3"
      )
    end

    it "treats the same stem with another extension as a collision (shared .sdr)" do
      second_file.update!(format: "mobi", path: "b/Same.mobi")

      names = item_names.values
      expect(names.map { |n| File.basename(n, ".*").downcase }.uniq.size).to eq(2)
    end

    it "is case-insensitive (the Kindle userstore is FAT)" do
      second_file.update!(path: "b/SAME.azw3")

      expect(item_names[second.public_id]).to eq("SAME [#{second.public_id.first(6)}].azw3")
    end

    it "uses the same unique name in removals" do
      second_delivery.update!(delivered_at: Time.current)
      second_delivery.request_eviction!("finished")

      removal = manifest["removals"].sole
      expect(removal["filename"]).to eq("Same [#{second.public_id.first(6)}].azw3")
      expect(manifest["items"].sole["filename"]).to eq("Same.azw3")
    end

    it "keeps a suffixed name when the other delivery is removed (a name on the Kindle never flips)" do
      first_delivery.mark_removed!

      expect(item_names).to eq(second.public_id => "Same [#{second.public_id.first(6)}].azw3")
    end

    it "does not take a plain name a removed delivery used to hold" do
      third = create(:book, title: "Same")
      create(:book_file, :on_disk, book: third, format: "azw3", path: "c/Same.azw3")
      first_delivery.mark_removed!
      second_delivery.mark_removed!
      create(:delivery, book: third, device: device)

      expect(item_names).to eq(third.public_id => "Same.azw3")
    end

    it "re-sending a removed book never steals the plain name another book already uses" do
      first_delivery.mark_removed!
      second_delivery.mark_removed!
      second_delivery.reactivate! # sent again alone: the plain name
      expect(item_names).to eq(second.public_id => "Same.azw3")

      first_delivery.reactivate!

      expect(item_names).to eq(
        second.public_id => "Same.azw3",
        first.public_id => "Same [#{first.public_id.first(6)}].azw3"
      )
      expect(second_delivery.reload).not_to be_disambiguated
    end

    it "offers the disambiguated name as the download filename" do
      get "/api/v1/books/#{second.public_id}/file", headers: headers

      expect(Rack::Utils.unescape(response.headers["Content-Disposition"]))
        .to include("Same [#{second.public_id.first(6)}].azw3")
    end
  end

  describe "web-reader write-back consent per target device" do
    let!(:book) { create(:book) }
    let!(:azw3) { create(:book_file, :on_disk, book: book, format: "azw3") }
    let!(:delivery) { create(:delivery, :delivered, book: book, device: device) }
    let!(:web_state) do
      create(:reading_state, book: book, device: Device.web_reader!, content_mtime: 1.minute.ago)
    end
    let!(:own_state) { create(:reading_state, book: book, device: device, content_mtime: 1.hour.ago) }

    it "does not offer a device the server-rewritten web bundle without consent" do
      summary = manifest["items"].sole["reading_state"]

      expect(summary["sha256"]).to eq(own_state.sha256)
    end

    it "offers no reading state at all when only the web bundle exists" do
      own_state.destroy!

      expect(manifest["items"].sole["reading_state"]).to be_nil
    end

    it "offers the web bundle to a device that opted in" do
      device.update!(reader_writeback: true)

      expect(manifest["items"].sole["reading_state"]["sha256"]).to eq(web_state.sha256)
    end

    it "does not serve the web bundle through the state endpoint without consent" do
      FileUtils.mkdir_p(own_state.absolute_path.dirname)
      File.binwrite(own_state.absolute_path, "own")
      get "/api/v1/books/#{book.public_id}/reading_state", headers: headers

      expect(response.headers["X-Sdr-Sha256"]).to eq(own_state.sha256)
    end

    it "serves the web bundle through the state endpoint after opt-in" do
      device.update!(reader_writeback: true)
      FileUtils.mkdir_p(web_state.absolute_path.dirname)
      File.binwrite(web_state.absolute_path, "web")

      get "/api/v1/books/#{book.public_id}/reading_state", headers: headers

      expect(response.headers["X-Sdr-Sha256"]).to eq(web_state.sha256)
    end
  end
  describe "sticky filenames" do
    let!(:early) { create(:book, title: "Same") }
    let!(:late) { create(:book, title: "Same") }
    let!(:late_file) { create(:book_file, :on_disk, book: late, format: "azw3", path: "l/Same.azw3") }

    before { allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false) }

    def item_names
      manifest["items"].to_h { |i| [ i["id"], i["filename"] ] }
    end

    def suffixed(book) = "Same [#{book.public_id.first(6)}].azw3"

    it "keeps the plain name of a delivered book when an earlier-queued book's file lands later" do
      earlier = create(:delivery, book: early, device: device, created_at: 2.days.ago)
      later = create(:delivery, book: late, device: device, created_at: 1.day.ago)
      expect(item_names).to eq(late.public_id => "Same.azw3")
      expect(earlier.reload.disambiguated).to be_nil
      expect(later.reload.disambiguated).to be(false)

      create(:book_file, :on_disk, book: early, format: "azw3", path: "e/Same.azw3")

      expect(item_names).to eq(late.public_id => "Same.azw3", early.public_id => suffixed(early))
    end

    it "keeps a suffix decided before the other delivery is removed, even when this book had no file at queueing" do
      first = create(:delivery, book: late, device: device, created_at: 2.days.ago)
      create(:book_file, :on_disk, book: early, format: "azw3", path: "e/Same.azw3")
      create(:delivery, book: early, device: device, created_at: 1.day.ago)
      expect(item_names[early.public_id]).to eq(suffixed(early))

      first.mark_removed!

      expect(item_names).to eq(early.public_id => suffixed(early))
    end

    it "freezes the names of deliveries that predate the decision column" do
      create(:book_file, :on_disk, book: early, format: "azw3", path: "e/Same.azw3")
      older = create(:delivery, book: early, device: device, created_at: 2.days.ago)
      newer = create(:delivery, book: late, device: device, created_at: 1.day.ago)
      Delivery.update_all(disambiguated: nil) # the migration leaves legacy rows undecided
      expect(item_names).to eq(early.public_id => "Same.azw3", late.public_id => suffixed(late))

      older.mark_removed!

      expect(item_names).to eq(late.public_id => suffixed(late))
      expect(newer.reload.disambiguated).to be(true)
    end

    it "does not re-decide the name of an evict-requested book that is re-sent" do
      create(:book_file, :on_disk, book: early, format: "azw3", path: "e/Same.azw3")
      holder = create(:delivery, book: early, device: device, created_at: 2.days.ago)
      resent = create(:delivery, :delivered, book: late, device: device, created_at: 1.day.ago)
      expect(item_names[late.public_id]).to eq(suffixed(late))
      holder.mark_removed!
      resent.request_eviction!("finished")

      resent.reactivate!

      expect(resent.reload).not_to be_evict_requested
      expect(item_names).to eq(late.public_id => suffixed(late))
    end
  end
end
