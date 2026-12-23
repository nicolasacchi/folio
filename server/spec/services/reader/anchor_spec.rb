require "rails_helper"

RSpec.describe Reader::Anchor do
  # A small multi-paragraph MOBI6 text with: HTML entities (&quot; &amp;
  # &#39;), a repeated phrase with divergent continuations (for
  # disambiguation), a multibyte UTF-8 character (café), and two last
  # sentences the page on the website spells differently.
  let(:sentences) do
    [
      %(It was the best of times, it was the &quot;worst&quot; of times.),
      %(Alice said &amp; smiled at the café by the riverside, near an old oak.),
      %(Later, Alice said &amp; smiled at the café by the seashore, far from that oak.),
      %(It was a wonderful afternoon by the old bridge, quite unlike any other day.),
      %(It&#39;s a lovely afternoon, isn&#39;t it?)
    ]
  end
  let(:raw_html) { "<html><body>\n" + sentences.map { |s| "<p>#{s}</p>\n" }.join + "</body></html>" }
  let(:book_file) { build_mobi_book_file(raw_html) }
  let(:raw) { Library::Mobi.raw_text(book_file.absolute_path) }

  def build_mobi_book_file(text)
    book_file = create(:book_file, format: "mobi", path: "#{SecureRandom.hex(4)}/anchor.mobi")
    MobiFixture.write_with_text(book_file.absolute_path, compression: Library::Mobi::COMPRESSION_NONE,
      text_length: text.b.bytesize, text_records: [ text.b ])
    # Reader::Anchor's disk cache is keyed by book_file.sha256 — the
    # factory's sequence-generated sha256 is deterministic per-process (not
    # tied to the real bytes just written above), so across separate rspec
    # runs it can collide with a stale tmp/cache/reader_anchor entry left by
    # a *different* book from an earlier run, silently serving wrong cached
    # text. Matches the :epub_fixture factory trait's own fix for the same
    # issue.
    book_file.update!(size: File.size(book_file.absolute_path), sha256: Library.sha256(book_file.absolute_path))
    book_file
  end

  describe "offset -> snippet -> locate round trip" do
    it "lands within a few bytes of the original offset" do
      offset = raw.index("Alice said")

      snippet = described_class.snippet_at(book_file, offset)
      expect(snippet[:exact]).to start_with("Alice said & smiled")

      located = described_class.locate(book_file, snippet[:exact], before: snippet[:before], after: snippet[:after])
      expect(located).to be_within(5).of(offset)
    end

    it "decodes entities into the snippet text" do
      offset = raw.index(%(&quot;worst&quot;))
      snippet = described_class.snippet_at(book_file, offset)

      expect(snippet[:exact]).to include(%("worst"))
    end
  end

  describe "EOF and mid-tag offsets" do
    it "clamps an offset past EOF to the end of the text" do
      near_end = described_class.snippet_at(book_file, raw.bytesize - 1)
      way_past = described_class.snippet_at(book_file, raw.bytesize + 10_000)

      expect(way_past).to eq(near_end)
    end

    it "maps an offset landing inside a tag to the nearest following text" do
      tag_start = raw.index("<p>Alice said")
      inside_tag_offset = tag_start + 2 # the '>' byte of "<p>", still inside the tag span

      snippet = described_class.snippet_at(book_file, inside_tag_offset)
      expect(snippet[:exact]).to start_with("Alice")
    end
  end

  describe "multiple-occurrence disambiguation" do
    it "picks the occurrence whose context matches the given after text" do
      first_offset = raw.index("Alice said")
      second_offset = raw.index("Alice said", first_offset + 1)
      expect(second_offset).not_to eq(first_offset)

      query = "Alice said & smiled at the café by the"

      located_first = described_class.locate(book_file, query, after: "riverside")
      located_second = described_class.locate(book_file, query, after: "seashore")

      expect(located_first).to eq(first_offset)
      expect(located_second).to eq(second_offset)
    end

    it "does not guess when two passages fit equally" do
      refrain = "And so it went on, day after day, until the bell rang."
      twice = build_mobi_book_file("<p>Before.</p><p>#{refrain}</p><p>After.</p>" * 2)

      expect(described_class.locate(twice, refrain)).to be_nil
      expect(described_class.locate(twice, refrain, before: "Before.", after: "After.")).to be_nil
    end
  end

  describe "a page whose text is not the Kindle's letter for letter" do
    it "finds it by the pieces that are, when a word in the middle differs" do
      page = "It was a wonderful afternoon by teh old bridge, quite unlike any other day."

      expect(described_class.locate(book_file, page, after: "It's a lovely afternoon, isn't it?"))
        .to eq(raw.index("It was a wonderful afternoon"))
    end

    it "finds a passage across a paragraph break the EPUB writes without a space" do
      expect(described_class.locate(book_file, "near an old oak.Later, Alice said"))
        .to eq(raw.index("near an old oak"))
    end

    it "finds it whatever the spaces, soft hyphens, and way of writing an accent" do
      accents = build_mobi_book_file("<p>Era gi&agrave; tardi.</p><p>Il caffe\u0300 di fronte&nbsp;&nbsp;chiudeva.</p>")
      stored = Library::Mobi.raw_text(accents.absolute_path)

      expect(described_class.locate(accents, "Il caff\u00E8 di fron\u00ADte chiudeva")).to eq(stored.index("Il caffe"))
    end

    it "tolerates smart-quote differences" do
      smart_quote_query = "It’s a lovely afternoon, isn’t it?"
      expected = raw.index("It&#39;s a lovely afternoon")

      expect(described_class.locate(book_file, smart_quote_query)).to eq(expected)
    end

    it "returns nil when nothing is close enough" do
      expect(described_class.locate(book_file, "this text does not appear anywhere in the book at all")).to be_nil
    end
  end

  describe "the file and the half the Kindle reads" do
    let(:book) { create(:book) }
    let(:kf8) { novel }
    let(:mobi6) { "<html><head><guide></guide></head><body>#{novel.gsub(/<p[^>]*>/, '<p width="1em" align="justify">')}</body></html>" }
    let(:passage) { page_at(120)["exact"] }

    it "finds the page in the KF8 half of a joint file whose MOBI6 half differs" do
      joint = kindle_text_file(book, kf8: kf8, mobi6: mobi6)
      expect(offset_of(mobi6, 120)).to be > offset_of(kf8, 120) + 1000

      expect(described_class.locate(joint, passage, half: :kf8)).to eq(offset_of(kf8, 120))
      expect(described_class.locate(joint, passage, half: :mobi6)).to eq(offset_of(mobi6, 120))
      # Told nothing, the half the Kindle's reader opens.
      expect(described_class.locate(joint, passage)).to eq(offset_of(kf8, 120))
      expect(described_class.snippet_at(joint, offset_of(kf8, 120), half: :kf8)[:exact]).to start_with("Paragraph 120 began")
    end

    it "looks in the copy the Kindle was given, not in the file it was made from" do
      file = kindle_text_file(book, kf8: mobi6)
      copy = Library::KindlePrep.root.join("#{book.public_id}.mobi")
      MobiFixture.write_with_halves(copy, kf8: kf8, mobi6: mobi6)
      file.update!(prepared_path: copy.relative_path_from(Library.base_root).to_s, prepared_sha256: Library.sha256(copy),
                   prepared_source_sha256: file.sha256)

      expect(described_class.locate(file, passage, half: :kf8)).to eq(offset_of(kf8, 120))
    end
  end

  describe "disk cache" do
    it "caches the offset map on disk, keyed by the book_file's sha256, and reuses it" do
      cache_path = described_class.cache_path(book_file.sha256)
      FileUtils.rm_f(cache_path)

      expect(Library::Mobi).to receive(:raw_text).once.and_call_original

      2.times { described_class.snippet_at(book_file, 0) }

      expect(File).to exist(cache_path)
    end

    it "finds the same places from the stored map as from the book" do
      page = "smiled at the café by the seashore"
      looks = Array.new(2) { [ described_class.locate(book_file, page), described_class.snippet_at(book_file, raw.index("Alice")) ] }

      expect(looks.first.first).to eq(raw.index("smiled at the caf\u00E9 by the seashore".b))
      expect(looks.last).to eq(looks.first)
    end

    it "builds the map again when the stored one cannot be read" do
      cache_path = described_class.cache_path(book_file.sha256)
      expected = described_class.locate(book_file, "quite unlike any other day")
      whole = File.binread(cache_path)

      [ "", "not a map of any book", whole[0...-1] ].each do |damaged|
        File.binwrite(cache_path, damaged)

        expect(described_class.locate(book_file, "quite unlike any other day")).to eq(expected)
        expect(File.binread(cache_path)).to eq(whole)
      end
    end
  end
end
