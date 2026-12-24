require 'rails_helper'

RSpec.describe "API v1 manifest (Folio Home fields)", type: :request do
  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:book) { create(:book, title: "Ready") }
  let!(:azw3) { create(:book_file, :on_disk, book: book, format: "azw3") }
  let!(:delivery) { create(:delivery, book: book, device: device) }
  let(:cover_dir) { Pathname.new(Dir.mktmpdir("home-covers-spec")) }

  before do
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
    # No libvips needed here: cover generation is the service spec's job.
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
  end

  after { FileUtils.rm_rf(cover_dir) }

  def items
    get "/api/v1/manifest", headers: headers
    response.parsed_body["items"]
  end

  def home_of(item_book = book)
    items.find { |i| i["id"] == item_book.public_id }["home"]
  end

  # A cached cover file for `target`, as the service would have left it.
  def stub_cover(target, bytes: "fake-jpeg-bytes")
    file = cover_dir.join("#{target.public_id}.jpg")
    File.binwrite(file, bytes)
    allow_any_instance_of(Book).to receive(:cover?).and_return(true)
    allow(Library::HomeCovers).to receive(:ensure).and_return(file)
    file
  end

  it "keeps version 4 (an older daemon must not freeze)" do
    get "/api/v1/manifest", headers: headers

    expect(response.parsed_body["version"]).to eq(4)
  end

  it "gives every item a home object with exactly the five members, and readers and children while Reader profiles is on" do
    other = create(:book, title: "Other")
    create(:book_file, :on_disk, book: other, format: "azw3")
    create(:delivery, book: other, device: device)

    list = items
    expect(list.size).to eq(2)
    list.each do |item|
      expect(item["home"]).to be_a(Hash)
      expect(item["home"].keys).to contain_exactly("progress_percent", "last_read_at", "cover", "cover_large", "reader",
                                                   "readers", "children")
    end

    device.update!(reader_profiles: false)
    items.each do |item|
      expect(item["home"].keys).to contain_exactly("progress_percent", "last_read_at", "cover", "cover_large", "reader")
    end
  end

  it "keeps every pre-existing item key with its value" do
    item = items.first

    expect(item.keys).to include("id", "title", "author", "series", "format", "filename", "size",
                                 "sha256", "url", "thumbnail", "reading_state")
    expect(item["id"]).to eq(book.public_id)
    expect(item["title"]).to eq("Ready")
    expect(item["sha256"]).to eq(azw3.sha256)
    expect(item["url"]).to eq("/api/v1/books/#{book.public_id}/file?fmt=azw3")
    expect(item["thumbnail"]).to be_nil
    expect(item["reading_state"]).to be_nil
  end

  describe "progress and last read" do
    it "is null/null without any reading state" do
      expect(home_of).to include("progress_percent" => nil, "last_read_at" => nil)
    end

    it "uses the one reading state: rounded percent and content_mtime" do
      at = Time.utc(2026, 12, 1, 10, 0, 0)
      create(:reading_state, book: book, device: device, content_mtime: at, progress_percent: 42.54)

      expect(home_of).to include("progress_percent" => 42.5, "last_read_at" => at.to_i)
    end

    it "clamps the percent into 0..100" do
      create(:reading_state, book: book, device: device, progress_percent: 140.0)

      expect(home_of["progress_percent"]).to eq(100.0)
    end

    it "takes the newer of two devices" do
      other = create(:device)
      create(:reading_state, book: book, device: device, content_mtime: 3.days.ago, progress_percent: 10)
      newer = create(:reading_state, book: book, device: other, content_mtime: 1.day.ago, progress_percent: 60)

      expect(home_of).to include("progress_percent" => 60.0, "last_read_at" => newer.content_mtime.to_i)
    end

    it "gives a null percent with a set time when the winning state has no percent" do
      state = create(:reading_state, book: book, device: device, progress_percent: nil)

      expect(home_of).to include("progress_percent" => nil, "last_read_at" => state.content_mtime.to_i)
    end

    it "still uses a web-device state without write-back consent, while reading_state stays hidden" do
      web = Device.web_reader!
      create(:reading_state, book: book, device: web, content_mtime: 1.hour.ago, progress_percent: 77)

      item = items.first
      expect(device.reader_writeback?).to be(false)
      expect(item["reading_state"]).to be_nil
      expect(item["home"]["progress_percent"]).to eq(77.0)
    end

    describe "web reader position of the device's main user (a shared book)" do
      let(:owner) { create(:user) }

      it "wins when newer than the sidecar state" do
        device.update!(main_user: owner)
        create(:reading_state, book: book, device: device, content_mtime: 3.days.ago, progress_percent: 10)
        position = ReaderPosition.create!(book: book, user: owner, percent: 55.0)

        expect(home_of).to include("progress_percent" => 55.0, "last_read_at" => position.updated_at.to_i)
      end

      it "loses when older" do
        device.update!(main_user: owner)
        state = create(:reading_state, book: book, device: device, content_mtime: 1.hour.ago, progress_percent: 10)
        ReaderPosition.create!(book: book, user: owner, percent: 55.0, updated_at: 2.days.ago)

        expect(home_of).to include("progress_percent" => 10.0, "last_read_at" => state.content_mtime.to_i)
      end

      it "is ignored when the device has no main user" do
        ReaderPosition.create!(book: book, user: owner, percent: 55.0)

        expect(home_of).to include("progress_percent" => nil, "last_read_at" => nil)
      end

      it "ignores another user's position" do
        device.update!(main_user: owner)
        ReaderPosition.create!(book: book, user: create(:user, email_address: "someone-else@example.com"), percent: 55.0)

        expect(home_of["progress_percent"]).to be_nil
      end
    end
  end

  describe "cover" do
    it "is null without a cover" do
      expect(home_of["cover"]).to be_nil
    end

    it "lists url, sha256 and size of the generated file" do
      file = stub_cover(book)

      expect(home_of["cover"]).to eq(
        "url" => "/api/v1/books/#{book.public_id}/home_cover",
        "sha256" => Digest::SHA256.file(file).hexdigest,
        "size" => File.size(file)
      )
    end

    it "announces the large rendition with its own url, asked for as large" do
      large = cover_dir.join("large.jpg")
      small = stub_cover(book)
      File.binwrite(large, "fake-large-jpeg-bytes")
      allow(Library::HomeCovers).to receive(:ensure) { |_book, large: false| large ? cover_dir.join("large.jpg") : small }

      home = home_of
      expect(home["cover_large"]).to eq(
        "url" => "/api/v1/books/#{book.public_id}/home_cover?size=large",
        "sha256" => Digest::SHA256.file(large).hexdigest,
        "size" => File.size(large)
      )
      expect(home["cover_large"]["sha256"]).not_to eq(home["cover"]["sha256"])
    end

    it "has no large cover without a cover" do
      expect(home_of["cover_large"]).to be_nil
    end

    it "is null, and the item still listed, when generation fails" do
      allow_any_instance_of(Book).to receive(:cover?).and_return(true)
      allow(Library::HomeCovers).to receive(:ensure).and_return(nil)

      list = items
      expect(list.size).to eq(1)
      expect(list.first["home"]["cover"]).to be_nil
    end

    it "generates at most 12 uncached covers per request" do
      books = Array.new(13) do |i|
        create(:book, title: format("Book %02d", i)).tap do |extra|
          create(:book_file, :on_disk, book: extra, format: "azw3")
          create(:delivery, book: extra, device: device)
        end
      end
      allow_any_instance_of(Book).to receive(:cover?).and_return(true)
      allow(Library::HomeCovers).to receive(:ensure) do |target|
        file = cover_dir.join("#{target.public_id}.jpg")
        File.binwrite(file, "jpeg-#{target.id}")
        file
      end

      list = items.select { |i| books.map(&:public_id).include?(i["id"]) }
      expect(list.size).to eq(13)
      expect(list.count { |i| i["home"]["cover"] }).to eq(12)
      expect(list.count { |i| i["home"]["cover"].nil? }).to eq(1)
    end

    it "does not spend the budget on books whose cover is a known failure" do
      allow_any_instance_of(Book).to receive(:cover?).and_return(true)
      failing = Array.new(13) do |i|
        create(:book, title: format("A failing %02d", i)).tap do |extra|
          create(:book_file, :on_disk, book: extra, format: "azw3")
          create(:delivery, book: extra, device: device)
        end
      end
      fresh = Array.new(11) do |i|
        create(:book, title: format("Z fresh %02d", i)).tap do |extra|
          create(:book_file, :on_disk, book: extra, format: "azw3")
          create(:delivery, book: extra, device: device)
        end
      end
      failing_ids = failing.map(&:id)
      allow(Library::HomeCovers).to receive(:known_failure?) { |target| failing_ids.include?(target.id) }
      allow(Library::HomeCovers).to receive(:ensure) do |target|
        raise "a known failure must not be generated again" if failing_ids.include?(target.id)

        file = cover_dir.join("#{target.public_id}.jpg")
        File.binwrite(file, "jpeg-#{target.id}")
        file
      end

      list = items
      by_id = list.index_by { |i| i["id"] }
      expect(failing.map { |b| by_id[b.public_id]["home"]["cover"] }).to all(be_nil)
      # 11 fresh + the default book: all 12 fit the budget.
      expect((fresh + [ book ]).map { |b| by_id[b.public_id]["home"]["cover"] }).to all(be_present)
    end

    it "does not count cached covers against the budget" do
      allow_any_instance_of(Book).to receive(:cover?).and_return(true)
      allow(Library::HomeCovers).to receive(:cached?).and_return(true)
      allow(Library::HomeCovers).to receive(:summary).and_return({ sha256: "a" * 64, size: 10 })
      13.times do
        extra = create(:book)
        create(:book_file, :on_disk, book: extra, format: "azw3")
        create(:delivery, book: extra, device: device)
      end

      expect(items.count { |i| i["home"]["cover"] }).to eq(14)
    end
  end

  it "does not add a query per book" do
    queries = lambda do
      count = 0
      counter = ->(*, payload) { count += 1 unless payload[:name] == "SCHEMA" || payload[:cached] }
      ActiveSupport::Notifications.subscribed(counter, "sql.active_record") do
        get "/api/v1/manifest", headers: headers
      end
      count
    end

    queries.call # warm up (token lookup caches, schema)
    baseline = queries.call
    5.times do
      extra = create(:book)
      create(:book_file, :on_disk, book: extra, format: "azw3")
      create(:delivery, book: extra, device: device)
      create(:reading_state, book: extra, device: device, progress_percent: 5)
    end

    expect(queries.call).to be <= baseline + 6
  end
end
