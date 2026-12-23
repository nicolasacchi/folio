require "rails_helper"

# Whose sidecar a reading-state call is about: the header X-Reader-Id, or
# without it the book's owner on the calling device. One row and one bundle
# file per book, device and reader (see Api::V1::ReadingStatesController).
RSpec.describe "API v1 reading states (one per reader)", type: :request do
  let!(:device) { create(:device, name: "kindle-pw12") }
  let!(:other_device) { create(:device, name: "kindle-old") }
  let!(:book) { create(:book) }
  let!(:nicola) { create(:user, email_address: "nicola@example.com", name: "Nicola") }
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let!(:delivery) { create(:delivery, book: book, device: device) }

  def api_headers(on, reader)
    headers = { "X-Api-Token" => on.raw_token, "CONTENT_TYPE" => "application/gzip" }
    headers["X-Reader-Id"] = reader.is_a?(User) ? reader.id.to_s : reader unless reader.nil?
    headers
  end

  # reader: a User, a raw header value, or nil for no header at all.
  def push(bytes, reader: nil, mtime: 1_752_150_000, on: device)
    put "/api/v1/books/#{book.public_id}/reading_state",
      params: bytes, headers: api_headers(on, reader).merge("X-Sdr-Mtime" => mtime.to_s)
  end

  def pull(reader: nil, on: device)
    get "/api/v1/books/#{book.public_id}/reading_state", headers: api_headers(on, reader)
  end

  def states = book.reading_states.order(:id)

  def bundles
    states.to_h { |state| [ state.user, File.binread(state.absolute_path) ] }
  end

  def files = Dir.glob(Library.reading_states_root.join(book.public_id, "*").to_s).map { |path| File.basename(path) }

  describe "PUT without X-Reader-Id" do
    it "stores the bundle as the owner's when the book has one on this device" do
      delivery.update!(owner: nicola)

      push("his-bundle")

      expect(response).to have_http_status(:ok)
      expect(states.sole.user).to eq(nicola)
      expect(bundles).to eq(nicola => "his-bundle")
    end

    it "stores it as nobody's for a shared book, under the file name every bundle had before" do
      push("shared-bundle")

      expect(response).to have_http_status(:ok)
      expect(states.sole.user).to be_nil
      expect(files).to eq([ "device-#{device.id}.tar.gz" ])
      expect(bundles).to eq(nil => "shared-bundle")
    end

    it "keeps writing to the same row, whoever else has a bookmark in the book" do
      delivery.update!(owner: nicola)
      push("his-first", mtime: 1000)
      push("hers", reader: serena, mtime: 2000)

      push("his-second", mtime: 3000)

      expect(states.count).to eq(2)
      expect(bundles).to eq(nicola => "his-second", serena => "hers")
    end
  end

  describe "PUT with X-Reader-Id" do
    it "stores the bundle as that reader's, in a row and a file of their own" do
      push("hers", reader: serena)

      expect(response).to have_http_status(:ok)
      expect(response.parsed_body).to eq("ok" => true, "mtime" => 1_752_150_000, "sha256" => Digest::SHA256.hexdigest("hers"))
      expect(states.sole).to have_attributes(user: serena, device: device)
      expect(files).to eq([ "device-#{device.id}-user-#{serena.id}.tar.gz" ])
    end

    it "replaces that reader's bundle when the same reader uploads again" do
      push("hers-first", reader: serena, mtime: 1000)
      push("hers-second", reader: serena, mtime: 2000)

      expect(states.sole.content_mtime.to_i).to eq(2000)
      expect(bundles).to eq(serena => "hers-second")
      expect(files.size).to eq(1)
    end

    it "keeps a second reader's bundle beside the first: two rows, two files, neither overwritten" do
      delivery.update!(owner: nicola)
      push("his", reader: nicola, mtime: 1000)
      push("hers", reader: serena, mtime: 2000)

      expect(states.map(&:user)).to eq([ nicola, serena ])
      expect(bundles).to eq(nicola => "his", serena => "hers")
      expect(files).to contain_exactly("device-#{device.id}-user-#{nicola.id}.tar.gz",
                                       "device-#{device.id}-user-#{serena.id}.tar.gz")
      expect(states.map { |state| state.content_mtime.to_i }).to eq([ 1000, 2000 ])
    end

    it "names the same row as no header does when the reader is the owner" do
      delivery.update!(owner: nicola)
      push("without", mtime: 1000)

      push("with", reader: nicola, mtime: 2000)

      expect(bundles).to eq(nicola => "with")
    end

    it "is taken at its word while the device's Reader profiles switch is off" do
      device.update!(reader_profiles: false)

      push("hers", reader: serena)

      expect(states.sole.user).to eq(serena)
    end

    it "is accepted for a book the device is about to remove" do
      delivery.update!(delivered_at: 1.day.ago)
      delivery.request_eviction!("finished")

      push("her-last", reader: serena)

      expect(response).to have_http_status(:ok)
      expect(bundles).to eq(serena => "her-last")
    end

    it "queues the parse of that reader's row" do
      expect { push("hers", reader: serena) }
        .to have_enqueued_job(ParseSidecarJob).with { |id| expect(ReadingState.find(id).user).to eq(serena) }
    end
  end

  describe "the reading an upload records" do
    # A bundle whose bytes are its position, so the parse needs no real KRDS.
    before do
      allow(Library::SidecarProgress).to receive(:parse) do |path|
        Library::SidecarProgress::Result.new(files: [], last_position: File.binread(path).to_i, annotation_count: 0,
                                             source: "krds")
      end
      allow(Library::SidecarAnnotations).to receive(:import_bundle)
    end

    it "counts for the reader the header names, and is nothing new when the Kindle only changes hands" do
      delivery.update!(owner: nicola)
      start = 1.hour.ago.to_i

      perform_enqueued_jobs do
        push("6000", reader: nicola, mtime: start)
        push("1000", reader: serena, mtime: start + 60)
        push("6000", reader: nicola, mtime: start + 120)
        push("1000", reader: serena, mtime: start + 180)
        push("1200", reader: serena, mtime: start + 240)
      end

      expect(ReadingSample.order(:id).pluck(:user_id, :last_position))
        .to eq([ [ nicola.id, 6000 ], [ serena.id, 1000 ], [ serena.id, 1200 ] ])
    end

    it "follows the book without a header: a shared book's reading and bookmark become the reader's it is given to" do
      perform_enqueued_jobs { push("500", mtime: 2.hours.ago.to_i) }
      delivery.give_to!(nicola)
      perform_enqueued_jobs { push("700", mtime: 1.hour.ago.to_i) }

      expect(ReadingSample.order(:id).pluck(:user_id, :last_position)).to eq([ [ nicola.id, 500 ], [ nicola.id, 700 ] ])
      expect(states.sole.user).to eq(nicola)
    end
  end

  describe "nobody's row of a shared book (what was on the Kindle before a reader was named)" do
    before { push("what was there", mtime: 1000) }

    it "is taken over by the first named reader: same row, the file moved to their name" do
      row = states.sole

      push("hers now", reader: serena, mtime: 2000)

      expect(states.sole).to have_attributes(id: row.id, user: serena)
      expect(files).to eq([ "device-#{device.id}-user-#{serena.id}.tar.gz" ])
      expect(bundles).to eq(serena => "hers now")
    end

    it "is not taken twice: the second named reader starts a row of their own" do
      push("hers", reader: serena, mtime: 2000)
      push("his", reader: nicola, mtime: 3000)

      expect(bundles).to eq(serena => "hers", nicola => "his")
    end

    it "is left alone once a reader has a row of their own there, and by an upload without a reader" do
      push("hers", reader: serena, mtime: 2000)
      push("shared again", mtime: 3000)
      push("his", reader: nicola, mtime: 4000)

      expect(bundles).to eq(serena => "hers", nil => "shared again", nicola => "his")
    end

    it "is not taken over in a book that has an owner" do
      delivery.update!(owner: nicola)

      push("hers", reader: serena, mtime: 2000)

      expect(bundles).to eq(nil => "what was there", serena => "hers")
      expect(files).to contain_exactly("device-#{device.id}.tar.gz", "device-#{device.id}-user-#{serena.id}.tar.gz")
    end

    it "is not taken over from another Kindle's" do
      create(:delivery, book: book, device: other_device)

      push("hers elsewhere", reader: serena, mtime: 2000, on: other_device)

      expect(states.map { |state| [ state.device, state.user ] }).to eq([ [ device, nil ], [ other_device, serena ] ])
      expect(File.binread(states.first.absolute_path)).to eq("what was there")
    end
  end

  describe "a shared book that was removed from the Kindle and is sent again from the web by a reader" do
    before do
      create(:book_file, :on_disk, book: book, format: "azw3")
      allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
      allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
      push("where it was left", mtime: 1000)
      delivery.update!(delivered_at: 2.days.ago)
      delivery.request_eviction!("finished")
      delivery.mark_removed!

      post session_path, params: { email_address: serena.email_address, password: "password" }
      post deliveries_path, params: { book_id: book.id, device_id: device.id }
    end

    def announced
      get "/api/v1/manifest", headers: api_headers(device, nil)
      response.parsed_body["items"].sole["reading_state"]
    end

    it "is hers, and comes back with its bookmark: the manifest announces that bundle and GET serves it" do
      expect(delivery.reload).to have_attributes(owner: serena, removed_at: nil)

      expect(announced).to include("mtime" => 1000, "sha256" => Digest::SHA256.hexdigest("where it was left"),
                                   "device_id" => device.id)
      pull
      expect(response).to have_http_status(:ok)
      expect(response.body).to eq("where it was left")
    end

    it "keeps that one row at the next upload" do
      push("read on", mtime: 2000)

      expect(bundles).to eq(serena => "read on")
      expect(announced).to include("mtime" => 2000)
    end
  end

  describe "a header that names no reader" do
    let(:nobody_id) { (User.maximum(:id) + 1000).to_s }

    it "is refused with 422 and nothing is stored, on upload" do
      [ "abc", "12345678901", "-1", "1 ", "", nobody_id ].each do |id|
        push("bundle", reader: id)

        expect(response).to have_http_status(:unprocessable_content), "accepted #{id.inspect}"
        expect(response.parsed_body).to eq("error" => "unknown reader")
      end
      expect(states).to be_empty
      expect(files).to be_empty
    end

    it "never falls back to the owner's row" do
      delivery.update!(owner: nicola)
      push("his", mtime: 1000)

      push("stray", reader: nobody_id, mtime: 2000)

      expect(response).to have_http_status(:unprocessable_content)
      expect(bundles).to eq(nicola => "his")
    end

    it "is refused with 422 on download too" do
      push("shared", mtime: 1000)

      [ "abc", "12345678901", nobody_id ].each do |id|
        pull(reader: id)

        expect(response).to have_http_status(:unprocessable_content), "accepted #{id.inspect}"
        expect(response.parsed_body).to eq("error" => "unknown reader")
      end
    end

    it "still 404s first for a book that is not on the device" do
      put "/api/v1/books/#{create(:book).public_id}/reading_state",
        params: "x", headers: api_headers(device, "abc").merge("X-Sdr-Mtime" => "1")

      expect(response).to have_http_status(:not_found)
    end
  end

  describe "GET" do
    before { create(:delivery, book: book, device: other_device, owner: serena) }

    it "serves the owner's newest bundle without a header, never another reader's newer one" do
      delivery.update!(owner: nicola)
      push("his", mtime: 1000)
      push("hers", reader: serena, mtime: 9000)
      push("nobody's", reader: nil, mtime: 9500, on: create(:device).tap { |d| create(:delivery, book: book, device: d) })

      pull

      expect(response).to have_http_status(:ok)
      expect(response.body).to eq("his")
      expect(response.headers["X-Sdr-Mtime"]).to eq("1000")
    end

    it "serves the owner's newest across devices" do
      delivery.update!(owner: serena)
      push("hers here", mtime: 1000)
      push("hers there", mtime: 2000, on: other_device)

      pull

      expect(response.body).to eq("hers there")
      expect(response.headers["X-Sdr-Device-Id"]).to eq(other_device.id.to_s)
      expect(response.headers["X-Sdr-Sha256"]).to eq(Digest::SHA256.hexdigest("hers there"))
    end

    it "serves a shared book only nobody's bundle without a header" do
      push("hers", reader: serena, mtime: 9000)
      pull
      expect(response).to have_http_status(:not_found)
      expect(response.parsed_body).to eq("error" => "no reading state")

      push("shared", mtime: 1000)
      pull
      expect(response.body).to eq("shared")
    end

    it "serves the named reader's newest bundle across devices, not the owner's" do
      delivery.update!(owner: nicola)
      push("his", mtime: 9000)
      push("hers here", reader: serena, mtime: 1000)
      push("hers there", mtime: 2000, on: other_device)

      pull(reader: serena)

      expect(response).to have_http_status(:ok)
      expect(response.body).to eq("hers there")
      expect(response.headers["X-Sdr-Mtime"]).to eq("2000")
    end

    it "404s for a named reader with no bundle, whatever the others have" do
      delivery.update!(owner: nicola)
      push("his", mtime: 1000)
      push("shared", mtime: 2000, on: create(:device).tap { |d| create(:delivery, book: book, device: d) })

      pull(reader: serena)

      expect(response).to have_http_status(:not_found)
      expect(response.parsed_body).to eq("error" => "no reading state")
    end

    it "offers a reader's web write-back only to a device that opted in, with or without the header" do
      delivery.update!(owner: serena)
      push("hers on the Kindle", mtime: 1000)
      ReadingState.new(book: book, device: Device.web_reader!, user: serena)
        .store!("hers from the web", content_mtime: Time.zone.at(5000))

      [ nil, serena ].each do |reader|
        pull(reader: reader)
        expect(response.body).to eq("hers on the Kindle")
      end

      device.update!(reader_writeback: true)
      [ nil, serena ].each do |reader|
        pull(reader: reader)
        expect(response.body).to eq("hers from the web")
      end
      pull(reader: nicola)
      expect(response).to have_http_status(:not_found)
    end
  end
end
