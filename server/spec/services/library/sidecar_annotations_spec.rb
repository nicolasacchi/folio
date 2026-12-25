require "rails_helper"
require "rubygems/package"

RSpec.describe Library::SidecarAnnotations do
  include SidecarCapture

  let(:book) { create(:book, title: "Il nome della rosa") }
  let(:device) { create(:device) }

  # A synthetic KRDS blob, for the layouts and cases the Paperwhite 12
  # captures (spec/fixtures/sidecars/pw12_*.azw3r) do not hold.
  def blob(*objects)
    Library::Krds.serialize(Library::Krds::Document.new(version: 1, objects: objects))
  end

  def str(value) = Library::Krds::Node.new(type: :string, value: value.b, short_empty: false)

  def annotation(kind, *children)
    Library::Krds::Node.new(type: :object, name: "annotation.personal.#{kind}", short_empty: false, children: children)
  end

  def cache(*items)
    Library::Krds::Node.new(type: :object, name: "annotation.cache.object", short_empty: false, children: items)
  end

  def at_ms(time) = Library::Krds::Node.new(type: :int64, value: (time.to_f * 1000).to_i)

  describe ".extract" do
    it "finds nothing in the captures whose annotation cache is empty" do
      %w[krds.mbp1 krds.mbs].each do |name|
        expect(described_class.extract(File.binread(Rails.root.join("spec/fixtures/sidecars", name)))).to eq([])
      end
    end

    it "reads kind, offsets and timestamp, and never derives text from other strings" do
      time = Time.zone.local(2026, 7, 6, 21, 0, 0)
      bytes = blob(cache(annotation("note", str("680:1"), str("720:1"), str("0\u{FFFC}0"), str("my note"), at_ms(time))))

      entry = described_class.extract(bytes).sole
      expect(entry).to have_attributes(kind: "note", position_start: 680, position_end: 720, text: nil)
      expect(entry.added_at.to_i).to eq(time.to_i)
    end

    it "takes the positions from the first two strings, so a note that reads like a number is not one" do
      bytes = blob(annotation("note", str("100"), str("120"), str("0\u{FFFC}0"), str("1984")))

      expect(described_class.extract(bytes).sole).to have_attributes(position_start: 100, position_end: 120, text: nil)
    end

    it "reads both ways a position is written, and ends an annotation with one position where it starts" do
      bytes = blob(annotation("highlight", str("8251"), str("8551:0")), annotation("bookmark", str("42:0")),
        annotation("bookmark", str("77"), str("0\u{FFFC}0")))

      expect(described_class.extract(bytes).map { |entry| [ entry.position_start, entry.position_end ] })
        .to eq([ [ 8251, 8551 ], [ 42, 42 ], [ 77, 77 ] ])
    end

    it "ignores objects whose first string is not a position, and unknown kinds" do
      bytes = blob(annotation("highlight", str("no position"), str("12")), annotation("sticker", str("12")))
      expect(described_class.extract(bytes)).to eq([])
    end

    it "reads the two highlights and the note of each Paperwhite 12 capture, with positions and created times" do
      read = lambda do |name|
        described_class.extract(capture(name))
          .map { |entry| [ entry.kind, entry.position_start, entry.position_end, entry.added_at.utc.iso8601, entry.text ] }
      end

      expect(read.call("pirandello")).to eq([
        [ "highlight", 8251, 8551, "2026-12-20T13:15:05Z", nil ],
        [ "highlight", 8990, 9168, "2026-12-20T13:15:11Z", nil ],
        [ "note", 9167, 9168, "2026-12-20T13:15:25Z", nil ]
      ])
      expect(read.call("camus_reader1")).to eq([
        [ "highlight", 1165, 1819, "2026-12-22T13:06:38Z", nil ],
        [ "highlight", 2061, 2409, "2026-12-22T13:06:42Z", nil ],
        [ "note", 2398, 2409, "2026-12-22T13:06:46Z", nil ]
      ])
      expect(read.call("camus_reader2")).to eq([
        [ "highlight", 6363, 6944, "2026-12-22T13:05:50Z", nil ],
        [ "highlight", 7139, 7635, "2026-12-22T13:05:53Z", nil ],
        [ "note", 7622, 7635, "2026-12-22T13:05:59Z", nil ]
      ])
    end

    it "returns nothing for non-KRDS bytes" do
      expect(described_class.extract("garbage")).to eq([])
    end
  end

  describe ".upsert" do
    let(:entry) do
      described_class::Entry.new(kind: "highlight", position_start: 100, position_end: 150)
    end

    it "creates a sidecar-origin annotation and is idempotent" do
      expect { described_class.upsert(book: book, device: device, entries: [ entry ]) }.to change(Annotation, :count).by(1)
      expect { described_class.upsert(book: book, device: device, entries: [ entry ]) }.not_to change(Annotation, :count)

      expect(Annotation.last).to have_attributes(source: "sidecar", position_start: 100, position_end: 150, book_id: book.id)
    end

    it "keeps distinct annotations with the same text at different positions" do
      entries = [ 100, 9000 ].map do |at|
        described_class::Entry.new(kind: "note", position_start: at, position_end: at, text: "ok")
      end

      expect { described_class.upsert(book: book, device: device, entries: entries) }.to change(Annotation, :count).by(2)
      expect(Annotation.order(:position_start).pluck(:position_start)).to eq([ 100, 9000 ])
    end

    it "stores 8 annotations from a krds.py-style cache as 8 rows without invented content" do
      template = str("0\u{FFFC}0")
      objects = [ *%w[10:0 20:0].map { |p| annotation("bookmark", str(p)) },
                  *%w[30:0 40:0 50:0].map { |p| annotation("highlight", str(p), str(p), template) },
                  *%w[60:0 70:0 80:0].map { |p| annotation("note", str(p), str(p), template, str("ok")) } ]
      entries = described_class.extract(blob(cache(*objects)))

      expect(entries.size).to eq(8)
      described_class.upsert(book: book, device: device, entries: entries)
      expect(Annotation.where(book_id: book.id).count).to eq(8)
      expect(Annotation.where(book_id: book.id).pluck(:content).compact).to be_empty
    end

    it "enriches a position-less clippings row with the same text, consuming it only once" do
      clipping = create(:annotation, book: book, device: device, content: "the  same passage", added_at: nil)
      first = described_class::Entry.new(kind: "highlight", position_start: 100, position_end: 150, text: "The same passage")
      second = described_class::Entry.new(kind: "highlight", position_start: 900, position_end: 950, text: "The same passage")

      expect { described_class.upsert(book: book, device: device, entries: [ first, second ]) }.to change(Annotation, :count).by(1)
      expect { described_class.upsert(book: book, device: device, entries: [ first, second ]) }.not_to change(Annotation, :count)

      expect(clipping.reload).to have_attributes(source: "clippings", position_start: 100, position_end: 150,
        content: "the  same passage")
    end

    it "never overwrites existing values nor deletes rows absent from the sidecar" do
      keep = create(:annotation, book: book, device: device, source: "sidecar", position_start: 1, position_end: 2, content: "kept")
      same_offsets = described_class::Entry.new(kind: "highlight", position_start: 1, position_end: 2, text: "other")

      described_class.upsert(book: book, device: device, entries: [ same_offsets ])
      described_class.upsert(book: book, device: device, entries: [])

      expect(keep.reload.content).to eq("kept")
      expect(Annotation.where(id: keep.id)).to exist
    end

    it "re-importing an unchanged sidecar costs a constant number of queries" do
      entries = (1..40).map { |i| described_class::Entry.new(kind: "highlight", position_start: i * 10, position_end: i * 10) }
      described_class.upsert(book: book, device: device, entries: entries)

      count = 0
      counter = ->(*, payload) { count += 1 unless payload[:name] == "SCHEMA" }
      ActiveSupport::Notifications.subscribed(counter, "sql.active_record") do
        described_class.upsert(book: book, device: device, entries: entries)
      end
      expect(count).to be <= 3
    end
  end

  describe ".import_bundle" do
    it "extracts from a synced bundle and skips the web device" do
      bytes = blob(annotation("bookmark", str("42:0")))
      path = Rails.root.join("tmp", "sa-#{SecureRandom.hex(4)}.tar.gz")
      File.open(path, "wb") do |io|
        Zlib::GzipWriter.wrap(io) do |gz|
          Gem::Package::TarWriter.new(gz) { |tar| tar.add_file_simple("b.sdr/b.mbp1", 0o644, bytes.bytesize) { |e| e.write(bytes) } }
        end
      end
      state = build(:reading_state, book: book, device: device)
      allow(state).to receive(:absolute_path).and_return(path)

      expect(described_class.import_bundle(state)).to eq(1)
      expect(Annotation.last).to have_attributes(kind: "bookmark", source: "sidecar", position_start: 42)

      fresh_book = create(:book)
      web_state = build(:reading_state, book: fresh_book, device: Device.web_reader!)
      allow(web_state).to receive(:absolute_path).and_return(path)
      expect(described_class.import_bundle(web_state)).to eq(0)
      expect(Annotation.where(book_id: fresh_book.id)).to be_empty
    ensure
      FileUtils.rm_f(path)
    end
  end

  # The Kindle got a new version of the book and moved what is in its sidecar.
  describe "the annotations of a sidecar that was moved to another version of the book" do
    let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
    let(:elmer) { create(:user, email_address: "elmer@example.com", name: "Elmer") }
    let(:versions) { %w[a b c].map { |letter| letter * 64 } }

    def entry(kind, from, to, second)
      described_class::Entry.new(kind: kind, position_start: from, position_end: to, added_at: Time.utc(2026, 12, 25, 10, 0, second))
    end

    def import(version, *entries, user: serena, on: device)
      described_class.upsert(book: book, device: on, user: user, entries: entries, version: version)
    end

    def rows
      Annotation.where(book_id: book.id).order(:id).pluck(:kind, :position_start, :position_end, :kindle_sha256)
    end

    it "are the same rows at their new positions, through two replacements" do
      import(versions[0], entry("highlight", 100, 160, 1), entry("note", 159, 160, 2))
      ids = Annotation.order(:id).ids
      Annotation.first.update!(content: "The words.")

      # The second highlight now stands where the first one stood.
      import(versions[1], entry("highlight", 300, 360, 1), entry("note", 359, 360, 2), entry("highlight", 100, 160, 3))
      import(versions[2], entry("highlight", 400, 460, 1), entry("note", 459, 460, 2), entry("highlight", 300, 360, 3))

      expect(rows).to eq([ [ "highlight", 400, 460, versions[2] ], [ "note", 459, 460, versions[2] ],
                           [ "highlight", 300, 360, versions[2] ] ])
      expect(Annotation.order(:id).ids.first(2)).to eq(ids)
      expect(Annotation.first.content).to eq("The words.")
    end

    it "are the rows from before versions were known, too" do
      old = create(:annotation, book: book, device: device, user: serena, source: "sidecar", kindle_sha256: versions[0],
        position_start: 100, position_end: 160, added_at: Time.utc(2026, 12, 25, 10, 0, 1),
        fingerprint: Digest::SHA256.hexdigest([ "sidecar", book.id, device.id, "highlight", 100, 160, "reader", serena.id ].join("\n")))

      import(versions[1], entry("highlight", 300, 360, 1), entry("highlight", 100, 160, 9))

      expect(old.reload).to have_attributes(position_start: 300, kindle_sha256: versions[1])
      expect(Annotation.count).to eq(2)
    end

    it "keep a new highlight apart from one that is gone and stood at the same offsets in the old version" do
      import(versions[0], entry("highlight", 100, 160, 1))
      import(versions[1], entry("highlight", 100, 160, 7))

      expect(rows).to eq([ [ "highlight", 100, 160, versions[0] ], [ "highlight", 100, 160, versions[1] ] ])
    end

    it "keep the version their offsets are of when the Kindle did not move them" do
      import(versions[0], entry("highlight", 100, 160, 1))

      expect(import(versions[1], entry("highlight", 100, 160, 1))).to eq(0)
      expect(rows).to eq([ [ "highlight", 100, 160, versions[0] ] ])
    end

    it "count in the new version where nothing before them changed, and do not where other words stand now" do
      file = kindle_text_file(book)
      first, second = [ 20, 120 ].map { |number| [ offset_of(novel, number), page_at(number)["exact"].bytesize ] }
      marks = [ first, second ].each_with_index.map { |(at, size), index| entry("highlight", at, at + size, index) }
      import(versions[0], *marks)
      Annotation.order(:id).zip([ page_at(20)["exact"], "Words that stood there before." ]) { |row, words| row.update!(content: words) }

      import(file.sha256, *marks)

      expect(Annotation.order(:id).pluck(:kindle_sha256)).to eq([ file.sha256, versions[0] ])
    end

    it "stay each reader's own" do
      import(versions[0], entry("highlight", 100, 160, 1))
      import(versions[0], entry("highlight", 100, 160, 2), user: elmer)

      import(versions[1], entry("highlight", 300, 360, 2), user: elmer)

      expect(Annotation.order(:id).pluck(:user_id, :position_start)).to eq([ [ serena.id, 100 ], [ elmer.id, 300 ] ])
    end

    it "are still the reader's when nobody's old sidecar brings them once more" do
      import(versions[0], entry("highlight", 100, 160, 1), user: nil)
      import(versions[0], entry("highlight", 100, 160, 1))
      import(versions[1], entry("highlight", 300, 360, 1))

      import(versions[0], entry("highlight", 100, 160, 1), user: nil)

      expect(rows).to eq([ [ "highlight", 300, 360, versions[1] ] ])
    end

    it "are the clipping they came from, when its time was read in another zone" do
      file = kindle_text_file(book)
      words = page_at(120)["exact"]
      clip = create(:annotation, book: book, device: device, user: serena, content: words, kindle_sha256: versions[0],
        added_at: Time.utc(2026, 12, 25, 11, 0, 1), position_start: 10, position_end: 20)
      start = offset_of(novel, 120)

      import(file.sha256, entry("highlight", start, start + words.bytesize, 1), entry("highlight", 40, 70, 5))

      expect(clip.reload).to have_attributes(position_start: start, kindle_sha256: file.sha256)
      expect(Annotation.count).to eq(2)
    end

    it "are all kept when two of one kind were made in the same second" do
      2.times { import(versions[0], entry("highlight", 100, 160, 1), entry("highlight", 200, 260, 1)) }

      expect(rows.map(&:second)).to eq([ 100, 200 ])
    end
  end

  # Two readers share the Kindle and each has a sidecar of their own for
  # the book; My Clippings.txt is one file for both and names neither.
  describe "whose an annotation is" do
    let!(:camus) { create(:book, title: "Lo straniero", author: "Albert Camus") }
    let(:nicola) { create(:user, email_address: "nicola@example.com", name: "Nicola") }
    let(:serena) { create(:user, email_address: "serena@example.com", name: "Serena") }
    let(:his) { synced_state(book: camus, device: device, user: nicola, azw3r: capture("camus_reader1")) }
    let(:hers) { synced_state(book: camus, device: device, user: serena, azw3r: capture("camus_reader2")) }

    # [reader, kind, text, location, positions] of every annotation of the
    # book, in reading order.
    def rows(of = camus)
      Annotation.where(book_id: of.id).order(:position_start, :position_end, :id).map do |row|
        [ row.user&.name, row.kind, row.content, [ row.location_start, row.location_end ], [ row.position_start, row.position_end ] ]
      end
    end

    def highlight_at(time, from, to)
      blob(cache(annotation("highlight", str(from.to_s), str(to.to_s), at_ms(time), at_ms(time), str("0\u{FFFC}0"))))
    end

    let(:whole) do
      [ [ "Nicola", "highlight", "Oggi la mamma è morta.", [ 8, 13 ], [ 1165, 1819 ] ],
        [ "Nicola", "highlight", "Non è colpa mia.", [ 14, 17 ], [ 2061, 2409 ] ],
        [ "Nicola", "note", "Xx", [ 16, nil ], [ 2398, 2409 ] ],
        [ "Serena", "highlight", "Ho pensato che era pur sempre una domenica di meno.", [ 43, 47 ], [ 6363, 6944 ] ],
        [ "Serena", "highlight", "Non avevo più niente da fare.", [ 48, 51 ], [ 7139, 7635 ] ],
        [ "Serena", "note", "Test note", [ 51, nil ], [ 7622, 7635 ] ] ]
    end

    it "gives each reader the three annotations of their own sidecar" do
      expect(described_class.import_bundle(his)).to eq(3)
      expect(described_class.import_bundle(hers)).to eq(3)

      expect(Annotation.where(book_id: camus.id).group(:user_id).count).to eq(nicola.id => 3, serena.id => 3)
      expect(rows.map { |reader, kind, *| [ reader, kind ] }).to eq(
        [ %w[Nicola highlight], %w[Nicola highlight], %w[Nicola note], %w[Serena highlight], %w[Serena highlight], %w[Serena note] ]
      )
    end

    it "leaves the annotations of nobody's sidecar nobody's" do
      described_class.import_bundle(synced_state(book: camus, device: device, azw3r: capture("camus_reader1")))

      expect(Annotation.where(book_id: camus.id).pluck(:user_id)).to eq([ nil, nil, nil ])
    end

    it "ends with one row per annotation, with text, location, positions and reader, when the clippings come first" do
      Library::Clippings.import(device, camus_clippings)
      expect(Annotation.where(book_id: camus.id).pluck(:user_id, :position_start).uniq).to eq([ [ nil, nil ] ])

      described_class.import_bundle(his)
      described_class.import_bundle(hers)

      expect(rows).to eq(whole)
      expect(Annotation.where(book_id: camus.id).pluck(:source).uniq).to eq(%w[clippings])
    end

    it "ends with the same rows when the sidecars come first" do
      described_class.import_bundle(hers)
      described_class.import_bundle(his)
      expect(Library::Clippings.import(device, camus_clippings)).to include(imported: 0, total: 6)

      expect(rows).to eq(whole)
      expect(Annotation.where(book_id: camus.id).pluck(:source).uniq).to eq(%w[sidecar])
    end

    it "changes nothing when everything is imported again, in either order" do
      Library::Clippings.import(device, camus_clippings)
      [ his, hers ].each { |state| described_class.import_bundle(state) }
      before = Annotation.order(:id).map(&:attributes)

      expect([ hers, his ].map { |state| described_class.import_bundle(state) }).to eq([ 0, 0 ])
      Library::Clippings.import(device, camus_clippings)

      expect(Annotation.order(:id).map(&:attributes)).to eq(before)
    end

    it "does not join a sidecar to the clippings of another Kindle" do
      Library::Clippings.import(create(:device), camus_clippings)

      described_class.import_bundle(his)

      expect(Annotation.where(book_id: camus.id, device_id: device.id).pluck(:source, :content).uniq).to eq([ [ "sidecar", nil ] ])
      expect(Annotation.where(book_id: camus.id).where.not(device_id: device.id).pluck(:user_id, :position_start).uniq)
        .to eq([ [ nil, nil ] ])
    end

    describe "a clipping parsed in another zone than the Kindle's" do
      let(:pirandello) { create(:book, title: "Il fu Mattia Pascal") }
      let(:state) { synced_state(book: pirandello, device: device, user: serena, azw3r: capture("pirandello")) }

      # The Kindle's 2:15:05 PM read as UTC: one hour after the sidecar's
      # 13:15:05.119 UTC.
      def legacy_highlight(**attributes)
        create(:annotation, book: pirandello, device: device, content: "Una delle poche cose.",
          added_at: Time.utc(2026, 12, 20, 14, 15, 5), location_start: 56, location_end: 58, **attributes)
      end

      it "is the sidecar's annotation when it is whole hours away at the same Kindle location" do
        legacy = legacy_highlight

        described_class.import_bundle(state)

        expect(legacy.reload).to have_attributes(user_id: serena.id, position_start: 8251, position_end: 8551,
          added_at: Time.utc(2026, 12, 20, 14, 15, 5), content: "Una delle poche cose.")
        expect(Annotation.where(book_id: pirandello.id).count).to eq(3)
      end

      it "is refused when its location is not the one of the sidecar's positions" do
        elsewhere = legacy_highlight(location_start: 56, location_end: 59)

        described_class.import_bundle(state)

        expect(elsewhere.reload).to have_attributes(user_id: nil, position_start: nil)
        expect(Annotation.where(book_id: pirandello.id, source: "sidecar").count).to eq(3)
      end

      it "is refused when it is not whole hours away, or more than fourteen" do
        near = legacy_highlight(added_at: Time.utc(2026, 12, 20, 14, 15, 6))
        far = legacy_highlight(added_at: Time.utc(2026, 12, 21, 4, 15, 5))

        described_class.import_bundle(state)

        expect([ near, far ].map { |row| row.reload.user_id }).to eq([ nil, nil ])
      end

      it "gives way to a clipping made in the very second" do
        legacy = legacy_highlight
        exact = create(:annotation, book: pirandello, device: device, content: "Una delle poche cose.",
          added_at: Time.utc(2026, 12, 20, 13, 15, 5), location_start: 56, location_end: 58)

        described_class.import_bundle(state)

        expect(exact.reload).to have_attributes(user_id: serena.id, position_start: 8251)
        expect(legacy.reload).to have_attributes(user_id: nil, position_start: nil)
      end
    end

    it "takes neither of two clippings that fit a sidecar entry equally" do
      twins = Array.new(2) do
        create(:annotation, book: camus, device: device, content: "Oggi la mamma è morta.",
          added_at: Time.utc(2026, 12, 22, 13, 6, 38), location_start: 8, location_end: 13)
      end

      described_class.import_bundle(his)

      expect(twins.map { |row| row.reload.attributes.values_at("user_id", "position_start") }).to eq([ [ nil, nil ], [ nil, nil ] ])
      expect(Annotation.where(book_id: camus.id, source: "sidecar", user_id: nicola.id).count).to eq(3)
    end

    describe "two readers who highlight the same passage" do
      let(:first_time) { Time.utc(2026, 12, 22, 13, 5, 50) }
      let(:second_time) { Time.utc(2026, 12, 22, 20, 30, 12) }
      let(:his) { synced_state(book: camus, device: device, user: nicola, azw3r: highlight_at(first_time, 6363, 6944)) }
      let(:hers) { synced_state(book: camus, device: device, user: serena, azw3r: highlight_at(second_time, 6363, 6944)) }
      let(:clippings) do
        passage = "Ho pensato che era pur sempre una domenica di meno."
        clipping("Lo straniero (Albert Camus)", "Highlight", "43-47", "Tuesday, December 22, 2026 2:05:50 PM", passage) +
          clipping("Lo straniero (Albert Camus)", "Highlight", "43-47", "Tuesday, December 22, 2026 9:30:12 PM", passage)
      end
      let(:two_rows) do
        [ "Nicola", "Serena" ].zip([ first_time, second_time ]).map do |reader, time|
          [ reader, time, "Ho pensato che era pur sempre una domenica di meno.", 43, 6363 ]
        end
      end

      def both
        Annotation.where(book_id: camus.id).order(:added_at)
          .map { |row| [ row.user&.name, row.added_at, row.content, row.location_start, row.position_start ] }
      end

      it "have a row each when the sidecars come first" do
        [ his, hers ].each { |state| described_class.import_bundle(state) }
        Library::Clippings.import(device, clippings)

        expect(both).to eq(two_rows)
      end

      it "have a row each when the clippings come first" do
        Library::Clippings.import(device, clippings)
        [ hers, his ].each { |state| described_class.import_bundle(state) }

        expect(both).to eq(two_rows)
      end

      it "have a row each when the second reader's sidecar comes after the clippings" do
        described_class.import_bundle(his)
        Library::Clippings.import(device, clippings)
        described_class.import_bundle(hers)

        expect(both).to eq(two_rows)
      end
    end

    it "never changes the reader an annotation already has" do
      Library::Clippings.import(device, camus_clippings)
      described_class.import_bundle(his)
      taken = Annotation.where(user_id: nicola.id).order(:id).map(&:attributes)

      # The same sidecar met again as another reader's.
      described_class.import_bundle(synced_state(book: camus, device: device, user: serena, azw3r: capture("camus_reader1")))

      expect(Annotation.where(user_id: nicola.id).order(:id).map(&:attributes)).to eq(taken)
      expect(Annotation.where(book_id: camus.id, user_id: serena.id).pluck(:source, :content)).to eq([ [ "sidecar", nil ] ] * 3)
    end

    it "gives nobody's annotations to the reader whose sidecar holds them, once" do
      nobodys = synced_state(book: camus, device: device, azw3r: capture("camus_reader1"))
      described_class.import_bundle(nobodys)

      expect(described_class.import_bundle(his)).to eq(3)
      expect(Annotation.where(book_id: camus.id).pluck(:user_id)).to eq([ nicola.id ] * 3)

      # Met again in nobody's sidecar they are still his, and still three.
      expect(described_class.import_bundle(nobodys)).to eq(0)
      expect(Annotation.where(book_id: camus.id).pluck(:user_id)).to eq([ nicola.id ] * 3)
    end
  end
end
