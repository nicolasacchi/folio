require 'rails_helper'

RSpec.describe Library::KindlePrep do
  let(:book) { create(:book) }
  let(:file) { create(:book_file, book: book, format: "azw3", sha256: "src-sha") }

  before do
    MobiFixture.write(file.absolute_path,
      exth: { 113 => "0a37-uuid", 112 => "calibre:0a37", 501 => "EBOK", 100 => "An Author" })
    allow(Calibre).to receive(:available?).and_return(false)
  end

  it "rewrites the store identity in the prepared copy" do
    described_class.prepare!(file)
    file.reload

    expect(file.prepared_path).to be_present
    expect(file.prepared_source_sha256).to eq("src-sha")
    expect(file.prepared_sha256).to eq(Library.sha256(file.prepared_absolute_path))
    expect(file.prepared_size).to eq(File.size(file.prepared_absolute_path))

    # No ASIN left, and the cdeType says personal document — the scanner
    # leaves AZW3 rows typeless without one, which the Library UI renders
    # as a cover-less text tile.
    identity = Library::MobiCde.parse(file.prepared_absolute_path)
    expect(identity).to eq(asin: nil, cde_type: "PDOC")
    expect(file.asin).to be_nil
    expect(file.cde_type).to eq("PDOC")

    # Non-identity records survive untouched.
    records = Library::MobiCde.exth_records(file.prepared_absolute_path)
    expect(records[100]).to eq("An Author")
    # The neutralized ASIN records are still present, under unknown type ids.
    expect(records[113 + 6000]).to eq("0a37-uuid")
    expect(records[112 + 6000]).to eq("calibre:0a37")
  end

  it "neutralizes an odd-length cdeType instead of rewriting it" do
    MobiFixture.write(file.absolute_path, exth: { 501 => "MAGZ!" })
    described_class.prepare!(file)

    records = Library::MobiCde.exth_records(file.prepared_absolute_path)
    expect(records[501]).to be_nil
    expect(records[501 + 6000]).to eq("MAGZ!")
  end

  it "leaves the source file untouched" do
    original = File.binread(file.absolute_path)
    described_class.prepare!(file)
    expect(File.binread(file.absolute_path)).to eq(original)
  end

  it "makes delivery helpers point at the prepared copy" do
    described_class.prepare!(file)
    file.reload

    expect(file).to be_prepared_fresh
    expect(file).not_to be_needs_preparation
    expect(file.delivery_path).to eq(file.prepared_absolute_path)
    expect(file.delivery_sha256).to eq(file.prepared_sha256)
  end

  it "detects staleness when the source changes" do
    described_class.prepare!(file)
    file.reload
    file.update!(sha256: "new-sha")

    expect(file).not_to be_prepared_fresh
    expect(file).to be_needs_preparation
    expect(file.delivery_sha256).to eq("new-sha")
  end

  it "declines non-mobi formats" do
    pdf = create(:book_file, book: create(:book), format: "pdf")
    expect(described_class.prepare!(pdf)).to be_nil
    expect(pdf).not_to be_needs_preparation
  end

  it "copes with files that have no EXTH block" do
    File.binwrite(file.absolute_path, "not a mobi at all")
    file.update!(sha256: "raw")

    expect { described_class.prepare!(file) }.not_to raise_error
    expect(file.reload).to be_prepared_fresh
  end

  describe "azw3 → joint mobi transcode" do
    it "converts through calibre and delivers a .mobi" do
      allow(Calibre).to receive(:available?).and_return(true)
      allow(Calibre).to receive(:convert) do |_source, staging, options:|
        expect(options).to eq([ "--mobi-file-type", "both" ])
        MobiFixture.write(staging.to_s, exth: { 113 => "re-added-uuid", 501 => "EBOK" })
      end

      described_class.prepare!(file)
      file.reload

      expect(file.prepared_path).to end_with(".mobi")
      expect(file.delivery_format).to eq("mobi")
      expect(file.delivery_filename).to eq("#{File.basename(file.filename, '.*')}.mobi")
      # The transcode output still gets its identity rewritten.
      expect(Library::MobiCde.parse(file.prepared_absolute_path)).to eq(asin: nil, cde_type: "PDOC")
    end

    it "falls back to the byte-patched copy when the transcode fails" do
      allow(Calibre).to receive(:available?).and_return(true)
      allow(Calibre).to receive(:convert).and_raise(Calibre::Error, "boom")

      described_class.prepare!(file)
      file.reload

      expect(file.prepared_path).to end_with(".azw3")
      expect(file.delivery_filename).to end_with(".azw3")
      expect(Library::MobiCde.parse(file.prepared_absolute_path)).to eq(asin: nil, cde_type: "PDOC")
    end

    it "never copies, patches or delivers a file Calibre refuses as DRM-protected" do
      allow(Calibre).to receive(:available?).and_return(true)
      allow(Calibre).to receive(:convert).and_raise(Calibre::DrmProtected, "DRMError")

      expect(described_class.prepare!(file)).to be_nil

      file.reload
      expect(file.prepared_path).to be_nil
      expect(file).to be_drm_protected
    end

    it "patches every MOBI header in a joint file" do
      path = Rails.root.join("tmp", "test_storage", "joint.mobi").to_s
      MobiFixture.write_joint(path, exth: { 113 => "uuid", 501 => "EBOK" })

      expect(described_class.neutralize_store_identity!(path)).to be(true)

      contents = File.binread(path)
      # Both EXTH copies rewritten: no live ASIN record, both cdeTypes PDOC.
      expect(contents.scan("PDOC").size).to eq(2)
      expect(contents.scan("EBOK")).to be_empty
      expect(Library::MobiCde.parse(path)).to eq(asin: nil, cde_type: "PDOC")
    end

    it "transcodes MOBI6-only sources too (the mobi7 reader has no chrome nav)" do
      mobi = create(:book_file, book: create(:book), format: "mobi", sha256: "m6")
      MobiFixture.write(mobi.absolute_path, exth: { 501 => "EBOK" })
      allow(Calibre).to receive(:available?).and_return(true)
      allow(Calibre).to receive(:convert) do |_source, staging, options:|
        MobiFixture.write_joint(staging.to_s, exth: { 501 => "EBOK" })
      end

      described_class.prepare!(mobi)

      expect(Calibre).to have_received(:convert)
      expect(Library::MobiCde.parse(mobi.reload.prepared_absolute_path)).to eq(asin: nil, cde_type: "PDOC")
    end

    it "leaves already-joint sources on the byte-patch path" do
      joint = create(:book_file, book: create(:book), format: "mobi", sha256: "j1")
      MobiFixture.write_joint(joint.absolute_path, exth: { 113 => "uuid", 501 => "EBOK" })
      allow(Calibre).to receive(:available?).and_return(true)
      allow(Calibre).to receive(:convert)

      described_class.prepare!(joint)

      expect(Calibre).not_to have_received(:convert)
      expect(Library::MobiCde.parse(joint.reload.prepared_absolute_path)).to eq(asin: nil, cde_type: "PDOC")
    end
  end

  describe "cover embedding" do
    let(:jpeg) { "\xFF\xD8\xFF\xE0jpeg-bytes".b }
    let(:png) { "\x89PNG\r\n\x1A\nxx".b }
    let(:path) { Rails.root.join("tmp", "test_storage", "cover-case.mobi").to_s }
    let(:cover_file) { Library.cover_path(book) }

    before do
      FileUtils.mkdir_p(cover_file.dirname)
      File.binwrite(cover_file, jpeg)
      allow(Calibre).to receive(:available?).and_return(true)
    end

    # Stands in for ebook-meta/ebook-convert producing a good cover.
    def good_file(to)
      MobiFixture.write_with_images(to.to_s, images: [ jpeg ], cover_offset: 0)
    end

    it "recognises JPEG, PNG and GIF targets as resolvable" do
      [ jpeg, png, "GIF89a..".b ].each do |image|
        MobiFixture.write_with_images(path, images: [ image ], cover_offset: 0)
        expect(described_class.embedded_cover?(path)).to be(true)
      end
    end

    it "does not re-embed a valid cover" do
      MobiFixture.write_with_images(path, images: [ jpeg ], cover_offset: 0)
      allow(Calibre).to receive(:run)

      described_class.embed_cover(path, book)

      expect(Calibre).not_to have_received(:run)
    end

    it "treats a cover index past the record table as dangling" do
      MobiFixture.write_with_images(path, images: [ jpeg ], cover_offset: 80)
      expect(described_class.embedded_cover?(path)).to be(false)
    end

    it "treats 0xFFFFFFFF as dangling" do
      MobiFixture.write_with_images(path, images: [ jpeg ], cover_offset: 0xFFFFFFFF)
      expect(described_class.embedded_cover?(path)).to be(false)
    end

    it "treats a cover that points at a non-image record as dangling" do
      MobiFixture.write_with_images(path, images: [ "FLIS\x00\x00".b ], cover_offset: 0)
      expect(described_class.embedded_cover?(path)).to be(false)
    end

    [ 80, 0xFFFFFFFF ].each do |dangling|
      it "embeds a cover when record 201 dangles (#{dangling}) and ebook-meta alone cannot fix it" do
        MobiFixture.write_with_images(path, images: [ jpeg ], cover_offset: dangling)
        # ebook-meta leaves a dangling record untouched (verified with calibre)
        allow(Calibre).to receive(:run)
        allow(Calibre).to receive(:convert) { |_src, target, **| good_file(target) }

        described_class.embed_cover(path, book)

        expect(Calibre).to have_received(:run).with("ebook-meta", path, "--cover", cover_file.to_s)
        expect(Calibre).to have_received(:convert)
        expect(described_class.embedded_cover?(path)).to be(true)
        expect(Dir.glob("#{path.delete_suffix('.mobi')}.rebuilt*")).to be_empty
      end
    end

    it "skips the rebuild when ebook-meta already produced a resolvable cover" do
      MobiFixture.write_with_images(path, images: [ jpeg ], cover_offset: nil)
      allow(Calibre).to receive(:run) { good_file(path) }
      allow(Calibre).to receive(:convert)

      described_class.embed_cover(path, book)

      expect(Calibre).not_to have_received(:convert)
      expect(described_class.embedded_cover?(path)).to be(true)
    end

    it "logs a warning when the file still has no resolvable cover" do
      MobiFixture.write_with_images(path, images: [ jpeg ], cover_offset: 80)
      allow(Calibre).to receive(:run)
      allow(Calibre).to receive(:convert) # produces nothing
      allow(Rails.logger).to receive(:warn)

      described_class.embed_cover(path, book)

      expect(Rails.logger).to have_received(:warn).with(/still has no resolvable embedded cover/)
    end

    it "passes the catalog cover to the transcode when the source cover dangles" do
      mobi = create(:book_file, book: book, format: "mobi", sha256: "dangle")
      MobiFixture.write_with_images(mobi.absolute_path, images: [ jpeg ], cover_offset: 80)
      allow(Calibre).to receive(:convert) { |_src, target, **| good_file(target) }
      allow(Calibre).to receive(:run)

      described_class.prepare!(mobi)

      expect(Calibre).to have_received(:convert)
        .with(anything, anything, options: [ "--mobi-file-type", "both", "--cover", cover_file.to_s ])
      expect(described_class.embedded_cover?(mobi.reload.prepared_absolute_path)).to be(true)
    end

    it "leaves a DRM-protected file untouched" do
      protected_file = create(:book_file, book: book, format: "mobi", sha256: "drm", drm: "calibre")
      MobiFixture.write_with_images(protected_file.absolute_path, images: [ jpeg ], cover_offset: 80)
      original = File.binread(protected_file.absolute_path)
      allow(Calibre).to receive(:run)
      allow(Calibre).to receive(:convert)

      expect(described_class.prepare!(protected_file)).to be_nil

      expect(Calibre).not_to have_received(:run)
      expect(Calibre).not_to have_received(:convert)
      expect(File.binread(protected_file.absolute_path)).to eq(original)
      expect(protected_file.reload.prepared_path).to be_nil
    end
  end
end
