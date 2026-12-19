require 'rails_helper'

RSpec.describe EnsureKindleFormatJob do
  # Locks in that deriving the list from Conversion::SOURCE_PREFERENCE (see
  # the constant's comment) preserves the exact ordering this job had
  # before the two lists were consolidated.
  it "keeps the pre-consolidation source preference order" do
    expect(described_class::CONVERSION_SOURCE_PREFERENCE).to eq(
      %w[epub fb2 docx html htmlz odt rtf lit cbz cbr djvu]
    )
  end

  it "does nothing when the book already has a Kindle-openable file" do
    book = create(:book)
    create(:book_file, :on_disk, book: book, format: "azw3")

    expect { described_class.perform_now(book.id) }.not_to change(Conversion, :count)
  end

  it "queues a conversion from the richest available non-Kindle format" do
    book = create(:book)
    create(:book_file, :on_disk, book: book, format: "html")
    epub = create(:book_file, :on_disk, book: book, format: "epub")

    expect { described_class.perform_now(book.id) }.to change(Conversion, :count).by(1)

    conversion = book.conversions.sole
    expect(conversion.book_file).to eq(epub)
    expect(conversion.target_format).to eq("mobi")
  end

  it "does nothing when the book has no convertible source file" do
    book = create(:book)

    expect { described_class.perform_now(book.id) }.not_to change(Conversion, :count)
  end

  it "treats losing the create! race to another worker as a no-op instead of raising" do
    book = create(:book)
    create(:book_file, :on_disk, book: book, format: "epub")
    # Simulate two workers both passing the active-scope pre-check before
    # either commits: book.conversions.create! is stubbed to raise the same
    # error the partial unique index (index_conversions_on_active_book_target)
    # raises when a concurrent worker's insert lands first.
    allow(Book).to receive(:find_by).with(id: book.id).and_return(book)
    allow(book.conversions).to receive(:create!).and_raise(
      ActiveRecord::RecordNotUnique.new("UNIQUE constraint failed: index_conversions_on_active_book_target")
    )

    expect { described_class.perform_now(book.id) }.not_to raise_error
    expect(Conversion.count).to eq(0)
    expect(ConvertBookJob).not_to have_been_enqueued
  end

  describe "an identical conversion that failed before" do
    let(:book) { create(:book) }
    let!(:epub) { create(:book_file, :on_disk, book: book, format: "epub") }

    before { create(:conversion, book: book, book_file: epub, target_format: "mobi", status: "failed", error: "No space left on device") }

    it "is not re-enqueued automatically" do
      expect { described_class.perform_now(book.id) }.not_to change(Conversion, :count)
    end

    it "is retried on an explicit user action (force)" do
      expect { described_class.perform_now(book.id, force: true) }.to change(Conversion, :count).by(1)
      expect(book.conversions.order(:id).last).to have_attributes(status: "pending", target_format: "mobi")
    end

    it "no longer counts once an identical conversion has completed since" do
      create(:conversion, book: book, book_file: epub, target_format: "mobi", status: "completed")

      expect(Conversion.failed_before?(epub, "mobi")).to be(false)
    end
  end

  describe "a mixed book whose protected file holds the MOBI slot" do
    it "converts to AZW3 instead of a MOBI that could never be stored" do
      book = create(:book)
      create(:book_file, :on_disk, book: book, format: "mobi", drm: "mobi")
      epub = create(:book_file, :on_disk, book: book, format: "epub", drm: "none")

      expect { described_class.perform_now(book.id) }.to change(Conversion, :count).by(1)
      expect(book.conversions.sole).to have_attributes(book_file: epub, target_format: "azw3")
    end

    it "does nothing, and says why, when both Kindle slots are taken by protected files" do
      book = create(:book)
      create(:book_file, :on_disk, book: book, format: "mobi", drm: "mobi")
      create(:book_file, :on_disk, book: book, format: "azw3", drm: "mobi")
      create(:book_file, :on_disk, book: book, format: "epub", drm: "none")

      expect { described_class.perform_now(book.id, force: true) }.not_to change(Conversion, :count)
      expect(book.reload.kindle_blocked_by_drm?).to be(true)
    end

    it "gives the reader's epub fallback a clear reason instead of a doomed conversion" do
      book = create(:book)
      create(:book_file, :on_disk, book: book, format: "epub", drm: "adept")
      create(:book_file, :on_disk, book: book, format: "docx", drm: "none")

      expect(book.conversion_source_for("epub")).to be_nil
      expect(book.conversion_blocker("epub")).to include("DRM-protected").and include("EPUB")
    end
  end
end
