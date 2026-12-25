require "rails_helper"

RSpec.describe Library::Reconversion do
  let(:book) { create(:book) }
  let(:source) { create(:book_file, book: book, format: "epub") }

  before do
    create(:book_file, book: book, format: "azw3", source: "converted", path: "#{book.public_id}/copy.azw3")
    create(:conversion, book: book, book_file: source, target_format: "azw3", status: "completed")
  end

  it "makes a copy again once its source has another content, and only once" do
    source.update!(sha256: "new")

    expect { 2.times { described_class.call(source) } }.to have_enqueued_job(ConvertBookJob).once
    expect(book.conversions.active.sole).to have_attributes(book_file: source, target_format: "azw3")
  end

  it "leaves a copy alone that is of the present content" do
    expect { described_class.call(source) }.not_to have_enqueued_job(ConvertBookJob)
  end

  it "converts nothing from a protected file" do
    source.update!(sha256: "new", drm: "adept")

    expect { described_class.call(source) }.not_to have_enqueued_job(ConvertBookJob)
  end
end
