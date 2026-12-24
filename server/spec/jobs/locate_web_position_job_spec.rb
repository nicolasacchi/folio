require "rails_helper"

RSpec.describe LocateWebPositionJob do
  let(:book) { create(:book) }
  let!(:file) { kindle_text_file(book) }
  let(:kindle) { create(:device, daemon_features: { "resume" => true }) }
  let(:place) { create(:reader_position, book: book, fraction: 0.6, percent: 60.0, context: page_at(120)) }

  before { allow(Rails).to receive(:cache).and_return(ActiveSupport::Cache::MemoryStore.new) }

  it "works a place out once per window, however many pages are turned" do
    create(:delivery, book: book, device: kindle)

    expect { 5.times { described_class.request(place) } }
      .to have_enqueued_job(described_class).with(book.id, place.user_id).exactly(:once)
  end

  it "looks at the page that is the last one when it runs" do
    place.update!(context: page_at(150))

    described_class.perform_now(book.id, place.user_id)

    expect(place.reload.kindle_position).to eq(offset_of(novel, 150))
  end

  it "does nothing for a book on no Kindle that opens books at the website's place" do
    create(:delivery, book: book, device: create(:device, daemon_features: { "resume" => false }))
    create(:delivery, book: book, device: create(:device, daemon_features: nil))
    create(:delivery, book: book, device: kindle, removed_at: 1.day.ago)

    expect { described_class.request(place) }.not_to have_enqueued_job(described_class)
  end

  it "does nothing for the page of a book's text version, which no Kindle position fits" do
    create(:delivery, book: book, device: kindle)

    expect { described_class.request(create(:reader_position, book: book, variant: "text")) }
      .not_to have_enqueued_job(described_class)
  end

  it "ignores a book or a reader deleted in the meantime" do
    expect { described_class.perform_now(-1, -1) }.not_to raise_error
  end
end
