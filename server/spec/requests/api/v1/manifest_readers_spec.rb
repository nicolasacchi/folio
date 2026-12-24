require "rails_helper"

# Reader profiles in the device manifest: `readers`, `default_reader` and
# `items[].home.reader` (see ReaderProfiles and the people contract).
RSpec.describe "API v1 manifest (reader profiles)", type: :request do
  include ActiveSupport::Testing::TimeHelpers

  let!(:device) { create(:device, catalog_enabled: true, catalog_notes: true) }
  let(:headers) { { "X-Api-Token" => device.raw_token } }
  let!(:nicola) { create(:user, email_address: "nik@example.com", name: "Nicola") }
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }

  before do
    allow_any_instance_of(BookFile).to receive(:needs_preparation?).and_return(false)
    allow(Library::HomeCovers).to receive(:ensure).and_return(nil)
  end

  def manifest
    get "/api/v1/manifest", headers: headers
    response.parsed_body
  end

  def readers = manifest["readers"]

  def reader(user) = readers.find { |entry| entry["id"] == user.id.to_s }

  def delivered_book(owner: nil, **attributes)
    book = create(:book, **attributes)
    create(:book_file, :on_disk, book: book, format: "azw3")
    create(:delivery, book: book, device: device, owner: owner, delivered_at: 1.day.ago)
    book
  end

  def home_of(book)
    manifest["items"].find { |item| item["id"] == book.public_id }["home"]
  end

  describe "readers" do
    it "lists every user by id, with the id as a decimal string and the name" do
      expect(readers.map { |entry| entry.slice("id", "name") }).to eq([
        { "id" => nicola.id.to_s, "name" => "Nicola" },
        { "id" => serena.id.to_s, "name" => "Serena" }
      ])
      expect(readers.map { |entry| entry["id"] }).to all(match(/\A[0-9]{1,9}\z/))
    end

    it "gives every reader exactly the five members" do
      expect(readers.map(&:keys)).to all(contain_exactly("id", "name", "stats", "quote", "child"))
    end

    it "puts the device's main user first, then by id" do
      later = create(:user, email_address: "zoe@example.com", name: "Zoe")
      device.update!(main_user: serena)

      expect(readers.map { |entry| entry["name"] }).to eq(%w[Serena Nicola Zoe])
      expect(later.id).to be > nicola.id
    end

    it "keeps version 4 and every member the manifest already had" do
      body = manifest

      expect(body["version"]).to eq(4)
      expect(body.keys).to include("paused", "generated_at", "items", "removals", "status_url", "clippings_url",
                                   "device_settings", "readers", "default_reader", "leave_code")
    end

    it "is empty, with no default, while the device's Reader profiles switch is off" do
      device.update!(reader_profiles: false, main_user: nicola)
      book = delivered_book(owner: serena)

      body = manifest

      expect(body["readers"]).to eq([])
      expect(body["default_reader"]).to be_nil
      expect(body["items"].first["id"]).to eq(book.public_id)
      expect(body["items"].first["home"]["reader"]).to be_nil
    end

    it "lists a single user too (kindled shows people from two on)" do
      serena.destroy!

      expect(readers.map { |entry| entry["name"] }).to eq(%w[Nicola])
      expect(manifest["default_reader"]).to eq(nicola.id.to_s)
    end
  end

  describe "default_reader" do
    it "is the device's main user when there is one" do
      device.update!(main_user: serena)

      expect(manifest["default_reader"]).to eq(serena.id.to_s)
    end

    it "is the first reader otherwise" do
      expect(manifest["default_reader"]).to eq(nicola.id.to_s)
    end
  end

  describe "items[].home.reader" do
    it "is the owner's id as a string, and null for a shared book" do
      hers = delivered_book(owner: serena)
      shared = delivered_book

      expect(home_of(hers)["reader"]).to eq(serena.id.to_s)
      expect(home_of(shared)["reader"]).to be_nil
    end
  end

  describe "an item's progress" do
    it "uses the web-reader position of the book's owner, not the main user's" do
      device.update!(main_user: nicola)
      book = delivered_book(owner: serena)
      ReaderPosition.create!(book: book, user: nicola, percent: 12.0)
      hers = ReaderPosition.create!(book: book, user: serena, percent: 64.0, updated_at: 1.hour.ago)

      expect(home_of(book)).to include("progress_percent" => 64.0, "last_read_at" => hers.updated_at.to_i)
    end

    it "uses the main user's for a shared book, and nobody's without a main user" do
      book = delivered_book
      ReaderPosition.create!(book: book, user: serena, percent: 64.0)

      expect(home_of(book)["progress_percent"]).to be_nil

      device.update!(main_user: serena)
      expect(home_of(book)["progress_percent"]).to eq(64.0)
    end

    it "still lets a newer sidecar state of the owner win over the owner's web position" do
      book = delivered_book(owner: serena)
      ReaderPosition.create!(book: book, user: serena, percent: 64.0, updated_at: 2.days.ago)
      create(:reading_state, book: book, device: device, user: serena, content_mtime: 1.hour.ago, progress_percent: 70)

      expect(home_of(book)["progress_percent"]).to eq(70.0)
    end
  end

  describe "stats" do
    # A Wednesday evening in Rome; "today" is 2026-12-16 there.
    let(:now) { Time.utc(2026, 12, 16, 20, 0, 0) }
    let(:book) { create(:book) }

    def sample(user, at, percent, of: book, source: "kindle", on: device)
      ReadingSample.create!(book: of, device: on, user: user, sampled_at: at, progress_percent: percent, source: source)
    end

    around { |example| travel_to(now) { example.run } }

    it "is null for a reader with no reading of their own" do
      sample(nil, now - 1.hour, 10)
      sample(nicola, now - 1.hour, 10, of: create(:book))

      expect(reader(serena)["stats"]).to be_nil
      expect(reader(nicola)["stats"]).to be_a(Hash)
    end

    it "has exactly the three integer members" do
      sample(nicola, now - 1.hour, 10)

      stats = reader(nicola)["stats"]

      expect(stats.keys).to contain_exactly("streak_days", "week_minutes", "finished_year")
      expect(stats.values).to all(be_an(Integer))
    end

    it "counts the streak of local days ending today, or yesterday when today has no reading yet" do
      [ 0, 1, 2, 4 ].each { |ago| sample(nicola, now - ago.days, 10 + ago) }
      [ 1, 2 ].each { |ago| sample(serena, now - ago.days, 10 + ago) }

      expect(reader(nicola)["stats"]["streak_days"]).to eq(3)
      expect(reader(serena)["stats"]["streak_days"]).to eq(2)
    end

    it "says 0 for a streak that ended before yesterday" do
      sample(nicola, now - 3.days, 10)

      expect(reader(nicola)["stats"]["streak_days"]).to eq(0)
    end

    it "sums the minutes of the sessions started in the last seven local days" do
      # 40 minutes two days ago, 25 minutes six days ago, 30 minutes eight days ago.
      [ [ 2.days, 40 ], [ 6.days, 25 ], [ 8.days, 30 ] ].each_with_index do |(ago, minutes), index|
        title = create(:book)
        start = now - ago
        (0..minutes).step(5) { |minute| sample(nicola, start + minute.minutes, 10 + index + (minute / 10.0), of: title) }
      end

      expect(reader(nicola)["stats"]["week_minutes"]).to eq(65)
    end

    it "counts the books first finished in the current local year" do
      finished = create(:book)
      last_year = create(:book)
      sample(nicola, now - 5.days, 50, of: finished)
      sample(nicola, now - 4.days, 99, of: finished)
      sample(nicola, now - 3.days, 100, of: finished)
      sample(nicola, Time.utc(2025, 11, 1, 12), 99, of: last_year)
      sample(nicola, now - 1.day, 60)

      expect(reader(nicola)["stats"]["finished_year"]).to eq(1)
    end

    it "counts only the reader's own samples: a shared book's Kindle reading is nobody's" do
      sample(nil, now - 1.hour, 99)
      sample(serena, now - 2.hours, 99, of: create(:book))
      sample(nicola, now - 3.hours, 20, of: create(:book))

      expect(reader(nicola)["stats"]).to include("finished_year" => 0, "streak_days" => 1)
    end

    it "counts the reader's web reading too" do
      sample(serena, now - 1.hour, 99, source: "web", on: Device.web_reader!)

      expect(reader(serena)["stats"]).to include("finished_year" => 1, "streak_days" => 1)
    end

    it "follows a book that is given to a reader" do
      delivery = create(:delivery, book: book, device: device, delivered_at: 3.days.ago)
      sample(nil, now - 1.hour, 99)
      expect(reader(serena)["stats"]).to be_nil

      delivery.give_to!(serena)

      expect(reader(serena)["stats"]).to include("finished_year" => 1, "streak_days" => 1)
    end
  end

  describe "quote" do
    let(:hers) { delivered_book(owner: serena, title: "Stoner") }

    it "is one highlight of a book that is the reader's, with the book's title" do
      create(:annotation, book: hers, device: device, content: "A coast is an argument between two maps.")

      expect(reader(serena)["quote"]).to eq("text" => "A coast is an argument between two maps.", "title" => "Stoner")
    end

    it "is null for a reader with no highlights on their books" do
      create(:annotation, book: hers, device: device)

      expect(reader(nicola)["quote"]).to be_nil
    end

    it "counts a book the reader once had on a Kindle, and one they opened in the web reader" do
      removed = create(:book, title: "Gone")
      create(:delivery, book: removed, device: device, owner: nicola, delivered_at: 9.days.ago, removed_at: 2.days.ago)
      create(:annotation, book: removed, device: device, content: "From a book that left.")
      expect(reader(nicola)["quote"]).to include("title" => "Gone")

      opened = create(:book, title: "Opened")
      ReaderPosition.create!(book: opened, user: serena, percent: 3.0)
      create(:annotation, book: opened, device: Device.web_reader!, source: "web", color: "yellow", content: "From the web.")
      expect(reader(serena)["quote"]).to eq("text" => "From the web.", "title" => "Opened")
    end

    it "is the reader's own highlight wherever they made it, and never another reader's in a book that is theirs" do
      create(:annotation, book: hers, device: device, user: nicola, content: "Nicola's passage in Serena's book.")

      expect(reader(serena)["quote"]).to be_nil
      expect(reader(nicola)["quote"]).to eq("text" => "Nicola's passage in Serena's book.", "title" => "Stoner")
    end

    it "is never another reader's highlight, whatever the day" do
      opened = create(:book, title: "Opened")
      ReaderPosition.create!(book: opened, user: serena, percent: 3.0)
      create(:annotation, book: hers, device: device, user: serena, content: "Her own.")
      create(:annotation, book: hers, device: device, content: "Nobody's, in her book.")
      6.times { |n| create(:annotation, book: [ hers, opened ][n % 2], device: device, user: nicola, content: "His, number #{n}.") }

      seen = (0...30).map { |day| travel_to(Time.utc(2026, 6, 1, 12) + day.days) { reader(serena)["quote"]["text"] } }

      expect(seen).to all(be_in([ "Her own.", "Nobody's, in her book." ]))
    end

    it "never takes a typed note, a bookmark or an empty highlight" do
      create(:annotation, book: hers, device: device, kind: "note", content: "Check the dates.")
      create(:annotation, book: hers, device: device, kind: "bookmark", content: nil)
      create(:annotation, book: hers, device: device, content: "")

      expect(reader(serena)["quote"]).to be_nil
    end

    it "is null for everybody while the device's notes switch is off" do
      create(:annotation, book: hers, device: device)
      device.update!(catalog_notes: false)

      expect(reader(serena)["quote"]).to be_nil
    end

    it "is null while the catalog is off for the device, even with notes ticked" do
      create(:annotation, book: hers, device: device)
      device.update!(catalog_enabled: false)

      expect(device.catalog_notes).to be(true)
      expect(readers.map { |entry| entry["quote"] }).to eq([ nil, nil ])
      expect(reader(serena).keys).to contain_exactly("id", "name", "stats", "quote", "child")
    end

    it "is cleaned like every text that crosses, and cut to 280 and 120 characters" do
      hers.update!(title: "T" * 200)
      create(:annotation, book: hers, device: device, content: "A\u0007 line\n\twith   <b>marks</b> #{"x" * 400}")

      quote = reader(serena)["quote"]

      expect(quote["text"]).to start_with("A line with <b>marks</b> xxx")
      expect(quote["text"].length).to eq(280)
      expect(quote["text"]).to end_with("…")
      expect(quote["title"].length).to eq(120)
    end

    it "prefers a passage that fits whole to one that would be cut" do
      create(:annotation, book: hers, device: device, content: "y" * 900)
      create(:annotation, book: hers, device: device, content: "Short enough to keep whole.")

      30.times do |day|
        travel_to(Time.utc(2026, 6, 1, 12) + day.days) do
          expect(reader(serena)["quote"]["text"]).to eq("Short enough to keep whole.")
        end
      end
    end

    it "is the same all local day, and changes over the days" do
      12.times { |n| create(:annotation, book: hers, device: device, content: "Passage number #{n}.") }

      seen = (0...20).map do |day|
        morning = travel_to(Time.utc(2026, 6, 1, 6) + day.days) { reader(serena)["quote"] }
        evening = travel_to(Time.utc(2026, 6, 1, 20) + day.days) { reader(serena)["quote"] }

        expect(evening).to eq(morning)
        morning["text"]
      end

      expect(seen.uniq.size).to be > 3
    end

    it "is kept for the day once chosen, even when more highlights arrive" do
      memory = ActiveSupport::Cache::MemoryStore.new
      allow(Rails).to receive(:cache).and_return(memory)
      create(:annotation, book: hers, device: device, content: "The first one.")

      expect(reader(serena)["quote"]["text"]).to eq("The first one.")
      20.times { |n| create(:annotation, book: hers, device: device, content: "Later passage #{n}.") }

      expect(reader(serena)["quote"]["text"]).to eq("The first one.")
    end
  end

  it "adds a constant number of queries, whatever the number of items" do
    queries = lambda do
      count = 0
      counter = ->(*, payload) { count += 1 unless payload[:name] == "SCHEMA" || payload[:cached] }
      ActiveSupport::Notifications.subscribed(counter, "sql.active_record") { get "/api/v1/manifest", headers: headers }
      count
    end
    device.update!(main_user: nicola)
    first = delivered_book(owner: serena)
    delivered_book
    create(:annotation, book: first, device: device)
    ReadingSample.create!(book: first, device: device, user: serena, sampled_at: 1.hour.ago, progress_percent: 5, source: "kindle")

    queries.call # warm up (token lookup caches, schema)
    baseline = queries.call
    6.times do |n|
      extra = delivered_book(owner: n.even? ? serena : nicola)
      ReaderPosition.create!(book: extra, user: n.even? ? serena : nicola, percent: 10.0 + n)
    end
    queries.call # what a file costs the first time it is listed

    expect(queries.call).to eq(baseline)
  end
end
