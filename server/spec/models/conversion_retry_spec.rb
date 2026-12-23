require "rails_helper"

RSpec.describe Conversion do
  it "no longer lists KFX as a conversion source" do
    expect(described_class::SOURCE_PREFERENCE).not_to include("kfx")
    expect(described_class::UNCONVERTIBLE_SOURCE_FORMATS).to include("kfx")
  end

  describe ".failed_before?" do
    let(:book) { create(:book) }
    let(:file) { create(:book_file, book: book, format: "epub") }

    it "stamps the source sha on create" do
      expect(create(:conversion, book: book, book_file: file).source_sha256).to eq(file.sha256)
    end

    it "is true once an identical conversion failed" do
      create(:conversion, book: book, book_file: file, status: "failed", error: "boom")

      expect(described_class.failed_before?(file, "azw3")).to be(true)
      expect(described_class.failed_before?(file, "mobi")).to be(false)
    end

    it "is false when the source bytes changed since the failure" do
      create(:conversion, book: book, book_file: file, status: "failed", error: "boom")
      file.update!(sha256: "changed")

      expect(described_class.failed_before?(file, "azw3")).to be(false)
    end

    it "does not count a worker timeout as a failure of the file" do
      create(:conversion, book: book, book_file: file, status: "failed", error: described_class::TIMEOUT_ERROR)

      expect(described_class.failed_before?(file, "azw3")).to be(false)
    end

    it "ignores completed conversions" do
      create(:conversion, book: book, book_file: file, status: "completed")

      expect(described_class.failed_before?(file, "azw3")).to be(false)
    end
  end
end
