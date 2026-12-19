require "rails_helper"
require "rubygems/package"

RSpec.describe Library::SidecarAnnotations do
  let(:book) { create(:book, title: "Il nome della rosa") }
  let(:device) { create(:device) }

  # Synthetic KRDS blob (the real fixtures hold an empty annotation cache,
  # so the object layout used here is the provisional one documented in the
  # service, not a verified device capture).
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
    it "finds nothing in the real fixtures" do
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

    it "does not mistake a note that looks like a number or a time for a position" do
      bytes = blob(annotation("note", str("100:0"), str("1984"), str("12:30 lunch")))

      expect(described_class.extract(bytes).sole).to have_attributes(position_start: 100, position_end: 100)
    end

    it "ignores objects without a position-like string and unknown kinds" do
      bytes = blob(annotation("highlight", str("no position")), annotation("sticker", str("12")))
      expect(described_class.extract(bytes)).to eq([])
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
end
