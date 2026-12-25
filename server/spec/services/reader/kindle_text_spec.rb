require "rails_helper"

RSpec.describe Reader::KindleText do
  include ActiveSupport::Testing::TimeHelpers

  let(:book) { create(:book) }

  # A book whose paragraphs share no words but the small ones, as a real one's.
  def paragraphs(count = 60)
    words = %w[harbour lantern quarrel winter letter bridge orchard signal kitchen thunder ladder captain ribbon
               mirror garden whistle blanket compass market shadow velvet engine pocket saddle]
    random = Random.new(7)
    Array.new(count) do |number|
      "Elmer #{number} said: “#{Array.new(18) { words.sample(random: random) }.join(" ")}, #{number * 37}.” And then he left."
    end
  end

  def markup(list) = "<html><body>#{list.map { |text| "<p class=\"calibre1\">#{text}</p>" }.join}</body></html>"

  # The text of a version, straight from its markup.
  def version(list)
    raw = list.is_a?(String) ? list : markup(list)
    described_class.new(Digest::SHA256.hexdigest("#{raw}#{SecureRandom.hex}"), nil, raw.bytesize) { raw.b }
  end

  def at(list, words) = markup(list).b.index(words.b) || raise("no #{words}")

  # What a reader sees from an offset on.
  def seen(list, offset) = markup(list).b.byteslice(offset, 60).force_encoding("UTF-8").scrub("")

  let(:old) { paragraphs }
  let(:here) { at(old, "Elmer 30 said") }

  def move(new, offset = here) = version(old).move_offset(offset, to: version(new))

  describe "#sentence" do
    it "has a word once when the place is inside it" do
      whole = [ "Elmer 30 said: “", old[30][/“(\w+)/, 1] ]

      [ 0, 1, 3 ].each do |letters|
        from = at(old, old[30]) + whole.first.bytesize + letters
        expect(version(old).sentence(from, from + 1)).to eq(whole)
      end
    end
  end

  describe "#move_offset" do
    it "stays on the sentence when a paragraph is added before it" do
      new = old.dup.insert(10, "Serena wrote a new paragraph.").insert(20, "Egon added another one.")

      place = move(new)

      expect(place.how).to eq("same")
      expect(place.at).to eq(at(new, "Elmer 30 said"))
    end

    it "stays on the sentence when the new paragraph right before it begins with the same words" do
      new = old.dup.insert(30, "Elmer 30 said nothing at all.")

      expect(move(new).at).to eq(at(new, "Elmer 30 said: "))
    end

    it "does not move at all before the first change" do
      new = old.dup.insert(40, "Serena wrote a new paragraph.")

      expect(move(new)).to have_attributes(at: here, how: "same")
    end

    it "opens where the sentence was when the sentence itself is written anew" do
      new = old.dup.insert(5, "Serena wrote a new paragraph.")
      new[31] = "Completely other words stand here now, and more of them than there were before in this place."

      place = move(new)

      expect(place.how).to eq("near")
      expect(place.at).to eq(at(new, "Completely other words"))
    end

    it "is exact when only a word further on in the sentence changed" do
      new = old.dup.insert(5, "Serena wrote a new paragraph.")
      new[31] = new[31].sub("said: “", "said, without “")

      expect(move(new).at).to eq(at(new, "Elmer 30 said, without"))
    end

    it "opens at what follows when the chapter is gone" do
      new = old[0...20] + old[40..]

      place = move(new)

      expect(place.how).to eq("near")
      expect(seen(new, place.at)).to start_with("Elmer 40 said")
    end

    it "follows a chapter to its new place" do
      new = old[25...40] + old[0...25] + old[40..]

      expect(move(new)).to have_attributes(at: at(new, "Elmer 30 said"), how: "same")
    end

    it "goes by the share when nothing of the text is left" do
      new = Array.new(40) { |n| "Tutto nuovo #{Digest::SHA256.hexdigest(n.to_s)}." }

      place = move(new)

      expect(place.how).to eq("share")
      expect(place.at.to_f / markup(new).bytesize).to be_within(0.001).of(here.to_f / markup(old).bytesize)
    end

    it "finds the right one of many paragraphs that differ in a number only" do
      before = novel
      after = before.sub("<p class=\"calibre1\">Paragraph 50 ", "<p class=\"calibre1\">Paragraph fifty began here.</p>\\0")
                    .sub("Paragraph 150 began with rain", "Paragraph 150 began with a storm")
      from = version(before)
      to = version(after)

      [ 3, 49, 50, 120, 199 ].each do |number|
        expect(from.move_offset(offset_of(before, number), to: to)).to have_attributes(at: offset_of(after, number), how: "same")
      end
      expect(from.move_offset(offset_of(before, 150), to: to).at).to eq(offset_of(after, 150))
    end

    it "takes any offset: in a tag, in the last words, past the end" do
      new = old.dup.insert(10, "Serena wrote a new paragraph.")
      size = markup(old).bytesize

      expect(move(new, here - 5).at).to eq(at(new, "Elmer 30 said"))
      expect(seen(new, move(new, size + 5000).at)).to start_with(/\S/)
      expect(move(new, 0).at).to eq(at(new, "Elmer 0 said"))
    end

    it "answers thousands of offsets of a long book in a moment" do
      long = Array.new(3000) { |n| "#{Digest::SHA256.hexdigest(n.to_s).scan(/.{6}/).join(" ")} e così via, sempre avanti." }
      new = long.dup
      new.slice!(500, 200)
      new.insert(1500, "Serena wrote a new paragraph.")
      from = version(long)
      to = version(new)
      offsets = (0..from.length).step(from.length / 2000).to_a
      from.move_offset(0, to: to)

      started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
      offsets.each { |offset| from.move_offset(offset, to: to) }

      expect(Process.clock_gettime(Process::CLOCK_MONOTONIC) - started).to be < 5
    end
  end

  describe "#move_range" do
    # The words a range holds in a version.
    def words(list, range) = markup(list).b.byteslice(range.first...range.last).force_encoding("UTF-8")

    def range_of(list, text)
      start = at(list, text)
      [ start, start + text.bytesize ]
    end

    def moved(new, text) = version(old).move_range(*range_of(old, text), to: version(new))

    it "keeps the words, with the quotes and the full stop around them" do
      new = old.dup.insert(10, "Serena wrote a new paragraph.")
      quote = old[30][/“.*”/]

      expect(words(new, moved(new, quote))).to eq(quote)
      expect(words(new, moved(new, "And then he left.")))
        .to eq("And then he left.")
    end

    it "is nil when its words are gone, in a sentence or in a whole chapter" do
      new = old.dup
      new[30] = "Completely other words stand here now."

      expect(moved(new, old[30])).to be_nil
      expect(moved(old[0...20] + old[40..], old[30])).to be_nil
    end

    it "stays with a passage somebody changed a word in" do
      new = old.dup.insert(3, "Serena wrote a new paragraph.")
      new[31] = new[31].sub("he left", "he slowly left")

      expect(words(new, moved(new, old[30]))).to eq(new[31])
    end

    it "does not take one short word for another one like it" do
      from = [ *old[0..5], "It was a long night for Egon and for everybody he knew.", *old[6..] ]
      new = [ *old[0..5], "Nothing of the sort.", *old[6..12], "Egon came late.", *old[13..] ]
      start = at(from, "Egon and")

      expect(version(from).move_range(start, start + 4, to: version(new))).to be_nil
    end

    it "keeps the order of what it moves" do
      new = old.dup.insert(10, "Serena wrote a new paragraph.")
      new[25] = "Completely other words stand here now."
      from = version(old)
      to = version(new)
      kept = old.filter_map { |text| from.move_range(*range_of(old, text), to: to) }

      expect(kept.size).to eq(old.size - 1)
      expect(kept.flatten).to eq(kept.flatten.sort)
    end

    it "keeps a passage of signs alone, and is nil when the signs are gone" do
      from = [ *old[0..5], "→ …", *old[6..] ]
      new = from.dup.insert(3, "Serena wrote a new paragraph.")
      range = range_of(from, "→ …")

      expect(words(new, version(from).move_range(*range, to: version(new)))).to eq("→ …")
      expect(version(from).move_range(*range, to: version(new - [ "→ …" ]))).to be_nil
    end

    it "keeps a point a point" do
      new = old.dup.insert(10, "Serena wrote a new paragraph.")
      spot = at(new, "Elmer 30 said")

      expect(version(old).move_range(here, here, to: version(new))).to eq([ spot, spot ])
      expect(version(old).move_range(here, here, to: version(old[0...20] + old[40..]))).to be_nil
    end
  end

  describe "the words at an offset" do
    let(:text) { version("<html><body><h1>One</h1><p>The caf&#233; was “closed”.</p><p>Serena <i>w</i>aited.</p></body></html>") }
    let(:raw) { "<html><body><h1>One</h1><p>The caf&#233; was “closed”.</p><p>Serena <i>w</i>aited.</p></body></html>".b }

    it "gives whole words, and keeps two paragraphs apart" do
      expect(text.between(raw.index("fé".b) || raw.index("af&#"), raw.index("osed".b))).to eq("café was “closed")
      expect(text.between(raw.index("One"), raw.index("Serena") + 6)).to eq("One The café was “closed”. Serena")
      expect(text.between(raw.bytesize, raw.bytesize + 10)).to be_nil
    end

    it "gives what stands around it, and finds that again" do
      around = version(old).around(here)

      expect(around[:exact]).to start_with("Elmer 30 said: “")
      expect(around[:before]).to end_with("And then he left. ")
      expect(version(old).locate(around)).to eq(here)
      expect(version(old).share(here)).to be_within(0.0001).of(here.to_f / markup(old).bytesize)
    end
  end

  describe "the versions of a book" do
    let(:kindle) { create(:device) }
    let(:epub) { create(:book_file, :epub_fixture, book: book, sha256: "e" * 64) }
    let(:kept_files) { described_class.root.join(book.public_id).glob("*") }

    before { create(:delivery, book: book, device: kindle, delivered_at: 1.day.ago) }

    # What ebook-convert makes of the book from now on.
    def write_book(list)
      allow(Calibre).to receive_messages(available?: false)
      allow(Calibre).to receive(:convert) { |_source, target, **| MobiFixture.write_with_halves(target, kf8: markup(list), mobi6: markup(list)) }
      ConvertBookJob.perform_now(book.conversions.create!(book_file: epub, target_format: "mobi").id)
      PrepareKindleFileJob.perform_now(book.id)
      Book.find(book.id).kindle_file.delivery_sha256
    end

    def find(sha256 = nil, **) = described_class.find(Book.find(book.id), sha256, **)

    let(:second) { old.dup.insert(5, "Serena wrote a new paragraph.") }
    let(:third) { second.dup.insert(0, "Egon wrote an even newer one.") }

    it "has nothing extra for a book that was never replaced" do
      sha256 = write_book(old)

      expect(find(sha256).around(here)[:exact]).to start_with("Elmer 30 said")
      expect(find.sha256).to eq(sha256)
      expect(kept_files).to be_empty
    end

    it "has nothing extra for one that was replaced but never sent to a Kindle" do
      Delivery.delete_all
      write_book(old)
      write_book(second)

      expect(kept_files).to be_empty
    end

    it "still knows the first version after two replacements in a row" do
      first = write_book(old)
      middle = write_book(second)
      last = write_book(third)

      place = find(first).move_offset(here, to: find(last))
      expect(place).to have_attributes(at: at(third, "Elmer 30 said"), how: "same")
      expect(find(middle).move_offset(at(second, "Elmer 30 said"), to: find(last)).at).to eq(place.at)
      expect(find(first).length).to eq(markup(old).bytesize)
    end

    it "keeps the half an older Kindle reads too" do
      first = write_book(old)
      write_book(second)

      expect(find(first, half: :mobi6).around(here)[:exact]).to start_with("Elmer 30 said")
    end

    it "does not know a version of another book, one nobody had, or a name that is a path" do
      write_book(old)
      other = create(:book)
      file = kindle_text_file(other)

      expect(find(file.sha256)).to be_nil
      expect(find("a" * 64)).to be_nil
      expect(find("../../#{"a" * 58}")).to be_nil
    end

    it "keeps the newest versions, beside them every one that is still in use, and none for ever" do
      stub_const("#{described_class}::KEPT", 2)
      handed, read, marked = Array.new(3) { |n| write_book(old.dup.insert(n, "Version #{n} by Serena.")) }
      book.deliveries.sole.update!(delivered_sha256: handed)
      create(:reading_state, book: book, device: kindle, kindle_sha256: read)
      create(:annotation, book: book, device: kindle, position_start: 5, position_end: 9, kindle_sha256: marked)
      others = Array.new(5) { |n| write_book(old.dup.insert(n, "Version #{n} by Egon.")) }

      expect([ handed, read, marked, *others ].map { |sha256| find(sha256).present? })
        .to eq([ true, true, true, false, false, true, true, true ])

      travel described_class::KEPT_FOR + 1.day
      described_class.sweep
      expect(kept_files).to be_empty
      expect(find(others[-1])).to be_present
    end

    it "still knows what a Kindle got before it was away for thirty replacements" do
      first = write_book(old)
      file = Book.find(book.id).kindle_file
      # Two versions each, as the conversion and the copy prepared from it are.
      60.times do |n|
        described_class.keep(file, path: file.absolute_path, sha256: file.sha256)
        MobiFixture.write_with_halves(file.absolute_path, kf8: markup([ "Version #{n}.", *old.first(3) ]))
        file.update!(sha256: Library.sha256(file.absolute_path))
      end

      expect(find(first).around(here)[:exact]).to start_with("Elmer 30 said")
    end

    it "knows the prepared copy of one format after another format took its place" do
      # The copy is another file than the one it is made of.
      allow(Library::KindlePrep).to receive(:neutralize_store_identity!) { |path| File.open(path, "ab") { |io| io.write("copy") } }
      first = write_book(old)
      state = create(:reading_state, book: book, device: kindle)
      kindle_text_file(book, kf8: markup(second), mobi6: markup(second))

      PrepareKindleFileJob.perform_now(book.id)

      now = Book.find(book.id).kindle_file
      expect(now).to have_attributes(format: "azw3", prepared_fresh?: true)
      expect(find(first).move_offset(here, to: find(now.prepared_sha256)))
        .to have_attributes(at: at(second, "Elmer 30 said"), how: "same")
      expect(state.reload.kindle_sha256).to eq(first)
      expect(book.file_for("mobi")).to have_attributes(prepared_path: nil, prepared_sha256: nil)
    end

    it "takes a Kindle's places for places in its own file when it is another one that is made again" do
      file = kindle_text_file(book)
      create(:book_file, :on_disk, book: book, format: "epub", source: "converted")
      state = create(:reading_state, book: book, device: kindle)
      allow(Calibre).to receive(:convert) { |_source, target, **| File.write(target, "a new EPUB " * 30) }

      ConvertBookJob.perform_now(book.conversions.create!(book_file: file, target_format: "epub").id)

      expect(state.reload.kindle_sha256).to eq(file.sha256)
    end

    describe "while a file is replaced and its row does not say so yet" do
      let(:unique) { old.dup.insert(40, "Egon #{SecureRandom.hex(8)}.") }
      let!(:file) { kindle_text_file(book, kf8: markup(unique)) }
      let(:replaced) { -> { MobiFixture.write_with_halves(file.absolute_path, kf8: markup(second)) } }

      it "gives the old text for the old checksum" do
        described_class.keep(file, path: file.absolute_path, sha256: file.sha256)
        replaced.call

        expect(find(file.sha256).around(here)[:exact]).to start_with("Elmer 30 said")
      end

      it "gives nothing when the old text was not kept, and remembers no wrong one" do
        original = File.binread(file.absolute_path)
        replaced.call

        expect(find(file.sha256)).to be_nil
        Reader::Anchor.snippet_at(file, here)

        File.binwrite(file.absolute_path, original)
        expect(find(file.sha256).around(here)[:exact]).to start_with("Elmer 30 said")
        expect(Reader::Anchor.snippet_at(file, here)[:exact]).to start_with("Elmer 30 said")
      end
    end

    it "takes no words from a text it cannot read" do
      file = kindle_text_file(book)
      MobiFixture.make_unreadable(file.absolute_path)
      file.update!(sha256: Library.sha256(file.absolute_path))
      mark = create(:annotation, book: book, device: kindle, source: "sidecar", content: nil, position_start: 40, position_end: 90)

      described_class.settle(book, file.sha256)

      expect(find(file.sha256)).to be_nil
      expect(mark.reload).to have_attributes(content: nil, kindle_sha256: file.sha256)
    end

    it "is gone with the book" do
      write_book(old)
      write_book(second)
      expect(described_class.root.join(book.public_id)).to be_directory

      Book.find(book.id).destroy!

      expect(described_class.root.join(book.public_id)).not_to exist
    end

    it "keeps what counted in the present file with the version it was made in" do
      write_book(old)
      state = create(:reading_state, book: book, device: kindle)
      passage = old[30][/“.*”/]
      start = at(old, passage)
      mark = create(:annotation, book: book, device: kindle, source: "sidecar", content: nil,
                                 position_start: start, position_end: start + passage.bytesize)
      first = Book.find(book.id).kindle_file.delivery_sha256

      write_book(second)

      expect(state.reload.kindle_sha256).to eq(first)
      expect(mark.reload).to have_attributes(kindle_sha256: first, content: passage)
    end

    it "does not hold up a replacement when the old text cannot be kept" do
      write_book(old)
      allow(Zlib::GzipWriter).to receive(:open).and_raise(Errno::ENOSPC)

      expect(find(write_book(second)).around(at(second, "Elmer 30 said"))[:exact]).to start_with("Elmer 30 said")
    end
  end
end
