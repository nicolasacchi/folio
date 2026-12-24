require "rails_helper"

# What RefreshReaderPicksJob computes and leaves in the cache, and when a
# request asks for it again. What the catalog serves from it is in
# spec/requests/api/v1/catalog/readers_spec.rb.
RSpec.describe KindleCatalog::Picks do
  include ActiveSupport::Testing::TimeHelpers

  let(:memory) { ActiveSupport::Cache::MemoryStore.new }
  let(:device) { create(:device) }
  let(:reader) { create(:user, email_address: "nik@example.com", name: "Nicola") }
  let(:other) { create(:user, email_address: "serena@example.com", name: "Serena") }

  before do
    allow(Rails).to receive(:cache).and_return(memory)
    allow(Library::Embeddings).to receive(:available?).and_return(true)
  end

  def book(**attributes)
    create(:book, **attributes).tap { |row| create(:book_file, book: row, format: "azw3") }
  end

  def read_on_kindle(title, owner:, at:)
    create(:delivery, book: title, device: device, owner: owner, delivered_at: at - 1.day)
    create(:reading_state, book: title, device: device, content_mtime: at, progress_percent: 50)
  end

  # nearest(book:) answers from this table: seed id => ids, nearest first.
  def stub_nearest(table)
    allow(Library::Embeddings).to receive(:nearest) do |book:, limit:, among:|
      ids = table.fetch(book.id, [])
      ids &= among if among
      ids.first(limit).each_with_index.map { |id, rank| [ id, rank / 100.0 ] }
    end
  end

  describe ".seed_ids" do
    it "is the books the reader read most recently, on their Kindle books and in the web reader, newest first" do
      kindle_old = book
      kindle_new = book
      web = book
      read_on_kindle(kindle_old, owner: reader, at: 5.days.ago)
      read_on_kindle(kindle_new, owner: reader, at: 1.day.ago)
      ReaderPosition.create!(book: web, user: reader, percent: 10.0, updated_at: 3.days.ago)

      expect(described_class.seed_ids(reader)).to eq([ kindle_new.id, web.id, kindle_old.id ])
    end

    it "leaves out what another reader, or nobody, read on a Kindle, and another user's web reading" do
      hers = book
      shared = book
      read_on_kindle(hers, owner: other, at: 1.day.ago)
      read_on_kindle(shared, owner: nil, at: 1.day.ago)
      ReaderPosition.create!(book: book, user: other, percent: 10.0)

      expect(described_class.seed_ids(reader)).to eq([])
    end

    it "follows whose bookmark a state is, not whose book it is" do
      hers = book
      his = book
      create(:delivery, book: hers, device: device, owner: other)
      create(:reading_state, book: hers, device: device, user: reader, content_mtime: 2.days.ago)
      create(:delivery, book: his, device: device, owner: reader)
      create(:reading_state, book: his, device: device, user: other, content_mtime: 1.day.ago)

      expect(described_class.seed_ids(reader)).to eq([ hers.id ])
      expect(described_class.seed_ids(other)).to eq([ his.id ])
    end

    it "counts a book once and takes the five most recent" do
      titles = (1..7).map { |n| book.tap { |row| ReaderPosition.create!(book: row, user: reader, percent: 1.0, updated_at: n.days.ago) } }
      read_on_kindle(titles[0], owner: reader, at: 2.hours.ago)
      ReaderPosition.create!(book: titles[0], user: reader, percent: 1.0, variant: "text", updated_at: 3.hours.ago)

      expect(described_class.seed_ids(reader)).to eq(titles.first(5).map(&:id))
    end

    it "only follows the state of the device the book is the reader's on" do
      title = book
      elsewhere = create(:device)
      create(:delivery, book: title, device: device, owner: reader)
      create(:reading_state, book: title, device: elsewhere, content_mtime: 1.day.ago)

      expect(described_class.seed_ids(reader)).to eq([])
    end
  end

  describe ".refresh!" do
    let(:seed_a) { book(title: "Seed A") }
    let(:seed_b) { book(title: "Seed B") }

    before do
      ReaderPosition.create!(book: seed_a, user: reader, percent: 30.0, updated_at: 1.hour.ago)
      ReaderPosition.create!(book: seed_b, user: reader, percent: 30.0, updated_at: 2.hours.ago)
    end

    def picked
      described_class.refresh!(reader)
      memory.read(described_class.cache_key(reader))
    end

    it "takes each seed's nearest books in turn, the most recently read seed first, without repeats" do
      near_a = (1..3).map { book }
      near_b = (1..3).map { book }
      stub_nearest(seed_a.id => near_a.map(&:id) + [ near_b[0].id ], seed_b.id => near_b.map(&:id))

      expect(picked[:book_ids]).to eq([ near_a[0], near_b[0], near_a[1], near_b[1], near_a[2], near_b[2] ].map(&:id))
    end

    it "stores the seeds it used and when, so a request can tell they are stale" do
      stub_nearest({})

      entry = picked

      expect(entry[:seeds]).to eq([ seed_a.id, seed_b.id ].sort)
      expect(entry[:built_at]).to be_within(5.seconds).of(Time.current)
      expect(described_class.stale?(entry, reader)).to be(false)
    end

    it "leaves out the seeds, what the reader had on any Kindle (even removed) and what they opened in the web reader" do
      had = book
      removed = book
      opened = book
      fresh = book
      create(:delivery, book: had, device: device, owner: reader)
      create(:delivery, book: removed, device: create(:device), owner: reader, delivered_at: 9.days.ago, removed_at: 1.day.ago)
      ReaderPosition.create!(book: opened, user: reader, percent: 0.0, updated_at: 30.days.ago)
      stub_nearest(seed_a.id => [ seed_b.id, had.id, removed.id, opened.id, fresh.id ])

      expect(picked[:book_ids]).to eq([ fresh.id ])
    end

    it "keeps a book only somebody else had" do
      theirs = book
      create(:delivery, book: theirs, device: device, owner: other, delivered_at: 1.day.ago)
      create(:delivery, book: book, device: device, delivered_at: 1.day.ago)
      stub_nearest(seed_a.id => [ theirs.id ])

      expect(picked[:book_ids]).to eq([ theirs.id ])
    end

    it "leaves out external entries and books DRM keeps from a Kindle" do
      external = create(:book, external_entry: true, store: "Kobo")
      protected_book = create(:book)
      create(:book_file, book: protected_book, format: "epub", drm: "adept")
      sendable = book
      stub_nearest(seed_a.id => [ external.id, protected_book.id, sendable.id ])

      expect(picked[:book_ids]).to eq([ sendable.id ])
    end

    it "picks a title once, keeping the best-ranked edition, whatever the case, spacing and punctuation around it" do
      first = book(title: "La Figlia di Iorio")
      again = book(title: "  la figlia  di IORIO. ")
      quoted = book(title: "«La figlia di Iorio»")
      other = book(title: "Cuore")
      inner = book(title: "La figlia, di Iorio")
      stub_nearest(seed_a.id => [ first.id, again.id, other.id ], seed_b.id => [ quoted.id, inner.id ])

      expect(picked[:book_ids]).to eq([ first.id, inner.id, other.id ])
    end

    it "lets the next edition stand in when the best-ranked one cannot be sent" do
      external = create(:book, title: "Cuore", external_entry: true, store: "Kobo")
      sendable = book(title: "cuore")
      stub_nearest(seed_a.id => [ external.id, sendable.id ])

      expect(picked[:book_ids]).to eq([ sendable.id ])
    end

    it "leaves out another edition of a book the reader has, had or opened, and of a seed" do
      create(:delivery, book: create(:book, title: "Cuore"), device: device, owner: reader)
      create(:delivery, book: create(:book, title: "Harbour Cyberpunk"), device: create(:device), owner: reader,
                        delivered_at: 9.days.ago, removed_at: 1.day.ago)
      ReaderPosition.create!(book: create(:book, title: "Le Favole del Faro"), user: reader, percent: 0.0,
                             updated_at: 30.days.ago)
      editions = [ "CUORE", "Harbour  Cyberpunk!", "le favole del faro", "(Seed A)" ].map { |title| book(title: title) }
      fresh = book(title: "Cuore di tenebra")
      stub_nearest(seed_a.id => editions.map(&:id) + [ fresh.id ])

      expect(picked[:book_ids]).to eq([ fresh.id ])
    end

    it "keeps an edition of a title only somebody else had" do
      create(:delivery, book: create(:book, title: "Cuore"), device: device, owner: other)
      edition = book(title: "Cuore")
      stub_nearest(seed_a.id => [ edition.id ])

      expect(picked[:book_ids]).to eq([ edition.id ])
    end

    it "still fills 24 picks from a neighbourhood full of duplicate editions" do
      titles = (1..30).map { |n| "Title #{n}" }
      editions = titles.flat_map { |title| [ book(title: title), book(title: title.upcase) ] }
      stub_nearest(seed_a.id => editions.map(&:id))

      ids = picked[:book_ids]

      expect(ids).to eq(editions.each_slice(2).map { |best, _| best.id }.first(24))
    end

    it "skips an id whose book is gone, and stops at 24" do
      many = (1..30).map { book }
      stub_nearest(seed_a.id => [ 0 ] + many.map(&:id))

      expect(picked[:book_ids]).to eq(many.first(24).map(&:id))
    end

    it "stores no picks for a reader who has read nothing, without asking the index" do
      ReaderPosition.where(user: reader).delete_all
      expect(Library::Embeddings).not_to receive(:nearest)

      expect(picked).to include(book_ids: [], seeds: [])
    end

    it "stores no picks while the embedding index is unavailable, so requests stop asking" do
      allow(Library::Embeddings).to receive(:available?).and_return(false)
      expect(Library::Embeddings).not_to receive(:nearest)

      entry = picked

      expect(entry[:book_ids]).to eq([])
      expect(described_class.stale?(entry, reader)).to be(false)
    end
  end

  describe "a child's picks" do
    let(:egon) { create(:user, email_address: "egon@example.com", name: "Egon", child: true) }
    let(:audience) { KindleCatalog::Audience.new(egon) }
    let(:seed) { kids_book(title: "Seed") }

    def kids_book(**attributes) = book(category: "fiction/kids_ya", **attributes)

    before { ReaderPosition.create!(book: seed, user: egon, percent: 30.0) }

    it "a child's picks come from their own books, however many nearer ones the library has" do
      nearer = (1..described_class::NEIGHBOURS + 5).map { create(:book) }
      suits = kids_book(title: "The Paper Fleet")
      stub_nearest(seed.id => nearer.map(&:id) + [ suits.id ])

      described_class.refresh!(egon)

      expect(described_class.books(audience, device)).to eq([ suits ])
    end

    it "drop a book at once when a parent hides it, and are then worked out again" do
      kept = kids_book(title: "The Paper Fleet")
      gone = kids_book(title: "Saltwater Catechism")
      stub_nearest(seed.id => [ gone.id, kept.id ])
      described_class.refresh!(egon)
      expect { expect(described_class.books(audience, device)).to eq([ gone, kept ]) }
        .not_to have_enqueued_job(RefreshReaderPicksJob)

      travel(1.minute) { ChildBook.create!(user: egon, book: gone, allowed: false) }
      later = KindleCatalog::Audience.new(User.find(egon.id))

      expect { expect(described_class.books(later, device)).to eq([ kept ]) }
        .to have_enqueued_job(RefreshReaderPicksJob).with(egon.id).exactly(:once)
    end
  end

  describe "asking for a refresh" do
    it "queues the job once, then not again until that refresh is done" do
      expect { 3.times { described_class.cached_ids(reader) } }
        .to have_enqueued_job(RefreshReaderPicksJob).with(reader.id).exactly(:once)

      allow(Library::Embeddings).to receive(:nearest).and_return([])
      described_class.refresh!(reader)
      ReaderPosition.create!(book: book, user: reader, percent: 1.0)

      expect { described_class.cached_ids(reader) }.to have_enqueued_job(RefreshReaderPicksJob).exactly(:once)
    end

    it "does not queue again while a refresh keeps failing, until the mark runs out" do
      ReaderPosition.create!(book: book, user: reader, percent: 1.0)
      allow(Library::Embeddings).to receive(:nearest).and_raise(SQLite3::BusyException)

      expect { described_class.cached_ids(reader) }.to have_enqueued_job(RefreshReaderPicksJob).exactly(:once)
      expect { described_class.refresh!(reader) }.to raise_error(SQLite3::BusyException)
      expect { described_class.cached_ids(reader) }.not_to have_enqueued_job(RefreshReaderPicksJob)

      travel_to(described_class::PENDING.from_now + 1.minute) do
        expect { described_class.cached_ids(reader) }.to have_enqueued_job(RefreshReaderPicksJob).exactly(:once)
      end
    end

    it "queues nothing, and serves nothing, with no working cache" do
      allow(Rails).to receive(:cache).and_return(ActiveSupport::Cache::NullStore.new)

      expect { expect(described_class.cached_ids(reader)).to eq([]) }.not_to have_enqueued_job(RefreshReaderPicksJob)
    end

    it "is stale when missing, older than twelve hours, or made from other seeds" do
      fresh = { book_ids: [], seeds: [], built_at: 11.hours.ago }

      expect(described_class.stale?(nil, reader)).to be(true)
      expect(described_class.stale?(fresh, reader)).to be(false)
      expect(described_class.stale?(fresh.merge(built_at: 13.hours.ago), reader)).to be(true)

      ReaderPosition.create!(book: book, user: reader, percent: 1.0)
      expect(described_class.stale?(fresh, reader)).to be(true)
    end

    it "is not stale because the same books were read again in another order" do
      first = book
      second = book
      ReaderPosition.create!(book: first, user: reader, percent: 1.0, updated_at: 2.hours.ago)
      position = ReaderPosition.create!(book: second, user: reader, percent: 1.0, updated_at: 3.hours.ago)
      entry = { book_ids: [], seeds: described_class.seed_ids(reader).sort, built_at: 1.hour.ago }

      position.update!(percent: 9.0, updated_at: Time.current)

      expect(described_class.seed_ids(reader)).to eq([ second.id, first.id ])
      expect(described_class.stale?(entry, reader)).to be(false)
    end
  end
end
