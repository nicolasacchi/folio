require "rails_helper"

# Reading states in the device manifest once a state is one reader's:
# `reading_state` and `home.progress_percent`/`last_read_at` describe the
# book's owner on the device, `reading_states` and `home.readers` every
# reader on their own (see Api::V1::ManifestsController).
RSpec.describe "API v1 manifest (reading states per reader)", type: :request do
  let!(:device) { create(:device, name: "kindle-pw12") }
  let!(:other_device) { create(:device, name: "kindle-old") }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:nicola) { create(:user, email_address: "nicola@example.com", name: "Nicola") }
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let!(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }

  before do
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
  end

  def delivered_book(owner: nil, **attributes)
    book = create(:book, **attributes)
    create(:book_file, :on_disk, book: book, format: "azw3")
    create(:delivery, book: book, device: device, owner: owner, delivered_at: 1.day.ago)
    book
  end

  def item_of(book)
    get "/api/v1/manifest", headers: headers
    response.parsed_body["items"].find { |item| item["id"] == book.public_id }
  end

  def state(book, user, at:, percent: nil, on: device)
    create(:reading_state, book: book, device: on, user: user, content_mtime: at, progress_percent: percent)
  end

  def summary_of(row)
    { "mtime" => row.content_mtime.to_i, "sha256" => row.sha256, "size" => row.size, "device_id" => row.device_id }
  end

  describe "reading_state (what a daemon that names no reader applies)" do
    it "is the owner's newest bundle across devices, never another reader's or nobody's newer one" do
      book = delivered_book(owner: nicola)
      state(book, nicola, at: 5.days.ago)
      his = state(book, nicola, at: 3.days.ago, on: other_device)
      state(book, serena, at: 1.hour.ago)
      state(book, nil, at: 1.minute.ago)

      expect(item_of(book)["reading_state"])
        .to eq(summary_of(his).merge("url" => "/api/v1/books/#{book.public_id}/reading_state"))
    end

    it "is nobody's newest for a shared book" do
      book = delivered_book
      nobodys = state(book, nil, at: 3.days.ago)
      state(book, serena, at: 1.hour.ago)

      expect(item_of(book)["reading_state"]).to include(summary_of(nobodys))
    end

    it "is null when only other readers have a bundle" do
      owned = delivered_book(owner: nicola)
      shared = delivered_book
      [ owned, shared ].each { |book| state(book, serena, at: 1.hour.ago) }

      expect(item_of(owned)["reading_state"]).to be_nil
      expect(item_of(shared)["reading_state"]).to be_nil
    end

    it "is the same with the Reader profiles switch off" do
      book = delivered_book(owner: nicola)
      his = state(book, nicola, at: 3.days.ago)
      state(book, serena, at: 1.hour.ago)
      device.update!(reader_profiles: false)

      expect(item_of(book)["reading_state"]).to include(summary_of(his))
    end
  end

  describe "reading_states" do
    it "gives every reader's newest bundle across devices by reader id, with exactly the four members" do
      book = delivered_book(owner: nicola)
      state(book, nicola, at: 5.days.ago)
      his = state(book, nicola, at: 3.days.ago, on: other_device)
      hers = state(book, serena, at: 1.hour.ago)

      expect(item_of(book)["reading_states"]).to eq(nicola.id.to_s => summary_of(his), serena.id.to_s => summary_of(hers))
    end

    it "lists only readers that have a bundle: not nobody's, not a reader with only a web position" do
      book = delivered_book
      state(book, nil, at: 1.hour.ago)
      hers = state(book, serena, at: 2.hours.ago)
      ReaderPosition.create!(book: book, user: elmer, percent: 30.0)

      expect(item_of(book)["reading_states"]).to eq(serena.id.to_s => summary_of(hers))
    end

    it "is an empty object for a book nobody named has opened" do
      book = delivered_book(owner: nicola)
      state(book, nil, at: 1.hour.ago)

      expect(item_of(book)["reading_states"]).to eq({})
    end

    it "is absent while the device's Reader profiles switch is off" do
      book = delivered_book(owner: nicola)
      state(book, nicola, at: 1.hour.ago)
      device.update!(reader_profiles: false)

      expect(item_of(book)).not_to have_key("reading_states")
    end

    it "holds a reader's web write-back only for a device that opted in" do
      book = delivered_book(owner: nicola)
      on_kindle = state(book, serena, at: 2.hours.ago)
      written_back = state(book, serena, at: 1.minute.ago, on: Device.web_reader!)

      expect(item_of(book)["reading_states"]).to eq(serena.id.to_s => summary_of(on_kindle))

      device.update!(reader_writeback: true)
      expect(item_of(book)["reading_states"]).to eq(serena.id.to_s => summary_of(written_back))
    end

    it "matches what the state endpoint serves each reader" do
      book = delivered_book(owner: nicola)
      [ [ nicola, "his" ], [ serena, "hers" ] ].each do |reader, bytes|
        ReadingState.new(book: book, device: device, user: reader).store!(bytes, content_mtime: 1.hour.ago)
      end

      announced = item_of(book)["reading_states"]

      [ [ nicola, "his" ], [ serena, "hers" ] ].each do |reader, bytes|
        get "/api/v1/books/#{book.public_id}/reading_state", headers: headers.merge("X-Reader-Id" => reader.id.to_s)
        expect(response.body).to eq(bytes)
        expect(response.headers["X-Sdr-Sha256"]).to eq(announced[reader.id.to_s]["sha256"])
      end
    end
  end

  describe "home.progress_percent and home.last_read_at (the legacy members)" do
    it "describe the owner only: another reader's newer bookmark does not move them" do
      book = delivered_book(owner: nicola)
      his = state(book, nicola, at: 3.days.ago, percent: 61.26)
      state(book, serena, at: 1.hour.ago, percent: 12)
      state(book, nil, at: 1.minute.ago, percent: 99)
      ReaderPosition.create!(book: book, user: serena, percent: 14.0)

      expect(item_of(book)["home"]).to include("progress_percent" => 61.3, "last_read_at" => his.content_mtime.to_i)
    end

    it "take the newest of the owner's states on any device and the owner's web position" do
      book = delivered_book(owner: nicola)
      state(book, nicola, at: 3.days.ago, percent: 40)
      state(book, nicola, at: 2.days.ago, percent: 50, on: other_device)
      expect(item_of(book)["home"]["progress_percent"]).to eq(50.0)

      on_web = ReaderPosition.create!(book: book, user: nicola, percent: 55.0)
      expect(item_of(book)["home"]).to include("progress_percent" => 55.0, "last_read_at" => on_web.updated_at.to_i)
    end

    it "are nobody's for a shared book, with the web position of the device's main user" do
      book = delivered_book
      nobodys = state(book, nil, at: 3.days.ago, percent: 20)
      state(book, serena, at: 1.hour.ago, percent: 70)
      expect(item_of(book)["home"]).to include("progress_percent" => 20.0, "last_read_at" => nobodys.content_mtime.to_i)

      device.update!(main_user: serena)
      on_web = ReaderPosition.create!(book: book, user: serena, percent: 33.0)
      expect(item_of(book)["home"]).to include("progress_percent" => 33.0, "last_read_at" => on_web.updated_at.to_i)
    end

    it "are null for an owner who has not opened the book, whoever else has" do
      book = delivered_book(owner: nicola)
      state(book, serena, at: 1.hour.ago, percent: 12)

      expect(item_of(book)["home"]).to include("progress_percent" => nil, "last_read_at" => nil)
    end
  end

  describe "home.readers" do
    it "gives each reader their own progress and last read, the owner included" do
      book = delivered_book(owner: nicola)
      his = state(book, nicola, at: 3.days.ago, percent: 61.26)
      hers = state(book, serena, at: 1.hour.ago, percent: 12)

      expect(item_of(book)["home"]["readers"]).to eq(
        nicola.id.to_s => { "progress_percent" => 61.3, "last_read_at" => his.content_mtime.to_i },
        serena.id.to_s => { "progress_percent" => 12.0, "last_read_at" => hers.content_mtime.to_i }
      )
    end

    it "lists a reader who only read the book in the web reader" do
      book = delivered_book(owner: nicola)
      on_web = ReaderPosition.create!(book: book, user: elmer, percent: 30.04)

      expect(item_of(book)["home"]["readers"])
        .to eq(elmer.id.to_s => { "progress_percent" => 30.0, "last_read_at" => on_web.updated_at.to_i })
    end

    it "leaves out a reader with neither, and nobody's bookmark" do
      book = delivered_book
      state(book, nil, at: 1.hour.ago, percent: 40)
      state(book, serena, at: 2.hours.ago, percent: 12)

      expect(item_of(book)["home"]["readers"].keys).to eq([ serena.id.to_s ])
    end

    it "is an empty object for a book no reader has opened" do
      expect(item_of(delivered_book(owner: nicola))["home"]["readers"]).to eq({})
    end

    it "takes the newest of a reader's states on any device and their web position" do
      book = delivered_book(owner: nicola)
      state(book, serena, at: 3.days.ago, percent: 10)
      there = state(book, serena, at: 2.days.ago, percent: 20, on: other_device)
      expect(item_of(book)["home"]["readers"][serena.id.to_s])
        .to eq("progress_percent" => 20.0, "last_read_at" => there.content_mtime.to_i)

      on_web = ReaderPosition.create!(book: book, user: serena, percent: 25.0)
      expect(item_of(book)["home"]["readers"][serena.id.to_s])
        .to eq("progress_percent" => 25.0, "last_read_at" => on_web.updated_at.to_i)
    end

    it "counts a web write-back the device may not download: it is a shown number, not a bundle" do
      book = delivered_book(owner: nicola)
      state(book, serena, at: 1.minute.ago, percent: 77, on: Device.web_reader!)

      item = item_of(book)
      expect(item["reading_states"]).to eq({})
      expect(item["home"]["readers"][serena.id.to_s]["progress_percent"]).to eq(77.0)
    end

    it "gives a null percent with a set time for a bundle that could not be parsed, and clamps the rest" do
      book = delivered_book
      unparsed = state(book, serena, at: 1.hour.ago)
      state(book, elmer, at: 1.hour.ago, percent: 140)

      readers = item_of(book)["home"]["readers"]
      expect(readers[serena.id.to_s]).to eq("progress_percent" => nil, "last_read_at" => unparsed.content_mtime.to_i)
      expect(readers[elmer.id.to_s]["progress_percent"]).to eq(100.0)
    end

    it "is absent while the device's Reader profiles switch is off, and the legacy members stay the owner's" do
      book = delivered_book(owner: nicola)
      state(book, nicola, at: 3.days.ago, percent: 61)
      state(book, serena, at: 1.hour.ago, percent: 12)
      device.update!(reader_profiles: false)

      home = item_of(book)["home"]
      expect(home).not_to have_key("readers")
      expect(home["progress_percent"]).to eq(61.0)
    end
  end

  it "costs the same number of queries whatever the number of items, readers and bookmarks" do
    queries = lambda do
      count = 0
      counter = ->(*, payload) { count += 1 unless payload[:name] == "SCHEMA" || payload[:cached] }
      ActiveSupport::Notifications.subscribed(counter, "sql.active_record") { get "/api/v1/manifest", headers: headers }
      count
    end
    first = delivered_book(owner: nicola)
    state(first, nicola, at: 1.day.ago, percent: 10)

    queries.call # warm up (token lookup caches, schema)
    baseline = queries.call
    4.times do |n|
      book = delivered_book(owner: n.even? ? serena : nil)
      [ nicola, serena, elmer, nil ].each { |reader| state(book, reader, at: (n + 1).hours.ago, percent: 10 + n) }
      [ nicola, serena, elmer ].each { |reader| ReaderPosition.create!(book: book, user: reader, percent: 5.0 + n) }
    end
    queries.call # what a file costs the first time it is listed

    expect(queries.call).to eq(baseline)
  end
end
