require "rails_helper"

RSpec.describe BookFile, "DRM handling" do
  describe "#drm_protected?" do
    it "is false for nil (not inspected), none and unknown, true for any scheme" do
      [ nil, "none", "unknown" ].each { |value| expect(build(:book_file, drm: value)).not_to be_drm_protected }
      %w[mobi kfx adept lcp epub_other pdf].each { |value| expect(build(:book_file, drm: value)).to be_drm_protected }
    end

    it "rejects values outside Library::Drm::VALUES" do
      expect(build(:book_file, drm: "bogus")).not_to be_valid
    end

    it "has matching scopes" do
      protected_file = create(:book_file, drm: "adept")
      clean = create(:book_file, drm: "none")
      unchecked = create(:book_file, drm: nil)
      unknown = create(:book_file, drm: "unknown")

      expect(described_class.drm_protected).to contain_exactly(protected_file)
      expect(described_class.unprotected).to contain_exactly(clean, unchecked, unknown)
      expect(described_class.drm_unchecked).to contain_exactly(unchecked)
    end
  end

  describe "#inspect_drm!" do
    it "records the verdict and the time, reading the file only" do
      file = create(:book_file, :on_disk, format: "azw3")
      File.binwrite(file.absolute_path, MobiFixture.build(encryption: 2))
      before = File.binread(file.absolute_path)

      expect(file.inspect_drm!).to eq("mobi")
      expect(file.reload).to have_attributes(drm: "mobi", drm_checked_at: be_present)
      expect(File.binread(file.absolute_path)).to eq(before)
    end

    it "leaves a file missing on disk uninspected" do
      file = create(:book_file, format: "azw3")

      expect(file.inspect_drm!).to be_nil
      expect(file.reload).to have_attributes(drm: nil, drm_checked_at: nil)
    end
  end

  describe "hands off a protected file" do
    let(:file) do
      create(:book_file, :on_disk, format: "azw3", drm: "mobi",
             prepared_path: "prepared/x.mobi", prepared_source_sha256: "same", prepared_sha256: "prep", prepared_size: 9,
             ocr_path: "ocr/x.pdf", ocr_sha256: "ocr", ocr_size: 7, ocr_source_sha256: "same")
    end

    before { file.update_columns(sha256: "same") }

    it "is not preparable by Library::KindlePrep, and prepare! does nothing" do
      expect(Library::KindlePrep.preparable?(file)).to be(false)
      expect(file.needs_preparation?).to be(false)
      expect(Calibre).not_to receive(:convert)
      expect(Calibre).not_to receive(:run)
      expect(Library::KindlePrep.prepare!(file)).to be_nil
    end

    it "delivers the original bytes even if stale companion columns exist" do
      FileUtils.mkdir_p(file.prepared_absolute_path.dirname)
      File.write(file.prepared_absolute_path, "prepared")
      FileUtils.mkdir_p(file.ocr_absolute_path.dirname)
      File.write(file.ocr_absolute_path, "ocr")

      %w[auto original text].each do |variant|
        expect(file.delivery_path(variant: variant)).to eq(file.absolute_path)
        expect(file.delivery_sha256(variant: variant)).to eq("same")
        expect(file.delivery_size(variant: variant)).to eq(file.size)
        expect(file.delivery_format(variant: variant)).to eq("azw3")
      end
      expect(file.read_source_path).to eq(file.absolute_path)
    ensure
      FileUtils.rm_f(file.prepared_absolute_path)
      FileUtils.rm_f(file.ocr_absolute_path)
    end
  end

  describe "Book pickers" do
    let(:book) { create(:book) }

    it "never offers a protected file as kindle, readable or OCR file" do
      create(:book_file, book: book, format: "epub", drm: "adept")
      create(:book_file, book: book, format: "azw3", drm: "mobi")
      create(:book_file, book: book, format: "pdf", drm: "pdf")

      expect(book.kindle_file).to be_nil
      expect(book.readable_file).to be_nil
      expect(book.ocr_candidate_file).to be_nil
      expect(book.conversion_source_for("mobi")).to be_nil
      expect(book.conversion_source_for("epub")).to be_nil
      expect(book).to be_drm_only
      expect(book).to be_kindle_blocked_by_drm
    end

    it "keeps a mixed book working through its unprotected file" do
      create(:book_file, book: book, format: "epub", drm: "adept")
      pdf = create(:book_file, book: book, format: "pdf", drm: "none")

      expect(book.kindle_file).to eq(pdf)
      expect(book.readable_file).to eq(pdf)
      expect(book.conversion_source_for("azw3")).to eq(pdf)
      expect(book.conversion_source_for("epub")).to be_nil # the protected EPUB holds that slot
      expect(book).not_to be_drm_only
      expect(book).not_to be_kindle_blocked_by_drm
    end

    it "does not block a book whose protected file is outweighed by a convertible one" do
      create(:book_file, book: book, format: "azw3", drm: "mobi")
      docx = create(:book_file, book: book, format: "docx", drm: "none")

      expect(book.kindle_file).to be_nil
      expect(book.conversion_source_for("mobi")).to eq(docx)
      expect(book).not_to be_kindle_blocked_by_drm
    end
  end
end
