require "rails_helper"

RSpec.describe Library::Notes do
  include SidecarCapture

  let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
  let(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }
  let!(:book) { create(:book, title: "The Lighthouse Diary", import_key: SecureRandom.uuid) }
  let(:device) { create(:device) }
  let(:made) { Time.utc(2026, 12, 22, 13, 5, 50) }

  # As a request has it: the book is read afresh each time.
  def notes(reader = serena) = described_class.new(Book.find(book.id), reader).list
  def summary(reader = serena, of: book) = described_class.library(reader).find { |entry| entry.book == of }

  def row(**facts) = create(:annotation, book: book, device: device, user: serena, added_at: made, **facts)
  def web_row(**facts) = row(device: Device.web_reader!, source: "web", color: "yellow", **facts)

  # Rows of a sidecar for the sentence of paragraph +number+: from its start to
  # its end, and the note typed at its last word.
  def span(number, markup = novel)
    from = offset_of(markup, number)
    [ from, from + format(KindleText::PARAGRAPH, number).bytesize ]
  end

  def sidecar_highlight(number, **facts)
    from, to = span(number)
    row(source: "sidecar", content: nil, position_start: from, position_end: to, **facts)
  end

  def sidecar_note(number, **facts)
    _, to = span(number)
    row(source: "sidecar", kind: "note", position_start: to - "quarrel.".length, position_end: to, added_at: made + 9, **facts)
  end

  def paragraph(number) = format(KindleText::PARAGRAPH, number)

  describe "what an item says" do
    before { kindle_text_file(book) }

    it "joins a Kindle's note with its highlight, with the words around it and the share of the book" do
      highlight = sidecar_highlight(100)
      sidecar_note(100, content: "Why the harbour?")

      item = notes.sole
      expect(item).to include(id: highlight.id.to_s, kind: "note", text: paragraph(100), note: "Why the harbour?",
                              made_at: "2026-12-22T13:05:50Z", where: "kindle")
      expect(item[:share]).to be_within(0.01).of(0.5)
      expect("#{paragraph(98)} #{paragraph(99)}").to end_with(" #{item[:before]}")
      expect("#{paragraph(101)} #{paragraph(102)}").to start_with("#{item[:after]} ")
      expect([ item[:before].length, item[:after].length ]).to all(be_between(80, 100))
    end

    it "has a bare highlight, from the Kindle and from the website, and no bookmark" do
      row(content: paragraph(7), location_start: 5, location_end: 6)
      web_row(content: paragraph(20), added_at: made + 60)
      row(kind: "bookmark", content: nil, position_start: 5, position_end: 5)

      expect(notes.map { |item| item.values_at(:kind, :text, :note, :where) })
        .to eq([ [ "highlight", paragraph(7), nil, "kindle" ], [ "highlight", paragraph(20), nil, "web" ] ])
      expect(notes.map { |item| item[:share] }).to match([ be_within(0.01).of(0.035), be_within(0.01).of(0.1) ])
      expect("#{paragraph(18)} #{paragraph(19)}").to end_with(" #{notes.last[:before]}")
      expect("#{paragraph(21)} #{paragraph(22)}").to start_with("#{notes.last[:after]} ")
    end

    it "keeps a passage and what was typed apart in a note of the website" do
      web_row(kind: "note", content: "the same old quarrel", note: "Which one?")

      expect(notes.sole).to include(kind: "note", text: "the same old quarrel", note: "Which one?", where: "web",
                                    before: "", after: "", share: nil)
    end

    it "gives a note without a highlight the sentence it was typed in" do
      note = sidecar_note(100, content: "Again?")

      expect(notes.sole).to include(id: note.id.to_s, kind: "note", text: paragraph(100), note: "Again?")
      expect(paragraph(99)).to end_with(notes.sole[:before])
    end

    it "tells the oldest first, by when it was made" do
      row(content: "later", added_at: made + 1.day)
      row(content: "first", added_at: made)

      expect(notes.pluck(:text)).to eq(%w[first later])
    end
  end

  describe "rows of the same highlight" do
    before { kindle_text_file(book) }

    # Two highlights of one second: neither side of the import dares to say which
    # of the two rows a clipping is.
    it "makes one item of a clipping and a sidecar row, under the id that was there first" do
      first = sidecar_highlight(100)
      second = sidecar_highlight(120)
      row(content: paragraph(120).delete_suffix("."), user: nil, location_start: 1, location_end: 2)
      create(:delivery, book: book, device: device, owner: serena)

      expect(notes.pluck(:id, :text)).to eq([ [ first.id.to_s, paragraph(100) ], [ second.id.to_s, paragraph(120) ] ])
      expect(summary.count).to eq(2)
    end

    it "keeps two highlights of the same words at two places" do
      row(content: "the same old quarrel", location_start: 5, location_end: 5)
      row(content: "the same old quarrel", location_start: 50, location_end: 50, added_at: made + 60)

      expect(notes.size).to eq(2)
    end

    it "makes one item of what a real Kindle wrote, before its sidecar is read and after, under the same ids" do
      book.update!(title: "Lo straniero", author: "Albert Camus")
      create(:delivery, book: book, device: device, owner: serena)
      Library::Clippings.import(device, camus_clippings)

      expected = [ [ "Ho pensato che era pur sempre una domenica di meno.", nil ], [ "Non avevo più niente da fare.", "Test note" ],
                   [ "Oggi la mamma è morta.", nil ], [ "Non è colpa mia.", "Xx" ] ]
      expect(notes.map { |item| item.values_at(:text, :note) }).to eq(expected)
      ids = notes.pluck(:id)

      entries = %w[camus_reader1 camus_reader2].flat_map { |name| Library::SidecarAnnotations.extract(capture(name)) }
      Library::SidecarAnnotations.upsert(book: book, device: device, user: serena, entries: entries)

      expect(book.annotations.where(user: serena).where.not(position_start: nil).count).to eq(6)
      expect(notes.map { |item| item.values_at(:text, :note) }).to eq(expected)
      expect(notes.pluck(:id)).to eq(ids)
    end

    it "shows the newest of a note that was edited on the Kindle" do
      sidecar_highlight(100, location_start: 60, location_end: 61)
      sidecar_note(100, content: "Why?", location_start: 61)
      # The same place in My Clippings.txt a day later, and a highlight made in
      # between that ends in the same location.
      row(content: "a neighbour", location_start: 61, location_end: 61, added_at: made + 23.hours)
      row(kind: "note", content: "Because of the rain", location_start: 61, added_at: made + 1.day)

      expect(notes.map { |item| item.values_at(:text, :note) })
        .to eq([ [ paragraph(100), "Because of the rain" ], [ "a neighbour", nil ] ])
    end

    it "still joins a note with its highlight when only one of them moved to the new version of the book" do
      sidecar_highlight(100, content: paragraph(100), kindle_sha256: "a" * 64, location_start: 60, location_end: 61)
      sidecar_note(103, content: "Why?", location_start: 61)

      expect(notes.map { |item| item.values_at(:text, :note) }).to eq([ [ paragraph(100), "Why?" ] ])
    end
  end

  describe "a row whose words are not known yet" do
    it "is left out, and appears under its own id when the clipping or the file brings them" do
      highlight = sidecar_highlight(100)
      other = sidecar_highlight(120)
      expect(notes).to eq([])
      expect(summary.count).to eq(0)
      without = summary.rev

      highlight.update!(content: "from the clippings")
      expect(notes.pluck(:id, :text)).to eq([ [ highlight.id.to_s, "from the clippings" ] ])
      expect(summary.count).to eq(1)
      with_one = summary.rev

      kindle_text_file(book)
      expect(notes.pluck(:id, :text)).to eq([ [ highlight.id.to_s, "from the clippings" ], [ other.id.to_s, paragraph(120) ] ])
      expect([ without, with_one, summary.rev ].uniq.size).to eq(3)
    end

    it "keeps a typed note back until its passage is known" do
      kindle_text_file(book)
      note = row(kind: "note", content: "Why?", location_start: 61)
      expect(notes).to eq([])

      _, to = span(100)
      note.update!(position_start: to - 8, position_end: to)
      expect(notes.pluck(:text, :note)).to eq([ [ paragraph(100), "Why?" ] ])
    end
  end

  describe "what is withheld" do
    def withheld = described_class.new(Book.find(book.id), serena).withheld

    before { kindle_text_file(book) }

    it "has the rows without words or a place, and none that is in an item, whichever row names it" do
      sidecar_highlight(100)
      sidecar_note(100, content: "Why?")
      sidecar_note(120, content: "And here?")
      web_row(kind: "note", content: "a passage", note: "Two")
      waiting = [ row(content: nil), row(kind: "note", content: "Where?", location_start: 9000) ]
      row(kind: "bookmark", content: nil)
      row(content: nil, user: elmer)

      expect(notes.size).to eq(3)
      expect(withheld).to eq(waiting.map { |one| one.id.to_s })
    end

    it "changes the rev when nobody's come and go" do
      create(:delivery, book: book, owner: serena)
      row(content: "nobody's", user: nil)
      given = summary
      create(:delivery, book: book, owner: elmer)
      hidden = summary
      Annotation.where(user_id: nil).delete_all

      expect([ given, hidden ].map(&:count)).to eq([ 1, 0 ])
      expect([ given.rev, hidden.rev, summary.rev ].uniq.size).to eq(3)
    end
  end

  describe "a book that was deleted and is sent again under its key" do
    def withheld(of) = described_class.new(Book.find(of.id), serena).withheld

    it "withholds the notes of before, until each has its book again or is really gone" do
      hers = row(content: "hers")
      lost = web_row(content: "of the website")
      row(content: "his", user: elmer)
      key = book.import_key
      book.destroy!

      again = create(:book, title: "The Lighthouse Diary", import_key: key)
      quiet = create(:book, import_key: SecureRandom.uuid)
      expect(withheld(again)).to eq([ hers.id.to_s, lost.id.to_s ])
      revs = [ [ again, quiet ].map { |one| summary(of: one).rev } ]

      hers.reload.update!(book: again)
      expect(described_class.new(again, serena).list.pluck(:id)).to eq([ hers.id.to_s ])
      expect(withheld(again)).to eq([ lost.id.to_s ])
      revs << [ again, quiet ].map { |one| summary(of: one).rev }

      lost.reload.destroy!
      expect(withheld(again)).to eq([])
      revs << [ again, quiet ].map { |one| summary(of: one).rev }
      expect(revs.transpose.map { |seen| seen.uniq.size }).to eq([ 3, 3 ])
    end
  end

  describe "a lone note whose Kindle text goes" do
    let!(:file) { kindle_text_file(book) }
    let!(:note) { sidecar_note(100, content: "Again?") }

    before { Reader::KindleText.settle(book, file.sha256) }

    it "still has its sentence, under the same id" do
      before = notes.sole
      BookFile.find(file.id).destroy!

      expect(Reader::KindleText.find(Book.find(book.id), file.sha256)).to be_nil
      expect(notes.sole).to include(id: note.id.to_s, kind: "note", text: before[:text], note: "Again?")
      expect(before[:text]).to eq(paragraph(100))
    end

    it "keeps it when the note was moved beside another sentence, because its own is gone" do
      cut = novel.sub(%r{<p[^>]*>Paragraph 100 .*?</p>}, "")
      MobiFixture.write_with_halves(file.absolute_path, kf8: cut)
      file.update!(sha256: Library.sha256(file.absolute_path))
      from, = span(101, cut)
      note.reload.update!(position_start: from, position_end: from + 9, kindle_sha256: file.sha256)

      expect(notes.sole).to include(text: paragraph(100), note: "Again?")
    end
  end

  describe "whose they are" do
    it "never has another reader's" do
      row(content: "hers")
      row(content: "his", user: elmer)

      expect(notes(serena).pluck(:text)).to eq([ "hers" ])
      expect(notes(elmer).pluck(:text)).to eq([ "his" ])
      expect(summary(elmer).count).to eq(1)
    end

    it "has nobody's in a book that is the reader's alone" do
      row(content: "nobody's", user: nil)
      expect(notes).to eq([])

      create(:delivery, book: book, owner: serena)
      expect(notes.pluck(:text)).to eq([ "nobody's" ])
      expect(notes(elmer)).to eq([])
    end

    it "leaves nobody's out as soon as somebody else has the book, in whatever way" do
      row(content: "nobody's", user: nil)
      create(:reader_position, book: book, user: serena)
      expect(summary.count).to eq(1)

      [ -> { create(:delivery, book: book, owner: elmer) }, -> { create(:delivery, book: book) }, -> { create(:reader_position, book: book, user: elmer) },
        -> { create(:reading_state, book: book, user: elmer) } ].each do |appear|
        sign = appear.call
        expect(notes).to eq([])
        expect(summary.count).to eq(0)
        sign.destroy!
        expect(notes.size).to eq(1)
      end
    end
  end

  describe "the notes of a reader whose account is deleted" do
    let!(:hers) { row(content: "hers") }

    before { create(:delivery, book: book, device: device, owner: serena) }

    def expect_withheld(his)
      elmer.reload.destroy!

      expect(his.reload.user_id).to be_nil
      expect(notes.pluck(:id)).to eq([ hers.id.to_s ])
      expect(described_class.new(Book.find(book.id), serena).withheld).to eq([ his.id.to_s ])
    end

    it "do not become somebody else's when they are of the website" do
      create(:reader_position, book: book, user: elmer)
      expect_withheld(web_row(content: "his", user: elmer))
    end

    it "do not become somebody else's when they are of a Kindle that has the book for another reader" do
      create(:reading_state, book: book, device: device, user: elmer)
      expect_withheld(row(content: "his", user: elmer))
    end
  end

  describe ".library" do
    it "has every book that was sent, and no other" do
      quiet = create(:book, import_key: SecureRandom.uuid)
      row(content: "a passage")
      create(:annotation, book: create(:book), user: serena)

      expect(described_class.library(serena).map { |entry| [ entry.book, entry.count ] }).to eq([ [ book, 1 ], [ quiet, 0 ] ])
      expect(described_class.library(serena).map(&:rev)).to all(match(/\A\h{16}\z/))
    end

    it "changes the rev when a note is made, edited, moved or deleted, and only then" do
      seen = [ summary.rev ]
      passage = web_row(kind: "note", content: "a passage", note: "One")
      seen << summary.rev
      passage.update!(note: "Two")
      seen << summary.rev
      Annotation.where(id: passage.id).update_all(position_start: 5, position_end: 9)
      seen << summary.rev
      row(content: "his", user: elmer)
      expect(summary.rev).to eq(seen.last)
      second = row(content: "another")
      seen << summary.rev
      expect(seen.uniq.size).to eq(5)

      second.destroy!
      expect(summary.rev).to eq(seen[3])
      passage.destroy!
      expect(summary).to have_attributes(count: 0, rev: seen.first)
    end

    it "asks a fixed number of times however many books there are, and reads no text while nothing changes" do
      kindle_text_file(book)
      sidecar_highlight(100)
      5.times { create(:annotation, book: create(:book, import_key: SecureRandom.uuid), user: serena) }
      allow(Rails).to receive(:cache).and_return(ActiveSupport::Cache::MemoryStore.new)
      first = described_class.library(serena)

      expect(Reader::KindleText).not_to receive(:find)
      queries = 0
      counter = ->(*, payload) { queries += 1 unless payload[:name] == "SCHEMA" }
      again = ActiveSupport::Notifications.subscribed(counter, "sql.active_record") { described_class.library(serena) }

      expect(again).to eq(first)
      expect(queries).to be <= 5
    end

    it "lists every book when the notes of one cannot be read, that one as it was before" do
      allow(Rails).to receive(:cache).and_return(ActiveSupport::Cache::MemoryStore.new)
      other = create(:book, import_key: SecureRandom.uuid)
      row(content: "a passage")
      create(:annotation, book: other, user: serena, content: "another")
      broken = [ book ]
      allow(described_class).to receive(:new).and_wrap_original do |original, asked, reader|
        raise "broken file" if broken.include?(asked)

        original.call(asked, reader)
      end

      expect(summary).to have_attributes(count: 0, rev: "")
      expect(summary(of: other).count).to eq(1)

      broken.clear
      read = summary
      expect(read).to have_attributes(count: 1, rev: be_present)

      broken << book
      row(content: "one more")
      expect(summary).to eq(read)

      broken.clear
      expect(summary.count).to eq(2)
    end
  end
end
