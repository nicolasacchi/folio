require 'rails_helper'

RSpec.describe Library::Clippings do
  SEP = "==========\r\n"

  let(:italian_clippings) do
    "\u{FEFF}Il nome della rosa (Umberto Eco)\r\n" \
    "- La tua evidenziazione a pagina 45 | posizione 680-682 | Aggiunto il lunedì 6 luglio 2026 21:13:22\r\n" \
    "\r\n" \
    "In principio era il Verbo e il Verbo era presso Dio.\r\n" + SEP +
    "Il nome della rosa (Umberto Eco)\r\n" \
    "- La tua nota alla posizione 690 | Aggiunto il lunedì 6 luglio 2026 21:15:00\r\n" \
    "\r\n" \
    "Da rileggere.\r\n" + SEP +
    "Il nome della rosa (Umberto Eco)\r\n" \
    "- Il tuo segnalibro alla posizione 700 | Aggiunto il lunedì 6 luglio 2026 21:16:00\r\n" \
    "\r\n" \
    "\r\n" + SEP
  end

  let(:english_clippings) do
    "The Salt Road (Ada Author)\r\n" \
    "- Your Highlight on page 12 | location 150-155 | Added on Monday, July 6, 2026 9:13:22 PM\r\n" \
    "\r\n" \
    "The road was long and white with salt.\r\n" + SEP
  end

  describe ".parse" do
    it "drops the byte order mark a Paperwhite 12 writes before every entry" do
      text = "\u{FEFF}Il nome della rosa (Umberto Eco)\r\n" \
        "- Your Highlight on Location 56-58 | Added on Sunday, December 20, 2026 2:15:05 PM\r\n\r\nPrimo.\r\n" + SEP +
        "\u{FEFF}Il nome della rosa (Umberto Eco)\r\n" \
        "- Your Note on Location 62 | Added on Sunday, December 20, 2026 2:15:25 PM\r\n\r\nSecondo.\r\n" + SEP

      entries = described_class.parse(text)

      expect(entries.map(&:raw_title)).to eq([ "Il nome della rosa", "Il nome della rosa" ])
      expect(entries.map(&:kind)).to eq(%w[highlight note])
      expect(entries.map(&:location_start)).to eq([ 56, 62 ])
    end

    it "parses Italian highlights, notes and bookmarks" do
      entries = described_class.parse(italian_clippings)

      expect(entries.map(&:kind)).to eq(%w[highlight note bookmark])

      highlight = entries.first
      expect(highlight.raw_title).to eq("Il nome della rosa")
      expect(highlight.raw_author).to eq("Umberto Eco")
      expect(highlight.page).to eq(45)
      expect(highlight.location_start).to eq(680)
      expect(highlight.location_end).to eq(682)
      expect(highlight.content).to eq("In principio era il Verbo e il Verbo era presso Dio.")
      expect(highlight.added_at).to eq(ReadingSample.zone.local(2026, 7, 6, 21, 13, 22))

      expect(entries.second.content).to eq("Da rileggere.")
      expect(entries.third.content).to be_nil
    end

    it "parses English entries" do
      entry = described_class.parse(english_clippings).first

      expect(entry.kind).to eq("highlight")
      expect(entry.page).to eq(12)
      expect(entry.location_start).to eq(150)
      expect(entry.added_at).to eq(ReadingSample.zone.local(2026, 7, 6, 21, 13, 22))
    end

    it "gives each entry a stable fingerprint" do
      first = described_class.parse(italian_clippings).map(&:fingerprint)
      second = described_class.parse(italian_clippings).map(&:fingerprint)
      expect(first).to eq(second)
      expect(first.uniq.size).to eq(3)
    end

    it "survives garbage" do
      expect(described_class.parse("random\ntext")).to eq([])
      expect(described_class.parse("")).to eq([])
    end
  end

  describe ".import" do
    let!(:device) { create(:device) }
    let!(:book) { create(:book, title: "Il nome della rosa", author: "Umberto Eco") }

    it "enriches a sidecar-origin row with the same text instead of adding a twin (sidecar first)" do
      twin = create(:annotation, book: book, device: device, source: "sidecar", kind: "note",
        content: "da  rileggere.", position_start: 690, position_end: 690, page: nil, added_at: nil)

      described_class.import(device, italian_clippings)
      described_class.import(device, italian_clippings)

      expect(device.annotations.notes.count).to eq(1)
      expect(twin.reload).to have_attributes(source: "sidecar", position_start: 690, location_start: 690,
        added_at: ReadingSample.zone.local(2026, 7, 6, 21, 15, 0))
    end

    it "fills the sidecar row made in the same second on that Kindle, text included, and leaves it its reader's" do
      serena = create(:user, email_address: "serena@example.com")
      row = create(:annotation, book: book, device: device, user: serena, source: "sidecar", content: nil,
        position_start: 101_900, position_end: 102_200, added_at: ReadingSample.zone.local(2026, 7, 6, 21, 13, 22))

      2.times { described_class.import(device, italian_clippings) }

      expect(device.annotations.highlights.count).to eq(1)
      expect(row.reload).to have_attributes(content: "In principio era il Verbo e il Verbo era presso Dio.", page: 45,
        location_start: 680, location_end: 682, position_start: 101_900, user_id: serena.id, source: "sidecar")
    end

    it "keeps a bookmark, which has no text to know it by, one row however often the file comes" do
      row = create(:annotation, book: book, device: device, source: "sidecar", kind: "bookmark", content: nil,
        position_start: 104_900, position_end: 104_900, added_at: ReadingSample.zone.local(2026, 7, 6, 21, 16, 0))

      2.times { described_class.import(device, italian_clippings) }

      expect(device.annotations.where(kind: "bookmark").count).to eq(1)
      expect(row.reload.location_start).to eq(700)
    end

    it "fills a sidecar row that is whole hours away only when the Kindle location agrees with its positions" do
      # Location 690 is positions 103350...103500.
      there = create(:annotation, book: book, device: device, source: "sidecar", kind: "note", content: nil,
        position_start: 103_400, position_end: 103_400, added_at: ReadingSample.zone.local(2026, 7, 6, 23, 15, 0))
      elsewhere = create(:annotation, book: book, device: device, source: "sidecar", content: nil,
        position_start: 50_000, position_end: 50_300, added_at: ReadingSample.zone.local(2026, 7, 6, 23, 13, 22))

      described_class.import(device, italian_clippings)

      expect(there.reload).to have_attributes(content: "Da rileggere.", location_start: 690)
      expect(elsewhere.reload).to have_attributes(content: nil, location_start: nil)
      expect(device.annotations.highlights.count).to eq(2)
    end

    it "adds a row of nobody's rather than choose between two sidecar rows made in the same second" do
      rows = [ 101_900, 101_950 ].map do |start|
        create(:annotation, book: book, device: device, source: "sidecar", content: nil,
          position_start: start, position_end: 102_200, added_at: ReadingSample.zone.local(2026, 7, 6, 21, 13, 22))
      end

      described_class.import(device, italian_clippings)

      expect(rows.map { |row| row.reload.content }).to eq([ nil, nil ])
      expect(device.annotations.highlights.where(source: "clippings").sole).to have_attributes(user_id: nil, location_start: 680)
    end

    it "leaves a sidecar row of another Kindle alone" do
      row = create(:annotation, book: book, device: create(:device), source: "sidecar", content: nil,
        position_start: 101_900, position_end: 102_200, added_at: ReadingSample.zone.local(2026, 7, 6, 21, 13, 22))

      described_class.import(device, italian_clippings)

      expect(row.reload.content).to be_nil
      expect(device.annotations.highlights.count).to eq(1)
    end

    it "creates annotations matched to books, idempotently" do
      stats = described_class.import(device, italian_clippings)
      expect(stats[:imported]).to eq(3)
      expect(device.annotations.count).to eq(3)
      expect(device.annotations.matched.count).to eq(3)
      expect(device.annotations.highlights.first.book).to eq(book)

      again = described_class.import(device, italian_clippings)
      expect(again[:imported]).to eq(0)
      expect(device.annotations.count).to eq(3)
    end

    it "prefers the author-matching book among same-title candidates" do
      other = create(:book, title: "Il nome della rosa", author: "Someone Else")

      described_class.import(device, italian_clippings)
      expect(device.annotations.highlights.first.book).to eq(book)
      expect(device.annotations.where(book: other)).to be_empty
    end

    it "matches 'Lastname, Firstname' catalog authors" do
      book.update!(author: "Eco, Umberto")

      described_class.import(device, italian_clippings)
      expect(device.annotations.matched.count).to eq(3)
    end

    it "finds a book whose title has an accented capital" do
      ombra = create(:book, title: "Élégie à l'Ombre", author: "Serena Autrice")
      entry = "Élégie à l'Ombre (Serena Autrice)\r\n" \
              "- Your Highlight on page 3 | location 40-42 | Added on Monday, July 6, 2026 9:13:22 PM\r\n\r\n" \
              "A line.\r\n==========\r\n"

      described_class.import(device, entry)

      expect(device.annotations.sole.book).to eq(ombra)
    end

    it "keeps unmatched entries and rematches them later" do
      book.update!(title: "Different Title")

      described_class.import(device, italian_clippings)
      expect(device.annotations.unmatched.count).to eq(3)

      book.update!(title: "Il nome della rosa")
      described_class.import(device, english_clippings)
      expect(device.annotations.unmatched.count).to eq(1) # only the English one
    end
  end
end
