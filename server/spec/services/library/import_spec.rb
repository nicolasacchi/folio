require "rails_helper"

RSpec.describe Library::Import do
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena Bianchi") }
  let!(:token) { create(:import_token, user: serena) }
  let(:key) { "0f8fad5b-d9cb-469f-a165-70867728950e" }
  let(:dir) { Pathname.new(Dir.mktmpdir("import-spec")) }

  before { SentEpub.stub_calibre(self) }
  after { FileUtils.rm_rf(dir) }

  def epub(**about)
    path = dir.join("#{SecureRandom.hex(4)}.epub")
    File.binwrite(path, SentEpub.build(**about))
    path
  end

  # about: what the EPUB says of itself (see SentEpub).
  def send_book(category: nil, kindle: false, keep_days: nil, **about)
    described_class.call(epub(**about), key: key, token: token, category: category, kindle: kindle, keep_days: keep_days)
  end

  # Everything the queued conversions do, and what they queue in turn.
  def run_conversions
    jobs = [ EnsureKindleFormatJob, ConvertBookJob ]
    perform_enqueued_jobs(only: jobs) while enqueued_jobs.any? { |job| jobs.include?(job[:job]) }
  end

  def kindle_copy(book) = File.read(book.file_for("mobi").absolute_path)

  describe ".epub?" do
    it "wants the mimetype entry first, stored, with the type of an EPUB" do
      type = [ "mimetype", "application/epub+zip" ]
      files = {
        DrmFixture.zip([ type ]) => true,
        DrmFixture.zip([ type ], compress: true) => false,
        DrmFixture.zip([ [ "chapter.txt", "Hello" ], type ]) => false,
        DrmFixture.zip([ [ "mimetype", "application/vnd.oasis.opendocument.text" ] ]) => false,
        "%PDF-1.4 #{"x" * 100}" => false,
        "" => false
      }

      files.each do |bytes, expected|
        path = dir.join("file")
        File.binwrite(path, bytes)
        expect(described_class.epub?(path)).to be(expected)
      end
    end
  end

  describe "a key Folio does not know" do
    it "makes a book of what the EPUB says, on the shelf asked for, and has a Kindle copy made" do
      result = nil
      expect {
        result = send_book(category: "fiction/sf", title: "The Lighthouse Diary", author: "Serena Bianchi",
                           series: "Two Coasts", series_index: 2.0, language: "eng", published_year: 2026)
      }.to have_enqueued_job(EnsureKindleFormatJob)

      expect(result).to have_attributes(status: :created, kindle: nil)
      expect(result.book.reload).to have_attributes(
        title: "The Lighthouse Diary", author: "Serena Bianchi", series: "Two Coasts", series_index: 2.0,
        language: "eng", published_year: 2026, category: "fiction/sf", import_key: key
      )
      expect(result.book.book_files.sole).to have_attributes(format: "epub", source: "import")
    end

    it "makes one book of two requests at once" do
      allow(Library::Ingest).to receive(:call).and_wrap_original do |original, *args, **options|
        sleep 0.1
        original.call(*args, **options)
      end
      paths = Array.new(2) { epub(title: "The Lighthouse Diary") }

      results = paths.map { |path|
        Thread.new { described_class.call(path, key: key, token: token) }
      }.map(&:value)

      expect(results.map(&:status)).to contain_exactly(:created, :unchanged)
      expect(results.map { |result| result.book.id }.uniq).to eq([ Book.sole.id ])
    end

    it "makes a new book when the one it had was deleted in Folio" do
      first = send_book(title: "The Lighthouse Diary").book
      first.destroy!

      result = send_book(title: "The Lighthouse Diary")

      expect(result.status).to eq(:created)
      expect(result.book).not_to eq(first)
    end

    describe "whose very bytes are in the library already" do
      let(:uploaded) do
        Library::Ingest.call(epub(title: "The Lighthouse Diary"), original_filename: "diary.epub").book
      end

      it "adopts that book, and the next version replaces it" do
        uploaded

        expect(send_book(title: "The Lighthouse Diary")).to have_attributes(status: :unchanged, book: uploaded)
        expect(send_book(title: "The Lighthouse Diary", text: "second"))
          .to have_attributes(status: :updated, book: uploaded)
        expect(Book.count).to eq(1)
      end

      it "leaves a book alone that is sent under another key" do
        uploaded.update!(import_key: SecureRandom.uuid)

        expect { expect(send_book(title: "The Lighthouse Diary").status).to eq(:unchanged) }
          .not_to(change { uploaded.reload.import_key })
      end

      it "leaves a book alone whose file only lies in a scanned folder" do
        path = epub(title: "The Lighthouse Diary")
        scanned = Library::Ingest.call(path, original_filename: "diary.epub", source: "scan", mode: :reference).book

        expect(send_book(title: "The Lighthouse Diary")).to have_attributes(status: :unchanged, book: scanned)
        expect(scanned.reload.import_key).to be_nil
      end
    end
  end

  describe "a key Folio knows" do
    let!(:book) do
      send_book(title: "The Lighthouse Diary", author: "Serena Bianchi", description: "First line.\nSecond line.",
                text: "first").book
    end

    it "puts the new file and what it says in the place of the old ones" do
      place = create(:reader_position, book: book, user: serena)

      result = send_book(title: "The Lighthouse Diaries", author: "S. Bianchi", series: "Two Coasts", text: "second")

      expect(result).to have_attributes(status: :updated, book: book)
      expect(book.reload).to have_attributes(title: "The Lighthouse Diaries", author: "S. Bianchi",
                                             series: "Two Coasts", description: nil)
      file = book.book_files.sole
      expect(SentEpub.about(file.absolute_path)).to include(text: "second")
      expect(file.sha256).to eq(Library.sha256(file.absolute_path))
      expect(ReaderPosition.exists?(place.id)).to be(true)
    end

    it "keeps what somebody corrected in Folio, and takes the rest" do
      book.update!(title: "The Diary of the Lighthouse", published_year: 1999)

      send_book(title: "The Lighthouse Diaries", author: "S. Bianchi", published_year: 2026, text: "second")

      expect(book.reload).to have_attributes(title: "The Diary of the Lighthouse", published_year: 1999,
                                             author: "S. Bianchi")
    end

    it "does not take an edit page saved without a change for a correction" do
      book.update!(series: "", description: "First line.\r\nSecond line.")

      send_book(title: "The Lighthouse Diary", series: "Two Coasts", description: "Another text.", text: "second")

      expect(book.reload).to have_attributes(series: "Two Coasts", description: "Another text.")
    end

    it "follows the title of a book without an author whose title holds a dash" do
      other = described_class.call(epub(title: "Harbours - North"), key: SecureRandom.uuid, token: token).book

      described_class.call(epub(title: "Harbours - South"), key: other.import_key, token: token)

      expect(other.reload).to have_attributes(title: "Harbours", author: "South")
    end

    it "shelves a book that has no category, and never moves one that has" do
      send_book(category: "fiction/sf", title: "The Lighthouse Diary", text: "second")
      expect(book.reload.category).to eq("fiction/sf")

      send_book(category: "fiction/kids_ya", title: "The Lighthouse Diary", text: "third")
      expect(book.reload.category).to eq("fiction/sf")
    end

    it "changes nothing when the same file comes again" do
      book.update!(title: "The Diary of the Lighthouse")

      result = send_book(title: "The Lighthouse Diary", author: "Serena Bianchi",
                         description: "First line.\nSecond line.", text: "first")

      expect(result).to have_attributes(status: :unchanged, book: book)
      expect(book.reload.title).to eq("The Diary of the Lighthouse")
    end

    it "takes the new cover, for the Home page of the Kindle too, and keeps the old one when there is none" do
      FileUtils.mkdir_p([ Library.covers_root, Library::HomeCovers.root ])
      File.write(book.cover_path, "old cover")
      FileUtils.touch(book.cover_path, mtime: 2.minutes.ago.to_time)
      [ Library::HomeCovers.path(book), Library::HomeCovers.large_path(book) ].each do |path|
        File.write(path, "small cover")
        FileUtils.touch(path, mtime: 1.minute.ago.to_time)
      end
      expect(Library::HomeCovers.cached?(book)).to be(true)

      send_book(title: "The Lighthouse Diary", text: "second")
      expect(File.read(book.cover_path)).to eq("old cover")
      expect(Library::HomeCovers.cached?(book)).to be(true)

      send_book(title: "The Lighthouse Diary", text: "third", cover: "new cover")
      expect(File.read(book.cover_path)).to eq("new cover")
      expect(Library::HomeCovers.cached?(book)).to be(false)
    end

    it "has the search index and the vectors follow the new metadata" do
      allow(Library::Embeddings).to receive(:available?).and_return(true)

      expect { send_book(title: "The Lighthouse Diaries", text: "second") }
        .to have_enqueued_job(IndexBookJob).with(book.id).and have_enqueued_job(EmbedBookJob).with(book.id)
    end

    it "has the text of a book opted in to full text taken from the new file" do
      allow(Calibre).to receive(:available?).and_return(true)
      allow(Calibre).to receive(:extract_text) { |path| "the #{SentEpub.about(path)[:text]} text" }
      book.update!(fulltext_enabled: true)
      BookSearch.index_book!(book, fulltext: "the first text")

      send_book(title: "The Lighthouse Diary", text: "second")
      perform_enqueued_jobs(only: IndexBookJob)

      expect(BookSearch.stored_fulltext(book.id)).to eq("the second text")
    end

    describe "whose file cannot be written over" do
      def expect_refusal(reason)
        sha256 = book.file_for("epub").sha256
        expect { send_book(title: "The Lighthouse Diaries", text: "second") }
          .to raise_error(described_class::NotReplaceable, reason)
        expect(book.reload.title).to eq("The Lighthouse Diary")
        expect(book.file_for("epub").sha256).to eq(sha256)
      end

      it "refuses when the file is gone" do
        FileUtils.rm_f(book.file_for("epub").absolute_path)
        expect_refusal(/its EPUB is gone/)
      end

      it "refuses when the file is only referenced in a scanned folder" do
        path = epub(title: "The Lighthouse Diary", text: "scanned")
        bytes = File.binread(path)
        book.file_for("epub").update!(path: path.to_s, sha256: Library.sha256(path))

        expect_refusal(/a folder Folio only reads/)
        expect(File.binread(path)).to eq(bytes)
      end

      it "refuses when the file is DRM-protected" do
        book.file_for("epub").update!(drm: "adept")
        expect_refusal(/DRM-protected/)
      end
    end

    describe "the Kindle copy" do
      def convert_by_naming_the_text
        allow(Calibre).to receive(:convert) do |source, target, **_options|
          text = SentEpub.about(source)[:text]
          yield if block_given?
          File.write(target, "#{text} " * 60)
        end
      end

      it "is made again from the new file" do
        convert_by_naming_the_text
        run_conversions
        expect(kindle_copy(book)).to start_with("first")

        send_book(title: "The Lighthouse Diary", text: "second")
        run_conversions

        expect(kindle_copy(book)).to start_with("second")
        expect(book.book_files.where(format: "mobi").count).to eq(1)
      end

      it "is of the second version when that one arrives while the first is being converted" do
        arrivals = [ "second" ]
        convert_by_naming_the_text do
          text = arrivals.shift
          send_book(title: "The Lighthouse Diary", text: text) if text
        end

        run_conversions

        expect(kindle_copy(book)).to start_with("second")
        expect(book.conversions.pluck(:status)).to eq(%w[completed completed])
      end

      it "is made for the first time when the first version could not be converted" do
        allow(Calibre).to receive(:convert).and_raise(Calibre::Error, "broken chapter")
        run_conversions
        expect(book.file_for("mobi")).to be_nil

        convert_by_naming_the_text
        send_book(title: "The Lighthouse Diary", text: "second")
        run_conversions

        expect(kindle_copy(book)).to start_with("second")
      end
    end
  end

  describe "sending the book on to a Kindle" do
    def sent = send_book(kindle: true, title: "The Lighthouse Diary").kindle

    it "queues it as the reader's own on the Kindle they prefer" do
      create(:device, name: "kindle-kitchen")
      serena.update!(preferred_device: create(:device, name: "kindle-serena"))

      expect(sent).to eq(status: "queued", device: "kindle-serena")
      expect(Delivery.sole).to have_attributes(owner: serena, device: serena.preferred_device)
    end

    it "takes the only Kindle there is when the reader prefers none, and says when the book is there already" do
      Device.web_reader!
      create(:device, name: "kindle-kitchen")

      expect(sent).to eq(status: "queued", device: "kindle-kitchen")
      expect(sent).to eq(status: "already", device: "kindle-kitchen")
    end

    it "takes the only Kindle in use when another one lies in a drawer" do
      create(:device, name: "kindle-attic", last_seen_at: 1.year.ago)
      create(:device, name: "kindle-kitchen", last_seen_at: 1.day.ago)

      expect(sent).to eq(status: "queued", device: "kindle-kitchen")
    end

    describe "for some days only" do
      let!(:kindle) { create(:device, name: "kindle-kitchen") }

      def sent(**options) = send_book(kindle: true, title: "The Lighthouse Diary", **options).kindle

      it "stores the days with the delivery, and says them" do
        expect(sent(keep_days: 14)).to eq(status: "queued", device: "kindle-kitchen", keep_days: 14)
        expect(Delivery.sole.keep_days).to eq(14)
      end

      it "lets the latest send say how long: other days, or for good" do
        sent(keep_days: 14)

        expect(sent(keep_days: 30)).to include(status: "already", keep_days: 30)
        expect(Delivery.sole.keep_days).to eq(30)

        expect(sent).to eq(status: "already", device: "kindle-kitchen")
        expect(Delivery.sole.keep_days).to be_nil
      end

      it "stores them with a book that comes back after it was removed" do
        sent
        Delivery.sole.update!(delivered_at: 20.days.ago, removed_at: 1.day.ago)

        expect(sent(keep_days: 14)).to include(status: "queued", keep_days: 14)
        expect(Delivery.sole).to have_attributes(removed_at: nil, delivered_at: nil, keep_days: 14)
      end

      it "says no days when no Kindle takes the book" do
        kindle.destroy!

        expect(sent(keep_days: 14)).to eq(status: "none", device: nil)
      end
    end

    it "sends a book again that was removed from the Kindle" do
      kindle = create(:device, name: "kindle-kitchen")
      book = send_book(title: "The Lighthouse Diary").book
      delivery = create(:delivery, book: book, device: kindle, delivered_at: 2.days.ago, removed_at: 1.day.ago)

      expect(sent).to eq(status: "queued", device: "kindle-kitchen")
      expect(delivery.reload).not_to be_removed
    end

    it "keeps the book and sends it nowhere when it cannot tell which Kindle is meant" do
      expect(sent).to eq(status: "none", device: nil)

      create_list(:device, 2)
      expect(sent).to eq(status: "none", device: nil)
      expect(Delivery.count).to eq(0)
      expect(Book.count).to eq(1)
    end
  end
end
