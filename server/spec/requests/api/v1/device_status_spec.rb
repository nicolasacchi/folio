require 'rails_helper'

RSpec.describe "API v1 device status", type: :request do
  let!(:device) { create(:device, low_space_threshold_mb: 500) }
  let(:headers) { { "X-Api-Token" => device.raw_token, "CONTENT_TYPE" => "application/json" } }

  it "rejects requests without a token" do
    post "/api/v1/device/status"
    expect(response).to have_http_status(:unauthorized)
  end

  it "stores telemetry and records a sync" do
    post "/api/v1/device/status", headers: headers, params: {
      free_bytes: 4_000_000_000, total_bytes: 6_000_000_000,
      battery_percent: 73, firmware_version: "5.16.2.1.1",
      serial: "G0910A0B", kindled_version: "0.2.0",
      sync: { downloaded: 2, sdr_pushed: 1, sdr_applied: 0, removed: 0, errors: 0, duration_ms: 3200 }
    }.to_json

    expect(response).to have_http_status(:ok)
    expect(response.parsed_body).to include("ok" => true, "low_space" => false)

    device.reload
    expect(device.free_bytes).to eq(4_000_000_000)
    expect(device.battery_percent).to eq(73)
    expect(device.firmware_version).to eq("5.16.2.1.1")
    expect(device.last_sync_at).to be_present

    sync = device.device_syncs.last
    expect(sync.downloaded_count).to eq(2)
    expect(sync.sdr_pushed_count).to eq(1)
    expect(sync.duration_ms).to eq(3200)
    expect(sync.free_bytes).to eq(4_000_000_000)
  end

  describe "v4 report fields" do
    def post_status(body)
      post "/api/v1/device/status", headers: headers, params: body.to_json
    end

    it "stores error messages and skipped items on the sync, answering ok" do
      post_status(sync: {
        errors: 2, error_messages: [ "disk full", "bad sha" ],
        skipped: [ { id: "abc", reason: "low_space" }, { id: "def", reason: "filename_collision" } ]
      })

      expect(response.parsed_body).to include("ok" => true)
      sync = device.device_syncs.last
      expect(sync.error_count).to eq(2)
      expect(sync.error_messages).to eq([ "disk full", "bad sha" ])
      expect(sync.skipped).to eq([ { "id" => "abc", "reason" => "low_space" },
                                   { "id" => "def", "reason" => "filename_collision" } ])
    end

    it "caps and sanitizes error messages server-side" do
      post_status(sync: {
        errors: 30,
        error_messages: Array.new(25) { |i| "e#{i}\u0000#{'x' * 500}" } + [ { "a" => 1 } ]
      })

      messages = device.device_syncs.last.error_messages
      expect(messages.size).to eq(10)
      expect(messages).to all(satisfy { |m| m.length <= 300 && !m.include?("\u0000") })
    end

    it "caps skipped items and drops unknown reasons or blank ids" do
      skipped = Array.new(80) { |i| { id: "id#{i}", reason: "too_large" } }
      post_status(sync: { skipped: [ { id: "x", reason: "made_up" }, { id: "", reason: "low_space" } ] + skipped })

      stored = device.device_syncs.last.skipped
      expect(stored.size).to eq(50)
      expect(stored.map { |e| e["reason"] }.uniq).to eq([ "too_large" ])
    end

    it "survives malformed shapes without a 500" do
      post_status(sync: { error_messages: "oops", skipped: { id: "a" } },
                  clock_skew_secs: { a: 1 }, features: "yes", orphans: "no")

      expect(response).to have_http_status(:ok)
      sync = device.device_syncs.last
      expect(sync.error_messages).to eq([])
      expect(sync.skipped).to eq([])
      expect(device.reload.clock_skew_secs).to be_nil
    end

    it "stores clock skew, pause state, features and orphans on the device" do
      post_status(
        paused: true, clock_skew_secs: -300,
        features: { sdr_push: true, lipc: false, hardening: "true", bogus: true },
        orphans: [ { id: "o1", filename: "Old Book.azw3" }, { id: "", filename: "x" } ]
      )

      device.reload
      expect(device.daemon_paused).to be(true)
      expect(device.clock_skew_secs).to eq(-300)
      expect(device.clock_skewed?).to be(true)
      expect(device.daemon_features).to eq("sdr_push" => true, "lipc" => false, "hardening" => true)
      expect(device.orphans).to eq([ { "id" => "o1", "filename" => "Old Book.azw3" } ])
    end

    it "stores the Folio Home feature flag and still drops unknown names" do
      post_status(features: { home: true, bogus: true })

      expect(device.reload.daemon_features).to eq("home" => true)
    end

    it "records the catalog feature the daemon reports" do
      post_status(features: { catalog: true, removals: false })

      expect(device.reload.daemon_features).to eq("catalog" => true, "removals" => false)
    end

    it "records whether Folio fills the screen of the Kindle" do
      post_status(features: { fullscreen: true, home: true })
      expect(device.reload.daemon_features).to eq("fullscreen" => true, "home" => true)
    end

    it "records the reader positions feature, on or off" do
      post_status(features: { positions: true, home: true })
      expect(device.reload.daemon_features).to eq("positions" => true, "home" => true)

      post_status(features: { positions: false })
      expect(device.reload.daemon_features).to eq("positions" => false)
    end

    it "records whether the Kindle keeps a child to their own books" do
      post_status(features: { children: true, home: true })

      expect(device.reload.daemon_features).to eq("children" => true, "home" => true)
    end

    it "records whether the Kindle opens a book where its reader left it on the website" do
      post_status(features: { resume: true })
      expect(Device.resuming).to eq([ device ])

      post_status(features: { resume: false })
      expect(Device.resuming).to be_empty
    end

    it "records the places and the vocabulary features" do
      post_status(features: { keep_places: true, vocabulary: false })

      expect(device.reload.daemon_features).to eq("keep_places" => true, "vocabulary" => false)
    end

    it "stores the address the Kindle has at home, and keeps it when a report says nothing of it" do
      post_status(lan_address: "192.168.1.37")
      post_status(free_bytes: 1)

      expect(device.reload.lan_address).to eq("192.168.1.37")
    end

    it "forgets the address when the Kindle has none, or sends something else" do
      [ nil, "", "kindle.example.com", "192.168.1.370", "192.168.1.37\n", "fe80::1", 42, { a: 1 }, [ "192.168.1.37" ] ].each do |other|
        device.update!(lan_address: "192.168.1.37")
        post_status(lan_address: other)

        expect(response).to have_http_status(:ok)
        expect(device.reload.lan_address).to be_nil, other.inspect
      end
    end

    it "leaves no home key when a report does not carry it (older daemon)" do
      post_status(features: { lipc: true })

      expect(device.reload.daemon_features).not_to have_key("home")
    end

    it "caps orphans at 50 and clamps absurd clock skew" do
      post_status(clock_skew_secs: 10**15,
                  orphans: Array.new(70) { |i| { id: "o#{i}", filename: "f#{i}" } })

      device.reload
      expect(device.orphans.size).to eq(50)
      expect(device.clock_skew_secs).to eq(Api::V1::DeviceStatusesController::MAX_CLOCK_SKEW)
    end

    it "leaves earlier daemon-reported fields alone when a later report omits them" do
      post_status(paused: true, clock_skew_secs: 5, features: { lipc: true })
      post_status(free_bytes: 1)

      device.reload
      expect(device.daemon_paused).to be(true)
      expect(device.clock_skew_secs).to eq(5)
      expect(device.daemon_features).to eq("lipc" => true)
    end
  end

  it "records the reader/experiment state the daemon reconciled" do
    device.update!(modern_reader_pinned: true, freeze_experiments: true)

    post "/api/v1/device/status", headers: headers, params: {
      free_bytes: 4_000_000_000, total_bytes: 6_000_000_000,
      reader_mode: "kpp", experiments_frozen: true
    }.to_json

    device.reload
    expect(device.reader_mode).to eq("kpp")
    expect(device.experiments_frozen).to be(true)
    expect(device.reader_settings_applied_at).to be_present
    expect(device.reader_settings_applied?).to be(true)
  end

  it "flags low space" do
    post "/api/v1/device/status", headers: headers, params: {
      free_bytes: 100.megabytes, total_bytes: 6_000_000_000
    }.to_json

    expect(response.parsed_body["low_space"]).to be(true)
  end

  describe "on-device reconciliation" do
    let!(:book_on_device) { create(:book) }
    let!(:book_gone) { create(:book) }
    before do
      [ book_on_device, book_gone ].each { |book| create(:book_file, book: book, format: "azw3") }
    end

    let!(:kept) { create(:delivery, :delivered, book: book_on_device, device: device, delivered_at: 2.days.ago) }
    let!(:vanished) { create(:delivery, :delivered, book: book_gone, device: device, delivered_at: 2.days.ago) }

    it "closes deliveries for books missing on the device and backfills present ones" do
      pending_book = create(:book)
      pending = create(:delivery, book: pending_book, device: device)

      post "/api/v1/device/status", headers: headers, params: {
        books: [ { id: book_on_device.public_id }, { id: pending_book.public_id } ]
      }.to_json

      expect(kept.reload.removed_at).to be_nil
      expect(vanished.reload.removed_at).to be_present
      expect(vanished.evict_reason).to eq("missing on device")
      expect(pending.reload).to be_delivered
    end

    it "queues a delivery again, instead of closing it, when the daemon reports it skipped" do
      post "/api/v1/device/status", headers: headers, params: {
        books: [ { id: book_on_device.public_id } ],
        sync: { skipped: [ { id: book_gone.public_id, reason: "auto_download_off" } ] }
      }.to_json

      expect(vanished.reload.removed_at).to be_nil
      expect(vanished).not_to be_delivered
    end

    it "never closes a delivery whose book the daemon reports as an orphan (omitted from the manifest once)" do
      post "/api/v1/device/status", headers: headers, params: {
        books: [ { id: book_on_device.public_id } ],
        orphans: [ { id: book_gone.public_id, filename: "Gone.azw3" } ]
      }.to_json

      expect(vanished.reload.removed_at).to be_nil
    end

    it "never closes a delivery whose book has no Kindle file (the server could not list it)" do
      book_gone.book_files.destroy_all

      post "/api/v1/device/status", headers: headers, params: { books: [] }.to_json

      expect(vanished.reload.removed_at).to be_nil
    end

    it "concludes nothing when the report carries no books list (paused, frozen or first pass)" do
      post "/api/v1/device/status", headers: headers, params: { paused: true }.to_json
      post "/api/v1/device/status", headers: headers, params: { free_bytes: 1 }.to_json

      expect(vanished.reload.removed_at).to be_nil
    end

    it "concludes nothing from a paused report even if it carries a list" do
      post "/api/v1/device/status", headers: headers, params: { paused: true, books: [] }.to_json

      expect(vanished.reload.removed_at).to be_nil
      expect(device.reload.last_sync_at).to be_nil
      expect(device.device_syncs).to be_empty
      expect(device.daemon_paused).to be(true)
    end

    it "does not close very recent deliveries (in-flight sync)" do
      vanished.update!(delivered_at: 5.minutes.ago)

      post "/api/v1/device/status", headers: headers, params: {
        books: [ { id: book_on_device.public_id } ]
      }.to_json

      expect(vanished.reload.removed_at).to be_nil
    end
  end

  describe "hostile or malformed fields" do
    it "answers 200 and keeps going for odd types instead of raising" do
      post "/api/v1/device/status", headers: headers, params: {
        free_bytes: [ 1 ], total_bytes: { a: 1 }, battery_percent: 10**30,
        books: [ "x", 5, nil, { id: [ 1 ] }, { id: "ok" } ],
        sync: { downloaded: 10**30, errors: [ 1 ], duration_ms: "abc" }
      }.to_json

      expect(response).to have_http_status(:ok)
      sync = device.reload.device_syncs.last
      expect(sync.downloaded_count).to eq(Api::V1::DeviceStatusesController::MAX_COUNT)
      expect(sync.error_count).to eq(0)
      expect(device.battery_percent).to eq(100)
    end
  end

  describe "a book sent for some days only" do
    let(:book) { create(:book, title: "What is new") }
    let!(:delivery) { create(:delivery, book: book, device: device, delivered_at: 15.days.ago, keep_days: 14) }

    before { create(:book_file, book: book, format: "azw3") }

    def report(**body)
      whole_pass = { books: [ { id: book.public_id } ], sync: { errors: 0 } }
      post "/api/v1/device/status", headers: headers, params: whole_pass.merge(body).to_json
    end

    it "is asked of the Kindle once its days are over, and stays in the library" do
      report
      expect(response.parsed_body["evictions_pending"]).to eq(1)

      get "/api/v1/manifest", headers: headers
      removal = response.parsed_body["removals"].sole
      expect(removal).to include("id" => book.public_id, "reason" => "expired")

      post removal["ack_url"], headers: headers
      expect(delivery.reload).to be_removed
      expect(Book.find(book.id).kindle_file).to be_present
    end

    it "waits for a pass that ran to its end without an error: only then is everything noted on the Kindle in Folio" do
      report(books: nil)
      expect(delivery.reload).not_to be_evict_requested

      report(paused: true)
      expect(delivery.reload).not_to be_evict_requested

      report(sync: { errors: 1, error_messages: [ "What is new: server returned 503" ] })
      expect(delivery.reload).not_to be_evict_requested

      report
      expect(delivery.reload).to be_evict_requested
    end

    it "goes on counting while the Kindle deletes no book, a removal taken back included" do
      report
      report(features: { removals: false })
      expect(delivery.reload).to have_attributes(evict_requested_at: nil, keep_days: 14)

      report(features: { removals: true })
      expect(delivery.reload).to be_evict_requested
    end
  end

  describe "auto-eviction" do
    it "does not pile up more requests while earlier ones are still pending" do
      device.update!(auto_evict: true)
      3.times do |n|
        book = create(:book)
        create(:book_file, book: book, format: "azw3", size: 300.megabytes)
        create(:reading_state, book: book, device: device, progress_percent: 100, content_mtime: (3 + n).days.ago)
        create(:delivery, :delivered, book: book, device: device, delivered_at: 2.weeks.ago)
      end
      # 400 MB must be freed in total: one 300 MB book is not enough, two are
      # (a third would be the pile-up).
      body = { free_bytes: 100.megabytes, total_bytes: 6_000_000_000 }

      post "/api/v1/device/status", headers: headers, params: body.to_json
      expect(device.deliveries.evict_requested.count).to eq(2)

      # Same report again: what is already requested is counted as freed.
      post "/api/v1/device/status", headers: headers, params: body.to_json
      expect(device.deliveries.evict_requested.count).to eq(2)
    end

    it "asks for nothing while the daemon reports its removals switch off" do
      device.update!(auto_evict: true)
      finished = create(:book)
      create(:book_file, book: finished, format: "azw3", size: 300.megabytes)
      create(:reading_state, book: finished, device: device, progress_percent: 100, content_mtime: 3.days.ago)
      create(:delivery, :delivered, book: finished, device: device, delivered_at: 2.weeks.ago)

      post "/api/v1/device/status", headers: headers, params: {
        free_bytes: 100.megabytes, total_bytes: 6_000_000_000, features: { removals: false }
      }.to_json

      expect(device.deliveries.evict_requested).to be_empty
    end

    it "takes back the removals asked for before the daemon said it deletes nothing" do
      book = create(:book)
      create(:book_file, book: book, format: "azw3")
      delivery = create(:delivery, :delivered, book: book, device: device, delivered_at: 2.weeks.ago)
      delivery.request_eviction!("requested from web")

      # A paused Kindle has looked at nothing: nothing is concluded.
      post "/api/v1/device/status", headers: headers, params: { paused: true, features: { removals: false } }.to_json
      expect(delivery.reload).to be_evict_requested

      post "/api/v1/device/status", headers: headers, params: { paused: false, features: { removals: false } }.to_json
      expect(delivery.reload).not_to be_evict_requested

      get "/api/v1/manifest", headers: headers
      expect(response.parsed_body["items"].map { |item| item["id"] }).to eq([ book.public_id ])
      expect(response.parsed_body["removals"]).to be_empty
    end

    it "queues plan suggestions when enabled and space is low" do
      device.update!(auto_evict: true)
      finished = create(:book)
      create(:book_file, book: finished, format: "azw3", size: 300.megabytes)
      create(:reading_state, book: finished, device: device, progress_percent: 100, content_mtime: 3.days.ago)
      delivery = create(:delivery, :delivered, book: finished, device: device, delivered_at: 2.weeks.ago)

      post "/api/v1/device/status", headers: headers, params: {
        free_bytes: 100.megabytes, total_bytes: 6_000_000_000,
        books: [ { id: finished.public_id } ]
      }.to_json

      expect(response.parsed_body["evictions_pending"]).to eq(1)
      expect(delivery.reload).to be_evict_requested
      expect(delivery.evict_reason).to eq("auto: finished")
    end

    it "does nothing when auto-evict is off" do
      finished = create(:book)
      create(:book_file, book: finished, format: "azw3", size: 300.megabytes)
      create(:reading_state, book: finished, device: device, progress_percent: 100, content_mtime: 3.days.ago)
      delivery = create(:delivery, :delivered, book: finished, device: device, delivered_at: 2.weeks.ago)

      post "/api/v1/device/status", headers: headers, params: {
        free_bytes: 100.megabytes, total_bytes: 6_000_000_000
      }.to_json

      expect(delivery.reload).not_to be_evict_requested
    end
  end
end
