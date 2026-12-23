require "rails_helper"

# Every job entry point refuses a DRM-protected source early, with a clear
# non-retried outcome instead of a failed Calibre run.
RSpec.describe "DRM hands-off in jobs" do
  let(:book) { create(:book) }

  before do
    allow(Calibre).to receive(:convert).and_raise("Calibre must not run")
    allow(Calibre).to receive(:extract_text).and_raise("Calibre must not run")
    allow(Library::Ocr).to receive(:call).and_raise("OCR must not run")
  end

  describe ConvertBookJob do
    it "records the refusal without running Calibre" do
      source = create(:book_file, :on_disk, book: book, format: "epub", drm: "adept")
      conversion = create(:conversion, book: book, book_file: source, target_format: "azw3")

      expect { described_class.perform_now(conversion.id) }.not_to raise_error

      expect(conversion.reload).to be_failed
      expect(conversion.error).to eq(Conversion::DRM_REFUSAL)
      expect(book.book_files.count).to eq(1)
    end
  end

  describe OcrBookJob do
    it "refuses a protected pdf" do
      source = create(:book_file, :on_disk, book: book, format: "pdf", drm: "pdf")
      conversion = create(:conversion, :ocr, book: book, book_file: source)

      expect { described_class.perform_now(conversion.id) }.not_to raise_error

      expect(conversion.reload.error).to eq(Conversion::DRM_REFUSAL)
    end
  end

  describe TextCompanionJob do
    it "refuses a protected pdf" do
      source = create(:book_file, :on_disk, book: book, format: "pdf", drm: "pdf")
      conversion = create(:conversion, :text, book: book, book_file: source)

      expect { described_class.perform_now(conversion.id) }.not_to raise_error

      expect(conversion.reload.error).to eq(Conversion::DRM_REFUSAL)
      expect(source.reload.text_path).to be_nil
    end
  end

  describe EnsureKindleFormatJob do
    it "creates no conversion from a protected file" do
      create(:book_file, book: book, format: "epub", drm: "adept")

      expect { described_class.perform_now(book.id) }.not_to change(Conversion, :count)
    end

    it "converts from the unprotected file of a mixed book" do
      create(:book_file, book: book, format: "epub", drm: "adept")
      docx = create(:book_file, book: book, format: "docx", drm: "none")

      expect { described_class.perform_now(book.id) }.to change(Conversion, :count).by(1)
      expect(book.conversions.sole.book_file).to eq(docx)
    end

    it "never uses a KFX as a conversion source" do
      create(:book_file, book: book, format: "kfx", drm: "none")

      expect { described_class.perform_now(book.id) }.not_to change(Conversion, :count)
    end

    it "does not re-enqueue an identical conversion that already failed" do
      source = create(:book_file, book: book, format: "epub")
      create(:conversion, book: book, book_file: source, target_format: "mobi", status: "failed", error: "boom")

      expect { described_class.perform_now(book.id) }.not_to change(Conversion, :count)
    end

    it "retries when the source bytes changed" do
      source = create(:book_file, book: book, format: "epub")
      create(:conversion, book: book, book_file: source, target_format: "mobi", status: "failed", error: "boom")
      source.update!(sha256: "new-bytes")

      expect { described_class.perform_now(book.id) }.to change(Conversion, :count).by(1)
    end
  end

  describe IndexBookJob do
    it "does not extract text from a protected file" do
      book.update!(fulltext_enabled: true)
      create(:book_file, :on_disk, book: book, format: "epub", drm: "adept")
      allow(Calibre).to receive(:available?).and_return(true)

      expect(Calibre).not_to receive(:extract_text)
      described_class.perform_now(book.id)
    end
  end

  describe PrepareKindleFileJob do
    it "does nothing for a protected file" do
      create(:book_file, :on_disk, book: book, format: "azw3", drm: "mobi")

      expect(Library::KindlePrep).not_to receive(:prepare!)
      described_class.perform_now(book.id)
    end
  end

  describe Reader::Anchor do
    it "yields no snippet or anchor for a protected file" do
      file = create(:book_file, :on_disk, book: book, format: "azw3", drm: "mobi")

      expect(Library::Mobi).not_to receive(:raw_text)
      expect(described_class.snippet_at(file, 100)).to eq(before: "", exact: "", after: "")
      expect(described_class.locate(file, "anything")).to be_nil
    end
  end
end
