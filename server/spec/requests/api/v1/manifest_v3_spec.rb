require 'rails_helper'

RSpec.describe "API v1 manifest (v3 fields)", type: :request do
  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:book) { create(:book, title: "Ready") }
  let!(:azw3) { create(:book_file, :on_disk, book: book, format: "azw3") }
  let!(:delivery) { create(:delivery, book: book, device: device) }

  # Pending books are only listed once prepared (see manifest_v4_spec); these
  # examples are about other fields.
  before { allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false) }

  def manifest
    get "/api/v1/manifest", headers: headers
    response.parsed_body
  end

  it "announces version 4 with status and clippings urls" do
    body = manifest
    expect(body["version"]).to eq(4)
    expect(body["status_url"]).to eq("/api/v1/device/status")
    expect(body["clippings_url"]).to eq("/api/v1/clippings")
    expect(body["removals"]).to eq([])
  end

  describe "device_settings" do
    it "carries the reader/experiment policy (defaults off)" do
      expect(manifest["device_settings"]).to eq(
        "modern_reader" => false, "freeze_experiments" => false
      )
    end

    it "reflects a policy the admin turned on" do
      device.update!(modern_reader_pinned: true, freeze_experiments: true)
      expect(manifest["device_settings"]).to eq(
        "modern_reader" => true, "freeze_experiments" => true
      )
    end
  end

  describe "thumbnails" do
    before do
      FileUtils.mkdir_p(Library.covers_root)
      File.binwrite(Library.cover_path(book), "\xFF\xD8fakejpeg")
    end

    it "includes the EXTH-derived thumbnail for EBOK files with a cover" do
      MobiFixture.write(azw3.absolute_path, exth: { 113 => "0a37-uuid", 501 => "EBOK" })

      item = manifest["items"].first
      expect(item["thumbnail"]).to eq(
        "url" => "/api/v1/books/#{book.public_id}/thumbnail",
        "filename" => "thumbnail_0a37-uuid_EBOK_portrait.jpg"
      )
    end

    it "omits the thumbnail for PDOC files (firmware generates those)" do
      MobiFixture.write(azw3.absolute_path, exth: { 113 => "0a37-uuid", 501 => "PDOC" })

      expect(manifest["items"].first["thumbnail"]).to be_nil
    end

    it "omits the thumbnail without a cover" do
      FileUtils.rm_f(Library.cover_path(book))
      MobiFixture.write(azw3.absolute_path, exth: { 113 => "0a37-uuid", 501 => "EBOK" })

      expect(manifest["items"].first["thumbnail"]).to be_nil
    end

    it "omits the thumbnail when the file has no ASIN" do
      MobiFixture.write(azw3.absolute_path, exth: { 501 => "EBOK" })

      expect(manifest["items"].first["thumbnail"]).to be_nil
    end
  end

  # kindled parses the manifest atomically, so a null required field on one
  # item would block every book and removal (see ManifestsController#show).
  describe "items with a missing required field" do
    let!(:other_book) { create(:book, title: "Also ready") }
    let!(:other_file) { create(:book_file, :on_disk, book: other_book, format: "azw3") }
    let!(:other_delivery) { create(:delivery, book: other_book, device: device) }

    # A prepared copy recorded without its size/sha: prepared_fresh? is
    # true, so delivery_size/delivery_sha256 return the nil columns.
    def half_record_prepared_copy(file, **columns)
      relative = "prepared/#{SecureRandom.hex(4)}.azw3"
      FileUtils.mkdir_p(Library.base_root.join(relative).dirname)
      File.write(Library.base_root.join(relative), "prepared")
      file.update_columns({ prepared_path: relative, prepared_source_sha256: file.sha256 }.merge(columns))
    end

    before do
      allow(PrepareKindleFileJob).to receive(:perform_later)
      allow(Rails.logger).to receive(:warn)
    end

    it "skips an item with a nil size and logs it, keeping the rest" do
      half_record_prepared_copy(azw3, prepared_sha256: "a" * 64, prepared_size: nil)

      body = manifest
      expect(response).to have_http_status(:ok)
      expect(body["items"].map { |item| item["id"] }).to eq([ other_book.public_id ])
      expect(Rails.logger).to have_received(:warn).with(/skipping item for book #{book.public_id}.*size/)
    end

    it "skips an item with a nil sha256" do
      half_record_prepared_copy(azw3, prepared_sha256: nil, prepared_size: 8)

      expect(manifest["items"].map { |item| item["id"] }).to eq([ other_book.public_id ])
    end

    it "never emits a null size, sha256 or filename" do
      half_record_prepared_copy(azw3, prepared_sha256: nil, prepared_size: nil)

      manifest["items"].each do |item|
        expect(item.values_at("size", "sha256", "filename")).to all(be_present)
      end
    end
  end

  describe "removals" do
    before { delivery.update!(delivered_at: 1.day.ago) }

    it "lists evict-requested deliveries and drops them from items" do
      delivery.request_eviction!("finished")

      body = manifest
      expect(body["items"]).to eq([])
      removal = body["removals"].sole
      expect(removal).to include(
        "id" => book.public_id,
        "delivery_id" => delivery.id,
        "filename" => azw3.delivery_filename,
        "reason" => "finished",
        "ack_url" => "/api/v1/removals/#{delivery.id}/ack"
      )
    end

    it "skips a removal whose filename cannot be resolved" do
      delivery.request_eviction!("finished")
      allow_any_instance_of(BookFile).to receive(:delivery_filename).and_return(nil)
      allow(Rails.logger).to receive(:warn)

      body = manifest
      expect(response).to have_http_status(:ok)
      expect(body["removals"]).to eq([])
      expect(Rails.logger).to have_received(:warn).with(/skipping removal for book #{book.public_id}.*filename/)
    end

    it "omits already-removed deliveries entirely" do
      delivery.request_eviction!("finished")
      delivery.mark_removed!

      body = manifest
      expect(body["items"]).to eq([])
      expect(body["removals"]).to eq([])
    end
  end
end
