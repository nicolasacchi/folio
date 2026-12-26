require "rails_helper"

RSpec.describe "API v1 vocabulary", type: :request do
  include ActiveSupport::Testing::TimeHelpers

  let!(:device) { create(:device) }
  let(:headers) { { "X-Api-Token" => device.raw_token, "CONTENT_TYPE" => "application/octet-stream" } }
  let!(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let!(:book) { create(:book, title: "The Salt Road", author: "Ada Author") }
  let(:evening) { Time.zone.local(2026, 7, 6, 21, 0, 0) }

  before { create(:delivery, :delivered, book: book, device: device) }

  dictionary = Rails.root.join("tmp", "vocabulary_spec_dictionary.sqlite3")

  before(:context) do
    ENV["DICTIONARY_DB"] = dictionary.to_s
    Dictionary.reset!
    Dictionary.with_db do |db|
      db.execute("INSERT INTO lemmas (lang, lemma, pos, glosses) VALUES ('en', 'mouse', 'noun', ?)",
        [ [ "a small rodent", "a pointing device" ].to_json ])
      db.execute("INSERT INTO lemma_forms (lang, surface, lemma) VALUES ('en', 'mice', 'mouse')")
    end
  end

  after(:context) do
    ENV.delete("DICTIONARY_DB")
    Dictionary.reset!
    FileUtils.rm_f([ "", "-wal", "-shm" ].map { |suffix| "#{dictionary}#{suffix}" })
  end

  def lookup(word, at: evening, **fields)
    { word: word, at: at, title: "The Salt Road", authors: "Author, Ada", usage: "Here is #{word}." }.merge(fields)
  end

  def open_book(user, book: self.book, device: self.device, at: evening - 1.day)
    create(:reading_state, book: book, device: device, user: user, content_mtime: at)
  end

  def upload(*lookups) = send_file(VocabularyFixture.build(*lookups))

  def send_file(bytes, headers: self.headers)
    perform_enqueued_jobs(only: SettleKindleLookupsJob) do
      put "/api/v1/vocabulary", headers: headers, params: bytes
    end
    response.parsed_body
  end

  def report
    perform_enqueued_jobs(only: SettleKindleLookupsJob) do
      post "/api/v1/device/status", headers: headers.merge("CONTENT_TYPE" => "application/json"), params: "{}"
    end
    expect(response).to have_http_status(:ok)
  end

  def waiting = KindleLookup.waiting.pluck(:word)

  def bookmark(user, at:, book: self.book, device: self.device)
    ReadingSample.create!(book: book, device: device, user: user, sampled_at: at, progress_percent: 10, source: "kindle")
  end

  it "requires a token" do
    put "/api/v1/vocabulary", headers: headers.except("X-Api-Token"), params: VocabularyFixture.build(lookup("mice"))

    expect(response).to have_http_status(:unauthorized)
    expect(KindleLookup.count).to eq(0)
  end

  it "is named in the manifest" do
    get "/api/v1/manifest", headers: headers

    expect(response.parsed_body["vocabulary_url"]).to eq("/api/v1/vocabulary")
  end

  describe "a book only one reader has open on that Kindle" do
    before { open_book(serena) }

    it "puts the lookup in the reader's notebook under its lemma, with the gloss and the sentence" do
      expect(upload(lookup("mice"))).to eq("new" => 1, "waiting" => 1)

      expect(response).to have_http_status(:ok)
      expect(serena.vocab_entries.sole).to have_attributes(word: "mice", lemma: "mouse", lang: "en", book: book,
        gloss: "a small rodent", context: "Here is mice.", looked_up_at: evening)
    end

    it "takes each lookup once, and only the new one of a longer list" do
      upload(lookup("mice"))
      expect(upload(lookup("mice"))).to eq("new" => 0, "waiting" => 0)
      expect(upload(lookup("mice"), lookup("salt"))).to eq("new" => 1, "waiting" => 1)

      expect(serena.vocab_entries.pluck(:word)).to contain_exactly("mice", "salt")
    end

    it "keeps a word the dictionary does not know, without a gloss" do
      upload(lookup("Zibaldone,"))

      expect(serena.vocab_entries.sole).to have_attributes(word: "Zibaldone,", lemma: "zibaldone", gloss: nil)
    end

    it "leaves a language without a notebook alone, for good" do
      expect(upload(lookup("Schatten", lang: "de"))).to eq("new" => 1, "waiting" => 0)
      expect(upload(lookup("Schatten", lang: "de"))).to eq("new" => 0, "waiting" => 0)
      expect(VocabEntry.count).to eq(0)
    end

    it "takes the language from the word's id, and a regional one for the language" do
      send_file(VocabularyFixture.database(
        "CREATE TABLE WORDS (id TEXT, word TEXT); CREATE TABLE BOOK_INFO (id TEXT, title TEXT);" \
        "CREATE TABLE LOOKUPS (id TEXT, word_key TEXT, book_key TEXT, timestamp INTEGER);" \
        "INSERT INTO WORDS VALUES ('en-GB:mice', 'mice'); INSERT INTO BOOK_INFO VALUES ('b', 'The Salt Road');" \
        "INSERT INTO LOOKUPS VALUES ('1', 'en-GB:mice', 'b', #{evening.to_i * 1000});"
      ))

      expect(serena.vocab_entries.sole).to have_attributes(lemma: "mouse", lang: "en", context: nil)
    end

    describe "a word that is in the notebook already" do
      let!(:entry) do
        VocabEntry.upsert_lookup(user: serena, word: "mouse", lemma: "mouse", lang: "en", book_id: book.id,
          context: "A mouse on the website.", gloss: "my own gloss", looked_up_at: evening)
      end

      it "keeps its gloss and takes the sentence of a later lookup" do
        upload(lookup("mice", at: evening + 1.hour))

        expect(entry.reload).to have_attributes(gloss: "my own gloss", word: "mice", context: "Here is mice.",
          looked_up_at: evening + 1.hour)
        expect(VocabEntry.count).to eq(1)
      end

      it "keeps its sentence too when the lookup was earlier" do
        upload(lookup("mice", at: evening - 1.hour))

        expect(entry.reload).to have_attributes(gloss: "my own gloss", word: "mouse", context: "A mouse on the website.",
          looked_up_at: evening)
      end
    end

    it "does not bring a removed word back, until it is looked up again" do
      upload(lookup("mice"))
      serena.vocab_entries.sole.destroy!

      upload(lookup("mice"), lookup("salt"))
      expect(serena.vocab_entries.pluck(:lemma)).to eq([ "salt" ])

      upload(lookup("mice"), lookup("mice", at: evening + 1.day, position: 7), lookup("salt"))
      expect(serena.vocab_entries.pluck(:lemma)).to contain_exactly("mouse", "salt")
    end

    it "takes a word looked up again at the same place, which has the same id" do
      upload(lookup("mice"))
      serena.vocab_entries.sole.destroy!

      expect(upload(lookup("mice", at: evening + 1.day))).to eq("new" => 1, "waiting" => 1)
      expect(serena.vocab_entries.sole.looked_up_at).to eq(evening + 1.day)
      expect(upload(lookup("mice", at: evening + 1.day))).to eq("new" => 0, "waiting" => 0)
    end

    it "cuts a time that has not come yet, and takes it for one lookup all the same" do
      list = lookup("mice", at: 3.years.from_now.change(usec: 0))
      came = Time.current
      upload(list)

      travel_to(2.days.from_now) do
        expect(upload(list)).to include("new" => 0)
        expect(serena.vocab_entries.sole.looked_up_at).to be_within(1.minute).of(came)
      end
    end

    it "takes all of a long list, in portions" do
      stub_const("Library::Vocabulary::PORTION", 2)

      upload(lookup("one"), lookup("two"), lookup("three"))

      expect(serena.vocab_entries.count).to eq(3)
      expect(waiting).to be_empty
    end

    it "keeps no sentence beside the notebook's once the word is settled" do
      upload(lookup("mice"), lookup("Schatten", lang: "de"), lookup("salt", title: "A Book of the Shop"))
      expect(KindleLookup.where.not(passage: nil).pluck(:word)).to eq([ "salt" ])

      travel_to(61.days.from_now) { report }
      expect(KindleLookup.where.not(passage: nil)).to be_empty
    end
  end

  describe "whose word it is" do
    let!(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }

    def share_the_book
      [ serena, elmer ].each { |reader| open_book(reader) }
    end

    it "is the reader's whose bookmark moved next, for two readers of one book" do
      share_the_book
      bookmark(elmer, at: evening - 1.minute)
      bookmark(serena, at: evening + 20.minutes)
      bookmark(elmer, at: evening + 2.hours)

      upload(lookup("mice"), lookup("salt", at: evening + 1.hour))

      expect(serena.vocab_entries.pluck(:word)).to eq([ "mice" ])
      expect(elmer.vocab_entries.pluck(:word)).to eq([ "salt" ])
    end

    it "is not told by a bookmark of more than a day later, of another book or of another Kindle" do
      share_the_book
      bookmark(serena, at: evening + 25.hours)
      bookmark(serena, at: evening + 1.minute, book: create(:book))
      bookmark(serena, at: evening + 1.minute, device: create(:device))

      upload(lookup("mice"))

      expect(waiting).to eq([ "mice" ])
      expect(VocabEntry.count).to eq(0)
    end

    it "is told by a bookmark of the same second, which is all a sidecar says of the time" do
      share_the_book
      bookmark(elmer, at: evening)

      upload(lookup("mice", at: evening + 0.4))

      expect(elmer.vocab_entries.count).to eq(1)
    end

    it "is told by a bookmark that did not move, when no page was turned" do
      open_book(elmer, at: evening + 2.minutes)
      open_book(serena)
      bookmark(serena, at: evening + 3.hours)

      upload(lookup("mice"))

      expect(elmer.vocab_entries.count).to eq(1)
      expect(serena.vocab_entries).to be_empty
    end

    it "waits when both had the book after a while: a Kindle offline knows only the last time of each" do
      share_the_book
      bookmark(serena, at: evening + 5.hours)
      bookmark(elmer, at: evening + 12.hours)

      upload(lookup("mice"))

      expect(waiting).to eq([ "mice" ])
    end

    it "is the reader's who came back after a while, when nobody else had the book" do
      share_the_book
      bookmark(elmer, at: evening + 5.hours)
      bookmark(elmer, at: evening + 12.hours)

      upload(lookup("mice"))

      expect(elmer.vocab_entries.count).to eq(1)
    end

    it "is not the only reader's from before the first bookmark Folio knows, but is from then on" do
      open_book(serena)
      bookmark(serena, at: evening - 1.day)

      upload(lookup("salt", at: evening - 3.years), lookup("mice"))

      expect(serena.vocab_entries.pluck(:word)).to eq([ "mice" ])
      expect(waiting).to eq([ "salt" ])
    end

    it "is not the only reader's from before a bookmark that left no sample" do
      open_book(serena)

      upload(lookup("salt", at: evening - 3.years), lookup("mice"))

      expect(serena.vocab_entries.pluck(:word)).to eq([ "mice" ])
      expect(waiting).to eq([ "salt" ])
    end

    it "is found in a book that is just being sent to the Kindle again" do
      Delivery.sole.update!(delivered_at: nil)
      open_book(serena)

      upload(lookup("mice"))

      expect(serena.vocab_entries.sole.book).to eq(book)
    end

    it "is each reader's own at one place in the book, one after the other" do
      share_the_book
      bookmark(serena, at: evening + 5.minutes)
      bookmark(elmer, at: evening + 2.days + 5.minutes)

      upload(lookup("mice"))
      upload(lookup("mice", at: evening + 2.days))

      expect([ serena, elmer ].map { |reader| reader.vocab_entries.pluck(:word) }).to eq([ [ "mice" ], [ "mice" ] ])
    end

    it "is nobody else's when its reader is deleted" do
      Delivery.sole.update!(owner: serena)
      share_the_book
      bookmark(elmer, at: evening + 5.minutes)
      upload(lookup("mice"))
      expect(elmer.vocab_entries.count).to eq(1)

      elmer.reload.destroy!

      expect(upload(lookup("mice"))).to eq("new" => 0, "waiting" => 0)
      expect(VocabEntry.count).to eq(0)
    end

    describe "with two Kindles, whose lists name one place alike" do
      let(:other) { create(:device) }
      let(:other_headers) { headers.merge("X-Api-Token" => other.raw_token) }

      before do
        create(:delivery, :delivered, book: book, device: other)
        open_book(serena)
        open_book(elmer, device: other)
      end

      it "is taken from each" do
        upload(lookup("mice"))
        send_file(VocabularyFixture.build(lookup("mice")), headers: other_headers)

        expect(serena.vocab_entries.count).to eq(1)
        expect(elmer.vocab_entries.count).to eq(1)
      end

      it "is never told by the readers of the other one" do
        put "/api/v1/vocabulary", headers: other_headers, params: VocabularyFixture.build(lookup("mice"))

        Library::Vocabulary.settle(device)

        expect(waiting).to eq([ "mice" ])
        expect(VocabEntry.count).to eq(0)
      end
    end

    describe "with two books of that title" do
      let!(:copy) { create(:book, title: "The Salt Road", author: "Ada Author") }

      it "is for the one that was sent to the Kindle" do
        Delivery.sole.update!(book: copy)
        open_book(serena, book: copy)

        upload(lookup("mice"))

        expect(serena.vocab_entries.sole.book).to eq(copy)
      end

      it "waits when both were, unless the author tells which" do
        create(:delivery, :delivered, book: copy, device: device)
        open_book(serena)
        open_book(elmer, book: copy)
        bookmark(elmer, at: evening + 5.minutes, book: copy)
        upload(lookup("mice"))
        expect(waiting).to eq([ "mice" ])

        book.update!(author: "Somebody Else")
        report
        expect(elmer.vocab_entries.sole.book).to eq(copy)
      end
    end

    it "is told again at a later upload, once the bookmark is there" do
      share_the_book
      upload(lookup("mice"))
      bookmark(elmer, at: evening + 10.minutes)

      expect(upload(lookup("mice"))).to eq("new" => 0, "waiting" => 1)
      expect(elmer.vocab_entries.sole).to have_attributes(lemma: "mouse", looked_up_at: evening)
    end

    describe "in a book only somebody else has a bookmark in so far" do
      let(:now) { Time.current.change(usec: 0) }

      before { open_book(serena) }

      it "waits for the bookmark of the one who has just begun it, and is theirs" do
        upload(lookup("mice", at: now - 1.hour))
        expect(waiting).to eq([ "mice" ])

        open_book(elmer, at: now - 30.minutes)
        bookmark(elmer, at: now - 30.minutes)

        report

        expect(waiting).to be_empty
        expect(elmer.vocab_entries.pluck(:word)).to eq([ "mice" ])
        expect(serena.vocab_entries).to be_empty
      end

      it "is the only reader's when a day has brought no other bookmark" do
        upload(lookup("mice", at: now - 1.hour))

        travel_to(now + 1.day) { report }
        expect(serena.vocab_entries.count).to eq(1)
      end
    end

    describe "is asked again after a pass of the Kindle" do
      it "without another word looked up, once the bookmark is there" do
        share_the_book
        upload(lookup("mice"))
        report
        expect(VocabEntry.count).to eq(0)

        bookmark(elmer, at: evening + 10.minutes)
        report

        expect(elmer.vocab_entries.sole).to have_attributes(lemma: "mouse", looked_up_at: evening)
        expect(serena.vocab_entries).to be_empty
      end

      it "only on the Kindle that has a word waiting" do
        share_the_book
        upload(lookup("mice"))
        other = create(:device)

        expect { post "/api/v1/device/status", headers: { "X-Api-Token" => other.raw_token } }
          .not_to have_enqueued_job(SettleKindleLookupsJob)
        expect { post "/api/v1/device/status", headers: { "X-Api-Token" => device.raw_token } }
          .to have_enqueued_job(SettleKindleLookupsJob).with(device.id)
      end
    end

    it "waits for a book Folio does not have, until it has it" do
      book.update!(title: "Another Road")
      open_book(serena)
      upload(lookup("mice"))
      expect(waiting).to eq([ "mice" ])

      book.update!(title: "The Salt Road")
      report
      expect(serena.vocab_entries.sole.book).to eq(book)
    end

    it "is asked for no longer than 60 days, also of a word looked up long before it came" do
      upload(lookup("mice", title: "A Book of the Shop"))
      travel_to(59.days.from_now) { report }
      expect(waiting).to eq([ "mice" ])

      travel_to(61.days.from_now) do
        report
        expect(waiting).to be_empty
        expect { post "/api/v1/device/status", headers: { "X-Api-Token" => device.raw_token } }
          .not_to have_enqueued_job(SettleKindleLookupsJob)
        expect(upload(lookup("mice", title: "A Book of the Shop"))).to eq("new" => 0, "waiting" => 0)
      end
    end

    it "is decided after the bookmarks that came in the same pass" do
      open_book(serena)

      put "/api/v1/vocabulary", headers: headers, params: VocabularyFixture.build(lookup("mice"))
      expect(response.parsed_body).to eq("new" => 1, "waiting" => 1)
      expect(VocabEntry.count).to eq(0)

      open_book(elmer)
      bookmark(elmer, at: evening + 10.minutes)
      perform_enqueued_jobs(only: SettleKindleLookupsJob)

      expect(elmer.vocab_entries.count).to eq(1)
      expect(serena.vocab_entries).to be_empty
    end

    it "waits when somebody without a name has a bookmark beside the only reader's" do
      open_book(serena)
      open_book(nil)

      upload(lookup("mice"))

      expect(waiting).to eq([ "mice" ])
    end

    it "is the owner's of the book on that Kindle, for a bookmark without a name" do
      Delivery.sole.update!(owner: elmer)
      open_book(nil)

      upload(lookup("mice"))

      expect(elmer.vocab_entries.count).to eq(1)
    end
  end

  describe "a file that is not to be trusted" do
    before { open_book(serena) }

    def expect_refused(bytes)
      send_file(bytes)
      expect(response).to have_http_status(:unprocessable_content)
      expect(KindleLookup.count).to eq(0)
    end

    it "is refused when it is not a SQLite file, or half of one" do
      expect_refused("not a database at all")
      expect_refused("")
      expect_refused(VocabularyFixture.build(lookup("mice")).first(9_000))
    end

    it "is refused when it is another database" do
      expect_refused(VocabularyFixture.database("CREATE TABLE notes (id TEXT);"))
      expect_refused(VocabularyFixture.database(VocabularyFixture::SCHEMA.sub("word_key TEXT, ", "")))
    end

    it "is refused when a table is a view, a virtual table or computes a column" do
      schema = VocabularyFixture::SCHEMA.sub("CREATE TABLE LOOKUPS", "CREATE TABLE OTHER")
      expect_refused(VocabularyFixture.database("#{schema} CREATE VIEW LOOKUPS AS SELECT * FROM OTHER;"))
      expect_refused(VocabularyFixture.database("#{schema} CREATE VIRTUAL TABLE LOOKUPS USING fts5(id, word_key, book_key, timestamp);"))
      expect_refused(VocabularyFixture.database(
        VocabularyFixture::SCHEMA.sub("usage TEXT", "usage TEXT AS (hex(zeroblob(400000000)))")
      ))
    end

    it "is refused when a page of it is damaged, also where the lookups can still be read" do
      list = VocabularyFixture.build(lookup("mice"))
      # The count of loose bytes in the page of LOOKUPS, the fourth of the file.
      list.setbyte((3 * 4096) + 7, 40)

      expect_refused(list)
    end

    it "is refused when a column has a name that is no text" do
      expect_refused(VocabularyFixture.database(
        VocabularyFixture::SCHEMA.sub("word_key TEXT, ", "zz TEXT, ") + "PRAGMA writable_schema=ON;" \
        "UPDATE sqlite_schema SET sql = replace(sql, 'zz', CAST(x'22ff22' AS TEXT)) WHERE name = 'LOOKUPS';"
      ))
    end

    it "is refused when it takes too long to read" do
      stub_const("Library::VocabularyFile::STATEMENT_TIMEOUT_MS", 50)

      expect_refused(VocabularyFixture.database(
        VocabularyFixture::SCHEMA.gsub(" PRIMARY KEY NOT NULL", "") +
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)" \
        "INSERT INTO WORDS (id, word) SELECT 'en:a', 'a' FROM n;" \
        "INSERT INTO LOOKUPS (id, word_key, timestamp) SELECT rowid, 'en:a', rowid FROM WORDS;"
      ))
    end

    it "has its views left alone, however they are nested" do
      columns = 1000.times.map { |n| "c#{n}" }.join(", ")
      views = 8.times.map { |n| "CREATE VIEW v#{n + 1} AS SELECT x.* FROM v#{n} x, v#{n} y;" }.join
      started = Process.clock_gettime(Process::CLOCK_MONOTONIC)

      send_file(VocabularyFixture.database(
        "#{VocabularyFixture::SCHEMA} CREATE TABLE w (#{columns}); CREATE VIEW v0 AS SELECT * FROM w; #{views}"
      ))

      expect(response).to have_http_status(:ok)
      expect(Process.clock_gettime(Process::CLOCK_MONOTONIC) - started).to be < 5
    end

    it "has its own checks left alone" do
      send_file(VocabularyFixture.database(
        VocabularyFixture::SCHEMA.sub("usage TEXT", "usage TEXT CHECK (usage = 'never')") +
        "PRAGMA ignore_check_constraints=ON; INSERT INTO WORDS (id, word) VALUES ('en:mice', 'mice');" \
        "INSERT INTO BOOK_INFO (id, title) VALUES ('b', 'The Salt Road');" \
        "INSERT INTO LOOKUPS (id, word_key, book_key, usage, timestamp) VALUES ('1', 'en:mice', 'b', 'Mice.', #{evening.to_i * 1000});"
      ))

      expect(serena.vocab_entries.sole.context).to eq("Mice.")
    end

    it "is read in WAL mode too, and nothing is written beside it" do
      Dir.mktmpdir do |dir|
        path = File.join(dir, "vocab.db")
        SQLite3::Database.open(path) { |db| db.execute("PRAGMA journal_mode=WAL"); db.execute_batch(VocabularyFixture::SCHEMA) }

        expect(Library::VocabularyFile.read(path)).to eq([])
        expect(Dir.children(dir)).to eq([ "vocab.db" ])
      end
    end

    it "has its strings cut, and a word or an id of an absurd length left out" do
      upload(lookup("mice", usage: "a" * 3_000_000), lookup("b" * 200_000), lookup("salt", id: "c" * 200_000))

      expect(response).to have_http_status(:ok)
      expect(serena.vocab_entries.sole).to have_attributes(word: "mice", context: "a" * Library::VocabularyFile::MAX_PASSAGE)
    end

    it "is read as text whatever bytes it holds" do
      upload(lookup("mice", usage: SQLite3::Blob.new("caf\xE9 mice".b)), lookup("\n"), lookup("\0"))

      expect(serena.vocab_entries.sole.context).to eq("caf\uFFFD mice")
    end

    it "has no more than its newest lookups read" do
      stub_const("Library::VocabularyFile::MAX_ROWS", 2)

      upload(lookup("one", at: evening - 2.days), lookup("two", at: evening - 1.day), lookup("three"))

      expect(serena.vocab_entries.pluck(:word)).to contain_exactly("two", "three")
    end

    it "is refused over 10 MB" do
      send_file("a" * (10.megabytes + 1))

      expect(response).to have_http_status(:content_too_large)
    end
  end

  it "keeps no copy of the file, taken or refused" do
    kept = []
    allow(Dir).to receive(:mktmpdir).and_wrap_original do |original, *args, &block|
      original.call(*args) { |dir| kept << dir; block.call(dir) }
    end
    list = VocabularyFixture.build(lookup("mice"))
    kept.clear

    send_file(list)
    send_file("not a database at all")

    expect(kept.size).to eq(2)
    expect(kept.select { |dir| File.exist?(dir) }).to be_empty
    expect(Library.base_root.glob("**/*vocab*")).to be_empty
  end
end
